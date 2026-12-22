import { toast } from 'sonner';

interface UnsavedSummary {
  isUnsaved: () => boolean;
  save: () => Promise<void>;
}

const NOTICE_ID = 'unsaved-summary';
let openSummary: UnsavedSummary | null = null;

export const dismissUnsavedNotice = () => { toast.dismiss(NOTICE_ID); };

/** The open meeting's summary registers here; the result unregisters it. */
export function trackUnsavedSummary(summary: UnsavedSummary) {
  openSummary = summary;
  return () => {
    if (openSummary !== summary) return;
    openSummary = null;
    dismissUnsavedNotice();
  };
}

/**
 * Every way out of a meeting goes through here: a summary edit is saved, then
 * `go` navigates. If the save fails the meeting stays open and this is false.
 */
export async function leaveMeeting(go: () => void): Promise<boolean> {
  const summary = openSummary;
  if (summary?.isUnsaved()) {
    try {
      // Again for text typed during the save.
      while (openSummary === summary && summary.isUnsaved()) await summary.save();
    } catch (error) {
      toast.error('This meeting stays open: its summary edit could not be saved', {
        id: NOTICE_ID,
        description: error instanceof Error ? error.message : String(error),
        duration: Infinity,
        action: { label: 'Leave without saving', onClick: go },
      });
      return false;
    }
    dismissUnsavedNotice();
  }
  go();
  return true;
}
