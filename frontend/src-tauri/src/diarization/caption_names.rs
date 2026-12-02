//! Names the call-side voices from the call app's live captions
//! (captions.json, saved by `meeting_captions`). Each caption piece is
//! matched to the transcript line it shares words with around its time, and
//! a voice gets the caption speaker behind most of its matched words. The
//! name is offered like the other guesses: Dor confirms or dismisses it.

use crate::audio::transcription::word_fixes::bare;
use crate::meeting_captions::{read_captions, CaptionPiece};
use log::{info, warn};
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};
use std::path::Path;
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

fn distance(line: &CaptionLine, t: f64) -> f64 {
    (line.start - t).max(t - line.end).max(0.0)
}

/// Reads the meeting's captions and puts each voice's caption name into its
/// voiceprints, clearing names an earlier run left on voices that no longer
/// have one. Does nothing for a meeting without captions.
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
            label: label.filter(|_| source == "system"),
            start,
            end,
            text,
        })
        .collect();
    let named = names_from_captions(&lines, &pieces);
    info!("Caption names for {meeting_id}: {} caption pieces, {} voices named", pieces.len(), named.len());
    match store_caption_names(&folder, &named) {
        Ok(true) => {
            let names = crate::summary::speaker_names::get_other_speaker_names(&pool, &meeting_id)
                .await
                .unwrap_or_default();
            let _ = app.emit(
                "meeting-speakers-identified",
                crate::summary::speaker_names::MeetingSpeakersIdentified { meeting_id, names },
            );
        }
        Ok(false) => {}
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

async fn meeting_folder(pool: &SqlitePool, meeting_id: &str) -> Option<std::path::PathBuf> {
    sqlx::query_scalar::<_, Option<String>>("SELECT folder_path FROM meetings WHERE id = ?")
        .bind(meeting_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .flatten()
        .map(std::path::PathBuf::from)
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
}
