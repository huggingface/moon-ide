import { describe, expect, it } from 'vitest';
import { composeErrorLines } from './composeError';

describe('composeErrorLines', () => {
	it('keeps the failure and drops the progress around it', () => {
		const stderr = [
			'docker compose failed (exit 1):  Container app-redis-1  Started',
			' Container app-gw-1  Started',
			'[+] Running 3/4',
			' Network app_default  Created',
			'Error response from daemon: driver failed programming external connectivity: port 6379 is already allocated',
		].join('\n');
		const { problems } = composeErrorLines(stderr);
		expect(problems).toEqual([
			'Error response from daemon: driver failed programming external connectivity: port 6379 is already allocated',
		]);
	});

	it('falls back to everything when nothing looks like an error', () => {
		const { problems } = composeErrorLines('docker compose failed (exit 1):  Container a-1  Started');
		expect(problems).toEqual(['docker compose failed (exit 1):  Container a-1  Started']);
	});

	it('keeps dependency failures', () => {
		const { problems } = composeErrorLines(
			' Container a-db-1  Waiting\ndependency failed to start: container a-db-1 is unhealthy',
		);
		expect(problems).toEqual(['dependency failed to start: container a-db-1 is unhealthy']);
	});
});
