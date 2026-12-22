//! Names the call-side voices from the call app's live captions
//! (captions.json, saved by `meeting_captions`). Each caption piece is
//! matched to the transcript line it shares words with around its time, and
//! a voice gets the caption speaker behind most of its matched words. The
//! name is offered like the other guesses: Dor confirms or dismisses it.
//!
//! A call-side line without a voice (too short to tell) joins the voice of
//! the caption speaker who clearly said it, or gets a label of its own,
//! "Priya Shah (captions)", when that speaker has no voice here. Such a label
//! has no voiceprint, so naming it never adds to a person's voice profile.

use crate::audio::transcription::word_fixes::bare;
use crate::meeting_captions::{read_captions, CaptionPiece};
use log::{info, warn};
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Emitter, Runtime};

/// Meet's name for the user.
const SELF_NAME: &str = "You";
/// Captions appear after the words are spoken and grow while they are
/// shown, so a piece is looked for from a little before its line starts to
/// well after it ends.
const BEFORE_LINE_SECONDS: f64 = 2.0;
const AFTER_LINE_SECONDS: f64 = 5.0;
/// A voice needs this many matched caption words before it is named, and
/// this share of them from one speaker: two people under one voice get no
/// name.
const MIN_WORDS: usize = 8;
const MIN_SHARE: f64 = 0.7;
/// A line without a voice needs this many words said in the same order by
/// one caption speaker, this share of its own words, and no other speaker
/// with more than half as many. On the labelled lines of two calls whose
/// voices Dor named, this picked the right person for 452 of 454 lines (85 of
/// 86 with 3 to 7 words); lines of 1 or 2 words were right for only 18 of 21.
const MIN_LINE_WORDS: usize = 3;
const MIN_LINE_COVER: f64 = 0.6;
/// Ends the label of a speaker known only from the captions.
const CAPTION_LABEL_END: &str = " (captions)";
/// The caption-only speakers Dor said are wrong, as a JSON list of names.
const CAPTION_DISMISSED_FILE: &str = "captions-dismissed.json";

/// A transcript line. `label` is the call-side voice; mic lines have none
/// and are never named, but take part in matching so the user's own
/// captions land on them and not on a nearby call-side line.
pub struct CaptionLine {
    pub label: Option<String>,
    pub start: f64,
    pub end: f64,
    pub text: String,
}

/// The caption name of each voice that has one, as (label, name).
pub fn names_from_captions(lines: &[CaptionLine], pieces: &[CaptionPiece]) -> Vec<(String, String)> {
    let line_words: Vec<HashSet<String>> =
        lines.iter().map(|l| l.text.split_whitespace().map(bare).filter(|w| !w.is_empty()).collect()).collect();
    // words[label][speaker] = matched words
    let mut words: HashMap<&str, HashMap<&str, usize>> = HashMap::new();
    for piece in pieces {
        let piece_words: Vec<String> = piece.text.split_whitespace().map(bare).filter(|w| !w.is_empty()).collect();
        let best = lines
            .iter()
            .zip(&line_words)
            .filter(|(l, _)| l.start - BEFORE_LINE_SECONDS <= piece.time && piece.time <= l.end + AFTER_LINE_SECONDS)
            .map(|(l, lw)| (l, piece_words.iter().filter(|w| lw.contains(*w)).count()))
            .filter(|(_, shared)| *shared > 0)
            // Most shared words, then the line nearest the piece's time.
            .max_by(|a, b| a.1.cmp(&b.1).then(distance(b.0, piece.time).total_cmp(&distance(a.0, piece.time))));
        if let Some((Some(label), shared)) = best.map(|(l, n)| (l.label.as_deref(), n)) {
            *words.entry(label).or_default().entry(&piece.speaker).or_default() += shared;
        }
    }
    let mut named: Vec<(String, String)> = words
        .into_iter()
        .filter_map(|(label, by_speaker)| {
            let total: usize = by_speaker.values().sum();
            let (speaker, top) = by_speaker.into_iter().max_by_key(|(_, n)| *n)?;
            (speaker != SELF_NAME && top >= MIN_WORDS && top as f64 >= MIN_SHARE * total as f64)
                .then(|| (label.to_string(), speaker.to_string()))
        })
        .collect();
    named.sort();
    named
}

/// The speaker a caption-only label stands for; None for a real voice.
pub(crate) fn caption_only_speaker(label: &str) -> Option<&str> {
    label.strip_suffix(CAPTION_LABEL_END)
}

