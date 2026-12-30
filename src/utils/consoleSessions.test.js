import { expect, it } from 'vitest';
import { mergeLogs } from './consoleSessions';

const line = (seq, message, crashed = null, launch_id = 'first') => ({
  seq, message, launch_id, crashed, timestamp: '2026-12-30T12:00:00Z',
});

it('restores a crash that happened entirely before the console opened', () => {
  const { first } = mergeLogs({}, [
    line(1, 'Starting'),
    line(2, 'error: unexpected argument'),
    line(3, 'exit code: 2', true),
  ]);
  expect(first).toMatchObject({ running: false, crashed: true });
  expect(first.logs[1].message).toContain('unexpected argument');
});

it('deduplicates snapshot overlap but preserves identical output and independent launches', () => {
  const snapshot = mergeLogs({}, [line(1, 'Starting'), line(2, 'waiting')]);
  const result = mergeLogs(snapshot, [
    line(2, 'waiting'), line(3, 'waiting'), line(4, 'Starting', null, 'second'),
    line(5, 'finished', false),
  ]);
  expect(result.first.logs.map(l => l.seq)).toEqual([1, 2, 3, 5]);
  expect(result.first).toMatchObject({ running: false, crashed: false });
  expect(result.second.running).toBe(true);
  expect(snapshot.first.logs).toHaveLength(2);
});
