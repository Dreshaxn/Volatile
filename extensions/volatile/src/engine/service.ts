/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import * as path from 'path';
import * as vscode from 'vscode';
import { findEngine } from './binary';
import { EngineClient, EngineRequester, spawnEngine } from './client';
import { Method, Parameters, Result } from './protocol';

const SYNCHRONIZE_DELAY_MS = 300;

/**
 * One workspace folder and the engine that knows it.
 *
 * The engine starts with the first question. From then on it follows the files on disk and the
 * unsaved text in editors.
 */
export class Repository implements vscode.Disposable {
	private readonly client: EngineClient;
	private readonly sourcesChanged = new vscode.EventEmitter<void>();
	/** Fires when the engine may answer differently, because a file changed on disk or in an editor. */
	readonly onDidChangeSources = this.sourcesChanged.event;
	private readonly disposables: vscode.Disposable[] = [this.sourcesChanged];
	/** Paths whose text may differ from what the engine has seen. */
	private readonly stale = new Set<string>();
	private timer: NodeJS.Timeout | undefined;

	constructor(
		readonly folder: vscode.Uri,
		extensionPath: string,
		private readonly log: vscode.LogOutputChannel,
	) {
		this.client = new EngineClient({
			start: async () => {
				const configured = vscode.workspace.getConfiguration('volatile').get<string>('engine.path', '');
				const executable = await findEngine(configured, extensionPath);
				log.info(`Starting ${executable} for ${folder.fsPath}`);
				return spawnEngine(executable);
			},
			prepare: engine => this.openIndex(engine),
			log: message => log.warn(message),
		});

		// Moving or deleting a folder is only reported for the folder, so this cannot watch `**/*.py`.
		const watcher = vscode.workspace.createFileSystemWatcher(new vscode.RelativePattern(folder, '**'));
		this.disposables.push(
			watcher,
			watcher.onDidCreate(uri => this.markStale(uri)),
			watcher.onDidChange(uri => this.onDidChangeFile(uri)),
			watcher.onDidDelete(uri => this.markStale(uri)),
			// Also fires when only the dirty state changes, for example after a revert.
			vscode.workspace.onDidChangeTextDocument(event => this.onDidChangeFile(event.document.uri)),
			vscode.workspace.onDidSaveTextDocument(document => this.onDidChangeFile(document.uri)),
			vscode.workspace.onDidCloseTextDocument(document => this.onDidChangeFile(document.uri)),
		);
	}

	/** The path that the engine uses for a file, or `undefined` for a file outside this folder. */
	relativePath(uri: vscode.Uri): string | undefined {
		if (uri.scheme !== 'file') {
			return undefined;
		}
		const relative = path.relative(this.folder.fsPath, uri.fsPath);
		const isInside = relative !== '' && relative !== '..' && !relative.startsWith(`..${path.sep}`) && !path.isAbsolute(relative);
		return isInside ? relative.split(path.sep).join('/') : undefined;
	}

	uriOf(relativePath: string): vscode.Uri {
		return vscode.Uri.joinPath(this.folder, relativePath);
	}

	/** Makes sure that the next question sees the current state of a file or folder, even if no event arrived yet. */
	markStale(uri: vscode.Uri): void {
		const relative = this.relativePath(uri);
		// Before the engine starts there is nothing to update: it reads the disk when it does.
		if (relative === undefined || !this.client.isStarted) {
			return;
		}
		this.stale.add(relative);
		this.sourcesChanged.fire();
		clearTimeout(this.timer);
		this.timer = setTimeout(async () => {
			try {
				if (this.client.isStarted) {
					this.synchronize(await this.client.connect());
				}
			} catch {
				// The next question starts the engine again and reports the problem if it persists.
			}
		}, SYNCHRONIZE_DELAY_MS);
	}

	async request<M extends Method>(method: M, parameters: Parameters[M], token?: vscode.CancellationToken): Promise<Result<M>> {
		const engine = await this.client.connect();
		this.synchronize(engine);
		return engine.request(method, parameters, token);
	}

