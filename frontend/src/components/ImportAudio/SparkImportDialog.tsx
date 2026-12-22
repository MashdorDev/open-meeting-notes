import React, { useCallback, useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Loader2 } from 'lucide-react';
import { useRouter } from 'next/navigation';
import { leaveMeeting } from '@/lib/leave-meeting';
import { toast } from 'sonner';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '../ui/dialog';
import { Button } from '../ui/button';
import { useSidebar } from '../Sidebar/SidebarProvider';

interface SparkMeeting {
  id: number;
  title: string;
  date: string;
  duration_seconds: number;
  meeting_id: string | null;
}

interface SparkMeetingPage {
  meetings: SparkMeeting[];
  page: number;
  total_pages: number;
  total_count: number;
}

interface SparkImportResult {
  meeting_id: string;
  segments_count: number;
  already_imported: boolean;
  summary_saved: boolean;
}

interface SparkImportDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
}

function formatMinutes(seconds: number): string {
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return `${minutes}m`;
  return `${Math.floor(minutes / 60)}h ${minutes % 60}m`;
}

export function SparkImportDialog({ open, onOpenChange }: SparkImportDialogProps) {
  const router = useRouter();
  const { refetchMeetings } = useSidebar();
  const [page, setPage] = useState(1);
  const [data, setData] = useState<SparkMeetingPage | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [importingId, setImportingId] = useState<number | null>(null);

  const load = useCallback(async (pageToLoad: number) => {
    setLoading(true);
    setError(null);
    try {
      setData(await invoke<SparkMeetingPage>('list_spark_meetings', { page: pageToLoad }));
    } catch (e) {
      setError(String(e));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    if (open) load(page);
  }, [open, page, load]);

  const openMeeting = (meetingId: string) => {
    onOpenChange(false);
    void leaveMeeting(() => router.push(`/meeting-details?id=${meetingId}`));
  };

  const handleImport = async (meeting: SparkMeeting) => {
    setImportingId(meeting.id);
    try {
      const result = await invoke<SparkImportResult>('import_spark_meeting', { sparkId: meeting.id });
      if (!result.already_imported) {
        if (result.summary_saved) {
          toast.success(`Imported "${meeting.title}" with ${result.segments_count} lines.`);
        } else {
          toast.warning(`Imported "${meeting.title}" without its summary`, {
            description: 'To get the summary, delete the meeting and import it again.',
          });
        }
        await refetchMeetings();
      }
      openMeeting(result.meeting_id);
    } catch (e) {
      toast.error('Spark import failed', { description: String(e) });
    } finally {
      setImportingId(null);
    }
  };

  return (
    <Dialog open={open} onOpenChange={(next) => importingId === null && onOpenChange(next)}>
      <DialogContent className="sm:max-w-[560px]">
        <DialogHeader>
          <DialogTitle>Import from Spark</DialogTitle>
          <DialogDescription>
            Spark meetings come in as text with Spark&apos;s summary. Spark doesn&apos;t say who spoke, so lines have no speaker.
          </DialogDescription>
        </DialogHeader>

        <div className="min-h-[200px] max-h-[420px] overflow-y-auto">
          {error ? (
            <div className="bg-red-50 border border-red-200 rounded-lg p-3">
              <p className="text-sm text-red-800">{error}</p>
              <p className="text-xs text-red-700 mt-1">
                Spark Desktop has to be running, with its CLI and meeting notes access turned on in Settings &gt; AI Agents.
              </p>
            </div>
          ) : loading && !data ? (
            <div className="flex items-center justify-center h-[200px] text-sm text-gray-500">
              <Loader2 className="h-4 w-4 mr-2 animate-spin" />
              Reading meetings from Spark...
            </div>
          ) : data && data.meetings.length === 0 ? (
            <p className="text-sm text-gray-500 py-8 text-center">Spark has no meeting transcripts.</p>
          ) : (
            <ul className="divide-y divide-gray-100">
              {data?.meetings.map((meeting) => (
                <li key={meeting.id} className="flex items-center gap-3 py-2">
                  <div className="flex-1 min-w-0">
                    <p className="text-sm font-medium text-gray-900 truncate">{meeting.title}</p>
                    <p className="text-xs text-gray-500">
                      {new Date(meeting.date).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' })}
                      {' · '}
                      {formatMinutes(meeting.duration_seconds)}
                    </p>
                  </div>
                  {meeting.meeting_id ? (
                    <Button
                      variant="outline"
                      size="sm"
                      disabled={importingId !== null}
                      onClick={() => openMeeting(meeting.meeting_id!)}
                    >
                      Open
                    </Button>
                  ) : (
                    <Button
                      size="sm"
                      className="bg-blue-600 hover:bg-blue-700"
                      disabled={importingId !== null}
                      onClick={() => handleImport(meeting)}
                    >
                      {importingId === meeting.id ? <Loader2 className="h-4 w-4 animate-spin" /> : 'Import'}
                    </Button>
                  )}
                </li>
              ))}
            </ul>
          )}
        </div>

        <DialogFooter className="flex items-center sm:justify-between">
          <span className="text-xs text-gray-500">
            {data ? `Page ${data.page} of ${data.total_pages} (${data.total_count} meetings)` : ''}
          </span>
          <div className="flex gap-2">
            <Button
              variant="outline"
              size="sm"
              disabled={loading || page <= 1}
              onClick={() => setPage((p) => p - 1)}
            >
              Newer
            </Button>
            <Button
              variant="outline"
              size="sm"
              disabled={loading || !data || page >= data.total_pages}
              onClick={() => setPage((p) => p + 1)}
            >
              Older
            </Button>
          </div>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
