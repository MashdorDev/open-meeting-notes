import type { Transcript } from '@/types';

function compareTranscripts(a: Transcript, b: Transcript): number {
  return (a.chunk_start_time || 0) - (b.chunk_start_time || 0)
    || (a.sequence_id || 0) - (b.sequence_id || 0);
}

/**
 * Adds the segments whose sequence_id is not in `seenIds` (and records them
 * there), keeping `list` in chronological order. Segments normally arrive in
 * order and are appended; a late one is moved back to its place. Returns
 * `list` itself when there was nothing new.
 */
export function insertTranscripts(
  list: Transcript[],
  seenIds: Set<number>,
  incoming: Transcript[]
): Transcript[] {
  let next = list;
  for (const transcript of incoming) {
    if (transcript.sequence_id !== undefined) {
      if (seenIds.has(transcript.sequence_id)) continue;
      seenIds.add(transcript.sequence_id);
    }
    if (next === list) next = [...list];
    let index = next.length;
    while (index > 0 && compareTranscripts(next[index - 1], transcript) > 0) index--;
    next.splice(index, 0, transcript);
  }
  return next;
}
