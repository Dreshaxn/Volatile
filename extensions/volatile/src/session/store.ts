/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import { createHash, randomBytes } from 'crypto';
import { promises as fs } from 'fs';
import * as path from 'path';
import { results } from '../engine/protocol';
import { array, Infer, number, object, oneOf, string } from '../engine/validation';

const SCHEMA = 'volatile.session.v1';
const SESSION_FILE = 'session.json';
/** The files that the learner edits. */
const PRACTICE_FOLDER = 'practice';
/** The same files with the original implementation. Never shown unless the learner asks for it. */
const REFERENCE_FOLDER = 'reference';

/**
 * Everything about a session except the text of its files.
 *
 * New fields have to be optional. A change that older sessions cannot satisfy needs a new schema name.
 */
const session = object({
	schema: oneOf(SCHEMA),
	id: string,
	/** The absolute path of the folder that the code comes from. */
	repository: string,
	/** In milliseconds since 1970, like `Date.now()`. */
	createdAt: number,
	lastActiveAt: number,
	/** Ids of the definitions that the learner selected. */
	roots: array(string),
	plan: results['learning/plan'],
	/** The id of the task that was opened last. */
	currentTask: string,
	files: array(object({
		path: string,
		role: oneOf('target', 'support', 'test', 'package'),
	})),
	/** Hashes of the original code, to notice when it changes. */
	fingerprints: results['learning/fingerprints'],
	sourceRoots: array(string),
	externalModules: array(string),
	omittedStatements: number,
});

export type Session = Infer<typeof session>;
export type SessionDraft = Omit<Session, 'schema' | 'id' | 'createdAt' | 'lastActiveAt' | 'files'>;

/** One file of a session, before and after the implementation of its tasks was hidden. */
export interface SessionFile {
	readonly path: string;
	readonly role: Session['files'][number]['role'];
	readonly reference: string;
	readonly practice: string;
}

/**
 * Keeps sessions on disk, each in a folder of its own: `<hash of the repository>/sessions/<id>`.
 *
 * Practice files are written once, when their session is created. After that they belong to the learner.
 */
export class SessionStore {
	/** The last write. Writes wait for each other, so that none of them is lost. */
	private pending: Promise<void> = Promise.resolve();

	constructor(
		private readonly root: string,
		private readonly log: (message: string) => void,
	) { }

	/** Writes a new session. It becomes visible only when all of its files are complete. */
	async create(draft: SessionDraft, files: readonly SessionFile[]): Promise<Session> {
		const now = Date.now();
		const created: Session = {
			schema: SCHEMA,
			id: randomBytes(6).toString('hex'),
			createdAt: now,
			lastActiveAt: now,
			files: files.map(({ path, role }) => ({ path, role })),
			...draft,
		};
		const folder = this.folderOf(created);
		const unfinished = `${folder}.new`;
		try {
			for (const file of files) {
				await writeNewFile(inside(path.join(unfinished, PRACTICE_FOLDER), file.path), file.practice);
				await writeNewFile(inside(path.join(unfinished, REFERENCE_FOLDER), file.path), file.reference);
			}
			await writeNewFile(path.join(unfinished, SESSION_FILE), serialize(created));
			await fs.rename(unfinished, folder);
		} catch (error) {
			await fs.rm(unfinished, { recursive: true, force: true });
			throw error;
		}
		return created;
	}

	/** Returns the sessions of a repository, the last used one first. */
	async list(repository: string): Promise<Session[]> {
		const folder = this.sessionsOf(repository);
		const names = await fs.readdir(folder).catch(ignoreMissing) ?? [];
		const sessions = await Promise.all(names.filter(isSessionId).map(name => this.read(path.join(folder, name))));
		return sessions.filter(session => session !== undefined).sort((a, b) => b.lastActiveAt - a.lastActiveAt);
	}

	/** Returns the session that a practice file belongs to. */
	async find(file: string): Promise<Session | undefined> {
		const folder = this.folderAround(file);
		return folder ? this.read(folder) : undefined;
	}

	isPracticeFile(file: string): boolean {
		return this.folderAround(file) !== undefined;
	}

	/** Changes some fields of a session. Fields that changed on disk in the meantime are kept. */
	update(session: Session, changes: Partial<Pick<Session, 'currentTask' | 'lastActiveAt'>>): Promise<Session> {
		const folder = this.folderOf(session);
		const written = this.pending.then(async () => {
			const updated: Session = { ...await this.read(folder) ?? session, ...changes };
			// Another window can write at the same time, so each uses a temporary file of its own.
			const temporary = path.join(folder, `${SESSION_FILE}.${process.pid}`);
			await fs.writeFile(temporary, serialize(updated), { flush: true });
			await fs.rename(temporary, path.join(folder, SESSION_FILE));
			return updated;
		});
		this.pending = written.then(() => { }, () => { });
		return written;
	}

	/** The absolute path of a practice file. */
	practiceFile(session: Session, file: string): string {
		return inside(path.join(this.folderOf(session), PRACTICE_FOLDER), file);
	}

	/** Reads the original text of a practice file. It contains the solution, so it must not reach the learner unasked. */
	readReference(session: Session, file: string): Promise<string> {
		return fs.readFile(inside(path.join(this.folderOf(session), REFERENCE_FOLDER), file), 'utf8');
	}

	private async read(folder: string): Promise<Session | undefined> {
		try {
			const found = session(JSON.parse(await fs.readFile(path.join(folder, SESSION_FILE), 'utf8')), 'session');
			if (this.folderOf(found) !== folder) {
				throw new Error('it describes another folder');
			}
			return found;
		} catch (error) {
			// It may come from a newer version or hold work that can be repaired, so it stays where it is.
			this.log(`The session in ${folder} cannot be read: ${error.message}`);
			return undefined;
		}
	}

	/** The folder of the session that a practice file belongs to, judging by its path. */
	private folderAround(file: string): string | undefined {
		const [repository, sessions, id, kind] = path.relative(this.root, file).split(path.sep);
		return sessions === 'sessions' && isSessionId(id) && kind === PRACTICE_FOLDER
			? path.join(this.root, repository, sessions, id)
			: undefined;
	}

	private folderOf(session: Session): string {
		return path.join(this.sessionsOf(session.repository), session.id);
	}

	private sessionsOf(repository: string): string {
		return path.join(this.root, createHash('sha256').update(repository).digest('hex').slice(0, 16), 'sessions');
	}
}

function serialize(session: Session): string {
	return JSON.stringify(session, undefined, '\t');
}

/** Resolves a relative path, and refuses one that leads out of the folder. */
function inside(folder: string, relative: string): string {
	const target = path.join(folder, relative);
	if (!target.startsWith(folder + path.sep)) {
		throw new Error(`${relative} is not a file of the session`);
	}
	return target;
}

async function writeNewFile(file: string, text: string): Promise<void> {
	await fs.mkdir(path.dirname(file), { recursive: true });
	await fs.writeFile(file, text, { flag: 'wx' });
}

function isSessionId(name: string): boolean {
	return /^[0-9a-f]{12}$/.test(name);
}

function ignoreMissing(error: NodeJS.ErrnoException): undefined {
	if (error.code !== 'ENOENT') {
		throw error;
	}
}
