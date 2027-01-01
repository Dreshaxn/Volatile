/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import * as vscode from 'vscode';
import { nameOf, Plan, PlanTask } from '../engine/protocol';
import { describeTask, planNotes } from '../rebuild/planItems';
import { currentTask, PracticeService, TaskProgress } from '../session/practice';
import { PracticeState, PracticeTracker } from '../session/tracker';
import { Session } from '../session/store';
import { listNames } from '../ui';

const VIEW = 'volatile.practice';
const OPEN_ITEM = '_volatile.openPracticeItem';
const REVEAL_ATTEMPTS = 5;
const REVEAL_DELAY_MS = 100;

export type PracticeItem =
	| { readonly kind: 'task'; readonly task: PlanTask }
	/** A task that comes before another one. */
	| { readonly kind: 'prerequisite'; readonly task: PlanTask; readonly parent: PracticeItem }
	| { readonly kind: 'references' }
	| { readonly kind: 'reference'; readonly reference: Plan['references'][number]; readonly parent: PracticeItem };

/** The tasks of the current practice, how far they are, and the definitions they use. */
export class PracticeTree implements vscode.TreeDataProvider<PracticeItem> {
	readonly onDidChangeTreeData: vscode.Event<void>;

	constructor(private readonly tracker: PracticeTracker) {
		this.onDidChangeTreeData = tracker.onDidChange;
	}

	getChildren(parent?: PracticeItem): PracticeItem[] {
		const session = this.tracker.state?.session;
		if (!session) {
			return [];
		}
		const { tasks } = session.plan;
		if (!parent) {
			return [
				...tasks.map(task => ({ kind: 'task' as const, task })),
				...referencesOf(session).length > 0 ? [{ kind: 'references' as const }] : [],
			];
		}
		switch (parent.kind) {
			case 'task':
				return tasks.filter(task => parent.task.prerequisites.includes(task.symbol.id)).map(task => ({ kind: 'prerequisite', task, parent }));
			case 'references':
				return referencesOf(session).map(reference => ({ kind: 'reference', reference, parent }));
			default:
				return [];
		}
	}

	getParent(item: PracticeItem): PracticeItem | undefined {
		return item.kind === 'prerequisite' || item.kind === 'reference' ? item.parent : undefined;
	}

	getTreeItem(item: PracticeItem): vscode.TreeItem {
		// The view asks only for items that it got from a state.
		const { session, progress } = this.tracker.state!;
		const { tasks } = session.plan;
		const { Collapsed, Expanded, None } = vscode.TreeItemCollapsibleState;
		if (item.kind === 'references') {
			return { id: `${session.id} references`, label: vscode.l10n.t("Reference only"), collapsibleState: Expanded };
		}
		if (item.kind === 'reference') {
			const { symbol, signature } = item.reference;
			return {
				id: `${session.id} reference ${symbol.id}`,
				...withDetails(symbol.qualifiedName, symbol.path, signature),
				iconPath: new vscode.ThemeIcon(`symbol-${symbol.kind}`),
				command: openItem(item),
			};
		}

		const { task } = item;
		const isCurrent = task === currentTask(session);
		const name = task.symbol.qualifiedName;
		const state = stateOf(progress?.get(task.symbol.id));
		if (item.kind === 'prerequisite') {
			return {
				id: `${session.id} ${getId(item.parent)} after ${task.symbol.id}`,
				...withDetails(vscode.l10n.t({ message: "After {0}", args: [name], comment: ['{0} is a function to rebuild first'] }), state.label, task.symbol.path),
				iconPath: new vscode.ThemeIcon(state.icon),
				command: openItem(item),
			};
		}
		const description = !isCurrent ? state.label : state.label
			? vscode.l10n.t({ message: "Current \u00b7 {0}", args: [state.label], comment: ['{0} is the progress of the current task, for example "In progress"'] })
			: vscode.l10n.t("Current");
		return {
			id: `${session.id} ${getId(item)}`,
			...withDetails(`${tasks.indexOf(task) + 1}. ${name}`, description, describeTask(session.plan, task), task.symbol.path),
			iconPath: new vscode.ThemeIcon(isCurrent ? 'arrow-right' : state.icon),
			collapsibleState: this.getChildren(item).length > 0 ? Collapsed : None,
			command: openItem(item),
		};
	}
}

/** The view in the sidebar. */
export class PracticeView implements vscode.Disposable {
	private readonly view: vscode.TreeView<PracticeItem>;
	private readonly disposables: vscode.Disposable[] = [];
	/** The task that was selected last, so that the selection moves only when the learner does. */
	private selected: string | undefined;

	constructor(
		private readonly tracker: PracticeTracker,
		practice: PracticeService,
		register: (command: string, run: (item: PracticeItem) => Promise<void>) => vscode.Disposable,
	) {
		this.view = vscode.window.createTreeView(VIEW, { treeDataProvider: new PracticeTree(tracker) });
		this.disposables.push(
			this.view,
			this.view.onDidChangeVisibility(event => {
				tracker.setWatched(event.visible);
				this.followCurrentTask();
			}),
			tracker.onDidChange(() => this.refresh()),
			register(OPEN_ITEM, async item => {
				const session = tracker.state?.session;
				if (session && (item.kind === 'task' || item.kind === 'prerequisite')) {
					await practice.open(session, item.task);
				} else if (session && item.kind === 'reference') {
					await practice.openReference(session, item.reference.symbol);
				}
			}),
		);
		tracker.setWatched(this.view.visible);
		this.refresh();
	}

