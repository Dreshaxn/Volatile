/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import * as assert from 'assert';
import { mkdtemp, rm } from 'fs/promises';
import { tmpdir } from 'os';
import * as path from 'path';
import { findEngine } from '../engine/binary';
import { EngineClient, EngineRequester, spawnEngine } from '../engine/client';
import { Method, results } from '../engine/protocol';
import { SHOP, writeFiles } from './shop';

/** Runs only where the engine was built, see `docs/volatile/HANDOFF.md`. */
suite('Volatile: engine process', () => {
	const pay = 'shop/service.py:Checkout.pay';
	const subtotal = 'shop/pricing.py:subtotal';
	let root: string;
	let client: EngineClient | undefined;
	let engine: EngineRequester;

	suiteSetup(async function () {
		const executable = await findEngine('', path.join(__dirname, '..', '..')).catch(() => undefined);
		if (!executable) {
			this.skip();
		}
		root = await mkdtemp(path.join(tmpdir(), 'volatile-engine-'));
		await writeFiles(root, SHOP);
		client = new EngineClient({
			start: async () => spawnEngine(executable),
			prepare: async engine => { await engine.request('index/open', { root }); },
			log: () => { },
		});
		engine = await client.connect();
	});

	suiteTeardown(async () => {
		client?.dispose();
		if (root) {
			await rm(root, { recursive: true, force: true });
		}
	});

	test('answers every request in the agreed shape', async () => {
		const reference = SHOP['shop/service.py'];
		const symbol = 'Checkout.pay';
		const practice = await engine.request('practice/render', {
			reference,
			edits: [{ symbol, replacement: { kind: 'stub', keepDocstring: true, comments: [] } }],
		});
		// Every request resolves only if its result passes the validator.
		const answers: Record<Method, object | null> = {
			'initialize': await engine.request('initialize', { protocolVersion: 1 }),
			'index/open': await engine.request('index/open', { root }),
			'index/status': await engine.request('index/status', {}),
			'file/update': await engine.request('file/update', { path: 'shop/draft.py', text: 'def draft(): pass\n' }),
			'file/changed': await engine.request('file/changed', { paths: ['shop/draft.py'] }),
			'selection/resolve': await engine.request('selection/resolve', { selections: [{ id: '0', path: 'shop/service.py' }] }),
			'symbol/search': await engine.request('symbol/search', { query: 'pay', limit: 5 }),
			'symbol/describe': await engine.request('symbol/describe', { id: pay }),
			'graph/neighbors': await engine.request('graph/neighbors', { id: pay, direction: 'outgoing', limit: 20 }),
			'graph/rank': await engine.request('graph/rank', { roots: [pay] }),
			'graph/trace': await engine.request('graph/trace', { id: pay, maxDepth: 3, maxSteps: 50 }),
			'graph/path': await engine.request('graph/path', { from: pay, to: subtotal }),
			'graph/subgraph': await engine.request('graph/subgraph', { roots: [pay], depth: 2, maxNodes: 20 }),
			'graph/entryPoints': await engine.request('graph/entryPoints', { limit: 5 }),
			'learning/plan': await engine.request('learning/plan', { roots: [pay] }),
			'learning/slice': await engine.request('learning/slice', { targets: [pay], tests: ['tests/test_service.py:test_pay'] }),
			'learning/fingerprints': await engine.request('learning/fingerprints', { paths: ['shop/service.py'], symbols: [pay] }),
			'practice/render': practice,
			'practice/inspect': await engine.request('practice/inspect', { reference, text: practice.text, symbol }),
			'practice/locate': await engine.request('practice/locate', { text: practice.text, symbol }),
			'practice/syntax': await engine.request('practice/syntax', { text: 'def broken(:\n' }),
		};

		assert.deepStrictEqual({
			offered: (await engine.request('initialize', { protocolVersion: 1 })).methods.toSorted(),
			empty: Object.entries(answers).filter(([, answer]) => answer === null || Array.isArray(answer) && answer.length === 0).map(([method]) => method),
		}, {
			offered: Object.keys(results).toSorted(),
			empty: [],
		});
	});

	test('accepts text that is not valid Unicode', async () => {
		await engine.request('file/update', { path: 'shop/odd.py', text: 'def odd():\n    return "\ud83d", "\u2028"\n' });

		assert.deepStrictEqual((await engine.request('symbol/describe', { id: 'shop/odd.py:odd' })).text, 'def odd():\n    return "\ufffd", "\u2028"');
	});
});