/// The words compared, with a word said several times in a row kept once:
/// "yeah, yeah, yeah" is no better evidence than "yeah".
fn spoken_words(text: &str) -> Vec<String> {
    let mut words: Vec<String> = text.split_whitespace().map(bare).filter(|w| !w.is_empty()).collect();
    words.dedup();
    words
}

/// The caption speaker who clearly said this line, if any.
fn speaker_of_line<'a>(line: &CaptionLine, pieces: &'a [CaptionPiece]) -> Option<&'a str> {
    let words = spoken_words(&line.text);
    let mut said: HashMap<&str, String> = HashMap::new();
    for p in pieces {
        if line.start - BEFORE_LINE_SECONDS <= p.time && p.time <= line.end + AFTER_LINE_SECONDS {
            let text = said.entry(&p.speaker).or_default();
            text.push(' ');
            text.push_str(&p.text);
        }
    }
    let mut shared: Vec<(usize, &str)> =
        said.into_iter().map(|(speaker, text)| (words_in_order(&words, &spoken_words(&text)), speaker)).collect();
    shared.sort_by(|a, b| b.cmp(a));
    let &(best, speaker) = shared.first()?;
    let runner_up = shared.get(1).map_or(0, |s| s.0);
    (speaker != SELF_NAME
        && best >= MIN_LINE_WORDS
        && best as f64 >= MIN_LINE_COVER * words.len() as f64
        && runner_up * 2 <= best)
        .then_some(speaker)
}

/// How many words both lists have in the same order (longest common
/// subsequence).
fn words_in_order(a: &[String], b: &[String]) -> usize {
    let mut row = vec![0; b.len() + 1];
    for x in a {
        let mut diagonal = 0;
        for (j, y) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = if x == y { diagonal + 1 } else { above.max(row[j]) };
            diagonal = above;
        }
    }
    row[b.len()]
}

fn distance(line: &CaptionLine, t: f64) -> f64 {
    (line.start - t).max(t - line.end).max(0.0)
}

/// Reads the meeting's captions and puts each voice's caption name into its
/// voiceprints, clearing names an earlier run left on voices that no longer
/// have one, then labels the lines without a voice. Does nothing for a
/// meeting without captions.
pub async fn name_voices_from_captions<R: Runtime>(app: AppHandle<R>, pool: SqlitePool, meeting_id: String) {
    let Some(folder) = meeting_folder(&pool, &meeting_id).await else { return };
    let Some(pieces) = read_captions(&folder) else { return };
    let rows: Vec<(String, Option<String>, f64, f64, String)> = match sqlx::query_as(
        "SELECT speaker, speaker_label, audio_start_time, audio_end_time, transcript FROM transcripts
         WHERE meeting_id = ? AND speaker IN ('mic', 'system')
           AND audio_start_time IS NOT NULL AND audio_end_time IS NOT NULL",
    )
    .bind(&meeting_id)
    .fetch_all(&pool)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            warn!("Caption names for {meeting_id}: failed to read transcript: {e}");
            return;
        }
    };
    let lines: Vec<CaptionLine> = rows
        .into_iter()
        .map(|(source, label, start, end, text)| CaptionLine {
            label: label.filter(|l| source == "system" && caption_only_speaker(l).is_none()),
            start,
            end,
            text,
        })
        .collect();
    let named = names_from_captions(&lines, &pieces);
    info!("Caption names for {meeting_id}: {} caption pieces, {} voices named", pieces.len(), named.len());
    let stored = store_caption_names(&folder, &named);
    let labelled = label_lines_from_captions(&pool, &meeting_id, &folder, &pieces, &named).await.unwrap_or_else(|e| {
        warn!("Caption names for {meeting_id}: lines not labelled: {e}");
        0
    });
    info!("Caption names for {meeting_id}: {labelled} lines without a voice labelled");
    match stored {
        Ok(changed) if changed || labelled > 0 => {
            let names = crate::summary::speaker_names::get_other_speaker_names(&pool, &meeting_id)
                .await
                .unwrap_or_default();
            let _ = app.emit(
                "meeting-speakers-identified",
                crate::summary::speaker_names::MeetingSpeakersIdentified { meeting_id, names },
            );
        }
        Ok(_) => {}
        Err(e) => warn!("Caption names for {meeting_id}: not saved: {e}"),
    }
}