	/** Shows the view and selects the current task. The focus stays in the editor unless it is asked for. */
	async reveal(focus = false): Promise<void> {
		const session = this.tracker.state?.session;
		this.selected = session && keyOf(session);
		await selectTask(this.view, () => this.tracker.state && currentTask(this.tracker.state.session), focus);
	}

	dispose(): void {
		vscode.Disposable.from(...this.disposables).dispose();
	}

	private refresh(): void {
		const { state } = this.tracker;
		this.view.message = state && notesFor(state).join(' ') || undefined;
		// Before the first search there is no telling.
		vscode.commands.executeCommand('setContext', 'volatile.hasNoPractice', this.tracker.isLoaded && !state);
		this.followCurrentTask();
	}

	private async followCurrentTask(): Promise<void> {
		const session = this.tracker.state?.session;
		if (session && this.view.visible && this.selected !== keyOf(session)) {
			await this.reveal();
		}
	}
}

/**
 * Shows a view and selects a task in it.
 *
 * A view that was hidden loads its items when it appears. Until then it ignores or rejects them, so
 * this looks at what is selected instead of trusting the call. It gives up after a while, because
 * the selection is only a convenience: the task says "Current" either way.
 */
export async function selectTask(view: Pick<vscode.TreeView<PracticeItem>, 'reveal' | 'selection' | 'visible'>, findTask: () => PlanTask | undefined, focus: boolean): Promise<void> {
	for (let attempt = 0; attempt < REVEAL_ATTEMPTS; attempt++) {
		const task = findTask();
		if (!task || attempt > 0 && !view.visible) {
			return;
		}
		try {
			await view.reveal({ kind: 'task', task }, { select: true, focus });
		} catch {
			// The items are changing at this moment.
		}
		if (view.selection.some(item => item.kind === 'task' && item.task.symbol.id === task.symbol.id)) {
			return;
		}
		await new Promise(resolve => setTimeout(resolve, REVEAL_DELAY_MS));
	}
}

function keyOf(session: Session): string {
	return `${session.id} ${session.currentTask}`;
}

function getId(item: PracticeItem): string {
	return item.kind === 'task' ? item.task.symbol.id : item.kind;
}

/** Definitions whose file is part of the practice. */
function referencesOf(session: Session): Plan['references'] {
	const files = new Set(session.files.map(file => file.path));
	return session.plan.references.filter(({ symbol }) => files.has(symbol.path));
}

/** Nothing here says that a task is done, because nothing has checked it. */
function stateOf(progress: TaskProgress | undefined): { readonly label: string | undefined; readonly icon: string } {
	switch (progress?.state) {
		case 'notStarted':
			return { label: vscode.l10n.t("Not started"), icon: 'circle-large' };
		case 'inProgress':
			return { label: vscode.l10n.t("In progress"), icon: 'edit' };
		case 'missing':
			return { label: vscode.l10n.t("Not in the file"), icon: 'warning' };
		case undefined:
			return { label: undefined, icon: 'circle-large' };
	}
}

/**
 * What the learner should know about the practice as a whole. Packages from outside are left out,
 * because the engine cannot always tell them from the repository's own.
 */
export function notesFor({ session, changedOriginals, isProgressUnavailable }: PracticeState): string[] {
	// Not in the title, because the sidebar would capitalize the names.
	const notes = [vscode.l10n.t({ message: "Rebuilding {0}.", args: [listNames(session.roots.map(nameOf))], comment: ['{0} is a list of functions and classes'] }), ...planNotes(session.plan)];
	if (changedOriginals.length > 0) {
		notes.push(vscode.l10n.t({
			message: "The original code changed since you started this practice: {0}. Your practice files stay as they are.",
			args: [listNames(changedOriginals)],
			comment: ['{0} is a list of functions and classes'],
		}));
	}
	if (session.omittedStatements > 0) {
		notes.push(vscode.l10n.t("Import-time statements left out of the practice files: {0}.", session.omittedStatements));
	}
	if (isProgressUnavailable) {
		notes.push(vscode.l10n.t("Volatile could not find out how far the tasks are."));
	}
	return notes;
}

function openItem(item: PracticeItem): vscode.Command {
	return { command: OPEN_ITEM, title: vscode.l10n.t("Open"), arguments: [item] };
}

/** A label with details that are also there for screen readers and in a narrow view. */
function withDetails(label: string, description: string | undefined, ...details: readonly string[]): Pick<vscode.TreeItem, 'label' | 'description' | 'tooltip' | 'accessibilityInformation'> {
	const all = [label, description, ...details].filter(text => text !== undefined);
	return { label, description, tooltip: all.join('\n'), accessibilityInformation: { label: all.join(', ') } };
}
