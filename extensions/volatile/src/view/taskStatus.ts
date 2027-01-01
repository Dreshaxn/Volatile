/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import * as vscode from 'vscode';
import { currentTask } from '../session/practice';
import { PracticeTracker } from '../session/tracker';

/** Shows the current task in the status bar, once the learner has opened a practice in this window. */
export function createTaskStatus(tracker: PracticeTracker): vscode.Disposable {
	const item = vscode.window.createStatusBarItem('volatile.task', vscode.StatusBarAlignment.Left);
	item.name = vscode.l10n.t("Volatile Practice Task");
	item.command = '_volatile.showCurrentTask';
	item.tooltip = vscode.l10n.t("Show the tasks of this practice");

	function update(): void {
		const session = tracker.state?.session;
		// Commands that lead nowhere are disabled.
		vscode.commands.executeCommand('setContext', 'volatile.hasNextTask', !!tracker.neighbor(1));
		vscode.commands.executeCommand('setContext', 'volatile.hasPreviousTask', !!tracker.neighbor(-1));
		if (!session || !tracker.isOpened) {
			item.hide();
			return;
		}
		const task = currentTask(session);
		const { tasks } = session.plan;
		const text = vscode.l10n.t({
			message: "Task {0} of {1}: {2}",
			args: [tasks.indexOf(task) + 1, tasks.length, task.symbol.qualifiedName],
			comment: ['{2} is the name of a function'],
		});
		item.text = `$(mortar-board) ${text}`;
		item.accessibilityInformation = { label: text };
		item.show();
	}

	update();
	return vscode.Disposable.from(item, tracker.onDidChange(update));
}
