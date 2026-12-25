//! Letter-timed lyrics cached by PulseSync's custom lyrics addon in the
//! Yandex Music desktop app's localStorage (LevelDB), read without locking it.

use super::{build_line, parse, Line};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const SP_CACHE: &str = "spicy-lyrics";
const CUSTOM_STORE: &str = "pulsesync:custom-lyrics:v1";

fn folder() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    let path = base.join("YandexMusic").join("Local Storage").join("leveldb");
    path.is_dir().then_some(path)
}

/// Changes whenever the database files do, sparing a full read on every poll.
pub fn stamp() -> u64 {
    use std::hash::{Hash, Hasher};
    let Some(dir) = folder() else { return 0 };
    let Ok(entries) = std::fs::read_dir(&dir) else { return 0 };
    let mut files: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            let changed = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            Some((entry.file_name(), meta.len(), changed))
        })
        .collect();
    files.sort();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    files.hash(&mut hasher);
    hasher.finish()
}

/// localStorage writes strings as `\0` + UTF-16LE, or `\1` + Latin-1.
fn decode_value(value: &[u8]) -> Option<String> {
    match value.first()? {
        0 => {
            let units: Vec<u16> = value[1..]
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            String::from_utf16(&units).ok()
        }
        1 => Some(value[1..].iter().map(|&b| b as char).collect()),
        _ => String::from_utf8(value.to_vec()).ok(),
    }
}

fn latest(records: &[leveldb_core::Record]) -> HashMap<&Vec<u8>, &leveldb_core::Record> {
    let mut newest: HashMap<&Vec<u8>, &leveldb_core::Record> = HashMap::new();
    for record in records {
        match newest.get_mut(&record.key) {
            Some(old) if record.seq >= old.seq => *old = record,
            Some(_) => {}
            None => {
                newest.insert(&record.key, record);
            }
        }
    }
    newest
}

/// Letter- or word-timed lyrics for `id`, if the addon has them.
pub fn read(id: &str) -> Option<Vec<Line>> {
    let dir = folder()?;
    let records = leveldb_core::read_dir(Path::new(&dir)).ok()?;
    let newest = latest(&records);
    let suffix = format!(":lyrics:{id}");
    let mut spicy: Option<&leveldb_core::Record> = None;
    let mut custom: Option<&leveldb_core::Record> = None;
    for (&key, &record) in &newest {
        let key = String::from_utf8_lossy(key);
        if key.contains(SP_CACHE) && key.ends_with(&suffix) {
            if spicy.is_none_or(|old| record.seq >= old.seq) {
                spicy = Some(record);
            }
        } else if key.ends_with(CUSTOM_STORE) {
            custom = Some(record);
        }
    }
    let spicy = spicy.and_then(|record| decode_value(&record.value)).and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let custom = custom.and_then(|record| decode_value(&record.value)).and_then(|text| serde_json::from_str::<Value>(&text).ok());
    choose(spicy.as_ref(), custom.as_ref(), id)
}

/// Picks the best lyrics available. A letter-level alignment from the user's
/// own addon wins over the automatic spicy cache, whose pieces are syllables.
fn choose(spicy: Option<&Value>, custom: Option<&Value>, id: &str) -> Option<Vec<Line>> {
    if let Some(lines) = custom.and_then(|v| from_custom_letters(v, id)) {
        if !lines.is_empty() {
            return Some(lines);
        }
    }
    if let Some(lines) = spicy.and_then(from_spicy) {
        if !lines.is_empty() {
            return Some(lines);
        }
    }
    custom.and_then(|v| from_custom_rest(v, id)).filter(|lines| !lines.is_empty())
}