fn store_caption_names(folder: &Path, named: &[(String, String)]) -> std::io::Result<bool> {
    use super::voiceprints::{read_voiceprints, write_voiceprints};
    let mut voices = read_voiceprints(folder)?;
    let mut changed = false;
    for v in voices.iter_mut() {
        let name = named.iter().find(|(label, _)| *label == v.label).map(|(_, n)| n.clone());
        if v.caption_name != name {
            v.caption_name = name;
            changed = true;
        }
    }
    if changed {
        write_voiceprints(folder, &voices)?;
    }
    Ok(changed)
}

/// Labels each call-side line that has no voice and no name with the voice
/// of the caption speaker who said it, or with a caption-only label. A
/// caption-only label from an earlier run is worked out again. Returns how
/// many lines have a caption speaker.
async fn label_lines_from_captions(
    pool: &SqlitePool,
    meeting_id: &str,
    folder: &Path,
    pieces: &[CaptionPiece],
    named: &[(String, String)],
) -> Result<usize, sqlx::Error> {
    let lines: Vec<(String, Option<String>, f64, f64, String)> = sqlx::query_as(
        "SELECT id, speaker_label, audio_start_time, audio_end_time, transcript FROM transcripts
         WHERE meeting_id = ? AND speaker = 'system' AND speaker_name IS NULL
           AND audio_start_time IS NOT NULL AND audio_end_time IS NOT NULL",
    )
    .bind(meeting_id)
    .fetch_all(pool)
    .await?;
    // The names Dor gave whole voices.
    let given: HashMap<String, String> = sqlx::query_as(
        "SELECT speaker_label, MIN(speaker_name) FROM transcripts
         WHERE meeting_id = ? AND speaker_label IS NOT NULL AND speaker_name IS NOT NULL
           AND COALESCE(speaker_name_pinned, 0) = 0
         GROUP BY speaker_label",
    )
    .bind(meeting_id)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let guesses = crate::api::api::folder_speaker_guesses(folder, crate::api::api::GuessUse::Shown);
    let dismissed = read_dismissed(folder);

    let mut labelled = 0;
    let mut tx = pool.begin().await?;
    for (id, old, start, end, text) in lines {
        if old.as_deref().is_some_and(|l| caption_only_speaker(l).is_none()) {
            continue;
        }
        let line = CaptionLine { label: None, start, end, text };
        let label = speaker_of_line(&line, pieces).and_then(|speaker| {
            voice_of_speaker(speaker, named, &given, &guesses).or_else(|| {
                (!dismissed.iter().any(|d| d == speaker)).then(|| format!("{speaker}{CAPTION_LABEL_END}"))
            })
        });
        labelled += label.is_some() as usize;
        if label == old {
            continue;
        }
        // With the name Dor gave the voice, like its other lines.
        sqlx::query(
            "UPDATE transcripts SET speaker_label = ?1, speaker_name =
                 (SELECT MIN(t.speaker_name) FROM transcripts t
                  WHERE t.meeting_id = ?2 AND t.speaker_label = ?1 AND COALESCE(t.speaker_name_pinned, 0) = 0)
             WHERE id = ?3 AND speaker_name IS NULL",
        )
        .bind(&label)
        .bind(meeting_id)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(labelled)
}

/// The voice in this meeting that is the caption speaker: one Dor gave that
/// name, else one the captions name so. A caption name he dismissed is not
/// among the guesses. One he named otherwise counts only when one name
/// is part of the other ("Gus" and "Gus Kirkpatrick"). Guesses from the voice alone are not
/// used: a wrong one would take the line along.
fn voice_of_speaker(
    speaker: &str,
    named: &[(String, String)],
    given: &HashMap<String, String>,
    guesses: &HashMap<String, String>,
) -> Option<String> {
    let words = |name: &str| -> HashSet<String> { name.split_whitespace().map(bare).collect() };
    let same_person = |name: &String| words(name).is_subset(&words(speaker)) || words(speaker).is_subset(&words(name));
    let by_hand = given.iter().filter(|(_, n)| words(n) == words(speaker)).map(|(l, _)| l).min();
    let by_captions = named
        .iter()
        .filter(|(l, n)| n == speaker && guesses.get(l) == Some(n))
        .filter(|(l, _)| given.get(l).is_none_or(same_person))
        .map(|(l, _)| l)
        .min();
    by_hand.or(by_captions).cloned()
}

fn read_dismissed(folder: &Path) -> Vec<String> {
    std::fs::read(folder.join(CAPTION_DISMISSED_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Dor said a caption-only speaker is wrong: its unnamed lines lose the
/// label, and a later run does not give it back.
pub(crate) async fn dismiss_caption_speaker(
    pool: &SqlitePool,
    meeting_id: &str,
    folder: &Path,
    label: &str,
    speaker: &str,
) -> Result<(), String> {
    let mut dismissed = read_dismissed(folder);
    if !dismissed.iter().any(|d| d == speaker) {
        dismissed.push(speaker.to_string());
        let json = serde_json::to_vec(&dismissed).map_err(|e| e.to_string())?;
        std::fs::write(folder.join(CAPTION_DISMISSED_FILE), json).map_err(|e| format!("Not saved: {e}"))?;
    }
    sqlx::query("UPDATE transcripts SET speaker_label = NULL WHERE meeting_id = ? AND speaker_label = ? AND speaker_name IS NULL")
        .bind(meeting_id)
        .bind(label)
        .execute(pool)
        .await
        .map_err(|e| format!("Database error: {e}"))?;
    Ok(())
}

/// The (meeting id, label) of each caption-only speaker in these meetings
/// who still has a line without a name.
pub(crate) async fn caption_only_labels(
    pool: &SqlitePool,
    meeting_ids: &[&str],
) -> Result<Vec<(String, String)>, sqlx::Error> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT meeting_id, speaker_label FROM transcripts
         WHERE meeting_id IN (SELECT value FROM json_each(?)) AND speaker_label IS NOT NULL AND speaker_name IS NULL",
    )
    .bind(serde_json::json!(meeting_ids).to_string())
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().filter(|(_, l)| caption_only_speaker(l).is_some()).collect())
}

async fn meeting_folder(pool: &SqlitePool, meeting_id: &str) -> Option<PathBuf> {
    sqlx::query_scalar::<_, Option<String>>("SELECT folder_path FROM meetings WHERE id = ?")
        .bind(meeting_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .flatten()
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(label: &str, start: f64, end: f64, text: &str) -> CaptionLine {
        CaptionLine { label: Some(label.into()), start, end, text: text.into() }
    }

    fn mic(start: f64, end: f64, text: &str) -> CaptionLine {
        CaptionLine { label: None, start, end, text: text.into() }
    }

    fn piece(speaker: &str, time: f64, text: &str) -> CaptionPiece {
        CaptionPiece { speaker: speaker.into(), time, text: text.into(), app: "meet".into() }
    }

    #[test]
    fn each_voice_gets_the_speaker_behind_its_words() {
        // From the 2026-12-01 call with Gus: captions trail the line by a second.
        let lines = [
            line("Speaker 1", 3.0, 9.0, "It's good. I was just watching the Sunrise and the Reaping movie yesterday."),
            line("Speaker 2", 20.0, 26.0, "Yeah, me neither. I was going to antagonize Brian, but this isn't a good angle."),
        ];
        let pieces = [
            piece("Gus Kirkpatrick", 4.5, "It's good. I was just watching"),
            piece("Gus Kirkpatrick", 8.0, "the Sunrise and the Reaping movie yesterday."),
            piece("Ben Ortiz", 21.0, "Yeah, me neither. I was going to"),
            piece("Ben Ortiz", 25.5, "antagonize Brian, but this isn't a good angle."),
        ];
        assert_eq!(
            names_from_captions(&lines, &pieces),
            vec![("Speaker 1".into(), "Gus Kirkpatrick".into()), ("Speaker 2".into(), "Ben Ortiz".into())]
        );
    }

    #[test]
    fn a_voice_holding_two_people_or_the_user_is_not_named() {
        let lines = [
            line("Speaker 1", 0.0, 6.0, "we should ship the website before the holiday rush starts"),
            line("Speaker 1", 10.0, 16.0, "no I think the blog post has to come first honestly"),
            line("Speaker 2", 20.0, 26.0, "sorry say that again I missed the last part"),
        ];
        let pieces = [
            piece("Gus Kirkpatrick", 2.0, "we should ship the website before the holiday rush starts"),
            piece("Ben Ortiz", 12.0, "no I think the blog post has to come first honestly"),
            piece("You", 22.0, "sorry say that again I missed the last part"),
        ];
        assert!(names_from_captions(&lines, &pieces).is_empty());
    }

    #[test]
    fn the_users_captions_land_on_their_own_lines() {
        // Dor answers right after Gus; his "You" pieces share words with
        // Gus's line but belong to the mic line.
        let lines = [
            line("Speaker 1", 0.0, 5.0, "did you get the PlayStation over to the house yet"),
            mic(5.2, 8.0, "no the PlayStation is still at the house"),
        ];
        let pieces = [
            piece("Gus Kirkpatrick", 2.0, "did you get the PlayStation over to the house yet"),
            piece("You", 6.5, "no the PlayStation is still at the house"),
        ];
        assert_eq!(names_from_captions(&lines, &pieces), vec![("Speaker 1".into(), "Gus Kirkpatrick".into())]);
    }

    #[test]
    fn too_few_words_name_nobody() {
        let lines = [line("Speaker 1", 0.0, 2.0, "Yeah, sure.")];
        assert!(names_from_captions(&lines, &[piece("Gus Kirkpatrick", 1.0, "Yeah, sure.")]).is_empty());
    }

    #[test]
    fn a_piece_far_from_a_line_is_not_matched() {
        let lines = [line("Speaker 1", 0.0, 5.0, "we should ship the website before the holiday rush starts")];
        let pieces = [piece("Gus Kirkpatrick", 30.0, "we should ship the website before the holiday rush starts")];
        assert!(names_from_captions(&lines, &pieces).is_empty());
    }

    #[test]
    fn a_line_goes_to_the_caption_speaker_only_when_it_is_clear() {
        let said = |text: &str, pieces: &[CaptionPiece]| {
            speaker_of_line(&mic(10.0, 11.5, text), pieces).map(str::to_string)
        };
        let gus = piece("Gus Kirkpatrick", 11.0, "Yeah, that works for me.");
        assert_eq!(said("That works for me.", &[gus.clone()]).as_deref(), Some("Gus Kirkpatrick"));
        // Another speaker said most of it too.
        assert_eq!(said("That works for me.", &[gus.clone(), piece("Ben Ortiz", 12.0, "works for me")]), None);
        // Short, or one word over and over.
        assert_eq!(said("Yeah.", &[gus.clone()]), None);
        let yeahs = piece("Gus Kirkpatrick", 11.0, "Yeah, yeah, yeah, yeah.");
        assert_eq!(said("Yeah, yeah, yeah.", &[yeahs]), None);
        // The user's own words, and a caption from another time.
        assert_eq!(said("That works for me.", &[piece("You", 11.0, "That works for me.")]), None);
        assert_eq!(said("That works for me.", &[piece("Gus Kirkpatrick", 30.0, "That works for me.")]), None);
    }

    type Row = (Option<String>, Option<String>);

    /// Lines as (id, label, name, pinned, text), each 10 seconds after the last.
    async fn meeting(lines: &[(&str, Option<&str>, Option<&str>, i64, &str)]) -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::query(
            "CREATE TABLE transcripts (id TEXT, meeting_id TEXT, speaker TEXT, speaker_label TEXT, speaker_name TEXT,
             speaker_name_pinned INTEGER, audio_start_time REAL, audio_end_time REAL, transcript TEXT)",
        )
        .execute(&pool)
        .await
        .unwrap();
        for (i, (id, label, name, pinned, text)) in lines.iter().enumerate() {
            sqlx::query("INSERT INTO transcripts VALUES (?, 'm1', 'system', ?, ?, ?, ?, ?, ?)")
                .bind(id)
                .bind(label)
                .bind(name)
                .bind(pinned)
                .bind(i as f64 * 10.0)
                .bind(i as f64 * 10.0 + 2.0)
                .bind(text)
                .execute(&pool)
                .await
                .unwrap();
        }
        pool
    }

    async fn row(pool: &SqlitePool, id: &str) -> Row {
        sqlx::query_as("SELECT speaker_label, speaker_name FROM transcripts WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    fn some(label: &str) -> Option<String> {
        Some(label.to_string())
    }

    fn voice(label: &str) -> crate::diarization::voiceprints::Voiceprint {
        serde_json::from_value(serde_json::json!({ "label": label, "segments": 5, "embedding": [0.6, 0.8] })).unwrap()
    }

    #[tokio::test]
    async fn a_line_without_a_voice_joins_its_speaker_or_gets_a_caption_label() {
        use crate::diarization::voiceprints::{read_voiceprints, write_voiceprints};
        let pool = meeting(&[
            ("gus", Some("Speaker 1"), None, 0, "we should ship the website before the holiday rush"),
            ("short-gus", None, None, 0, "that works for me"),
            ("short-ana", None, None, 0, "see you on Monday"),
            ("by-hand", None, Some("Ben"), 1, "thanks for the update"),
            ("ben", Some("Speaker 2"), Some("Ben Ortiz"), 0, "the blog post has to come first"),
            ("short-ben", None, None, 0, "send me the draft"),
        ])
        .await;
        let folder = tempfile::tempdir().unwrap();
        write_voiceprints(folder.path(), &[voice("Speaker 1"), voice("Speaker 2")]).unwrap();
        let named = [("Speaker 1".to_string(), "Gus Kirkpatrick".to_string())];
        store_caption_names(folder.path(), &named).unwrap();
        let before = read_voiceprints(folder.path()).unwrap();
        let pieces = [
            piece("Gus Kirkpatrick", 11.0, "that works for me"),
            piece("Ana Silva", 21.0, "see you on Monday"),
            piece("Ana Silva", 31.0, "thanks for the update"),
            piece("Ana Silva", 41.0, "the blog post has to come first"),
            piece("Ben Ortiz", 51.0, "send me the draft"),
        ];
        let label = || label_lines_from_captions(&pool, "m1", folder.path(), &pieces, &named);

        assert_eq!(label().await.unwrap(), 3);
        assert_eq!(row(&pool, "short-gus").await, (some("Speaker 1"), None));
        assert_eq!(row(&pool, "short-ana").await, (some("Ana Silva (captions)"), None));
        assert_eq!(row(&pool, "by-hand").await, (None, some("Ben")));
        assert_eq!(row(&pool, "ben").await, (some("Speaker 2"), some("Ben Ortiz")));
        // The voice Dor named: the line gets its name too.
        assert_eq!(row(&pool, "short-ben").await, (some("Speaker 2"), some("Ben Ortiz")));
        assert_eq!(read_voiceprints(folder.path()).unwrap(), before);

        // A rejected speaker stays away on the next run.
        dismiss_caption_speaker(&pool, "m1", folder.path(), "Ana Silva (captions)", "Ana Silva").await.unwrap();
        label().await.unwrap();
        assert_eq!(row(&pool, "short-ana").await, (None, None));
    }

    #[test]
    fn a_voice_dor_named_otherwise_is_not_the_caption_speaker() {
        let map = |l: &str, n: &str| HashMap::from([(l.to_string(), n.to_string())]);
        let named = [("Speaker 1".to_string(), "Ana Silva".to_string())];
        let guesses = map("Speaker 1", "Ana Silva");
        let voice = |given| voice_of_speaker("Ana Silva", &named, &given, &guesses);
        assert_eq!(voice(HashMap::new()), some("Speaker 1"));
        assert_eq!(voice(map("Speaker 1", "Ana")), some("Speaker 1"));
        assert_eq!(voice(map("Speaker 1", "Ben")), None);
        assert_eq!(voice(map("Speaker 1", "Ben Silva")), None);
        // Guessed from the voice, or dismissed.
        assert_eq!(voice_of_speaker("Ana Silva", &[], &HashMap::new(), &guesses), None);
        assert_eq!(voice_of_speaker("Ana Silva", &named, &HashMap::new(), &HashMap::new()), None);
    }

    #[tokio::test]
    async fn a_caption_label_is_worked_out_again_until_dor_names_it() {
        let pool = meeting(&[
            ("renamed", Some("Ana Silva (captions)"), Some("Ana"), 0, "words the captions never had"),
            ("stale", Some("Ben Ortiz (captions)"), None, 0, "other words they never had"),
            ("new", None, None, 0, "see you on Monday"),
        ])
        .await;
        // Every line of Ana's has a name, so only Ben is left to confirm.
        let ben = ("m1".to_string(), "Ben Ortiz (captions)".to_string());
        assert_eq!(caption_only_labels(&pool, &["m1"]).await.unwrap(), vec![ben]);
        let folder = tempfile::tempdir().unwrap();
        let pieces = [piece("Ana Silva", 21.0, "see you on Monday")];
        label_lines_from_captions(&pool, "m1", folder.path(), &pieces, &[]).await.unwrap();
        assert_eq!(row(&pool, "renamed").await, (some("Ana Silva (captions)"), some("Ana")));
        assert_eq!(row(&pool, "stale").await, (None, None));
        assert_eq!(row(&pool, "new").await, (some("Ana Silva (captions)"), some("Ana")));
    }
}
