/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import * as vscode from 'vscode';
import { EngineError, EngineErrorCode, nameOf, Plan, PlanTask, Result } from '../engine/protocol';
import { EngineService, Repository } from '../engine/service';
import { Session, SessionFile, SessionStore } from './store';

const LAST_SESSION_KEY = 'volatile.lastSession';

/** A problem with a localized message that tells the learner what to do. */
export class PracticeError extends Error { }

/** Creates practice sessions and opens their files. */
export class PracticeService {
	constructor(
		private readonly engines: EngineService,
		private readonly store: SessionStore,
		private readonly workspaceState: vscode.Memento,
	) { }

	/** Returns the sessions of some folders. The last one of this window comes first, then the last used ones. */
	async list(folders: readonly vscode.Uri[]): Promise<Session[]> {
		const sessions = (await Promise.all(folders.map(folder => this.store.list(folder.fsPath)))).flat();
		const last = this.workspaceState.get<string>(LAST_SESSION_KEY);
		return sessions.sort((a, b) => Number(b.id === last) - Number(a.id === last) || b.lastActiveAt - a.lastActiveAt);
	}

	/** Returns the session that a practice file belongs to. */
	async find(uri: vscode.Uri): Promise<Session | undefined> {
		return uri.scheme === 'file' ? this.store.find(uri.fsPath) : undefined;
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
		const task = chosen ?? session.plan.tasks.find(task => task.symbol.id === session.currentTask) ?? session.plan.tasks[0];
		const uri = vscode.Uri.file(this.store.practiceFile(session, task.symbol.path));
		if (!await exists(uri)) {
			throw new PracticeError(vscode.l10n.t("A file of this practice no longer exists: {0}. Start a new practice instead.", task.symbol.path));
		}
		const editor = await vscode.window.showTextDocument(uri, { preview: false });
		await this.store.update(session, { currentTask: task.symbol.id, lastActiveAt: Date.now() });
		await this.workspaceState.update(LAST_SESSION_KEY, session.id);

		// The editor remembers its last position, which is only worth replacing for a new task or a new window.
		if (chosen || editor.selection.isEqual(new vscode.Selection(0, 0, 0, 0))) {
			const range = await this.repositoryOf(session)?.request('practice/locate', {
				text: editor.document.getText(),
				symbol: task.symbol.qualifiedName,
			});
			if (range) {
				const start = new vscode.Position(range.start.line, range.start.character);
				editor.selection = new vscode.Selection(start, start);
				editor.revealRange(new vscode.Range(start, new vscode.Position(range.end.line, range.end.character)), vscode.TextEditorRevealType.InCenterIfOutsideViewport);
			}
		}
	}

	/** Returns the names of the definitions whose original is different from when the session started. */
	async changedOriginals(session: Session): Promise<string[]> {
		const before = session.fingerprints.symbols;
		const ids = Object.keys(before);
		const now = await this.repositoryOf(session)?.request('learning/fingerprints', { symbols: ids });
		return now ? ids.filter(id => now.symbols[id] !== before[id]).map(nameOf) : [];
	}

	/** The engine for the original code, unless its folder is not open in this window. */
	private repositoryOf(session: Session): Repository | undefined {
		return this.engines.repositoryFor(vscode.Uri.file(session.repository));
	}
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

async function exists(uri: vscode.Uri): Promise<boolean> {
	try {
		await vscode.workspace.fs.stat(uri);
		return true;
	} catch {
		return false;
	}
}
