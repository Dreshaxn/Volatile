/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import { constants, promises as fs } from 'fs';
import * as path from 'path';
import { EngineError, EngineErrorCode } from './protocol';

/**
 * Finds the engine: the configured one, the one that ships with the extension, or the one that was
 * built from the sources next to it.
 *
 * @param configured The value of `volatile.engine.path`. When it is set, nothing else is tried, so
 * that a mistake in it does not go unnoticed.
 */
export async function findEngine(configured: string, extensionPath: string): Promise<string> {
	const name = process.platform === 'win32' ? 'volatile-engine.exe' : 'volatile-engine';
	const target = path.join(extensionPath, '..', '..', 'engine', 'target');
	const candidates = configured ? [configured] : [
		path.join(extensionPath, 'bin', name),
		path.join(target, 'release', name),
		path.join(target, 'debug', name),
	];
	for (const candidate of candidates) {
		if (path.isAbsolute(candidate) && await isExecutableFile(candidate)) {
			return candidate;
		}
	}
	throw new EngineError(EngineErrorCode.NotFound, `No analysis engine at ${candidates.join(' or ')}`);
}

async function isExecutableFile(file: string): Promise<boolean> {
	try {
		await fs.access(file, constants.X_OK);
		return (await fs.stat(file)).isFile();
	} catch {
		return false;
	}
}
