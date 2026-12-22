import React from 'react';
import { afterAll, afterEach, beforeEach, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
const originals = await Promise.all(['@tauri-apps/api/core', '@tauri-apps/api/event', '../../src/contexts/RecordingStateContext', '../../src/services/indexedDBService'].map(async path =>
  [path, { ...await import(path) }] as const));
const originalStorage = globalThis.sessionStorage;
afterAll(() => {
  for (const [path, exports] of originals) mock.module(path, () => exports);
  globalThis.sessionStorage = originalStorage;
});

const handlers = new Map<string, Set<(event: any) => void>>();
let registered: string[] = [];
let pendingListens: (() => void)[] | null = null;
let isRecording = false;
let history: () => Promise<any[]> = async () => [];
const saveTranscript = mock(async (_meetingId: string, _update: any) => {});

mock.module('@tauri-apps/api/core', () => ({
  invoke: async (command: string) => command === 'get_transcript_history' ? history() : null,
}));
mock.module('@tauri-apps/api/event', () => ({
  listen: async (name: string, handler: (event: any) => void) => {
    registered.push(name);
    if (pendingListens) await new Promise<void>(resolve => pendingListens!.push(resolve));
    if (!handlers.has(name)) handlers.set(name, new Set());
    handlers.get(name)!.add(handler);
    return () => { handlers.get(name)!.delete(handler); };
  },
}));
mock.module('../../src/contexts/RecordingStateContext', () => ({ useRecordingState: () => ({ isRecording }) }));
mock.module('../../src/services/indexedDBService', () => ({ indexedDBService: {
  init: async () => {}, saveMeetingMetadata: async () => {}, getMeetingMetadata: async () => null,
  markMeetingSaved: async () => {}, saveTranscript,
} }));
const { TranscriptProvider, useTranscripts } = await import('../../src/contexts/TranscriptContext');

let context: ReturnType<typeof useTranscripts>;
const Probe = () => { context = useTranscripts(); return null; };
const tree = () => <TranscriptProvider><Probe /></TranscriptProvider>;
const emit = (name: string, payload: any = {}) => [...(handlers.get(name) ?? [])].forEach(handler => handler({ payload }));
const segment = (sequence_id: number) =>
  ({ text: `line ${sequence_id}`, timestamp: '', source: 'mic', sequence_id, chunk_start_time: sequence_id });
const settle = () => act(async () => { await new Promise(resolve => setTimeout(resolve, 30)); });
const shown = () => context.transcripts.map(t => t.sequence_id);

let renderer: ReactTestRenderer | undefined;
beforeEach(() => {
  handlers.clear();
  registered = [];
  pendingListens = null;
  isRecording = false;
  history = async () => [];
  saveTranscript.mockClear();
  const store = new Map<string, string>();
  globalThis.sessionStorage = {
    getItem: (key: string) => store.get(key) ?? null,
    setItem: (key: string, value: string) => { store.set(key, value); },
    removeItem: (key: string) => { store.delete(key); },
  } as any;
});
afterEach(async () => { if (renderer) await act(async () => renderer!.unmount()); renderer = undefined; });

test('a new meeting id keeps one listener and every segment', async () => {
  await act(async () => { renderer = create(tree()); });
  await settle();
  await act(async () => { emit('recording-started'); emit('transcript-update', segment(0)); });
  await settle();
  const meetingId = context.currentMeetingId!;
  await act(async () => { emit('transcript-update', segment(2)); emit('transcript-update', segment(2)); });
  await settle();
  await act(async () => { emit('transcript-update', segment(1)); });
  await settle();
  expect(shown()).toEqual([0, 1, 2]);
  expect(saveTranscript.mock.calls.map(([id, update]) => [id, update.sequence_id]))
    .toEqual([[meetingId, 0], [meetingId, 2], [meetingId, 1]]);

  await act(async () => { await context.markMeetingAsSaved(); });
  expect(context.currentMeetingId).toBeNull();
  expect(registered.filter(name => name === 'transcript-update')).toHaveLength(1);
  expect(registered.filter(name => name === 'recording-started')).toHaveLength(1);

  await act(async () => { context.clearTranscripts(); });
  await act(async () => { emit('transcript-update', segment(0)); });
  await settle();
  expect(shown()).toEqual([0]);
});

test('unmounting while listen is pending leaves no listener', async () => {
  pendingListens = [];
  await act(async () => { renderer = create(tree()); });
  await act(async () => { renderer!.unmount(); });
  renderer = undefined;
  const release = pendingListens;
  pendingListens = null;
  await act(async () => { release.forEach(resolve => resolve()); });
  await settle();
  expect([...handlers.values()].reduce((total, set) => total + set.size, 0)).toBe(0);
});

test('reload sync keeps a segment that lands while history is loading', async () => {
  let resolveHistory!: (segments: any[]) => void;
  history = () => new Promise(resolve => { resolveHistory = resolve; });
  isRecording = true;
  await act(async () => { renderer = create(tree()); });
  await settle();
  await act(async () => { emit('transcript-update', segment(2)); });
  await settle();
  await act(async () => {
    resolveHistory([0, 1].map(n => ({ id: `seg_${n}`, text: `line ${n}`, sequence_id: n, audio_start_time: n })));
  });
  await act(async () => { emit('transcript-update', segment(1)); });
  await settle();
  expect(shown()).toEqual([0, 1, 2]);
});

test('reload sync fetches history when a segment lands before isRecording is true', async () => {
  history = async () => [0, 1].map(n => ({ id: `seg_${n}`, text: `line ${n}`, sequence_id: n, audio_start_time: n }));
  await act(async () => { renderer = create(tree()); });
  await settle();
  await act(async () => { emit('transcript-update', segment(2)); });
  await settle();
  expect(shown()).toEqual([2]);
  isRecording = true;
  await act(async () => { renderer!.update(tree()); });
  await settle();
  expect(shown()).toEqual([0, 1, 2]);
});
