/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import * as assert from 'assert';
import { mkdtemp, readFile, rm, writeFile } from 'fs/promises';
import { tmpdir } from 'os';
import * as path from 'path';
import * as vscode from 'vscode';
import { findEngine } from '../engine/binary';
import { EngineService, Repository } from '../engine/service';
import { planItems } from '../rebuild/planItems';
import { resolveSelections } from '../rebuild/rebuildInIsolation';
import { PracticeService } from '../session/practice';
import { SessionStore } from '../session/store';
import { PracticeTracker } from '../session/tracker';
import { notesFor, PracticeItem, PracticeTree, selectTask } from '../view/practiceView';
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
		let tracker: PracticeTracker;

		/** Starts from what is on disk and in the state of the workspace, like a new window. */
		function restart(): void {
			stop();
			engines = new EngineService(extensionPath, log);
			practice = new PracticeService(engines, new SessionStore(storage, message => log.warn(message)), workspaceState);
			tracker = new PracticeTracker(practice, log);
		}

		function stop(): void {
			tracker?.dispose();
			practice?.dispose();
			engines?.dispose();
		}

		setup(async () => {
			storage = await mkdtemp(path.join(tmpdir(), 'volatile-practice-'));
			workspaceState = new TestMemento();
			restart();
		});

		teardown(async () => {
			stop();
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

		/** What the view says, one line for each item. */
		function outline(): string[] {
			const tree = new PracticeTree(tracker);
			const describe = (parent?: PracticeItem, indent = ''): string[] => tree.getChildren(parent).flatMap(item => {
				const { label, description } = tree.getTreeItem(item);
				return [`${indent}${[label, description].filter(text => text !== undefined).join(' | ')}`, ...describe(item, `${indent}  `)];
			});
			return [...describe(), ...tracker.state ? notesFor(tracker.state) : []];
		}

		/** Waits until the view says something, because it follows the learner after a pause. */
		async function expectOutline(expected: readonly string[]): Promise<void> {
			for (let attempt = 0; attempt < 100 && outline().join() !== expected.join(); attempt++) {
				await new Promise(resolve => setTimeout(resolve, 50));
			}
			assert.deepStrictEqual(outline(), expected);
		}

		const rest = ['Reference only', '  with_tax | shop/pricing.py', '  Order | shop/models.py', 'Rebuilding Checkout.pay.'];

		test('the view follows the learner and reports progress without judging it', async () => {
			const plan = await repository.request('learning/plan', { roots: [pay] });
			const session = await practice.create(repository, [pay], plan);
			await practice.open(session, plan.tasks[0]);
			await expectOutline(['1. subtotal | Current \u00b7 Not started', '2. Checkout.pay | Not started', '  After subtotal | Not started', ...rest]);

			// Unsaved work counts, whether it is right or not.
			const editor = vscode.window.activeTextEditor!;
			const placeholder = editor.document.positionAt(editor.document.getText().indexOf('raise NotImplementedError'));
			await editor.edit(edit => edit.replace(new vscode.Range(placeholder, placeholder.translate(0, 25)), 'return 0'));
			await expectOutline(['1. subtotal | Current \u00b7 In progress', '2. Checkout.pay | Not started', '  After subtotal | In progress', ...rest]);

			// Moving the cursor into another task is enough to turn to it.
			const service = vscode.Uri.file(editor.document.uri.fsPath.replace('pricing.py', 'service.py'));
			select(await vscode.window.showTextDocument(service), 'def pay');
			await expectOutline(['1. subtotal | In progress', '2. Checkout.pay | Current \u00b7 Not started', '  After subtotal | In progress', ...rest]);
			const stored = (await practice.find(service))?.currentTask;

			await vscode.window.activeTextEditor!.edit(edit => edit.replace(new vscode.Range(8, 0, 11, 0), ''));
			const withoutPay = ['1. subtotal | In progress', '2. Checkout.pay | Current \u00b7 Not in the file', '  After subtotal | In progress', ...rest];
			await expectOutline(withoutPay);

			// Another program changes the original, for example `git pull`, while the learner does nothing.
			await writeFiles(folder.fsPath, { 'shop/pricing.py': SHOP['shop/pricing.py'].replace('total = 0', 'total = 1') });
			await expectOutline([
				...withoutPay,
				'The original code changed since you started this practice: subtotal. Your practice files stay as they are.',
			]);
			assert.strictEqual(stored, pay);
		});

		test('moves between the tasks and opens what they use, always in the practice files', async () => {
			const plan = await repository.request('learning/plan', { roots: [pay] });
			const session = await practice.create(repository, [pay], plan);
			const steps: string[] = [];
			const note = () => steps.push(`${practice.isPracticeFile(vscode.window.activeTextEditor!.document.uri)} ${activeLine()} (${[-1, 1].map(offset => tracker.neighbor(offset as -1 | 1)?.symbol.name ?? '-')})`);
			await practice.open(session);
			note();
			await practice.open(tracker.state!.session, tracker.neighbor(1));
			note();
			await practice.openReference(tracker.state!.session, plan.references[0].symbol);
			note();

			assert.deepStrictEqual(steps, [
				'true pricing.py: def subtotal(items: list[int]) -> int: (-,pay)',
				'true service.py: def pay(self, order: Order) -> float: (subtotal,-)',
				'true pricing.py: def with_tax(amount: float) -> float: (subtotal,-)',
			]);
		});

		test('selects the task in a view that is still loading', async () => {
			const { tasks: [task] } = await repository.request('learning/plan', { roots: [pay] });
			const calls: string[] = [];
			const view = {
				visible: false,
				selection: [] as PracticeItem[],
				/** Like the workbench, which ignores unknown items at first and rejects them while it loads. */
				async reveal(item: PracticeItem): Promise<void> {
					view.visible = true;
					calls.push(['ignored', 'rejected', 'selected'][calls.length]);
					if (calls.length === 2) {
						throw new Error('Tree element not found');
					}
					view.selection = calls.length === 3 ? [item] : [];
				},
			};
			await selectTask(view, () => task, false);
			assert.deepStrictEqual({ calls, selection: view.selection }, { calls: ['ignored', 'rejected', 'selected'], selection: [{ kind: 'task', task }] });
		});

		test('offers the last practice after a restart, and recovers from missing files', async () => {
			const plan = await repository.request('learning/plan', { roots: [pay] });
			await practice.open(await practice.create(repository, [pay], plan), plan.tasks[1]);
			const file = vscode.window.activeTextEditor!.document.uri.fsPath;
			await vscode.commands.executeCommand('workbench.action.closeActiveEditor');
			restart();
			await new Promise(resolve => setTimeout(resolve, 400));
			const ignored = outline();

			tracker.setWatched(true);
			const started = ['1. subtotal | Not started', '2. Checkout.pay | Current \u00b7 Not started', '  After subtotal | Not started', ...rest];
			await expectOutline(started);
			assert.deepStrictEqual({ ignored, isOpened: tracker.isOpened }, { ignored: [], isOpened: false });

			// Without the original text there is nothing to compare with.
			const reference = file.replace(`${path.sep}practice${path.sep}`, `${path.sep}reference${path.sep}`);
			const text = await readFile(reference, 'utf8');
			await rm(reference);
			tracker.setWatched(true);
			await expectOutline(['1. subtotal', '2. Checkout.pay | Current', '  After subtotal', ...rest, 'Volatile could not find out how far the tasks are.']);
			await writeFile(reference, text);
			tracker.setWatched(true);
			await expectOutline(started);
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
