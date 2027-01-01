/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import * as vscode from 'vscode';
import { EngineError, EngineErrorCode, PlanTask } from '../engine/protocol';
import { currentTask, PracticeService, TaskProgress } from './practice';
import { Session } from './store';

const UPDATE_DELAY_MS = 200;

/** The practice to show, and what is known about it. */
export interface PracticeState {
	readonly session: Session;
	/** Absent until the engine has answered, and when it cannot. */
	readonly progress?: ReadonlyMap<string, TaskProgress>;
	/** Names of the definitions whose original changed since the practice started. */
	readonly changedOriginals: readonly string[];
	/** The engine could not say how far the tasks are. */
	readonly isProgressUnavailable: boolean;
}

/**
 * Knows which practice and task the learner is working on, and how far the tasks are.
 *
 * That is the practice of the active editor, or else the last one. Everything is worked out again
 * from the editors and the disk after each change, so no order of events can leave it wrong.
 */
export class PracticeTracker implements vscode.Disposable {
	private readonly changed = new vscode.EventEmitter<void>();
	readonly onDidChange = this.changed.event;
	private readonly disposables: vscode.Disposable[] = [this.changed];
	private current: PracticeState | undefined;
	/** Everything in the state that is shown somewhere. */
	private summary: string | undefined;
	private loaded = false;
	private opened = false;
	private watched = false;
	private failed = false;
	private timer: NodeJS.Timeout | undefined;
	private cancellation: vscode.CancellationTokenSource | undefined;

	constructor(
		private readonly practice: PracticeService,
		private readonly log: vscode.LogOutputChannel,
	) {
		this.disposables.push(
			practice.onDidChangeTask(session => {
				this.opened = true;
				this.failed = false;
				this.show(session);
				this.scheduleUpdate();
			}),
			vscode.window.onDidChangeActiveTextEditor(() => this.scheduleUpdate()),
			vscode.window.onDidChangeTextEditorSelection(event => this.onDidChangeFile(event.textEditor.document.uri)),
			vscode.workspace.onDidChangeTextDocument(event => this.onDidChangeFile(event.document.uri)),
			practice.onDidChangeOriginals(() => this.scheduleUpdate()),
			vscode.workspace.onDidChangeWorkspaceFolders(() => {
				this.set(undefined);
				this.scheduleUpdate();
			}),
		);
		this.scheduleUpdate();
	}

	get state(): PracticeState | undefined {
		return this.current;
	}

	/** Whether the tracker has looked for a practice yet. */
	get isLoaded(): boolean {
		return this.loaded;
	}

	/** Whether the learner worked on a practice in this window. Otherwise the state is only an offer to resume. */
	get isOpened(): boolean {
		return this.opened;
	}

	/** Says whether the state is visible somewhere, even if no practice is open. */
	setWatched(watched: boolean): void {
		this.watched = watched;
		this.failed = false;
		this.scheduleUpdate();
	}

	/** Returns the task before or after the current one. */
	neighbor(offset: -1 | 1): PlanTask | undefined {
		const session = this.current?.session;
		return session?.plan.tasks[session.plan.tasks.indexOf(currentTask(session)) + offset];
	}

	dispose(): void {
		clearTimeout(this.timer);
		this.cancellation?.cancel();
		vscode.Disposable.from(...this.disposables).dispose();
	}

	private onDidChangeFile(uri: vscode.Uri): void {
		if (this.practice.isPracticeFile(uri)) {
			this.scheduleUpdate();
		}
	}

	/** Brings the state up to date after a short pause, and drops an update that is out of date already. */
	private scheduleUpdate(): void {
		this.cancellation?.cancel();
		clearTimeout(this.timer);
		this.timer = setTimeout(() => this.update(), UPDATE_DELAY_MS);
	}

	private async update(): Promise<void> {
		const { token } = this.cancellation = new vscode.CancellationTokenSource();
		try {
			const editor = vscode.window.activeTextEditor;
			const edited = editor && await this.practice.find(editor.document.uri);
			this.opened ||= edited !== undefined;
			if (!this.opened && !this.watched) {
				return;
			}
			const session = edited ?? this.current?.session ?? await this.lastSession();
			if (token.isCancellationRequested) {
				return;
			}
			const isFirst = !this.loaded;
			this.loaded = true;
			this.show(session);
			if (isFirst && !session) {
				this.changed.fire();
			}
			// A request that stopped the engine could stop it again, so this waits for the learner.
			if (!session || this.failed) {
				return;
			}

			const progress = await this.practice.progress(session, token);
			if (token.isCancellationRequested) {
				return;
			}
			const task = edited && this.taskAt(session, progress, editor);
			if (task && task !== currentTask(session)) {
				await this.practice.turnTo(session, task);
				return;
			}
			const changedOriginals = await this.practice.changedOriginals(session, token);
			if (!token.isCancellationRequested) {
				this.set({ session, progress, changedOriginals, isProgressUnavailable: !progress });
			}
		} catch (error) {
			if (token.isCancellationRequested || error instanceof EngineError && error.code === EngineErrorCode.Cancelled) {
				return;
			}
			this.log.warn(`The progress of the practice is unknown: ${error.message}`);
			this.failed = true;
			if (this.current) {
				this.set({ session: this.current.session, changedOriginals: [], isProgressUnavailable: true });
			}
		}
	}

	/** Shows a session at once. What is known about the same practice stays until there is something newer. */
	private show(session: Session | undefined): void {
		this.set(session && {
			...this.current?.session.id === session.id ? this.current : { changedOriginals: [], isProgressUnavailable: false },
			session,
		});
	}

	/** Typing changes the state all the time, but seldom in a way that anyone can see. */
	private set(state: PracticeState | undefined): void {
		const before = this.summary;
		this.current = state;
		this.summary = state && JSON.stringify([
			state.session.id,
			state.session.currentTask,
			state.session.plan.tasks.map(task => state.progress?.get(task.symbol.id)?.state),
			state.changedOriginals,
			state.isProgressUnavailable,
			this.opened,
		]);
		if (this.summary !== before) {
			this.changed.fire();
		}
	}

	private async lastSession(): Promise<Session | undefined> {
		const folders = vscode.workspace.workspaceFolders ?? [];
		return (await this.practice.list(folders.map(folder => folder.uri)))[0];
	}

	/** Returns the task whose definition contains the cursor. */
	private taskAt(session: Session, progress: PracticeState['progress'], { document, selection }: vscode.TextEditor): PlanTask | undefined {
		return session.plan.tasks.find(({ symbol }) => {
			const range = progress?.get(symbol.id)?.range;
			return range
				&& this.practice.fileOf(session, symbol).toString() === document.uri.toString()
				&& new vscode.Range(range.start.line, range.start.character, range.end.line, range.end.character).contains(selection.active);
		});
	}
}
