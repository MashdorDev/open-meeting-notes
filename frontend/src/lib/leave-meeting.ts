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
 * Everything that ends a summary edit (leaving the meeting, quitting, generating
 * a new summary) goes through here: the edit is saved, then `go` runs. If the
 * save fails the meeting stays as it is and this is false.
 */
export async function leaveMeeting(go: () => void, refused = {
  title: 'This meeting stays open: its summary edit could not be saved',
  action: 'Leave without saving',
}): Promise<boolean> {
  const summary = openSummary;
  if (summary?.isUnsaved()) {
    try {
      // Again for text typed during the save.
      while (openSummary === summary && summary.isUnsaved()) await summary.save();
    } catch (error) {
      toast.error(refused.title, {
        id: NOTICE_ID,
        description: error instanceof Error ? error.message : String(error),
        duration: Infinity,
        action: { label: refused.action, onClick: go },
      });
      return false;
    }
    dismissUnsavedNotice();
  }
  go();
  return true;
}
