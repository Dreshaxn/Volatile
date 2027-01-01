/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

/** Returns the value unchanged if it has the expected shape, and throws a {@link ValidationError} otherwise. */
export type Validator<T> = (value: unknown, path: string) => T;

/** The type that a validator accepts. */
export type Infer<V> = V extends Validator<infer T> ? T : never;

/** A value from another process does not have the promised shape. */
export class ValidationError extends Error {
	constructor(path: string, expected: string) {
		super(`${path}: expected ${expected}`);
		this.name = 'ValidationError';
	}
}

export const string: Validator<string> = (value, path) => {
	if (typeof value !== 'string') {
		throw new ValidationError(path, 'a string');
	}
	return value;
};

export const number: Validator<number> = (value, path) => {
	if (typeof value !== 'number') {
		throw new ValidationError(path, 'a number');
	}
	return value;
};

export const boolean: Validator<boolean> = (value, path) => {
	if (typeof value !== 'boolean') {
		throw new ValidationError(path, 'a boolean');
	}
	return value;
};

export function oneOf<const T extends string>(...allowed: readonly T[]): Validator<T> {
	return (value, path) => {
		const match = allowed.find(candidate => candidate === value);
		if (match === undefined) {
			throw new ValidationError(path, `one of ${allowed.join(', ')}`);
		}
		return match;
	};
}

export function optional<T>(validator: Validator<T>): Validator<T | undefined> {
	return (value, path) => value === undefined ? undefined : validator(value, path);
}

export function nullable<T>(validator: Validator<T>): Validator<T | null> {
	return (value, path) => value === null ? null : validator(value, path);
}

export function array<T>(validator: Validator<T>): Validator<readonly T[]> {
	return (value, path) => {
		if (!Array.isArray(value)) {
			throw new ValidationError(path, 'an array');
		}
		value.forEach((item, index) => validator(item, `${path}[${index}]`));
		return value;
	};
}

/** An object with arbitrary keys. */
export function record<T>(validator: Validator<T>): Validator<Readonly<Record<string, T>>> {
	return (value, path) => {
		assertObject(value, path);
		for (const [key, item] of Object.entries(value)) {
			validator(item, `${path}[${JSON.stringify(key)}]`);
		}
		return value as Record<string, T>;
	};
}

/** An object with known fields. Other fields are allowed, so that the engine can add some. */
export function object<S extends Record<string, Validator<unknown>>>(shape: S): Validator<{ readonly [K in keyof S]: Infer<S[K]> }> {
	const fields = Object.entries(shape);
	return (value, path) => {
		assertObject(value, path);
		for (const [key, validator] of fields) {
			validator(value[key], `${path}.${key}`);
		}
		return value as { readonly [K in keyof S]: Infer<S[K]> };
	};
}

function assertObject(value: unknown, path: string): asserts value is Record<string, unknown> {
	if (typeof value !== 'object' || value === null || Array.isArray(value)) {
		throw new ValidationError(path, 'an object');
	}
}
