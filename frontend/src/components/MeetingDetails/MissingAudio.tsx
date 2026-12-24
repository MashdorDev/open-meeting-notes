"use client";

import { useCallback, useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { toast } from 'sonner';
import { Button } from '@/components/ui/button';
import { ConfirmationModal } from '@/components/ConfirmationModel/confirmation-modal';
import { useConfig } from '@/contexts/ConfigContext';

interface MissingAudioProps {
  meetingFolder: string;
  onAdded: () => void;
}

interface Missing {
  folder: string;
  seconds: number;
  state: 'available' | 'unreachable' | 'unreadable';
}

const WHERE = {
  available: (folder: string) => `The missing audio is still in ${folder}.`,
  unreachable: (folder: string) => `The missing audio is in ${folder}, which is not connected.`,
  unreadable: (folder: string) => `The files for it in ${folder} are damaged or deleted.`,
};

/** Offers to add audio left on a lost drive; renders nothing when none is missing. */
export function MissingAudio({ meetingFolder, onAdded }: MissingAudioProps) {
  const { transcriptModelConfig } = useConfig();
  const [missing, setMissing] = useState<Missing | null>(null);
  const [adding, setAdding] = useState(false);
  const [confirmDismiss, setConfirmDismiss] = useState(false);

  const check = useCallback(() => invoke<Missing | null>('get_missing_audio', { meetingFolder }), [meetingFolder]);

  useEffect(() => {
    let current = true;
    check()
      .then(found => { if (current) setMissing(found); })
      .catch(error => console.error('Failed to check for missing audio:', error));
    return () => { current = false; };
  }, [check]);

  if (!missing) return null;
  const { folder, seconds, state } = missing;

  const add = async () => {
    setAdding(true);
    try {
      const complete = await invoke<boolean>('add_missing_audio', { meetingFolder });
      toast.dismiss(`recording-audio-missing-${folder}`);
      onAdded();
      if (!complete) {
        toast.warning('Only part of the missing audio could be added');
        return;
      }
      // The stop pass skips a recording with missing audio.
      toast.success('The missing audio was added', transcriptModelConfig.provider === 'parakeet' ? {
        description: 'The transcript was made without it. Choose Improve to transcribe the complete recording again. If you see Restore live text instead, choose that first.',
        duration: 15000,
      } : undefined);
    } catch (error) {
      console.error('Failed to add the missing audio:', error);
      toast.error('Could not add the missing audio', { description: String(error) });
    } finally {
      // Also after a failure: it can have found out that the files are damaged.
      await check().then(setMissing).catch(error => console.error('Failed to check for missing audio:', error));
      setAdding(false);
    }
  };

  const askDismiss = async () => {
    // The drive can have been connected or pulled out since the page opened.
    const now = await check().catch(() => missing);
    setMissing(now);
    if (now?.state === 'unreadable') await dismiss(false);
    else if (now) setConfirmDismiss(true);
  };

  const dismiss = async (untilConnected: boolean) => {
    setConfirmDismiss(false);
    try {
      await invoke('dismiss_missing_audio', { meetingFolder, untilConnected });
      toast.dismiss(`recording-audio-missing-${folder}`);
      setMissing(await check());
      toast.info('Improve and Enhance work for this meeting again', { description: 'Lines in the silent part keep the text they have now.' });
    } catch (error) {
      console.error('Failed to dismiss the missing audio notice:', error);
      toast.error('Could not dismiss the notice', { description: String(error) });
    }
  };

  return (
    <div className="mt-2 flex items-center justify-between gap-2 rounded-md bg-amber-50 px-3 py-2 text-sm text-amber-900">
      <span className="min-w-0 break-words">
        {seconds < 90 ? `${seconds} s` : `${Math.round(seconds / 60)} min`} of the recording is silent. {WHERE[state](folder)}
      </span>
      <div className="flex shrink-0 gap-2">
        <Button size="sm" variant="outline" disabled={adding} onClick={() => void askDismiss()}>
          Dismiss
        </Button>
        <Button size="sm" disabled={adding} onClick={() => void add()}>
          {adding ? 'Adding...' : state === 'unreadable' ? 'Try again' : 'Add missing audio'}
        </Button>
      </div>
      <ConfirmationModal
        isOpen={confirmDismiss}
        title="Dismiss without the audio"
        confirmLabel="Dismiss"
        text={state === 'unreachable'
          ? `If ${folder} is on a drive you can still connect, connect it and add the audio instead. Nothing is deleted, and this notice comes back when the folder is there again.`
          : `The folder ${folder} is there, so the audio can probably still be added. Nothing is deleted, but this notice will not come back.`}
        onConfirm={() => void dismiss(state === 'unreachable')}
        onCancel={() => setConfirmDismiss(false)}
      />
    </div>
  );
}
