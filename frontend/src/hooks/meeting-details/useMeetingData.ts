import { useState, useCallback, useRef, useEffect } from 'react';
import { MeetingSummary, Summary, Transcript } from '@/types';
import { BlockNoteSummaryViewRef } from '@/components/AISummary/BlockNoteSummaryView';
import { CurrentMeeting, useSidebar } from '@/components/Sidebar/SidebarProvider';
import { invoke as invokeTauri } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { toast } from 'sonner';
import { dismissUnsavedNotice, trackUnsavedSummary } from '@/lib/leave-meeting';
import { hasVisibleSummaryContent, parseSummaryContent } from '@/lib/summary-content';

interface UseMeetingDataProps {
  meeting: any;
  summaryData: MeetingSummary | null;
  /** The summary as stored, before parsing. */
  storedSummary: unknown;
  onMeetingUpdated?: () => Promise<void>;
}

export function useMeetingData({ meeting, summaryData, storedSummary, onMeetingUpdated }: UseMeetingDataProps) {
  // State
  // Use prop directly since summary generation fetches transcripts independently
  const transcripts = meeting.transcripts;
  const [meetingTitle, setMeetingTitle] = useState(meeting.title || '+ New Call');
  const [aiSummary, setAiSummary] = useState<MeetingSummary | null>(summaryData);
  const [isSaving, setIsSaving] = useState(false);
  const [isSummaryDirty, setIsSummaryDirty] = useState(false);

  // Ref for BlockNoteSummaryView
  const blockNoteSummaryRef = useRef<BlockNoteSummaryViewRef>(null);

  const storedSummaryRef = useRef(storedSummary);

  const showSummary = useCallback((summary: MeetingSummary | null, stored: unknown) => {
    storedSummaryRef.current = stored;
    setAiSummary(summary);
  }, []);

  // Saving an edit leaves aiSummary alone, since replacing it would reset the
  // open editor. Once the editor closes, the saved text has to take its place.
  const showStoredSummary = useCallback(() => {
    setAiSummary(parseSummaryContent(storedSummaryRef.current));
  }, []);

  // Leaving this meeting saves the edit first.
  useEffect(() => trackUnsavedSummary({
    isUnsaved: () => blockNoteSummaryRef.current?.isDirty ?? false,
    save: async () => { await blockNoteSummaryRef.current?.saveSummary(true); },
  }), []);

  // Sidebar context
  const { setCurrentMeeting, setMeetings, meetings: sidebarMeetings } = useSidebar();

  // Sync aiSummary state when summaryData prop changes (fixes display of fetched summaries)
  useEffect(() => {
    console.log('[useMeetingData] Syncing summary data from prop:', summaryData ? 'present' : 'null');
    setAiSummary(summaryData);
  }, [summaryData]); // Only trigger when parent prop changes, not when aiSummary changes

  // Names of the people on the other side, found in the transcript after saving
  const [otherSpeakerNames, setOtherSpeakerNames] = useState<string[]>([]);
  useEffect(() => {
    let cancelled = false;
    setOtherSpeakerNames([]);
    invokeTauri<string[]>('api_get_meeting_speakers', { meetingId: meeting.id })
      .then(names => { if (!cancelled) setOtherSpeakerNames(names); })
      .catch(error => console.error('Failed to load speaker names:', error));
    const unlisten = listen<{ meeting_id: string; names: string[] }>('meeting-speakers-identified', (event) => {
      if (event.payload.meeting_id === meeting.id) {
        setOtherSpeakerNames(event.payload.names);
      }
    });
    return () => {
      cancelled = true;
      unlisten.then(fn => fn());
    };
  }, [meeting.id]);

  useEffect(() => {
    const unlisten = listen<{ meeting_id: string; title: string }>('meeting-title-generated', (event) => {
      if (event.payload.meeting_id === meeting.id) {
        setMeetingTitle(event.payload.title);
      }
    });
    return () => {
      unlisten.then(fn => fn());
    };
  }, [meeting.id]);

  const handleSummaryChange = useCallback((newSummary: Summary) => {
    setAiSummary(newSummary);
  }, []);



  const handleSaveSummary = useCallback(async (summary: MeetingSummary, onlyIfCurrent = false) => {
    if (!hasVisibleSummaryContent(summary)) {
      throw new Error('Summary contains no visible content to save.');
    }

    const formattedSummary = 'markdown' in summary || 'summary_json' in summary
      ? summary
      : { MeetingName: meetingTitle, ...summary };
    await invokeTauri('api_save_meeting_summary', {
      meetingId: meeting.id,
      summary: formattedSummary,
      base: onlyIfCurrent ? storedSummaryRef.current : null,
    });
    storedSummaryRef.current = formattedSummary;
  }, [meeting.id, meetingTitle]);

  const saveAllChanges = useCallback(async () => {
    setIsSaving(true);
    try {
      await blockNoteSummaryRef.current?.saveSummary();
      dismissUnsavedNotice();
      toast.success("Changes saved successfully");
    } catch (error) {
      console.error('Failed to save changes:', error);
      toast.error("Failed to save changes", { description: String(error) });
    } finally {
      setIsSaving(false);
    }
  }, []);

  // Update meeting title from external source (e.g., AI summary)
  const updateMeetingTitle = useCallback((newTitle: string) => {
    console.log('📝 Updating meeting title to:', newTitle);
    setMeetingTitle(newTitle);
    const updatedMeetings = sidebarMeetings.map((m: CurrentMeeting) =>
      m.id === meeting.id ? { id: m.id, title: newTitle } : m
    );
    setMeetings(updatedMeetings);
    setCurrentMeeting({ id: meeting.id, title: newTitle });
  }, [meeting.id, sidebarMeetings, setMeetings, setCurrentMeeting]);

  const saveOtherSpeakerNames = useCallback(async (names: string[]) => {
    try {
      const saved = await invokeTauri<string[]>('api_set_meeting_speakers', { meetingId: meeting.id, names });
      setOtherSpeakerNames(saved);
    } catch (error) {
      console.error('Failed to save speaker names:', error);
      toast.error('Could not save the name', { description: String(error) });
      throw error;
    }
  }, [meeting.id]);

  return {
    // State
    transcripts,
    otherSpeakerNames,
    saveOtherSpeakerNames,
    meetingTitle,
    aiSummary,
    isSaving,
    isSummaryDirty,
    blockNoteSummaryRef,

    // Setters
    setMeetingTitle,
    showSummary,
    showStoredSummary,
    setIsSummaryDirty,

    // Handlers
    handleSummaryChange,
    handleSaveSummary,
    saveAllChanges,
    updateMeetingTitle,
  };
}
