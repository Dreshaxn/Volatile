/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import * as assert from 'assert';
import { mkdtemp, readdir, readFile, rm, writeFile } from 'fs/promises';
import { tmpdir } from 'os';
import * as path from 'path';
import { SessionDraft, SessionFile, SessionStore } from '../session/store';

suite('Volatile: session store', () => {
	const repository = path.join(tmpdir(), 'shop');
	const draft: SessionDraft = {
		repository,
		roots: ['shop/pricing.py:subtotal'],
		plan: { tasks: [], references: [], externalModules: [], cycles: [], truncated: false, dropped: [] },
		currentTask: 'shop/pricing.py:subtotal',
		fingerprints: { files: {}, symbols: {} },
		sourceRoots: [''],
		externalModules: [],
		omittedStatements: 0,
	};
	const files: readonly SessionFile[] = [{ path: 'shop/pricing.py', role: 'target', reference: 'original', practice: 'hidden' }];
	let root: string;
	let messages: string[];
	let store: SessionStore;

	setup(async () => {
		root = await mkdtemp(path.join(tmpdir(), 'volatile-store-'));
		messages = [];
		store = new SessionStore(root, message => messages.push(message));
	});

	teardown(() => rm(root, { recursive: true, force: true }));

	async function filesOnDisk(): Promise<string[]> {
		const entries = await readdir(root, { recursive: true, withFileTypes: true });
		return entries.filter(entry => entry.isFile()).map(entry => path.relative(root, path.join(entry.parentPath, entry.name)).split(path.sep).slice(2).join('/')).sort();
	}

	test('keeps every session with its files', async () => {
		const first = await store.create(draft, files);
		const file = store.practiceFile(first, 'shop/pricing.py');
		await writeFile(file, 'my work');
		const second = await store.create(draft, files);
		// A new store stands for a new window.
		const reopened = new SessionStore(root, message => messages.push(message));

		assert.deepStrictEqual({
			sessions: new Set((await reopened.list(repository)).map(session => session.id)),
			found: await reopened.find(file),
			reference: await reopened.find(file.replace('practice', 'reference')),
			isPracticeFile: [file, path.dirname(path.dirname(path.dirname(file))), repository].map(name => reopened.isPracticeFile(name)),
			elsewhere: await reopened.list(path.join(tmpdir(), 'other')),
			text: await readFile(file, 'utf8'),
			files: await filesOnDisk(),
			messages,
		}, {
			sessions: new Set([first.id, second.id]),
			found: first,
			reference: undefined,
			isPracticeFile: [true, false, false],
			elsewhere: [],
			text: 'my work',
			files: [first, second].flatMap(({ id }) => ['practice/shop/pricing.py', 'reference/shop/pricing.py', 'session.json'].map(name => `${id}/${name}`)).sort(),
			messages: [],
		});
	});

	test('leaves nothing behind when a session cannot be written', async () => {
		await assert.rejects(store.create(draft, [...files, { ...files[0], path: '../../outside.py' }]), /outside\.py is not a file of the session/);
		await assert.rejects(store.create(draft, [...files, ...files]), { code: 'EEXIST' });

		assert.deepStrictEqual({ files: await filesOnDisk(), sessions: await store.list(repository) }, { files: [], sessions: [] });
	});

	test('merges updates that happen at the same time', async () => {
		const older = await store.create(draft, files);
		const newer = await store.create(draft, files);
		await Promise.all([
			store.update(older, { currentTask: 'a.py:next' }),
			store.update(older, { lastActiveAt: newer.lastActiveAt + 1 }),
		]);

		assert.deepStrictEqual({ sessions: await store.list(repository), files: (await filesOnDisk()).length }, {
			sessions: [{ ...older, currentTask: 'a.py:next', lastActiveAt: newer.lastActiveAt + 1 }, newer],
			files: 6,
		});
	});

	test('leaves sessions alone that it cannot read', async () => {
		const damaged = ['{', JSON.stringify({ schema: 'volatile.session.v2' }), undefined];
		for (const text of damaged) {
			const created = await store.create(draft, files);
			const file = path.join(path.dirname(path.dirname(path.dirname(store.practiceFile(created, 'shop/pricing.py')))), 'session.json');
			// The last one is valid, but claims to be a different session.
			await writeFile(file, text ?? JSON.stringify({ ...created, id: '000000000000' }));
		}

		assert.deepStrictEqual({ sessions: await store.list(repository), messages: messages.length, files: (await filesOnDisk()).length }, { sessions: [], messages: 3, files: 9 });
	});
});
