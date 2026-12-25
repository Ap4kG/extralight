//! Time-synced lyrics from a public lookup service. Off when the user says so.

use super::web::{encode, get};
use super::{post, Event};
use serde_json::Value;

#[cfg(target_os = "linux")]
#[path = "../linux/sources/yandex_lyrics.rs"]
mod yandex;

const HOST: &str = "lrclib.net";
/// Seconds a copy may differ in length. More, and the lines would come at the wrong time.
const APART: f64 = 5.0;
/// Another version of a song has its own timing.
const VERSIONS: [&str; 8] = ["live", "remix", "acoustic", "instrumental", "karaoke", "sped", "slowed", "cover"];

/// One timed syllable, letter or word inside a line.
#[derive(Clone, Debug, PartialEq)]
pub struct Piece {
    pub text: String,
    /// Seconds into the song.
    pub start: f64,
    pub end: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub at: f64,
    pub text: String,
    /// Timed pieces for karaoke; empty for line-timed lyrics.
    pub pieces: Vec<Piece>,
}

/// Looks up on a short-lived thread and posts `Event::Lyrics` with `key`.
/// Local, letter-timed lyrics for a Yandex Music track are preferred and watch
/// briefly for the addon to finish aligning a song that has none yet.
pub fn find(key: String, title: String, artist: String, length: f64, yandex_id: Option<String>) {
    std::thread::spawn(move || {
        #[cfg(target_os = "linux")]
        if let Some(id) = yandex_id.as_deref() {
            if let Some(lines) = yandex::read(id) {
                if !lines.is_empty() {
                    post(Event::Lyrics(key, lines));
                    return;
                }
            }
        }
        let lines = lrclib(&title, &artist, length).unwrap_or_default();
        post(Event::Lyrics(key.clone(), lines));
        #[cfg(target_os = "linux")]
        if let Some(id) = yandex_id.as_deref() {
            // The addon may align a song after it starts, replacing plain lines.
            if let Some(lines) = yandex::read(id) {
                if !lines.is_empty() {
                    post(Event::Lyrics(key, lines));
                    return;
                }
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(24);
            let mut last = yandex::stamp();
            while std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(750));
                let now = yandex::stamp();
                if now == last {
                    continue;
                }
                last = now;
                if let Some(lines) = yandex::read(id) {
                    if !lines.is_empty() {
                        post(Event::Lyrics(key, lines));
                        return;
                    }
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = yandex_id;
    });
}

fn lrclib(title: &str, artist: &str, length: f64) -> Option<Vec<Line>> {
    let path = format!(
        "/api/get?track_name={}&artist_name={}&duration={}",
        encode(title), encode(artist), length.round() as u32
    );
    ask(&path).and_then(|v| timed(&v)).or_else(|| {
        // That needs the very same names and length. Many songs were added from
        // a video, with a longer title and a few seconds more.
        let words = format!("{} {}", pieces(title).first()?, names(artist).first()?);
        pick(ask(&format!("/api/search?q={}", encode(&words)))?.as_array()?, title, artist, length)
    })
}

fn ask(path: &str) -> Option<Value> {
    serde_json::from_slice(&get(HOST, path).ok()?).ok()
}

fn timed(song: &Value) -> Option<Vec<Line>> {
    Some(parse(song.get("syncedLyrics")?.as_str()?)).filter(|lines| !lines.is_empty())
}

/// The lyrics of the same song in `found` that is closest in length.
fn pick(found: &[Value], title: &str, artist: &str, length: f64) -> Option<Vec<Line>> {
    let ours = bare(pieces(title).first()?);
    let singers: Vec<String> = names(artist).into_iter().map(bare).filter(|n| !n.is_empty()).collect();
    let version = |t: &str| {
        let t = t.to_lowercase();
        VERSIONS.map(|v| t.split(|c: char| !c.is_alphanumeric()).any(|word| word == v))
    };
    let mut fits: Vec<(f64, &Value)> = found
        .iter()
        .filter_map(|song| {
            let (name, by) = (song["trackName"].as_str()?, song["artistName"].as_str()?);
            let apart = (song["duration"].as_f64()? - length).abs();
            // The singer is sometimes only in the title.
            let who = [bare(by), bare(name)];
            let same = pieces(name).into_iter().any(|p| bare(p) == ours)
                && singers.iter().any(|s| who.iter().any(|w| w.contains(s)))
                && version(name) == version(title);
            (same && apart <= APART).then_some((apart, song))
        })
        .collect();
    fits.sort_by(|a, b| a.0.total_cmp(&b.0));
    fits.into_iter().find_map(|(_, song)| timed(song))
}

/// The parts of a title such as `Singer - Song (feat. Guest) [Official Video]`.
fn pieces(title: &str) -> Vec<&str> {
    title
        .split(['(', ')', '[', ']', '|', '"'])
        .flat_map(|p| p.split(" - "))
        .map(|p| {
            // ASCII only, so places stay the same as in `p`.
            let low = p.to_ascii_lowercase();
            let end = [" feat", " ft.", " ft "].iter().filter_map(|w| low.find(w)).min();
            p[..end.unwrap_or(p.len())].trim()
        })
        .filter(|p| !bare(p).is_empty())
        .collect()
}

fn names(artist: &str) -> Vec<&str> {
    artist.split([',', '&', ';']).map(str::trim).filter(|n| !n.is_empty()).collect()
}

/// Only what counts when comparing: no spaces, signs or capitals.
fn bare(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Index of the line being sung at `now`.
pub fn current(lines: &[Line], now: f64) -> Option<usize> {
    lines.partition_point(|l| l.at <= now).checked_sub(1)
}

/// Joins timed syllables into a line, moving spaces between words onto the
/// next piece so every piece is drawable and measureable.
fn build_line(raw: Vec<(String, f64, f64)>, fallback_at: Option<f64>) -> Option<Line> {
    let mut pieces = vec![];
    let mut pending = String::new();
    for (text, start, end) in raw {
        let start = start.max(0.0);
        let end = end.max(start);
        let keep = text.trim_end();
        if keep.trim().is_empty() {
            pending.push_str(&text);
            continue;
        }
        let mut joined = std::mem::take(&mut pending);
        joined.push_str(keep);
        if pieces.is_empty() {
            joined = joined.trim_start().to_string();
        }
        if !joined.is_empty() {
            pieces.push(Piece { text: joined, start, end });
        }
        let trailing = &text[keep.len()..];
        if !trailing.is_empty() {
            pending.push_str(trailing);
        }
    }
    if pieces.is_empty() {
        return None;
    }
    let text: String = pieces.iter().map(|p| p.text.as_str()).collect();
    if text.trim().is_empty() {
        return None;
    }
    let at = fallback_at.unwrap_or(pieces[0].start).max(0.0);
    Some(Line { at, text, pieces })
}

/// Reads `[mm:ss.xx] text`, including several stamps on one line.
fn parse(text: &str) -> Vec<Line> {
    let mut lines = vec![];
    for mut rest in text.lines() {
        let mut stamps = vec![];
        while let Some((stamp, after)) = rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
            let Some((m, s)) = stamp.split_once(':') else { break };
            let (Ok(m), Ok(s)) = (m.parse::<f64>(), s.parse::<f64>()) else { break };
            stamps.push(m * 60.0 + s);
            rest = after.trim_start();
        }
        lines.extend(stamps.into_iter().map(|at| Line { at, text: rest.trim().into(), pieces: vec![] }));
    }
    lines.sort_by(|a, b| a.at.total_cmp(&b.at));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stamps_tags_and_repeats() {
        let got = parse("[ar:Someone]\n[00:12.50] Hello\n[01:02.00][00:05.00] Again\n\njunk\n[00:20.0]");
        let want = [(5.0, "Again"), (12.5, "Hello"), (20.0, ""), (62.0, "Again")];
        assert_eq!(got, want.map(|(at, t)| Line { at, text: t.into(), pieces: vec![] }));
    }

    #[test]
    fn builds_timed_pieces_with_spaces_between_words() {
        let raw = vec![
            (" Привет".into(), 1.0, 1.4),
            (" ".into(), 1.4, 1.4),
            ("мир".into(), 1.4, 2.0),
            ("!".into(), 2.0, 2.1),
        ];
        let line = build_line(raw, Some(1.0)).unwrap();
        assert_eq!(line.at, 1.0);
        assert_eq!(line.text, "Привет мир!");
        let texts: Vec<_> = line.pieces.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(texts, ["Привет", " мир", "!"]);
    }

    #[test]
    fn picks_the_same_song_from_a_search() {
        let song = |name: &str, by: &str, long: f64, text: &str| {
            serde_json::json!({ "trackName": name, "artistName": by, "duration": long, "syncedLyrics": format!("[00:01.00] {text}") })
        };
        let first = |found: &[Value], title, artist, length| pick(found, title, artist, length).map(|l| l[0].text.clone());
        let found = [
            song("Smile", "Olica", 227.0, "far"),
            song("Smile", "Olica & Guest", 224.0, "near"),
            song("Smile (Live)", "Olica", 223.0, "live"),
            song("Smile Again", "Olica", 223.0, "another song"),
            song("Smile", "Somebody", 223.0, "another singer"),
            serde_json::json!({ "trackName": "Smile", "artistName": "Olica", "duration": 223.0, "syncedLyrics": null }),
        ];
        assert_eq!(first(&found, "Smile", "Olica", 223.1).as_deref(), Some("near"));
        assert_eq!(first(&found[..1], "Smile", "Olica", 223.1).as_deref(), Some("far"));
        assert_eq!(first(&found[2..], "Smile", "Olica", 223.1), None);
        assert_eq!(first(&found[..1], "Smile", "Olica", 240.0), None);
        // Titles as they come from videos, in either script.
        let video = [song("OLICA - \u{1797}\u{17d2}\u{1787}\u{17b6}\u{1794}\u{17cb} - NISAI (ft. KZ) [Official Audio]", "Olicaztc", 230.0, "a")];
        assert_eq!(first(&video, "Nisai", "Olica", 231.0).as_deref(), Some("a"));
        assert_eq!(first(&video, "\u{1797}\u{17d2}\u{1787}\u{17b6}\u{1794}\u{17cb}", "Olica, KZ", 231.0).as_deref(), Some("a"));
        let guest = [song("NORITH - DECADE OF LOVE FT. VANNDA", "Channel", 222.0, "b")];
        assert_eq!(first(&guest, "Decade of Love (feat. VannDa)", "Norith", 222.0).as_deref(), Some("b"));
        assert_eq!(first(&guest, "", "", 222.0), None);
    }

    #[test]
    fn finds_the_current_line() {
        let lines = parse("[00:05.00] a\n[00:10.00] b");
        assert_eq!(current(&lines, 2.0), None);
        assert_eq!(current(&lines, 5.0), Some(0));
        assert_eq!(current(&lines, 99.0), Some(1));
        assert_eq!(current(&[], 1.0), None);
    }
}
