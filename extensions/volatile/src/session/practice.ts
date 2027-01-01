/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import * as vscode from 'vscode';
import { EngineError, EngineErrorCode, EngineRange, EngineSymbol, nameOf, Plan, PlanTask, Result } from '../engine/protocol';
import { EngineService, Repository } from '../engine/service';
import { Session, SessionFile, SessionStore } from './store';

const LAST_SESSION_KEY = 'volatile.lastSession';

/** A problem with a localized message that tells the learner what to do. */
export class PracticeError extends Error { }

/** What can be said about a task without judging the attempt. */
export interface TaskProgress {
	/** `missing` means that the practice file does not contain the definition. */
	readonly state: 'notStarted' | 'inProgress' | 'missing';
	/** Where the definition is in the practice file. */
	readonly range?: EngineRange;
}

/** Creates practice sessions and opens their files. */
export class PracticeService implements vscode.Disposable {
	private readonly taskChanged = new vscode.EventEmitter<Session>();
	/** Fires when the learner turns to another practice or task, with the new state of the session. */
	readonly onDidChangeTask = this.taskChanged.event;
	/** Fires when the original code changes, which may concern any practice. */
	readonly onDidChangeOriginals: vscode.Event<void>;

	constructor(
		private readonly engines: EngineService,
		private readonly store: SessionStore,
		private readonly workspaceState: vscode.Memento,
	) {
		this.onDidChangeOriginals = engines.onDidChangeSources;
	}

	/** Returns the sessions of some folders. The last one of this window comes first, then the last used ones. */
	async list(folders: readonly vscode.Uri[]): Promise<Session[]> {
		const sessions = (await Promise.all(folders.map(folder => this.store.list(folder.fsPath)))).flat();
		const last = this.workspaceState.get<string>(LAST_SESSION_KEY);
		return sessions.sort((a, b) => Number(b.id === last) - Number(a.id === last) || b.lastActiveAt - a.lastActiveAt);
	}

	isPracticeFile(uri: vscode.Uri): boolean {
		return uri.scheme === 'file' && this.store.isPracticeFile(uri.fsPath);
	}

	/** Returns the session that a practice file belongs to. */
	async find(uri: vscode.Uri): Promise<Session | undefined> {
		return uri.scheme === 'file' ? this.store.find(uri.fsPath) : undefined;
	}

	/** The practice file with the copy of a definition. */
	fileOf(session: Session, symbol: EngineSymbol): vscode.Uri {
		return vscode.Uri.file(this.store.practiceFile(session, symbol.path));
	}

	/** Copies the code that the tasks need, and hides the implementation of every task in the copy. */
	async create(repository: Repository, roots: readonly string[], plan: Plan, token?: vscode.CancellationToken): Promise<Session> {
		const slice = await cut(repository, plan, token);
		const fingerprints = await repository.request('learning/fingerprints', {
			paths: slice.files.map(file => file.path),
			symbols: [...plan.tasks, ...plan.references].map(({ symbol }) => symbol.id),
		}, token);
		// The code can be edited between two questions. A session has to describe one state of it.
		const isConsistent = slice.files.every(file => fingerprints.files[file.path] === file.sourceHash)
			&& plan.tasks.every(task => fingerprints.symbols[task.symbol.id] === task.hash);
		if (!isConsistent) {
			throw new PracticeError(vscode.l10n.t("The code changed in the meantime. Try again."));
		}

		const files = await Promise.all(slice.files.map(async ({ path, role, text }): Promise<SessionFile> => ({
			path,
			role,
			reference: text,
			practice: await hideTasks(repository, text, plan.tasks.filter(task => task.symbol.path === path), token),
		})));
		if (token?.isCancellationRequested) {
			throw new EngineError(EngineErrorCode.Cancelled, 'Cancelled before the files were written');
		}
		return this.store.create({
			repository: repository.folder.fsPath,
			roots,
			plan,
			currentTask: plan.tasks[0].symbol.id,
			fingerprints,
			sourceRoots: slice.sourceRoots,
			externalModules: slice.externalModules,
			omittedStatements: slice.omittedStatements,
		}, files);
	}

	/** Opens the practice file of a task. Without a task, returns to where the learner left off. */
	async open(session: Session, chosen?: PlanTask): Promise<void> {
		const task = chosen ?? currentTask(session);
		const document = await this.openFile(session, task.symbol);
		// The editor remembers its last position, which is only worth replacing for a new task or a new window.
		const selection = chosen && await this.locate(session, document, task.symbol);
		const editor = await vscode.window.showTextDocument(document, { preview: false, selection });
		if (!chosen && editor.selection.isEqual(new vscode.Selection(0, 0, 0, 0))) {
			const start = await this.locate(session, document, task.symbol);
			if (start) {
				editor.selection = new vscode.Selection(start.start, start.end);
				editor.revealRange(start, vscode.TextEditorRevealType.InCenterIfOutsideViewport);
			}
		}
		await this.turnTo(session, task);
	}

	/** Opens a definition that the tasks use, in the copy that belongs to the practice. */
	async openReference(session: Session, symbol: EngineSymbol): Promise<void> {
		const document = await this.openFile(session, symbol);
		const selection = await this.locate(session, document, symbol);
		if (!selection) {
			throw new PracticeError(vscode.l10n.t("{0} is not in the practice files, because the tasks work without it.", symbol.qualifiedName));
		}
		await vscode.window.showTextDocument(document, { preview: true, selection });
	}