/// Spicy Lyrics v5 cache: `lyrics.Content[].Lead.Syllables[]`.
fn from_spicy(value: &Value) -> Option<Vec<Line>> {
    let lyrics = value.get("lyrics")?;
    if !lyrics.get("Type")?.as_str()?.eq_ignore_ascii_case("Syllable") {
        return None;
    }
    let mut lines = vec![];
    for item in lyrics.get("Content")?.as_array()? {
        let lead = item.get("Lead").or_else(|| item.get("Background"));
        let fallback = lead
            .and_then(|l| l.get("StartTime"))
            .or_else(|| item.get("StartTime"))
            .and_then(Value::as_f64);
        let mut raw: Vec<(String, f64, f64)> = vec![];
        let mut part_of_word: Vec<Option<bool>> = vec![];
        if let Some(syllables) = lead
            .and_then(|l| l.get("Syllables"))
            .and_then(Value::as_array)
        {
            for syllable in syllables {
                let Some(text) = syllable.get("Text").and_then(Value::as_str) else { continue };
                let Some(start) = syllable.get("StartTime").and_then(Value::as_f64) else { continue };
                let end = syllable.get("EndTime").and_then(Value::as_f64).unwrap_or(start);
                part_of_word.push(syllable.get("IsPartOfWord").and_then(Value::as_bool));
                raw.push((text.to_string(), start, end));
            }
        }
        // Some sources spell spaces out as syllables of their own. In those the
        // flag is not a word boundary: it often sits on the last letter of a
        // word. Only when a line has no space syllables at all does it mark
        // where each whole word begins.
        let spaced = raw.iter().any(|(text, _, _)| text.chars().any(char::is_whitespace));
        if !spaced && raw.len() > 1 && part_of_word.iter().all(|part| *part == Some(false)) {
            for i in 1..raw.len() {
                let (before, rest) = raw.split_at_mut(i);
                let previous = before.last().is_some_and(|(text, _, _)| {
                    !text.is_empty() && !text.ends_with(char::is_whitespace)
                });
                let text = &mut rest[0].0;
                let punct = text.starts_with([',', '.', '!', '?', ':', ';', ')', ']', '}', '…', '»', '”', '’', '\'']);
                if previous && !text.is_empty() && !text.starts_with(char::is_whitespace) && !punct {
                    text.insert(0, ' ');
                }
            }
        }
        if raw.iter().all(|(text, _, _)| text.trim().is_empty()) {
            if let Some(at) = fallback {
                lines.push(Line { at, text: String::new(), pieces: vec![] });
            }
        } else if let Some(line) = build_line(raw, fallback) {
            lines.push(line);
        }
    }
    lines.sort_by(|a, b| a.at.total_cmp(&b.at));
    Some(lines)
}

/// PulseSync custom lyrics store: `tracks[id].letterLines`, `wordLines` or `lrc`.
#[cfg(test)]
fn from_custom(value: &Value, id: &str) -> Option<Vec<Line>> {
    from_custom_letters(value, id).or_else(|| from_custom_rest(value, id))
}

/// Letter-by-letter timing written by the user's own alignment addon.
fn from_custom_letters(value: &Value, id: &str) -> Option<Vec<Line>> {
    let track = value.pointer(&format!("/tracks/{id}"))?;
    let raw_lines = track.get("letterLines").and_then(Value::as_array)?;
    let mut lines = vec![];
    for raw_line in raw_lines {
        let Some(items) = raw_line.as_array() else { continue };
        let fallback = items.first().and_then(|item| item.get("start")).and_then(Value::as_f64);
        let raw: Vec<(String, f64, f64)> = items
            .iter()
            .filter_map(|item| {
                let text = item.get("text")?.as_str()?.to_string();
                let start = item.get("start")?.as_f64()?;
                let end = item.get("end").and_then(Value::as_f64).unwrap_or(start);
                Some((text, start, end))
            })
            .collect();
        if let Some(line) = build_line(raw, fallback) {
            lines.push(line);
        }
    }
    if !lines.is_empty() {
        lines.sort_by(|a, b| a.at.total_cmp(&b.at));
        Some(lines)
    } else {
        None
    }
}

