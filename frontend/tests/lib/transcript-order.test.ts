import { expect, test } from 'bun:test';
import { insertTranscripts } from '../../src/lib/transcript-order';
import type { Transcript } from '../../src/types';

const line = (sequence_id: number, chunk_start_time = sequence_id): Transcript =>
  ({ id: `${sequence_id}`, text: `line ${sequence_id}`, timestamp: '', sequence_id, chunk_start_time });
const ids = (list: Transcript[]) => list.map(t => t.sequence_id);

test('appends new segments without changing the previous list', () => {
  const seen = new Set<number>();
  const first = insertTranscripts([], seen, [line(0), line(1)]);
  const second = insertTranscripts(first, seen, [line(2)]);
  expect(ids(first)).toEqual([0, 1]);
  expect(ids(second)).toEqual([0, 1, 2]);
});

test('a repeated segment is skipped and keeps the same list', () => {
  const seen = new Set<number>();
  const list = insertTranscripts([], seen, [line(0), line(0), line(1)]);
  expect(ids(list)).toEqual([0, 1]);
  expect(insertTranscripts(list, seen, [line(1), line(0)])).toBe(list);
});

test('late segments go to their place by start time, then sequence', () => {
  const seen = new Set<number>();
  const list = insertTranscripts([], seen, [line(1, 10), line(5, 50)]);
  expect(ids(insertTranscripts(list, seen, [line(6, 30), line(4, 50), line(7, 5)]))).toEqual([7, 1, 6, 4, 5]);
});

test('merging a history snapshot keeps a segment that arrived meanwhile', () => {
  const seen = new Set<number>();
  const live = insertTranscripts([], seen, [line(3)]);
  expect(ids(insertTranscripts(live, seen, [line(0), line(1), line(2)]))).toEqual([0, 1, 2, 3]);
});
