/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

/**
 * The contract with the `volatile-engine` process. The Rust types in `engine/crates/volatile-engine`
 * are the authority, and `server.rs` lists every request.
 *
 * Paths are relative to the repository and use `/`. A symbol id is `path/to/file.py:Qualified.name`.
 */

import { array, boolean, Infer, nullable, number, object, oneOf, optional, record, string, Validator } from './validation';

export const PROTOCOL_VERSION = 1;

export enum EngineErrorCode {
	ParseError = -32700,
	InvalidRequest = -32600,
	MethodNotFound = -32601,
	InvalidParams = -32602,
	Internal = -32603,
	Cancelled = -32800,
	/** No index is open. */
	NotOpen = 1,
	UnknownFile = 2,
	UnknownSymbol = 3,
	UnsupportedVersion = 4,
	ScopeTooLarge = 5,

	// The remaining codes never come from the engine. They describe the connection to it.

	/** There is no executable to start. */
	NotFound = 1001,
	/** The process ended before it answered. */
	Stopped = 1002,
	/** The process ended so often that it is not started again for a while. */
	Unavailable = 1003,
	/** The engine answered with something that is not part of the contract. */
	InvalidResponse = 1004,
}

export class EngineError extends Error {
	constructor(readonly code: EngineErrorCode, message: string) {
		super(message);
		this.name = 'EngineError';
	}
}

/** Zero-based, with UTF-16 columns, like `vscode.Position`. */
const position = object({
	line: number,
	character: number,
});

const range = object({
	start: position,
	end: position,
});

const symbol = object({
	id: string,
	name: string,
	qualifiedName: string,
	kind: oneOf('class', 'function', 'method'),
	path: string,
	/** The complete definition, including decorators. */
	range,
	ownership: oneOf('application', 'test', 'thirdParty', 'stdlib', 'generated', 'unknown'),
	parameters: array(string),
	isAsync: boolean,
});

const indexSummary = object({
	files: number,
	symbols: number,
	edges: number,
	bytes: number,
	skippedFiles: number,
	/** A limit left files out, so an absent dependency proves nothing. */
	truncated: boolean,
	sourceRoots: array(string),
	elapsedMs: number,
});

const updateResult = object({
	changedFiles: number,
	resolvedFiles: number,
	elapsedMs: number,
});

const selectionIssue = oneOf('NO_SYMBOL', 'AMBIGUOUS_ROOT', 'MODULE_CODE', 'INVALID_RANGE', 'UNKNOWN_FILE');

const selectionResult = object({
	mappings: array(object({
		selectionId: string,
		symbolIds: array(string),
		/** The selection covers complete definitions, lies inside one, or is a whole file. */
		match: optional(oneOf('exact', 'enclosing', 'file')),
		issue: optional(selectionIssue),
		/** Definitions to offer when the selection is ambiguous. */
		candidates: array(string),
	})),
	/** Every resolved symbol once, in definition order. */
	roots: array(symbol),
	candidates: array(symbol),
});

/** What the syntax tree says about one definition. Never prose. */
const facts = object({
	name: string,
	signature: string,
	isClass: boolean,
	isAsync: boolean,
	decorators: array(string),
	parameters: array(object({
		name: string,
		kind: oneOf('positional', 'keywordOnly', 'args', 'kwargs'),
		annotation: optional(string),
		default: optional(string),
	})),
	returns: optional(string),
	docstring: optional(string),
	/** The statements of the original, in order. */
	steps: array(object({
		depth: number,
		kind: oneOf('assign', 'call', 'condition', 'otherwise', 'loop', 'repeat', 'return', 'yield', 'raise', 'try', 'handle', 'finally', 'with', 'update', 'define', 'match', 'exit', 'other'),
		subject: string,
		target: optional(string),
	})),
	raises: array(string),
	calls: array(string),
	concepts: array(string),
	branches: number,
	loops: number,
	loopDepth: number,
	isRecursive: boolean,
	returnsValue: boolean,
	statements: number,
	isPlaceholder: boolean,
});