/// Word-level timing or plain line text from the custom store.
fn from_custom_rest(value: &Value, id: &str) -> Option<Vec<Line>> {
    let track = value.pointer(&format!("/tracks/{id}"))?;
    if let Some(raw_lines) = track.get("wordLines").and_then(Value::as_array) {
        let mut lines = vec![];
        for raw_line in raw_lines {
            let at = raw_line.get("time").and_then(Value::as_f64);
            let raw: Vec<(String, f64, f64)> = raw_line
                .get("words")
                .and_then(Value::as_array)
                .map(|words| {
                    words
                        .iter()
                        .filter_map(|word| {
                            let text = word.get("text")?.as_str()?.to_string();
                            let start = word.get("start")?.as_f64()?;
                            let end = word.get("end").and_then(Value::as_f64).unwrap_or(start);
                            Some((text, start, end))
                        })
                        .collect()
                })
                .unwrap_or_default();
            if let Some(line) = build_line(raw, at) {
                lines.push(line);
            } else if let (Some(at), Some(text)) =
                (at, raw_line.get("text").and_then(Value::as_str))
            {
                if !text.trim().is_empty() {
                    lines.push(Line { at, text: text.trim().to_string(), pieces: vec![] });
                }
            }
        }
        if !lines.is_empty() {
            lines.sort_by(|a, b| a.at.total_cmp(&b.at));
            return Some(lines);
        }
    }
    if let Some(lrc) = track.get("lrc").and_then(Value::as_str) {
        let lines = parse(lrc);
        if !lines.is_empty() {
            return Some(lines);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_spicy_syllables_as_letter_pieces() {
        let json = serde_json::json!({
            "lyrics": {
                "Type": "Syllable",
                "Content": [{
                    "Type": "Vocal",
                    "Lead": {
                        "StartTime": 0.91,
                        "EndTime": 1.9,
                        "Syllables": [
                            {"Text": "К", "StartTime": 0.91, "EndTime": 1.2},
                            {"Text": "о", "StartTime": 1.2, "EndTime": 1.5},
                            {"Text": "т", "StartTime": 1.5, "EndTime": 1.8},
                            {"Text": " ", "StartTime": 1.8, "EndTime": 1.8},
                            {"Text": "д", "StartTime": 1.8, "EndTime": 1.9}
                        ]
                    }
                }]
            }
        });
        let lines = from_spicy(&json).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].at, 0.91);
        assert_eq!(lines[0].text, "Кот д");
        let pieces: Vec<_> = lines[0].pieces.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(pieces, ["К", "о", "т", " д"]);
        assert_eq!(lines[0].pieces[3].start, 1.8);
    }

    #[test]
    fn puts_spaces_between_words_that_spicy_only_marks() {
        let json = serde_json::json!({
            "lyrics": {
                "Type": "Syllable",
                "Content": [{
                    "Type": "Vocal",
                    "Lead": {
                        "StartTime": 1.0,
                        "EndTime": 2.0,
                        "Syllables": [
                            {"Text": "Сиськи,", "StartTime": 1.0, "EndTime": 1.4, "IsPartOfWord": false},
                            {"Text": "кондиции", "StartTime": 1.4, "EndTime": 2.0, "IsPartOfWord": false},
                            {"Text": "!", "StartTime": 2.0, "EndTime": 2.1, "IsPartOfWord": false}
                        ]
                    }
                }]
            }
        });
        let lines = from_spicy(&json).unwrap();
        assert_eq!(lines[0].text, "Сиськи, кондиции!");
        let pieces: Vec<_> = lines[0].pieces.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(pieces, ["Сиськи,", " кондиции", "!"]);
    }

    #[test]
    fn keeps_letter_timed_words_together_when_spaces_are_their_own_syllables() {
        let json = serde_json::json!({
            "lyrics": {
                "Type": "Syllable",
                "Content": [{
                    "Type": "Vocal",
                    "Lead": {
                        "StartTime": 1.0,
                        "EndTime": 2.0,
                        "Syllables": [
                            {"Text": "т", "StartTime": 1.0, "EndTime": 1.1, "IsPartOfWord": true},
                            {"Text": "ы", "StartTime": 1.1, "EndTime": 1.2, "IsPartOfWord": false},
                            {"Text": " ", "StartTime": 1.2, "EndTime": 1.2, "IsPartOfWord": false},
                            {"Text": "х", "StartTime": 1.2, "EndTime": 1.3, "IsPartOfWord": true},
                            {"Text": "о", "StartTime": 1.3, "EndTime": 1.4, "IsPartOfWord": true},
                            {"Text": "ч", "StartTime": 1.4, "EndTime": 1.5, "IsPartOfWord": true},
                            {"Text": "е", "StartTime": 1.5, "EndTime": 1.6, "IsPartOfWord": true},
                            {"Text": "ш", "StartTime": 1.6, "EndTime": 1.7, "IsPartOfWord": true},
                            {"Text": "ь", "StartTime": 1.7, "EndTime": 1.8, "IsPartOfWord": false}
                        ]
                    }
                }]
            }
        });
        let lines = from_spicy(&json).unwrap();
        assert_eq!(lines[0].text, "ты хочешь");
    }

    #[test]
    fn a_single_word_split_into_letters_gets_no_spaces() {
        let json = serde_json::json!({
            "lyrics": {
                "Type": "Syllable",
                "Content": [{
                    "Type": "Vocal",
                    "Lead": {
                        "StartTime": 1.0,
                        "EndTime": 2.0,
                        "Syllables": [
                            {"Text": "Д", "StartTime": 1.0, "EndTime": 1.1, "IsPartOfWord": true},
                            {"Text": "е", "StartTime": 1.1, "EndTime": 1.2, "IsPartOfWord": true},
                            {"Text": "ж", "StartTime": 1.2, "EndTime": 1.3, "IsPartOfWord": true},
                            {"Text": "а", "StartTime": 1.3, "EndTime": 1.4, "IsPartOfWord": true},
                            {"Text": "в", "StartTime": 1.4, "EndTime": 1.5, "IsPartOfWord": true},
                            {"Text": "ю", "StartTime": 1.5, "EndTime": 1.6, "IsPartOfWord": false}
                        ]
                    }
                }]
            }
        });
        let lines = from_spicy(&json).unwrap();
        assert_eq!(lines[0].text, "Дежавю");
    }

    #[test]
    fn reads_custom_letter_lines_and_falls_back_to_lrc() {
        let json = serde_json::json!({
            "tracks": {
                "42": {
                    "letterLines": [[
                        {"text": "А", "start": 1.0, "end": 1.5},
                        {"text": " ", "start": 1.5, "end": 1.6},
                        {"text": "а", "start": 1.6, "end": 2.0}
                    ]],
                    "lrc": "[00:01.00] А а"
                },
                "empty": { "lrc": "[00:02.00] Привет" }
            }
        });
        let lines = from_custom(&json, "42").unwrap();
        assert_eq!(lines[0].text, "А а");
        assert_eq!(lines[0].pieces.len(), 2);
        let lrc = from_custom(&json, "empty").unwrap();
        assert_eq!(lrc[0].text, "Привет");
        assert!(lrc[0].pieces.is_empty());
    }

    #[test]
    fn decodes_utf16_and_latin1_local_storage_values() {
        let mut utf16 = vec![0];
        for unit in "\"да\"".encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode_value(&utf16).as_deref(), Some("\"да\""));
        assert_eq!(decode_value(&[1, b'a', b'b']).as_deref(), Some("ab"));
    }

    #[test]
    fn prefers_the_users_letter_timing_over_the_spicy_cache() {
        let custom = serde_json::json!({
            "tracks": {
                "42": {
                    "letterLines": [[
                        {"text": "А", "start": 1.0, "end": 1.1},
                        {"text": " ", "start": 1.1, "end": 1.1},
                        {"text": "а", "start": 1.1, "end": 1.2}
                    ]],
                    "lrc": "[00:01.00] А а"
                }
            }
        });
        let spicy = serde_json::json!({
            "lyrics": {
                "Type": "Syllable",
                "Content": [{
                    "Type": "Vocal",
                    "Lead": {
                        "StartTime": 1.0,
                        "EndTime": 1.3,
                        "Syllables": [
                            {"Text": "Аа", "StartTime": 1.0, "EndTime": 1.3, "IsPartOfWord": false}
                        ]
                    }
                }]
            }
        });
        let lines = choose(Some(&spicy), Some(&custom), "42").unwrap();
        assert_eq!(lines.len(), 1);
        let texts: Vec<_> = lines[0].pieces.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(texts, ["А", " а"]);
        // Without letter timing the spicy cache is still better than plain lines.
        let plain = serde_json::json!({ "tracks": { "42": { "lrc": "[00:01.00] А а" } } });
        let lines = choose(Some(&spicy), Some(&plain), "42").unwrap();
        assert_eq!(lines[0].pieces.len(), 1);
    }

}
