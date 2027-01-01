/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import * as assert from 'assert';
import { EventEmitter } from 'events';
import { PassThrough } from 'stream';
import { CancellationToken, EngineClient, EngineProcess } from '../engine/client';
import { EngineError, EngineErrorCode } from '../engine/protocol';

interface Message {
	readonly id?: number;
	readonly method: string;
	readonly params: object;
}

/** Records what the client sends, and answers only what a test tells it to. */
class FakeProcess extends EventEmitter implements EngineProcess {
	readonly stdin = new PassThrough();
	readonly stdout = new PassThrough();
	readonly stderr = new PassThrough();
	readonly received: Message[] = [];
	isKilled = false;

	constructor() {
		super();
		this.stdin.setEncoding('utf8').on('data', (text: string) => {
			for (const line of text.trimEnd().split('\n')) {
				const message: Message = JSON.parse(line);
				if (message.method === 'initialize') {
					this.answer(message.id, { protocolVersion: 1, engineVersion: '0', languages: [], methods: [] });
				} else {
					this.received.push(message);
					this.emit('received');
				}
			}
		});
	}

	answer(id: number | undefined, result: object | null): void {
		this.stdout.write(`${JSON.stringify({ jsonrpc: '2.0', id, result })}\n`);
	}

	async waitFor(count: number): Promise<readonly Message[]> {
		while (this.received.length < count) {
			await new Promise(resolve => this.once('received', resolve));
		}
		return this.received;
	}

	kill(): boolean {
		this.isKilled = true;
		return true;
	}
}

class FakeCancellation implements CancellationToken {
	isCancellationRequested = false;
	private readonly emitter = new EventEmitter();

	readonly onCancellationRequested = (listener: () => void) => {
		this.emitter.on('cancel', listener);
		return { dispose: () => this.emitter.off('cancel', listener) };
	};

	cancel(): void {
		this.isCancellationRequested = true;
		this.emitter.emit('cancel');
	}
}

suite('Volatile: engine client', () => {
	let processes: FakeProcess[];
	let client: EngineClient;

	setup(() => {
		processes = [];
		client = new EngineClient({
			start: async () => {
				const process = new FakeProcess();
				processes.push(process);
				return process;
			},
			prepare: async () => { },
			log: () => { },
		});
	});

	teardown(() => client.dispose());

	async function outcome(request: Promise<object | null>): Promise<object | string | null> {
		try {
			return await request;
		} catch (error) {
			return error instanceof EngineError ? EngineErrorCode[error.code] : String(error);
		}
	}

	test('matches answers that arrive in pieces and out of order', async () => {
		const engine = await client.connect();
		const first = engine.request('learning/fingerprints', { paths: ['first'] });
		const second = engine.request('learning/fingerprints', { paths: ['second'] });
		const [{ id: firstId }, { id: secondId }] = await processes[0].waitFor(2);
		const text = [secondId, firstId]
			.map(id => `${JSON.stringify({ id, result: { files: { [`😀\u2028${id}`]: 'hash' }, symbols: {} } })}\n`)
			.join('');
		for (const byte of Buffer.from(text)) {
			processes[0].stdout.write(Buffer.from([byte]));
		}

		assert.deepStrictEqual(await Promise.all([first, second]), [
			{ files: { [`😀\u2028${firstId}`]: 'hash' }, symbols: {} },
			{ files: { [`😀\u2028${secondId}`]: 'hash' }, symbols: {} },
		]);
	});

	test('cancels a request and ignores its late answer', async () => {
		const engine = await client.connect();
		const cancellation = new FakeCancellation();
		const slow = outcome(engine.request('practice/locate', { text: '', symbol: 'a' }, cancellation));
		const [{ id }] = await processes[0].waitFor(1);
		cancellation.cancel();
		const tooLate = outcome(engine.request('practice/locate', { text: '', symbol: 'b' }, cancellation));
		const next = outcome(engine.request('practice/locate', { text: '', symbol: 'c' }));
		const received = await processes[0].waitFor(3);
		processes[0].answer(id, null);
		processes[0].answer(received[2].id, null);

		assert.deepStrictEqual({
			outcomes: await Promise.all([slow, tooLate, next]),
			sent: received.slice(1).map(({ method, params }) => ({ method, params })),
		}, {
			outcomes: ['Cancelled', 'Cancelled', null],
			sent: [
				{ method: '$/cancelRequest', params: { id } },
				{ method: 'practice/locate', params: { text: '', symbol: 'c' } },
			],
		});
	});

	test('fails only the request that the engine rejects or answers wrongly', async () => {
		const engine = await client.connect();
		const requests = ['a', 'b', 'c'].map(symbol => outcome(engine.request('practice/locate', { text: '', symbol })));
		const [rejected, wrong, right] = await processes[0].waitFor(3);
		processes[0].stdout.write(`${JSON.stringify({ id: rejected.id, error: { code: 3, message: 'a is not in the index' } })}\n`);
		processes[0].answer(wrong.id, { start: { line: 1, character: '2' }, end: { line: 1, character: 2 } });
		processes[0].answer(right.id, null);

		assert.deepStrictEqual(await Promise.all(requests), ['UnknownSymbol', 'InvalidResponse', null]);
	});

	test('starts again after unreadable output', async () => {
		const requests = ['a', 'b'].map(async symbol => (await client.connect()).request('practice/locate', { text: '', symbol }));
		const outcomes = Promise.all(requests.map(outcome));
		while (processes.length === 0) {
			await new Promise(resolve => setImmediate(resolve));
		}
		await processes[0].waitFor(2);
		processes[0].stdout.write('thread panicked\n');
		const failed = await outcomes;
		await client.connect();

		assert.deepStrictEqual({ failed, killed: processes.map(process => process.isKilled) }, {
			failed: ['Stopped', 'Stopped'],
			killed: [true, false],
		});
	});

	test('gives up when the engine keeps stopping', async () => {
		const outcomes = [];
		for (let attempt = 0; attempt < 4; attempt++) {
			const request = client.connect().then(engine => engine.request('practice/locate', { text: '', symbol: 'a' }));
			const result = outcome(request);
			if (attempt < 3) {
				while (processes.length <= attempt) {
					await new Promise(resolve => setImmediate(resolve));
				}
				await processes[attempt].waitFor(1);
				processes[attempt].emit('close', 101, null);
			}
			outcomes.push(await result);
		}

		assert.deepStrictEqual({ outcomes, started: processes.length }, {
			outcomes: ['Stopped', 'Stopped', 'Stopped', 'Unavailable'],
			started: 3,
		});
	});
});