	/** Remembers the task that the learner is working on. */
	async turnTo(session: Session, task: PlanTask): Promise<void> {
		const updated = await this.store.update(session, { currentTask: task.symbol.id, lastActiveAt: Date.now() });
		await this.workspaceState.update(LAST_SESSION_KEY, session.id);
		this.taskChanged.fire(updated);
	}

	/** Returns the progress of every task by id, or `undefined` if the original code is not open in this window. */
	async progress(session: Session, token?: vscode.CancellationToken): Promise<ReadonlyMap<string, TaskProgress> | undefined> {
		const repository = this.repositoryOf(session);
		return repository && new Map(await Promise.all(session.plan.tasks.map(async ({ symbol }): Promise<[string, TaskProgress]> => {
			const text = await readText(this.fileOf(session, symbol));
			if (text === undefined) {
				return [symbol.id, { state: 'missing' }];
			}
			const reference = await this.store.readReference(session, symbol.path);
			const { found, range, actual } = await repository.request('practice/inspect', { reference, text, symbol: symbol.qualifiedName }, token);
			return [symbol.id, { state: !found ? 'missing' : actual?.isPlaceholder ? 'notStarted' : 'inProgress', range }];
		})));
	}

	/** Returns the names of the definitions whose original is different from when the session started. */
	async changedOriginals(session: Session, token?: vscode.CancellationToken): Promise<string[]> {
		const before = session.fingerprints.symbols;
		const ids = Object.keys(before);
		const now = await this.repositoryOf(session)?.request('learning/fingerprints', { symbols: ids }, token);
		return now ? ids.filter(id => now.symbols[id] !== before[id]).map(nameOf) : [];
	}

	dispose(): void {
		this.taskChanged.dispose();
	}

	private async openFile(session: Session, symbol: EngineSymbol): Promise<vscode.TextDocument> {
		const uri = this.fileOf(session, symbol);
		if (!await exists(uri)) {
			throw new PracticeError(vscode.l10n.t("A file of this practice no longer exists: {0}. Start a new practice instead.", symbol.path));
		}
		return vscode.workspace.openTextDocument(uri);
	}

	/** Returns the start of a definition in a practice file. */
	private async locate(session: Session, document: vscode.TextDocument, symbol: EngineSymbol): Promise<vscode.Range | undefined> {
		const range = await this.repositoryOf(session)?.request('practice/locate', { text: document.getText(), symbol: symbol.qualifiedName });
		if (!range) {
			return undefined;
		}
		const start = new vscode.Position(range.start.line, range.start.character);
		return new vscode.Range(start, start);
	}

	/** The engine for the original code, unless its folder is not open in this window. */
	private repositoryOf(session: Session): Repository | undefined {
		return this.engines.repositoryFor(vscode.Uri.file(session.repository));
	}
}

/** The task that was opened last. */
export function currentTask({ plan, currentTask }: Session): PlanTask {
	return plan.tasks.find(task => task.symbol.id === currentTask) ?? plan.tasks[0];
}

/** Copies the smallest set of files in which the tasks and their tests still work. */
async function cut(repository: Repository, plan: Plan, token?: vscode.CancellationToken): Promise<Result<'learning/slice'>> {
	const targets = plan.tasks.map(task => task.symbol.id);
	const tests = [...new Set(plan.tasks.flatMap(task => task.tests.map(test => test.id)))];
	try {
		return await repository.request('learning/slice', { targets, tests }, token);
	} catch (error) {
		// Tests can need much more of the repository than the tasks do.
		if (tests.length > 0 && error instanceof EngineError && error.code === EngineErrorCode.ScopeTooLarge) {
			return repository.request('learning/slice', { targets }, token);
		}
		throw error;
	}
}

/** Replaces the implementation of tasks by a placeholder. */
async function hideTasks(repository: Repository, text: string, tasks: readonly PlanTask[], token?: vscode.CancellationToken): Promise<string> {
	if (tasks.length === 0) {
		return text;
	}
	const result = await repository.request('practice/render', {
		reference: text,
		edits: tasks.map(({ symbol }) => ({
			symbol: symbol.qualifiedName,
			replacement: { kind: 'stub', keepDocstring: true, comments: [] },
		})),
	}, token);
	const visible = result.edits.find(edit => edit.outcome !== 'replaced');
	if (visible) {
		throw new Error(`The implementation of ${visible.symbol} could not be hidden`);
	}
	return result.text;
}

/** Reads a file the way the learner sees it, including unsaved changes. */
async function readText(uri: vscode.Uri): Promise<string | undefined> {
	const open = vscode.workspace.textDocuments.find(document => document.uri.toString() === uri.toString());
	return open?.getText() ?? (await exists(uri) ? new TextDecoder().decode(await vscode.workspace.fs.readFile(uri)) : undefined);
}

async function exists(uri: vscode.Uri): Promise<boolean> {
	try {
		await vscode.workspace.fs.stat(uri);
		return true;
	} catch {
		return false;
	}
}
