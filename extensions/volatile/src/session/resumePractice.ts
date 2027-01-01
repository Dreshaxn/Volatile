/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import * as vscode from 'vscode';
import { nameOf } from '../engine/protocol';
import { listNames } from '../ui';
import { PracticeService } from './practice';
import { Session } from './store';

/** Returns to a practice session of this workspace. Asks which one if there are several. */
export async function resumePractice(practice: PracticeService): Promise<void> {
	const sessions = await practice.list((vscode.workspace.workspaceFolders ?? []).map(folder => folder.uri));
	if (sessions.length === 0) {
		vscode.window.showInformationMessage(vscode.l10n.t("There is no practice to resume. To start one, right-click a Python function and choose Rebuild in Isolation."));
		return;
	}
	const session = sessions.length === 1 ? sessions[0] : (await vscode.window.showQuickPick(sessions.map(sessionItem), {
		title: vscode.l10n.t("Resume Practice"),
		placeHolder: vscode.l10n.t("Choose the practice to resume"),
		matchOnDetail: true,
	}))?.session;
	if (session) {
		await practice.open(session);
		await reportChangedOriginals(practice, session);
	}
}

/** Tells the learner when the code that the practice came from is different now. */
export async function reportChangedOriginals(practice: PracticeService, session: Session): Promise<void> {
	const changed = await practice.changedOriginals(session);
	if (changed.length > 0) {
		vscode.window.showInformationMessage(vscode.l10n.t({
			message: "The original code changed since you started this practice: {0}. Your practice files stay as they are.",
			args: [listNames(changed)],
			comment: ['{0} is a list of functions and classes'],
		}));
	}
}

function sessionItem(session: Session): vscode.QuickPickItem & { readonly session: Session } {
	return {
		label: listNames(session.roots.map(nameOf)),
		description: new Date(session.lastActiveAt).toLocaleString(vscode.env.language, { dateStyle: 'medium', timeStyle: 'short' }),
		detail: vscode.l10n.t("Current task: {0}", nameOf(session.currentTask)),
		session,
	};
}
