import { afterAll, afterEach, beforeEach, expect, mock, test } from 'bun:test';

const sonner = { ...await import('sonner') };
afterAll(() => { mock.module('sonner', () => sonner); });
const error = mock((_title: string, _options: any) => {});
const dismiss = mock((_id: string) => {});
mock.module('sonner', () => ({ toast: { error, dismiss } }));
const { leaveMeeting, trackUnsavedSummary } = await import('../../src/lib/leave-meeting');

let unsaved = '';
let saved: string[] = [];
let save: () => Promise<void>;
let untrack = () => {};
const go = mock(() => {});

beforeEach(() => {
  [go, error, dismiss].forEach(fn => fn.mockClear());
  unsaved = '';
  saved = [];
  save = async () => { saved.push(unsaved); unsaved = ''; };
  untrack = trackUnsavedSummary({ isUnsaved: () => unsaved !== '', save: () => save() });
});
afterEach(() => untrack());

test('leaves at once when nothing is unsaved', () => {
  void leaveMeeting(go);
  expect(go).toHaveBeenCalledTimes(1);
  expect(saved).toEqual([]);
});

test('saves the edit, and text typed during the save, before leaving', async () => {
  unsaved = 'edit';
  save = async () => {
    expect(go).not.toHaveBeenCalled();
    saved.push(unsaved);
    unsaved = saved.length === 1 ? 'edit, more' : '';
  };
  expect(await leaveMeeting(go)).toBe(true);
  expect(saved).toEqual(['edit', 'edit, more']);
  expect(go).toHaveBeenCalledTimes(1);
});

test('stays and gives the reason when the save fails', async () => {
  unsaved = 'edit';
  save = async () => { throw 'database is locked'; };
  expect(await leaveMeeting(go)).toBe(false);
  expect(go).not.toHaveBeenCalled();
  expect(unsaved).toBe('edit');
  const [, options] = error.mock.calls[0];
  expect(options.description).toBe('database is locked');
  options.action.onClick();
  expect(go).toHaveBeenCalledTimes(1);
});
