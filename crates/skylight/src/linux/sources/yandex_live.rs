//! Live playback position pushed by the PulseSync custom-lyrics addon.
//!
//! The addon runs inside Yandex Music's page, where `pulsesyncApi.getProgress()`
//! sees the player's real position. Every 100 ms it POSTs a small JSON snapshot
//! to a loopback listener here. PulseSync's own `/get_track` stops updating
//! `progress.position` after the first event, and Yandex Music's MPRIS entry
//! can trail the audio pipeline, so this is the most direct clock available.

use serde_json::Value;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const PORT: u16 = 2008;
/// A snapshot older than this means the addon or Yandex Music stopped talking.
const FRESH: Duration = Duration::from_millis(2000);

struct Live {
    id: String,
    real_id: String,
    title: String,
    position: f64,
    duration: f64,
    playing: bool,
    at: Instant,
}

#[derive(Clone, Debug)]
pub struct Reading {
    pub id: String,
    pub real_id: String,
    pub title: String,
    pub position: f64,
    pub playing: bool,
}

fn slot() -> &'static Mutex<Option<Live>> {
    static SLOT: OnceLock<Mutex<Option<Live>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn text(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn accept(value: &Value) {
    let id = text(value, "id");
    if id.is_empty() {
        return;
    }
    let live = Live {
        id,
        real_id: text(value, "realId"),
        title: text(value, "title"),
        position: value.get("position").and_then(Value::as_f64).unwrap_or(0.0).max(0.0),
        duration: value.get("duration").and_then(Value::as_f64).unwrap_or(0.0).max(0.0),
        playing: value.get("playing").and_then(Value::as_bool).unwrap_or(false),
        at: Instant::now(),
    };
    if let Ok(mut guard) = slot().lock() {
        *guard = Some(live);
    }
}

/// Latest position, moved forward by the time passed since the addon sent it.
/// None when the addon has gone quiet.
pub fn current() -> Option<Reading> {
    let guard = slot().lock().ok()?;
    let live = guard.as_ref()?;
    let elapsed = live.at.elapsed();
    if elapsed > FRESH {
        return None;
    }
    let mut position = live.position;
    if live.playing {
        position += elapsed.as_secs_f64();
    }
    if live.duration > 0.0 {
        position = position.min(live.duration);
    }
    Some(Reading {
        id: live.id.clone(),
        real_id: live.real_id.clone(),
        title: live.title.clone(),
        position,
        playing: live.playing,
    })
}

/// True when a reading belongs to the track PulseSync is showing.
pub fn belongs(reading: &Reading, id: &str, title: &str) -> bool {
    reading.id == id
        || (!reading.real_id.is_empty() && reading.real_id == id)
        || (!title.is_empty() && reading.title.trim().eq_ignore_ascii_case(title.trim()))
}

fn reply(stream: &mut TcpStream, status: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

fn body_of(request: &[u8]) -> Option<&[u8]> {
    let split = request.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = &request[..split];
    let body = &request[split + 4..];
    let text = String::from_utf8_lossy(head);
    let length = text
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim().eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    body.get(..length)
}

fn handle(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
    let mut request = Vec::with_capacity(2048);
    let mut buf = [0u8; 2048];
    let mut header_end = None;
    let mut needed = None;
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => request.extend_from_slice(&buf[..n]),
            Err(_) => break,
        }
        if header_end.is_none() {
            if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = Some(pos + 4);
                let text = String::from_utf8_lossy(&request[..pos]);
                let length = text
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.trim().eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                needed = Some(pos + 4 + length);
            }
        }
        if let Some(total) = needed {
            if request.len() >= total || request.len() > 65536 {
                break;
            }
        } else if request.len() > 65536 {
            break;
        }
    }
    if request.is_empty() {
        return;
    }
    let first = String::from_utf8_lossy(&request[..request.len().min(1024)]);
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    match (method, path) {
        ("OPTIONS", _) => reply(&mut stream, "204 No Content", ""),
        ("GET", _) => {
            let body = match current() {
                Some(reading) => serde_json::json!({
                    "ok": true,
                    "id": reading.id,
                    "realId": reading.real_id,
                    "title": reading.title,
                    "position": reading.position,
                    "playing": reading.playing,
                })
                .to_string(),
                None => r#"{"ok":false}"#.to_string(),
            };
            reply(&mut stream, "200 OK", &body);
        }
        ("POST", _) => {
            if let Some(body) = body_of(&request) {
                if let Ok(value) = serde_json::from_slice::<Value>(body) {
                    accept(&value);
                    reply(&mut stream, "200 OK", r#"{"ok":true}"#);
                    return;
                }
            }
            reply(&mut stream, "400 Bad Request", r#"{"ok":false}"#);
        }
        _ => reply(&mut stream, "404 Not Found", r#"{"ok":false}"#),
    }
}

/// Starts the loopback listener once. Does nothing if the port is taken.
pub fn start() {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    std::thread::spawn(move || {
        let Ok(listener) = TcpListener::bind(("127.0.0.1", PORT)) else { return };
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || handle(stream));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_posted_snapshot_is_read_back_with_elapsed_time() {
        accept(&serde_json::json!({
            "id": "152738789",
            "realId": "152738799",
            "title": "в аквапарке",
            "position": 10.5,
            "duration": 156.2,
            "playing": true
        }));
        let reading = current().expect("fresh snapshot");
        assert_eq!(reading.id, "152738789");
        assert_eq!(reading.real_id, "152738799");
        assert!(reading.position >= 10.5 && reading.position < 12.0);
        assert!(belongs(&reading, "152738799", "другое"));
        assert!(belongs(&reading, "xxx", "в аквапарке"));
        assert!(!belongs(&reading, "xxx", "другое"));
    }

    #[test]
    fn reads_content_length_body() {
        let request = b"POST /progress HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\n\r\nhelloignored";
        assert_eq!(body_of(request), Some(&b"hello"[..]));
    }
}
