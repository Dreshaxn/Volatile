/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import * as vscode from 'vscode';
import { EngineSymbol, nameOf, Plan, SelectionIssue, SelectionResult } from '../engine/protocol';
import { EngineService, Repository } from '../engine/service';
import { PracticeService } from '../session/practice';
import { Session } from '../session/store';
import { whileBusy } from '../ui';
import { PracticeView } from '../view/practiceView';
import { planItems, planNotes, SymbolItem, symbolItem } from './planItems';

/** A place in an editor, or a whole file when there is no range. */
export interface SourceSelection {
	readonly uri: vscode.Uri;
	readonly range?: vscode.Range;
}

/**
 * Finds the definitions that were selected, shows which tasks it takes to rebuild them, and opens a
 * practice file for the chosen task. In a practice file, shows the tasks that belong to it.
 */
export async function rebuildInIsolation(service: EngineService, practice: PracticeService, view: PracticeView, selections: readonly SourceSelection[]): Promise<void> {
	if (selections.length === 0) {
		vscode.window.showInformationMessage(vscode.l10n.t("Open a Python file and place the cursor in a function first."));
		return;
	}
	if (practice.isPracticeFile(selections[0].uri)) {
		await view.reveal(true);
		return;
	}
	const repository = service.repositoryFor(selections[0].uri);
	if (!repository) {
		vscode.window.showInformationMessage(vscode.l10n.t("Open the folder that contains this file first. Volatile needs the code around it."));
		return;
	}
	if (selections.some(selection => service.repositoryFor(selection.uri) !== repository)) {
		vscode.window.showInformationMessage(vscode.l10n.t("Choose files from only one folder of the workspace."));
		return;
	}

	const analyzing = vscode.l10n.t("Analyzing the code...");
	const result = await whileBusy(vscode.l10n.t("Rebuild in Isolation"), analyzing, token => resolveSelections(repository, selections, token));
	const roots = (await chooseRoots(result)).map(root => root.id);
	if (roots.length === 0) {
		return;
	}
	const earlier = (await practice.list([repository.folder])).find(session => isSameSet(session.roots, roots));
	if (earlier) {
		const choice = await chooseBetween(earlier);
		if (choice === 'continue') {
			await practice.open(earlier);
			await view.reveal();
		}
		if (choice !== 'startNew') {
			return;
		}
	}

	const plan = await whileBusy(titleFor(roots), analyzing, token => repository.request('learning/plan', { roots }, token));
	const start = await showPlan(roots, plan, result);
	if (!start?.symbol) {
		return;
	}
	if (!start.task) {
		const { line, character } = start.symbol.range.start;
		const position = new vscode.Position(line, character);
		await vscode.window.showTextDocument(repository.uriOf(start.symbol.path), { selection: new vscode.Range(position, position) });
		return;
	}
	const session = await whileBusy(titleFor(roots), vscode.l10n.t("Creating the practice files..."), token => practice.create(repository, roots, plan, token));
	await practice.open(session, start.task);
	await view.reveal();
}

/** Asks the engine which definitions were selected, based on the current text of the files. */
export function resolveSelections(repository: Repository, selections: readonly SourceSelection[], token?: vscode.CancellationToken): Promise<SelectionResult> {
	for (const { uri } of selections) {
		repository.markStale(uri);
	}
	return repository.request('selection/resolve', {
		selections: selections.map(({ uri, range }, index) => ({
			id: String(index),
			path: repository.relativePath(uri) ?? '',
			// Spelled out, because `vscode.Range` turns into an array in JSON.
			range: range && {
				start: { line: range.start.line, character: range.start.character },
				end: { line: range.end.line, character: range.end.character },
			},
		})),
	}, token);
}

/** Returns the definitions to rebuild. Asks when the selection does not say, and explains when there are none. */
async function chooseRoots(result: SelectionResult): Promise<readonly EngineSymbol[]> {
	if (result.candidates.length > 0) {
		const picks = await vscode.window.showQuickPick(result.candidates.map(symbolItem), {
			title: vscode.l10n.t("Rebuild in Isolation"),
			placeHolder: vscode.l10n.t("Choose the definitions to rebuild"),
			prompt: vscode.l10n.t("The selection covers only parts of several definitions."),
			canPickMany: true,
			matchOnDescription: true,
		});
		return picks?.length ? [...result.roots, ...picks.map(pick => pick.symbol!)] : [];
	}
	if (result.roots.length === 0) {
		const issue = result.mappings.find(mapping => mapping.issue)?.issue ?? 'NO_SYMBOL';
		vscode.window.showInformationMessage(describeIssue(issue));
	}
	return result.roots;
}

function describeIssue(issue: SelectionIssue): string {
	switch (issue) {
		case 'NO_SYMBOL':
		case 'AMBIGUOUS_ROOT':
			return vscode.l10n.t("There is no function or class here. Place the cursor in one, or select it.");
		case 'MODULE_CODE':
			return vscode.l10n.t("This code runs when the file is imported and belongs to no function or class. Place the cursor in a function or class instead.");
		case 'INVALID_RANGE':
			return vscode.l10n.t("The file changed in the meantime. Try again.");
		case 'UNKNOWN_FILE':
			return vscode.l10n.t("This file is not part of the analyzed code. Volatile leaves out ignored, generated, installed and very large files.");
	}
}

/** Asks what to do about an existing practice for the same code. */
async function chooseBetween(earlier: Session): Promise<'continue' | 'startNew' | undefined> {
	const picked = await vscode.window.showQuickPick([
		{
			label: vscode.l10n.t("Continue Practice"),
			detail: vscode.l10n.t("Current task: {0}", nameOf(earlier.currentTask)),
			iconPath: new vscode.ThemeIcon('debug-continue'),
			choice: 'continue' as const,
		},
		{
			label: vscode.l10n.t("Start New Practice"),
			detail: vscode.l10n.t("Keeps the files of the earlier practice"),
			iconPath: new vscode.ThemeIcon('add'),
			choice: 'startNew' as const,
		},
	], {
		title: titleFor(earlier.roots),
		placeHolder: vscode.l10n.t("You already have a practice for this code"),
	});
	return picked?.choice;
}

function showPlan(roots: readonly string[], plan: Plan, result: SelectionResult): Thenable<SymbolItem | undefined> {
	const notes: string[] = [];
	const skipped = result.mappings.filter(mapping => mapping.issue && mapping.issue !== 'AMBIGUOUS_ROOT').length;
	if (skipped > 0) {
		notes.push(vscode.l10n.t("Selections without a function or class: {0}.", skipped));
	}
	notes.push(...planNotes(plan));
	return vscode.window.showQuickPick(planItems(plan), {
		title: titleFor(roots),
		placeHolder: vscode.l10n.t("Choose the task to start with"),
		prompt: notes.join(' ') || undefined,
		matchOnDescription: true,
	});
}

function titleFor(roots: readonly string[]): string {
	return roots.length === 1
		? vscode.l10n.t("Rebuild in Isolation: {0}", nameOf(roots[0]))
		: vscode.l10n.t("Rebuild in Isolation: {0} definitions", roots.length);
}

function isSameSet(a: readonly string[], b: readonly string[]): boolean {
	return a.length === b.length && new Set([...a, ...b]).size === a.length;
}
