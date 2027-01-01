/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import * as vscode from 'vscode';
import { EngineSymbol, nameOf, Plan, PlanTask } from '../engine/protocol';

export interface SymbolItem extends vscode.QuickPickItem {
	/** Absent for separators. */
	readonly symbol?: EngineSymbol;
	/** Absent for definitions that are not rebuilt. */
	readonly task?: PlanTask;
}

export function symbolItem(symbol: EngineSymbol): SymbolItem {
	return {
		label: symbol.qualifiedName,
		description: symbol.path,
		iconPath: new vscode.ThemeIcon(`symbol-${symbol.kind}`),
		symbol,
	};
}

/** Lists the tasks of a plan in order, followed by the definitions that are only for reference. */
export function planItems(plan: Plan): SymbolItem[] {
	const tasks = [
		separator(vscode.l10n.t("Tasks in order")),
		...plan.tasks.map((task, index) => ({
			...symbolItem(task.symbol),
			label: `${index + 1}. ${task.symbol.qualifiedName}`,
			detail: describeTask(plan, task),
			task,
		})),
	];
	return plan.references.length === 0 ? tasks : [
		...tasks,
		separator(vscode.l10n.t("Reference only, opens the original")),
		...plan.references.map(reference => symbolItem(reference.symbol)),
	];
}

/** Says why a task is part of a plan, and what belongs to it. */
export function describeTask(plan: Plan, task: PlanTask): string {
	const facts = [task.reason === 'selected' ? vscode.l10n.t("Selected") : vscode.l10n.t("Used by your selection")];
	if (task.prerequisites.length > 0) {
		facts.push(vscode.l10n.t({
			message: "After {0}",
			args: [task.prerequisites.map(nameOf).join(', ')],
			comment: ['{0} is a list of functions to rebuild first'],
		}));
	}
	if (task.cycle !== undefined) {
		facts.push(vscode.l10n.t({
			message: "Together with {0}",
			args: [plan.cycles[task.cycle].filter(id => id !== task.symbol.id).map(nameOf).join(', ')],
			comment: ['{0} is a list of functions that call each other'],
		}));
	}
	if (task.tests.length > 0) {
		facts.push(vscode.l10n.t("Related tests: {0}", task.tests.length));
	}
	return facts.join(' \u00b7 ');
}

/** Says what a plan leaves out. */
export function planNotes(plan: Plan): string[] {
	if (plan.dropped.length > 0) {
		return [vscode.l10n.t("Selected definitions left out because there are too many: {0}.", plan.dropped.length)];
	}
	return plan.truncated ? [vscode.l10n.t("The code is too large to follow completely, so some dependencies may be missing.")] : [];
}

function separator(label: string): SymbolItem {
	return { label, kind: vscode.QuickPickItemKind.Separator };
}