/** A name that leads out of the repository, or nowhere that the engine can prove. */
const openReference = object({
	name: string,
	kind: oneOf('external', 'dynamic'),
	module: optional(string),
	ownership: string,
	path: string,
	range,
});

const edgeKind = oneOf('CALLS', 'IMPORTS', 'INSTANTIATES', 'READS', 'USES_TYPE', 'WRITES');

const plan = object({
	/** In an order in which they can be rebuilt. */
	tasks: array(object({
		symbol,
		facts,
		hash: string,
		/** Chosen by the learner, or proposed because the choice depends on it. */
		reason: oneOf('selected', 'dependency'),
		/** Ids of the tasks to finish first. */
		prerequisites: array(string),
		/** An index into `cycles`, for tasks that need each other. */
		cycle: optional(number),
		uses: array(string),
		usedBy: array(string),
		tests: array(object({ id: string, isDirect: boolean })),
		openReferences: array(openReference),
	})),
	/** Definitions that the tasks need and that are not rebuilt. */
	references: array(object({
		symbol,
		signature: string,
		role: oneOf('model', 'helper'),
		score: number,
	})),
	externalModules: array(object({ name: string, ownership: string })),
	cycles: array(array(string)),
	/** The scope was cut off, so something that it needs may be missing. */
	truncated: boolean,
	/** Selected symbols that became references because there were too many. */
	dropped: array(string),
});

const textProblem = object({
	code: oneOf('missingSyntax', 'syntaxError', 'undefinedName'),
	detail: string,
	range,
});

/** The shape of every result, by method. */
export const results = {
	'initialize': object({
		protocolVersion: number,
		engineVersion: string,
		languages: array(string),
		methods: array(string),
	}),
	'index/open': indexSummary,
	'index/status': indexSummary,
	'file/update': updateResult,
	'file/changed': updateResult,
	'selection/resolve': selectionResult,
	'symbol/search': array(symbol),
	'symbol/describe': object({ symbol, facts: nullable(facts), text: string, hash: string }),
	'graph/neighbors': object({
		neighbors: array(object({ symbol, kind: edgeKind, references: array(range), referencePath: string })),
		openReferences: array(openReference),
		truncated: boolean,
	}),
	// The only result in snake case, to match the specification of CodeSomething.
	'graph/rank': object({
		roots: array(string),
		ranking: array(object({
			symbol_id: string,
			depth: number,
			weight: number,
			reachable_from: array(string),
			score: number,
			path_ids: array(string),
		})),
		warnings: array(object({ code: string, message: string })),
		truncated: boolean,
	}),
	/** What the source says could run, in source order. Not a recording. */
	'graph/trace': object({
		root: symbol,
		steps: array(object({
			depth: number,
			name: string,
			symbol: optional(symbol),
			path: string,
			range,
			conditions: array(oneOf('branch', 'loop', 'error', 'deferred')),
			isCycle: boolean,
			isRepeated: boolean,
		})),
		truncated: boolean,
	}),
	'graph/path': nullable(array(symbol)),
	'graph/subgraph': object({
		/** The distance is positive for dependencies and negative for dependents. */
		nodes: array(object({ symbol, distance: number })),
		edges: array(object({ source: string, target: string, kind: edgeKind })),
		truncated: boolean,
	}),
	'graph/entryPoints': array(object({
		symbol,
		kind: oneOf('route', 'command', 'main', 'uncalled'),
		detail: string,
	})),
	'learning/plan': plan,
	'learning/slice': object({
		files: array(object({
			path: string,
			text: string,
			role: oneOf('target', 'support', 'test', 'package'),
			sourceHash: string,
		})),
		sourceRoots: array(string),
		externalModules: array(string),
		omittedStatements: number,
	}),
	/** Files and symbols that no longer exist are absent. */
	'learning/fingerprints': object({ files: record(string), symbols: record(string) }),
	'practice/render': object({
		text: string,
		edits: array(object({ symbol: string, outcome: oneOf('replaced', 'inserted', 'notFound') })),
	}),
	'practice/inspect': object({
		problems: array(textProblem),
		found: boolean,
		range: optional(range),
		actual: optional(facts),
		expected: facts,
		signature: array(object({ code: string, expected: string, actual: string, isBreaking: boolean })),
		unusedCalls: array(string),
		addedDefinitions: array(string),
	}),
	'practice/locate': nullable(range),
	'practice/syntax': array(textProblem),
} satisfies Record<string, Validator<unknown>>;

