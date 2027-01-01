/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

// This file does not import `vscode`, so that it can be tested without an extension host.

import { spawn } from 'child_process';
import { Readable, Writable } from 'stream';
import { EngineError, EngineErrorCode, Method, Parameters, PROTOCOL_VERSION, Result, results } from './protocol';
import { nullable, number, object, optional, string } from './validation';

/** The part of `vscode.CancellationToken` that the client needs. */
export interface CancellationToken {
	readonly isCancellationRequested: boolean;
	readonly onCancellationRequested: (listener: () => void) => { dispose(): void };
}

/** The part of a child process that the client needs. */
export interface EngineProcess {
	readonly stdin: Writable;
	readonly stdout: Readable;
	readonly stderr: Readable;
	on(event: 'error', listener: (error: Error) => void): this;
	on(event: 'close', listener: (code: number | null, signal: string | null) => void): this;
	kill(): boolean;
}

export interface EngineRequester {
	request<M extends Method>(method: M, parameters: Parameters[M], token?: CancellationToken): Promise<Result<M>>;
}

export interface EngineClientOptions {
	/** Starts a process. Throws an {@link EngineError} when there is none to start. */
	start(): Promise<EngineProcess>;
	/** Brings a new process into a usable state, also after a restart. Other requests wait for it. */
	prepare(engine: EngineRequester): Promise<void>;
	log(message: string): void;
}

export function spawnEngine(executable: string): EngineProcess {
	return spawn(executable, ['serve', '--stdio'], { stdio: 'pipe', windowsHide: true });
}

const response = object({
	id: nullable(number),
	error: optional(object({ code: number, message: string })),
});

interface PendingRequest {
	readonly method: Method;
	readonly resolve: (result: unknown) => void;
	readonly reject: (error: EngineError) => void;
	readonly subscription: { dispose(): void } | undefined;
}

/** One process, from its start to its end. */
class Connection implements EngineRequester {
	private readonly pending = new Map<number, PendingRequest>();
	private lastId = 0;
	private incomplete = '';
	private end: EngineError | undefined;

	constructor(
		private readonly process: EngineProcess,
		private readonly log: (message: string) => void,
		private readonly onUnexpectedEnd: () => void,
	) {
		// Decoding in the stream keeps characters intact that are split between two chunks.
		process.stdout.setEncoding('utf8').on('data', (chunk: string) => this.read(chunk));
		process.stderr.setEncoding('utf8').on('data', (chunk: string) => log(chunk.trimEnd()));
		// Writing to a process that just ended reports the problem here, and `close` follows.
		process.stdin.on('error', error => this.fail(error.message));
		process.on('error', error => this.fail(error.message));
		process.on('close', (code, signal) => this.fail(code === null ? `signal ${signal}` : `exit code ${code}`));
	}

	request<M extends Method>(method: M, parameters: Parameters[M], token?: CancellationToken): Promise<Result<M>> {
		return new Promise((resolve, reject) => {
			if (this.end) {
				reject(this.end);
				return;
			}
			if (token?.isCancellationRequested) {
				reject(cancelled());
				return;
			}
			const id = ++this.lastId;
			const subscription = token?.onCancellationRequested(() => {
				if (this.take(id)) {
					this.send({ method: '$/cancelRequest', params: { id } });
					reject(cancelled());
				}
			});
			this.pending.set(id, { method, resolve: result => resolve(result as Result<M>), reject, subscription });
			this.send({ id, method, params: parameters });
		});
	}

	dispose(): void {
		this.finish(new EngineError(EngineErrorCode.Stopped, 'The analysis engine was shut down'));
	}

	private send(message: { id?: number; method: string; params: object }): void {
		// Half of a surrogate pair is legal in an editor, but not in the UTF-8 that the engine reads.
		// The replacement has the same length, so positions stay correct.
		const line = JSON.stringify({ jsonrpc: '2.0', ...message }, (_key, value) => typeof value === 'string' ? value.toWellFormed() : value);
		this.process.stdin.write(`${line}\n`);
	}

