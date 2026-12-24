"use client";

import { useCallback, useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { toast } from 'sonner';
import { Button } from '@/components/ui/button';
import { useConfig } from '@/contexts/ConfigContext';

interface MissingAudioProps {
  meetingFolder: string;
  onAdded: () => void;
}

/** Offers to add audio left on a lost drive; renders nothing when none is missing. */
export function MissingAudio({ meetingFolder, onAdded }: MissingAudioProps) {
  const { transcriptModelConfig } = useConfig();
  const [missingIn, setMissingIn] = useState<string | null>(null);
  const [adding, setAdding] = useState(false);

  const check = useCallback(() => invoke<string | null>('get_missing_audio_folder', { meetingFolder }), [meetingFolder]);

  useEffect(() => {
    let current = true;
    check()
      .then(folder => { if (current) setMissingIn(folder); })
      .catch(error => console.error('Failed to check for missing audio:', error));
    return () => { current = false; };
  }, [check]);

  if (!missingIn) return null;

  const add = async () => {
    setAdding(true);
    try {
      await invoke('add_missing_audio', { meetingFolder });
      toast.dismiss(`recording-audio-missing-${missingIn}`);
      onAdded();
      const left = await check();
      setMissingIn(left);
      if (left) {
        toast.warning('Only part of the missing audio could be added', {
          description: `The rest in ${left} could not be read.`,
        });
        return;
      }
      // The stop pass skips a recording with missing audio.
      toast.success('The missing audio was added', transcriptModelConfig.provider === 'parakeet' ? {
        description: 'The transcript still has the text written live. Choose Improve to transcribe the complete recording again.',
        duration: 15000,
      } : undefined);
    } catch (error) {
      console.error('Failed to add the missing audio:', error);
      toast.error('Could not add the missing audio', { description: String(error) });
    } finally {
      setAdding(false);
    }
  };

  return (
    <div className="mt-2 flex items-center justify-between gap-2 rounded-md bg-amber-50 px-3 py-2 text-sm text-amber-900">
      <span className="min-w-0 break-words">
        Part of the recording is silent. The missing audio is still in {missingIn}.
      </span>
      <Button size="sm" disabled={adding} onClick={() => void add()}>
        {adding ? 'Adding...' : 'Add missing audio'}
      </Button>
    </div>
  );
}
