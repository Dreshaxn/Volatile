/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import * as assert from 'assert';
import { mkdtemp, readFile, rm } from 'fs/promises';
import { tmpdir } from 'os';
import * as path from 'path';
import * as vscode from 'vscode';
import { findEngine } from '../engine/binary';
import { EngineService, Repository } from '../engine/service';
import { planItems } from '../rebuild/planItems';
import { resolveSelections } from '../rebuild/rebuildInIsolation';
import { PracticeService } from '../session/practice';
import { SessionStore } from '../session/store';
import { SHOP, writeFiles } from './shop';

/** Stands for the state of a workspace, which VS Code keeps when a window closes. */
class TestMemento implements vscode.Memento {
	private readonly values = new Map<string, unknown>();

	keys(): readonly string[] {
		return [...this.values.keys()];
	}

	get<T>(key: string, defaultValue?: T): T {
		return (this.values.get(key) ?? defaultValue) as T;
	}

	async update(key: string, value: unknown): Promise<void> {
		this.values.set(key, value);
	}
}

/** Runs only where the engine was built, see `docs/volatile/HANDOFF.md`. */
suite('Volatile: rebuild in isolation', () => {
	const extensionPath = path.join(__dirname, '..', '..');
	let folder: vscode.Uri;
	let log: vscode.LogOutputChannel;
	let repository: Repository;

	suiteSetup(async function () {
		if (!await findEngine('', extensionPath).catch(() => undefined)) {
			this.skip();
		}
		folder = vscode.workspace.workspaceFolders![0].uri;
		await writeFiles(folder.fsPath, SHOP);
		log = vscode.window.createOutputChannel('Volatile Tests', { log: true });
	});

	setup(() => {
		repository = new Repository(folder, extensionPath, log);
	});

	teardown(async () => {
		repository.dispose();
		await vscode.commands.executeCommand('workbench.action.revertAndCloseActiveEditor');
	});

	suiteTeardown(async () => {
		log?.dispose();
		// The folder itself has to stay, because the window has it open.
		for (const name of folder ? ['shop', 'tests', 'extra', 'renamed'] : []) {
			await rm(path.join(folder.fsPath, name), { recursive: true, force: true });
		}
	});

	async function open(file: string): Promise<vscode.TextEditor> {
		return vscode.window.showTextDocument(vscode.Uri.joinPath(folder, file));
	}

	/** Places the cursor behind the first occurrence of some text. */
	function select(editor: vscode.TextEditor, text: string): void {
		const position = editor.document.positionAt(editor.document.getText().indexOf(text) + text.length);
		editor.selection = new vscode.Selection(position, position);
	}

	async function resolve(file: string, range?: vscode.Range): Promise<string[]> {
		const result = await resolveSelections(repository, [{ uri: vscode.Uri.joinPath(folder, file), range }]);
		return [...result.roots.map(root => root.id), ...result.mappings.flatMap(mapping => mapping.issue ?? [])];
	}

	test('plans the tasks for the function at the cursor', async () => {
		const editor = await open('shop/service.py');
		select(editor, 'amount = with');
		const { roots } = await resolveSelections(repository, [{ uri: editor.document.uri, range: editor.selection }]);
		const plan = await repository.request('learning/plan', { roots: roots.map(root => root.id) });

		assert.deepStrictEqual({
			roots: roots.map(root => root.id),
			items: planItems(plan).map(({ label, description, detail }) => [label, description, detail].filter(text => text !== undefined).join(' | ')),
		}, {
			roots: ['shop/service.py:Checkout.pay'],
			items: [
				'Tasks in order',
				'1. subtotal | shop/pricing.py | Used by your selection \u00b7 Related tests: 1',
				'2. Checkout.pay | shop/service.py | Selected \u00b7 After subtotal \u00b7 Related tests: 1',
				'Reference only, opens the original',
				'with_tax | shop/pricing.py',
				'Order | shop/models.py',
			],
		});
	});

	test('follows unsaved and reverted text', async () => {
		const editor = await open('shop/pricing.py');
		const start = new vscode.Range(0, 0, 0, 0);
		const saved = await resolve('shop/pricing.py', start);
		await editor.edit(edit => edit.insert(start.start, 'def discount(): return 1\n\n'));
		const unsaved = await resolve('shop/pricing.py', start);
		await vscode.commands.executeCommand('workbench.action.files.revert');
		const reverted = await resolve('shop/pricing.py', start);

		assert.deepStrictEqual({ saved, unsaved, reverted }, {
			saved: ['MODULE_CODE'],
			unsaved: ['shop/pricing.py:discount'],
			reverted: ['MODULE_CODE'],
		});
	});

	test('follows files and folders on disk', async () => {
		/** Waits for the file watcher to report a change. */
		async function waitForTool(...expected: string[]): Promise<void> {
			let found: string[];
			do {
				await new Promise(resolve => setTimeout(resolve, 50));
				found = (await repository.request('symbol/search', { query: 'tool', limit: 5 })).map(symbol => symbol.path);
			} while (found.join() !== expected.join());
		}

		await waitForTool();
		await writeFiles(folder.fsPath, { 'extra/tool.py': 'def tool(): pass\n' });
		await waitForTool('extra/tool.py');
		await vscode.workspace.fs.rename(vscode.Uri.joinPath(folder, 'extra'), vscode.Uri.joinPath(folder, 'renamed'));
		await waitForTool('renamed/tool.py');
		await vscode.workspace.fs.delete(vscode.Uri.joinPath(folder, 'renamed'), { recursive: true });
		await waitForTool();
	});

	suite('practice', () => {
		const pay = 'shop/service.py:Checkout.pay';
		let storage: string;
		let engines: EngineService;
		let practice: PracticeService;
		let workspaceState: TestMemento;

		/** Starts from what is on disk and in the state of the workspace, like a new window. */
		function restart(): void {
			engines?.dispose();
			engines = new EngineService(extensionPath, log);
			practice = new PracticeService(engines, new SessionStore(storage, message => log.warn(message)), workspaceState);
		}

		setup(async () => {
			storage = await mkdtemp(path.join(tmpdir(), 'volatile-practice-'));
			workspaceState = new TestMemento();
			restart();
		});

		teardown(async () => {
			engines.dispose();
			await writeFiles(folder.fsPath, SHOP);
			await rm(storage, { recursive: true, force: true });
		});

		function activeLine(): string {
			const editor = vscode.window.activeTextEditor!;
			return `${path.basename(editor.document.uri.fsPath)}: ${editor.document.lineAt(editor.selection.active).text.trim()}`;
		}

		test('hides the implementation of every task and leaves the original alone', async () => {
			const plan = await repository.request('learning/plan', { roots: [pay] });
			const session = await practice.create(repository, [pay], plan);
			await practice.open(session, plan.tasks[1]);
			const service = vscode.window.activeTextEditor!.document;
			const read = (name: string) => readFile(service.uri.fsPath.replace(path.join('shop', 'service.py'), name), 'utf8');

			assert.deepStrictEqual({
				line: activeLine(),
				files: session.files.map(file => `${file.role} ${file.path}`),
				service: service.getText(),
				pricing: await read(path.join('shop', 'pricing.py')),
				models: await read(path.join('shop', 'models.py')),
				original: await readFile(path.join(folder.fsPath, 'shop', 'service.py'), 'utf8'),
			}, {
				line: 'service.py: def pay(self, order: Order) -> float:',
				files: ['package shop/__init__.py', 'support shop/models.py', 'target shop/pricing.py', 'target shop/service.py', 'test tests/test_service.py'],
				service: `from shop.models import Order
from shop.pricing import subtotal, with_tax


class Checkout:
	def __init__(self, rows: dict):
		self.rows = rows

	def pay(self, order: Order) -> float:
		"""Charge an order and store it as paid."""
		raise NotImplementedError
`,
				pricing: `TAX = 0.2


def subtotal(items: list[int]) -> int:
	"""Add up the item prices."""
	raise NotImplementedError


def with_tax(amount: float) -> float:
	return amount * (1 + TAX)
`,
				models: SHOP['shop/models.py'],
				original: SHOP['shop/service.py'],
			});
		});

		test('returns to the work after a restart and notices changes in the original', async () => {
			const plan = await repository.request('learning/plan', { roots: [pay] });
			const session = await practice.create(repository, [pay], plan);
			await practice.open(session, plan.tasks[1]);
			const editor = vscode.window.activeTextEditor!;
			await editor.edit(edit => edit.insert(editor.document.lineAt(10).range.end, '  # my work'));
			await editor.document.save();
			await vscode.commands.executeCommand('workbench.action.closeActiveEditor');
			// The start of another practice for the same code must not touch the first one.
			await practice.create(repository, [pay], plan);
			await writeFiles(folder.fsPath, { 'shop/pricing.py': SHOP['shop/pricing.py'].replace('total = 0', 'total = 1') });

			restart();
			const sessions = await practice.list([folder]);
			await practice.open(sessions[0]);

			assert.deepStrictEqual({
				sessions: sessions.length,
				resumed: sessions[0].id,
				owner: (await practice.find(vscode.window.activeTextEditor!.document.uri))?.id,
				file: path.basename(vscode.window.activeTextEditor!.document.uri.fsPath),
				work: vscode.window.activeTextEditor!.document.lineAt(10).text,
				changed: await practice.changedOriginals(sessions[0]),
			}, {
				sessions: 2,
				resumed: session.id,
				owner: session.id,
				file: 'service.py',
				work: '\t\traise NotImplementedError  # my work',
				changed: ['subtotal'],
			});
		});

		test('refuses to mix two states of the code', async () => {
			const plan = await repository.request('learning/plan', { roots: [pay] });
			await (await open('shop/pricing.py')).edit(edit => edit.insert(new vscode.Position(5, 0), '\n'));
			repository.markStale(vscode.Uri.joinPath(folder, 'shop/pricing.py'));

			await assert.rejects(practice.create(repository, [pay], plan), /The code changed in the meantime/);
			assert.deepStrictEqual(await practice.list([folder]), []);
		});
	});

	/** Runs a command and confirms whatever it asks. */
	async function runAndConfirm(command: string): Promise<void> {
		const done = vscode.commands.executeCommand(command);
		let isDone = false;
		done.then(() => isDone = true, () => isDone = true);
		// Nothing tells an extension that a picker is visible, so this confirms until there is none left.
		while (!isDone) {
			await vscode.commands.executeCommand('workbench.action.acceptSelectedQuickOpenItem');
			await new Promise(resolve => setTimeout(resolve, 50));
		}
		await done;
	}

	test('the commands open a practice file and return to it', async () => {
		select(await open('shop/service.py'), 'amount = with');
		await runAndConfirm('volatile.rebuildInIsolation');
		const { document, selection } = vscode.window.activeTextEditor!;
		// `<session>/practice/shop/pricing.py` in the storage of the test profile.
		const session = path.resolve(document.uri.fsPath, '..', '..', '..');
		const lines = document.getText(new vscode.Range(selection.active, new vscode.Position(selection.active.line + 3, 0)));
		await vscode.window.activeTextEditor!.edit(edit => edit.insert(new vscode.Position(0, 0), '# my work\n'));
		await document.save();

		const returned: string[] = [];
		for (const command of ['volatile.rebuildInIsolation', 'volatile.resumePractice']) {
			select(await open('shop/service.py'), 'amount = with');
			await runAndConfirm(command);
			const { document } = vscode.window.activeTextEditor!;
			returned.push(`${path.relative(session, document.uri.fsPath).split(path.sep).join('/')}: ${document.lineAt(0).text}`);
		}
		assert.deepStrictEqual({ lines, isInWorkspace: !!vscode.workspace.getWorkspaceFolder(document.uri), returned }, {
			lines: 'def subtotal(items: list[int]) -> int:\n\t"""Add up the item prices."""\n\traise NotImplementedError\n',
			isInWorkspace: false,
			returned: ['practice/shop/pricing.py: # my work', 'practice/shop/pricing.py: # my work'],
		});
		await rm(session, { recursive: true });
	});
});