export type Method = keyof typeof results;
export type Result<M extends Method> = Infer<(typeof results)[M]>;

export type EngineRange = Infer<typeof range>;
export type EngineSymbol = Infer<typeof symbol>;
export type SelectionIssue = Infer<typeof selectionIssue>;
export type SelectionResult = Infer<typeof selectionResult>;
export type Plan = Infer<typeof plan>;
export type PlanTask = Plan['tasks'][number];

/** The qualified name in a symbol id. */
export function nameOf(id: string): string {
	return id.slice(id.lastIndexOf(':') + 1);
}

export interface SelectionInput {
	/** Chosen by the caller, and returned as `selectionId`. */
	readonly id: string;
	readonly path: string;
	/** Absent for the whole file. */
	readonly range?: EngineRange;
}

export type Replacement =
	| { readonly kind: 'original' }
	| { readonly kind: 'stub'; readonly keepDocstring: boolean; readonly comments: readonly string[] }
	| { readonly kind: 'omit'; readonly comments: readonly string[] };

/** The parameters of every request, by method. */
export interface Parameters extends Record<Method, object> {
	'initialize': { readonly protocolVersion: number };
	'index/open': {
		/** An absolute path. */
		readonly root: string;
		readonly limits?: { readonly maxFiles?: number; readonly maxFileBytes?: number; readonly maxTotalBytes?: number };
	};
	'index/status': {};
	/** Uses this text instead of the file on disk, until the file is reported as changed. */
	'file/update': { readonly path: string; readonly text: string };
	/** Reads files from disk again. A folder stands for all files that are or were below it. */
	'file/changed': { readonly paths: readonly string[] };
	'selection/resolve': { readonly selections: readonly SelectionInput[] };
	'symbol/search': { readonly query: string; readonly limit: number };
	'symbol/describe': { readonly id: string };
	'graph/neighbors': { readonly id: string; readonly direction: 'outgoing' | 'incoming'; readonly limit: number };
	'graph/rank': { readonly roots: readonly string[]; readonly maxRanked?: number; readonly maxDepth?: number };
	'graph/trace': { readonly id: string; readonly maxDepth: number; readonly maxSteps: number };
	'graph/path': { readonly from: string; readonly to: string };
	'graph/subgraph': { readonly roots: readonly string[]; readonly depth: number; readonly maxNodes: number };
	'graph/entryPoints': { readonly limit: number };
	'learning/plan': {
		readonly roots: readonly string[];
		readonly options?: { readonly includeDependencies?: boolean; readonly maxTasks?: number };
	};
	'learning/slice': { readonly targets: readonly string[]; readonly tests?: readonly string[] };
	'learning/fingerprints': { readonly paths?: readonly string[]; readonly symbols?: readonly string[] };
	'practice/render': {
		readonly reference: string;
		/** Absent when a practice file is made for the first time. */
		readonly text?: string;
		readonly edits: readonly { readonly symbol: string; readonly replacement: Replacement }[];
	};
	'practice/inspect': { readonly reference: string; readonly text: string; readonly symbol: string };
	'practice/locate': { readonly text: string; readonly symbol: string };
	'practice/syntax': { readonly text: string };
}
