/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import * as path from 'path';
import * as vscode from 'vscode';
import { EngineError, EngineErrorCode } from './engine/protocol';
import { EngineService } from './engine/service';
import { rebuildInIsolation, SourceSelection } from './rebuild/rebuildInIsolation';
import { PracticeError, PracticeService } from './session/practice';
import { resumePractice } from './session/resumePractice';
import { SessionStore } from './session/store';
import { PracticeTracker } from './session/tracker';
import { PracticeView } from './view/practiceView';
import { createTaskStatus } from './view/taskStatus';

export function activate(context: vscode.ExtensionContext): void {
	const log = vscode.window.createOutputChannel('Volatile', { log: true });
	const service = new EngineService(context.extensionPath, log);
	const store = new SessionStore(path.join(context.globalStorageUri.fsPath, 'repositories'), message => log.warn(message));
	const practice = new PracticeService(service, store, context.workspaceState);

	/** Registers a command whose problems are explained to the user. */
	function register<A extends readonly unknown[]>(command: string, run: (...args: A) => Promise<void>): vscode.Disposable {
		return vscode.commands.registerCommand(command, async (...args: A) => {
			try {
				await run(...args);
			} catch (error) {
				await reportError(error, log);
			}
		});
	}

	const tracker = new PracticeTracker(practice, log);
	const view = new PracticeView(tracker, practice, register);

	/** Opens the task before or after the current one. */
	async function openNeighbor(offset: -1 | 1): Promise<void> {
		const session = tracker.state?.session;
		const task = tracker.neighbor(offset);
		if (session && task) {
			await practice.open(session, task);
		}
	}

	context.subscriptions.push(
		log,
		service,
		practice,
		tracker,
		view,
		createTaskStatus(tracker),
		register('volatile.rebuildInIsolation', (_resource?: vscode.Uri, resources?: readonly vscode.Uri[]) => rebuildInIsolation(service, practice, view, currentSelections(resources))),
		register('volatile.resumePractice', () => resumePractice(practice, view)),
		register('_volatile.showCurrentTask', () => view.reveal(true)),
		register('volatile.nextTask', () => openNeighbor(1)),
		register('volatile.previousTask', () => openNeighbor(-1)),
		// A practice file has the same name as its original, and both can be open.
		vscode.window.registerFileDecorationProvider({
			provideFileDecoration: uri => practice.isPracticeFile(uri)
				? new vscode.FileDecoration('P', vscode.l10n.t("Practice file"))
				: undefined,
		}),
	);
}

/** Only the Explorer passes a list of files. Everywhere else the command is about the active editor. */
function currentSelections(resources: readonly vscode.Uri[] | undefined): SourceSelection[] {
	if (Array.isArray(resources)) {
		return resources.map(uri => ({ uri }));
	}
	const editor = vscode.window.activeTextEditor;
	return editor ? editor.selections.map(range => ({ uri: editor.document.uri, range })) : [];
}

async function reportError(error: Error, log: vscode.LogOutputChannel): Promise<void> {
	const code = error instanceof EngineError ? error.code : undefined;
	if (code === EngineErrorCode.Cancelled) {
		return;
	}
	log.error(error);
	if (error instanceof PracticeError) {
		vscode.window.showErrorMessage(error.message);
		return;
	}
	if (code === EngineErrorCode.ScopeTooLarge) {
		vscode.window.showErrorMessage(vscode.l10n.t("This code depends on too much of the repository to rebuild it in isolation. Select something smaller."));
		return;
	}
	if (code === EngineErrorCode.NotFound) {
		const openSettings = vscode.l10n.t("Open Settings");
		const message = vscode.l10n.t("The Volatile analysis engine was not found. Check the path in the settings.");
		if (await vscode.window.showErrorMessage(message, openSettings) === openSettings) {
			await vscode.commands.executeCommand('workbench.action.openSettings', 'volatile.engine.path');
		}
		return;
	}
	const showLog = vscode.l10n.t("Show Log");
	const message = code === EngineErrorCode.Stopped
		? vscode.l10n.t("The Volatile analysis engine stopped unexpectedly. Try again.")
		: code === EngineErrorCode.Unavailable
			? vscode.l10n.t("The Volatile analysis engine keeps stopping. Wait a few minutes before you try again.")
			: vscode.l10n.t("Volatile could not analyze this code.");
	if (await vscode.window.showErrorMessage(message, showLog) === showLog) {
		log.show();
	}
}
