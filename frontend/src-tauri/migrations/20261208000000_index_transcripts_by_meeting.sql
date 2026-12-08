-- Every meeting page, the stop pass and the home list filter transcripts by
-- meeting and order by start time; without an index each of those scanned
-- the whole table (the home list once per meeting). Measured on a 14-meeting,
-- 4,667-line library: home list 36 ms -> 2.7 ms, one meeting 5.9 -> 2.1 ms.
CREATE INDEX IF NOT EXISTS idx_transcripts_meeting_start ON transcripts(meeting_id, audio_start_time);
