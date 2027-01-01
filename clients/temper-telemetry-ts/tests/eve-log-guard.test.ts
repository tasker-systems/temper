import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { guardEveLogs } from '../src/index.js';

/**
 * The guard's own rules, on hand-written records. That eve really writes records of this shape is
 * checked in each agent's `tests/eve-log-guard.test.ts`, which drives eve's own logger.
 */
const METHODS = ['error', 'warn', 'log', 'info', 'debug'] as const;
const real = Object.fromEntries(METHODS.map((method) => [method, console[method]]));
let printed: unknown[][];

beforeEach(() => {
	printed = [];
	vi.stubEnv('EVE_DEV', undefined);
	for (const method of METHODS) console[method] = (...args: unknown[]) => void printed.push(args);
});
afterEach(() => {
	Object.assign(console, real);
	vi.unstubAllEnvs();
});

describe('guardEveLogs', () => {
	it.each(METHODS)('passes lines from other code through untouched on console.%s', (method) => {
		guardEveLogs();
		const cases = [[], ['plain %s', 'text'], [new Error('ours')], [{ message: 'ours' }], ['[steward-dispatch] [eve:x] y', 1]];
		for (const args of cases) console[method](...args);
		expect(printed).toHaveLength(cases.length);
		cases.forEach((args, i) => {
			expect(printed[i]).toHaveLength(args.length);
			args.forEach((arg, j) => expect(printed[i]?.[j]).toBe(arg));
		});
	});

	// eve writes its info and debug records with console.log.
	it.each(METHODS)('filters records written with console.%s', (method) => {
		guardEveLogs();
		console[method]('[eve:a] some text', { errorId: 'e1', data: 'some text' });
		expect(printed).toEqual([['[eve:a] [line withheld]', { errorId: 'e1', withheld: 1 }]]);
	});

	it('keeps listed fields, and counts the rest without naming them', () => {
		guardEveLogs();
		console.error('[eve:harness.tool-loop] tool execution failed', {
			toolName: 'temper__search',
			toolCallId: 'call_1',
			attempt: 2,
			filename: 'plan.pdf',
			error: { errorId: 'e1', name: 'TypeError', message: 'some text', detail: 'some text' }
		});
		expect(printed).toEqual([
			[
				'[eve:harness.tool-loop] tool execution failed',
				{
					toolName: 'temper__search',
					toolCallId: 'call_1',
					attempt: 2,
					withheld: 1,
					error: { errorId: 'e1', name: 'TypeError', withheld: 2 }
				}
			]
		]);
	});

	it.each([
		['text in a listed field', { code: 'two words', status: ['x'], reason: { a: 1 } }, { withheld: 3 }],
		['`name` outside an error, where it can be a file name', { name: 'plan.pdf' }, { withheld: 1 }],
		['an object inside an error', { error: { error: { name: 'E' }, data: 'x' } }, { error: { withheld: 2 } }],
		['an error type that is not a known one', { details: { upstreamType: 'some-token', gatewayType: 'some-token' } }, { details: { withheld: 2 } }],
		['an error given as text', { error: 'some text' }, { withheld: 1 }]
	])('withholds %s', (_what, fields, expected) => {
		guardEveLogs();
		console.warn('[eve:x] turn failed', fields);
		expect(printed).toEqual([['[eve:x] turn failed', expected]]);
	});

	it("keeps Slack's error codes, only in Slack's own records", () => {
		guardEveLogs();
		console.warn('[eve:slack.api] assistant.threads.setStatus returned not-ok', { error: 'missing_scope' });
		console.warn('[eve:slack.api] assistant.threads.setStatus returned not-ok', { error: 'some text' });
		console.warn('[eve:other] turn failed', { error: 'missing_scope' });
		expect(printed.map(([, fields]) => fields)).toEqual([{ error: 'missing_scope' }, { withheld: 1 }, { withheld: 1 }]);
	});

	it.each([
		['an unlisted line', ['[eve:a.b] some\ntext', { errorId: 'e1' }], ['[eve:a.b] [line withheld]', { errorId: 'e1' }]],
		['a record it cannot read', ['[eve:a b] text', 'text'], ['[eve:unknown] [line withheld]']],
		['a bare second argument', ['[eve:a] turn failed', 'text'], ['[eve:a] turn failed', { withheld: 1 }]]
	])('still prints one record for %s', (_what, args, expected) => {
		guardEveLogs();
		console.error(...args);
		expect(printed).toEqual([expected]);
	});

	it('prints a record, and does not throw, when a field throws on read', () => {
		guardEveLogs();
		const fields = Object.defineProperty({}, 'code', { enumerable: true, get: () => { throw new Error('text'); } });
		expect(() => console.error('[eve:a] turn failed', fields)).not.toThrow();
		expect(printed).toEqual([['[eve:unknown] [line withheld]']]);
	});

	it('installs once, also from a second copy of the module', async () => {
		guardEveLogs();
		const installed = console.error;
		vi.resetModules();
		(await import('../src/index.js')).guardEveLogs();
		expect(console.error).toBe(installed);
	});

	it('leaves the console alone under eve dev', () => {
		vi.stubEnv('EVE_DEV', '1');
		const before = console.error;
		guardEveLogs();
		expect(console.error).toBe(before);
	});
});
