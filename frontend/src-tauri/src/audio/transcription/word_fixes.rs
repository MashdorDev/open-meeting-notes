//! Word fixes: "heard -> meant" pairs the user keeps for names the model
//! gets wrong ("lost drive" -> "Lost Tribe"). Applied to saved lines, after
//! the live save and after the stop pass. Parakeet takes no prompt, and
//! boosting its decoder toward listed words added junk before it fixed names
//! (tried 2026-12-01), so the fix is on the text.

use super::words::TranscriptWord;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Runtime};
use tauri_plugin_store::StoreExt;

const STORE_FILE: &str = "word-fixes.json";
const STORE_KEY: &str = "fixes";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WordFix {
    pub heard: String,
    pub meant: String,
}

/// The saved list; empty when there is none or it cannot be read.
pub fn load<R: Runtime>(app: &AppHandle<R>) -> Vec<WordFix> {
    let Ok(store) = app.store(STORE_FILE) else {
        return Vec::new();
    };
    store
        .get(STORE_KEY)
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

#[tauri::command]
pub fn get_word_fixes<R: Runtime>(app: AppHandle<R>) -> Vec<WordFix> {
    load(&app)
}

/// Saves the list, dropping pairs with a blank side.
#[tauri::command]
pub fn set_word_fixes<R: Runtime>(app: AppHandle<R>, fixes: Vec<WordFix>) -> Result<(), String> {
    let fixes: Vec<WordFix> = fixes
        .into_iter()
        .map(|f| WordFix { heard: f.heard.trim().to_string(), meant: f.meant.trim().to_string() })
        .filter(|f| !f.heard.is_empty() && !f.meant.is_empty())
        .collect();
    let store = app.store(STORE_FILE).map_err(|e| format!("Could not open word fixes: {e}"))?;
    store.set(STORE_KEY, serde_json::json!(fixes));
    store.save().map_err(|e| format!("Could not save word fixes: {e}"))
}

/// A word without case or the punctuation around it, for matching.
fn bare(word: &str) -> String {
    word.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase()
}

/// Applies the fixes to one line. With word times, the words are rewritten
/// and the text is rebuilt from them; without, the text is fixed word by
/// word. Returns the new text and words only when something changed.
pub fn apply(text: &str, words: &[TranscriptWord], fixes: &[WordFix]) -> Option<(String, Vec<TranscriptWord>)> {
    if fixes.is_empty() {
        return None;
    }
    let timed = !words.is_empty();
    let mut current: Vec<TranscriptWord> = if timed {
        words.to_vec()
    } else {
        text.split_whitespace()
            .map(|w| TranscriptWord { text: w.to_string(), start: 0.0, end: 0.0 })
            .collect()
    };
    let mut changed = false;
    for fix in fixes {
        let heard: Vec<String> = fix.heard.split_whitespace().map(bare).collect();
        let meant: Vec<&str> = fix.meant.split_whitespace().collect();
        if heard.is_empty() || meant.is_empty() || heard.iter().any(|w| w.is_empty()) {
            continue;
        }
        let mut i = 0;
        while i + heard.len() <= current.len() {
            if !current[i..i + heard.len()].iter().zip(&heard).all(|(w, h)| bare(&w.text) == *h) {
                i += 1;
                continue;
            }
            let replaced = replace(&current[i..i + heard.len()], &meant);
            let count = replaced.len();
            current.splice(i..i + heard.len(), replaced);
            changed = true;
            i += count;
        }
    }
    if !changed {
        return None;
    }
    let text = current.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
    Some((text, if timed { current } else { Vec::new() }))
}

/// The meant words in place of the heard ones: punctuation before the first
/// and after the last heard word is kept. Equal counts keep each word's
/// time; otherwise the meant words share the heard words' span evenly.
fn replace(heard: &[TranscriptWord], meant: &[&str]) -> Vec<TranscriptWord> {
    let first = &heard[0].text;
    let last = &heard[heard.len() - 1].text;
    let lead: String = first.chars().take_while(|c| !c.is_alphanumeric()).collect();
    let trail: String = {
        let rev: String = last.chars().rev().take_while(|c| !c.is_alphanumeric()).collect();
        rev.chars().rev().collect()
    };
    let (start, end) = (heard[0].start, heard[heard.len() - 1].end);
    let step = (end - start) / meant.len() as f64;
    meant
        .iter()
        .enumerate()
        .map(|(k, word)| {
            let mut text = word.to_string();
            if k == 0 {
                text.insert_str(0, &lead);
            }
            if k == meant.len() - 1 {
                text.push_str(&trail);
            }
            let (s, e) = if meant.len() == heard.len() {
                (heard[k].start, heard[k].end)
            } else {
                (start + step * k as f64, start + step * (k + 1) as f64)
            };
            TranscriptWord { text, start: s, end: e }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fix(heard: &str, meant: &str) -> WordFix {
        WordFix { heard: heard.into(), meant: meant.into() }
    }

    fn words(line: &str) -> Vec<TranscriptWord> {
        line.split_whitespace()
            .enumerate()
            .map(|(i, w)| TranscriptWord { text: w.into(), start: i as f64, end: i as f64 + 1.0 })
            .collect()
    }

    #[test]
    fn a_misheard_name_is_replaced_keeping_times_and_punctuation() {
        // From the 2026-12-01 staff meeting.
        let line = words("Splash for Lost Drive, at uh FJC.");
        let (text, out) = apply("", &line, &[fix("lost drive", "Lost Tribe")]).unwrap();
        assert_eq!(text, "Splash for Lost Tribe, at uh FJC.");
        assert_eq!((out[3].text.as_str(), out[3].start, out[3].end), ("Tribe,", 3.0, 4.0));
    }

    #[test]
    fn a_different_word_count_shares_the_span() {
        let line = words("And Sunday Madriddo competition");
        let (text, out) = apply("", &line, &[fix("Madriddo", "a dreidel")]).unwrap();
        assert_eq!(text, "And Sunday a dreidel competition");
        assert_eq!((out[2].start, out[2].end, out[3].start, out[3].end), (2.0, 2.5, 2.5, 3.0));
        assert_eq!(out[4].start, 3.0);
    }

    #[test]
    fn lines_without_word_times_are_fixed_as_text() {
        let (text, out) = apply("Minecraft, finale, family field, um", &[], &[fix("family field", "Family Feud")]).unwrap();
        assert_eq!(text, "Minecraft, finale, Family Feud, um");
        assert!(out.is_empty());
    }

    #[test]
    fn nothing_changes_without_a_whole_word_match() {
        let fixes = [fix("lost drive", "Lost Tribe"), fix("Noah", "Noa")];
        assert!(apply("", &words("we lost driveway Noahs"), &fixes).is_none());
        assert!(apply("anything", &[], &[]).is_none());
    }
}