	private read(chunk: string): void {
		// Not `readline`: it also splits at U+2028, which source code can contain and JSON does not escape.
		const lines = chunk.split('\n');
		lines[0] = this.incomplete + lines[0];
		this.incomplete = lines.pop()!;
		for (const line of lines) {
			if (this.end) {
				return;
			}
			this.receive(line);
		}
	}

	private receive(line: string): void {
		let message: { readonly result?: unknown };
		let id: number | null;
		let error: { readonly code: number; readonly message: string } | undefined;
		try {
			message = JSON.parse(line);
			({ id, error } = response(message, 'response'));
		} catch (problem) {
			// Nobody can tell which request this was the answer to, so one of them would wait forever.
			this.fail(`unreadable output (${problem.message})`);
			return;
		}
		if (id === null) {
			this.fail(`the engine could not read a request (${error?.message})`);
			return;
		}
		const request = this.take(id);
		if (!request) {
			return; // It was cancelled in the meantime.
		}
		if (error) {
			request.reject(new EngineError(error.code, error.message));
			return;
		}
		try {
			request.resolve(results[request.method](message.result, request.method));
		} catch (problem) {
			this.log(`Invalid response: ${problem.message}`);
			request.reject(new EngineError(EngineErrorCode.InvalidResponse, problem.message));
		}
	}

	private take(id: number): PendingRequest | undefined {
		const request = this.pending.get(id);
		this.pending.delete(id);
		request?.subscription?.dispose();
		return request;
	}

	private fail(reason: string): void {
		if (!this.end) {
			this.log(`The analysis engine stopped: ${reason}`);
			this.finish(new EngineError(EngineErrorCode.Stopped, `The analysis engine stopped: ${reason}`));
			this.onUnexpectedEnd();
		}
	}

	private finish(error: EngineError): void {
		if (this.end) {
			return;
		}
		this.end = error;
		for (const id of [...this.pending.keys()]) {
			this.take(id)?.reject(error);
		}
		// The engine only reads the repository, so there is nothing it could leave half done.
		this.process.kill();
	}
}

function cancelled(): EngineError {
	return new EngineError(EngineErrorCode.Cancelled, 'The request was cancelled');
}

const MAX_STOPS = 3;
const STOP_WINDOW_MS = 3 * 60 * 1000;

/**
 * Keeps one engine process available.
 *
 * It starts with the first question, and starts again with the next question after it stopped. A
 * request that was running at that point fails instead of being repeated, because it may be the cause.
 */
export class EngineClient {
	private ready: Promise<EngineRequester> | undefined;
	private connection: Connection | undefined;
	private stops: number[] = [];
	private isDisposed = false;

	constructor(private readonly options: EngineClientOptions) { }

	/** Whether an engine runs or is being started. */
	get isStarted(): boolean {
		return this.ready !== undefined;
	}

	/** Returns the running engine, and starts it if necessary. */
	connect(): Promise<EngineRequester> {
		if (!this.ready) {
			const ready = this.start();
			this.ready = ready;
			ready.catch(() => {
				if (this.ready === ready) {
					this.ready = undefined;
				}
			});
		}
		return this.ready;
	}

	dispose(): void {
		this.isDisposed = true;
		this.connection?.dispose();
	}

	private async start(): Promise<EngineRequester> {
		const now = Date.now();
		this.stops = this.stops.filter(time => now - time < STOP_WINDOW_MS);
		if (this.stops.length >= MAX_STOPS) {
			throw new EngineError(EngineErrorCode.Unavailable, 'The analysis engine stopped several times in a row');
		}
		const process = await this.options.start();
		const connection = new Connection(process, this.options.log, () => {
			this.stops.push(Date.now());
			this.ready = undefined;
		});
		this.connection = connection;
		try {
			if (this.isDisposed) {
				throw new EngineError(EngineErrorCode.Stopped, 'The analysis engine was shut down');
			}
			await connection.request('initialize', { protocolVersion: PROTOCOL_VERSION });
			await this.options.prepare(connection);
		} catch (error) {
			connection.dispose();
			throw error;
		}
		return connection;
	}
}