	dispose(): void {
		clearTimeout(this.timer);
		vscode.Disposable.from(...this.disposables).dispose();
		this.client.dispose();
	}

	private onDidChangeFile(uri: vscode.Uri): void {
		if (isSourceFile(uri)) {
			this.markStale(uri);
		}
	}

	private async openIndex(engine: EngineRequester): Promise<void> {
		// The engine reads the disk now, so it only misses what is not saved.
		this.stale.clear();
		for (const relative of this.unsavedDocuments().keys()) {
			this.stale.add(relative);
		}
		const summary = await engine.request('index/open', { root: this.folder.fsPath });
		this.log.info(`Indexed ${summary.files} files with ${summary.symbols} symbols in ${Math.round(summary.elapsedMs)} ms`);
		if (summary.truncated) {
			this.log.warn('The repository is too large to index completely, so some dependencies may be missing');
		}
	}

	/** Sends pending changes. The engine applies them before it answers anything that is sent later. */
	private synchronize(engine: EngineRequester): void {
		if (this.stale.size === 0) {
			return;
		}
		const unsaved = this.unsavedDocuments();
		const updates: Promise<object>[] = [];
		const paths: string[] = [];
		for (const relative of this.stale) {
			const document = unsaved.get(relative);
			if (document) {
				updates.push(engine.request('file/update', { path: relative, text: document.getText() }));
			} else {
				paths.push(relative);
			}
		}
		if (paths.length > 0) {
			updates.push(engine.request('file/changed', { paths }));
		}
		this.stale.clear();
		for (const update of updates) {
			update.catch(error => this.log.warn(`A file could not be updated: ${error.message}`));
		}
	}

	private unsavedDocuments(): Map<string, vscode.TextDocument> {
		const documents = new Map<string, vscode.TextDocument>();
		for (const document of vscode.workspace.textDocuments) {
			const relative = document.isDirty && isSourceFile(document.uri) ? this.relativePath(document.uri) : undefined;
			if (relative !== undefined) {
				documents.set(relative, document);
			}
		}
		return documents;
	}
}

/** The repositories of the workspace, one for each folder that was asked about. */
export class EngineService implements vscode.Disposable {
	private readonly repositories = new Map<string, Repository>();
	private readonly sourcesChanged = new vscode.EventEmitter<void>();
	/** Fires when the code in any of the repositories changes. */
	readonly onDidChangeSources = this.sourcesChanged.event;
	private readonly disposables: vscode.Disposable[] = [this.sourcesChanged];

	constructor(
		private readonly extensionPath: string,
		private readonly log: vscode.LogOutputChannel,
	) {
		this.disposables.push(
			vscode.workspace.onDidChangeWorkspaceFolders(event => {
				for (const folder of event.removed) {
					this.close(folder.uri.toString());
				}
			}),
			vscode.workspace.onDidChangeConfiguration(event => {
				if (event.affectsConfiguration('volatile.engine.path')) {
					this.closeAll();
				}
			}),
		);
	}

	/** Returns `undefined` for a file that is not on disk in a folder of the workspace. */
	repositoryFor(uri: vscode.Uri): Repository | undefined {
		const folder = vscode.workspace.getWorkspaceFolder(uri);
		if (!folder || folder.uri.scheme !== 'file') {
			return undefined;
		}
		const key = folder.uri.toString();
		let repository = this.repositories.get(key);
		if (!repository) {
			repository = new Repository(folder.uri, this.extensionPath, this.log);
			repository.onDidChangeSources(() => this.sourcesChanged.fire());
			this.repositories.set(key, repository);
		}
		return repository;
	}

	dispose(): void {
		vscode.Disposable.from(...this.disposables).dispose();
		this.closeAll();
	}

	private closeAll(): void {
		for (const key of [...this.repositories.keys()]) {
			this.close(key);
		}
	}

	private close(key: string): void {
		this.repositories.get(key)?.dispose();
		this.repositories.delete(key);
	}
}

/** Whether the engine can analyze a file. The menus in `package.json` have to repeat this condition. */
function isSourceFile(uri: vscode.Uri): boolean {
	return uri.path.endsWith('.py');
}
