/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import * as vscode from 'vscode';
import { nameOf } from '../engine/protocol';
import { listNames } from '../ui';
import { PracticeView } from '../view/practiceView';
import { PracticeService } from './practice';
import { Session } from './store';

/** Returns to a practice session of this workspace. Asks which one if there are several. */
export async function resumePractice(practice: PracticeService, view: PracticeView): Promise<void> {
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
		await view.reveal();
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
