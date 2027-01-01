/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import * as vscode from 'vscode';

/** Work that takes longer than this shows that it is running. */
const BUSY_DELAY_MS = 150;

/** A long list hides the point of a message. */
const MAX_NAMES = 3;

/** Shows a busy picker if the task takes a while. Closing the picker cancels the task. */
export async function whileBusy<T>(title: string, placeholder: string, task: (token: vscode.CancellationToken) => Promise<T>): Promise<T> {
	const cancellation = new vscode.CancellationTokenSource();
	const picker = vscode.window.createQuickPick();
	picker.title = title;
	picker.placeholder = placeholder;
	picker.busy = true;
	const listener = picker.onDidHide(() => cancellation.cancel());
	const timer = setTimeout(() => picker.show(), BUSY_DELAY_MS);
	try {
		return await task(cancellation.token);
	} finally {
		clearTimeout(timer);
		listener.dispose();
		picker.dispose();
		cancellation.dispose();
	}
}

/** Like `showQuickPick`, which cannot start at an item other than the first one. */
export function pickFrom<T extends vscode.QuickPickItem>(title: string, placeholder: string, items: readonly T[], active: T | undefined): Promise<T | undefined> {
	return new Promise(resolve => {
		const picker = vscode.window.createQuickPick<T>();
		picker.title = title;
		picker.placeholder = placeholder;
		picker.matchOnDescription = true;
		picker.items = items;
		if (active) {
			picker.activeItems = [active];
		}
		picker.onDidAccept(() => {
			resolve(picker.selectedItems[0]);
			picker.hide();
		});
		picker.onDidHide(() => {
			resolve(undefined);
			picker.dispose();
		});
		picker.show();
	});
}

/** Lists the first few names, and counts the others. */
export function listNames(names: readonly string[]): string {
	const listed = names.slice(0, MAX_NAMES).join(', ');
	return names.length <= MAX_NAMES ? listed : vscode.l10n.t({
		message: "{0} and {1} more",
		args: [listed, names.length - MAX_NAMES],
		comment: ['{0} is a list of functions, {1} is a number'],
	});
}
