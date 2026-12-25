//! Players that speak MPRIS, the desktop's media interface, with PulseSync's
//! local Yandex Music API preferred when it has something to say.

use super::{accent, pick, Art, Choice, Command, Player, Track, What, Wishes, GRACE};
#[path = "yandex_live.rs"]
mod live;
use crate::sources::apps::{exe, Browsers, Face, Faces};
use crate::sources::media::Pulse;
use crate::sources::{bus, post, web, Event};
use std::collections::HashMap;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{Error, Result};
use zbus::blocking::{Connection, MessageIterator, Proxy};
use zbus::zvariant::{ObjectPath, OwnedValue};
use zbus::MatchRule;

const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
/// The synthetic player shown while PulseSync reports on Yandex Music.
const PULSE_ID: &str = "yandexmusic";
const PULSE_URL: &str = "http://127.0.0.1:2007/get_track";
/// How often the player list and its own clock are checked even when idle.
const SYNC: Duration = Duration::from_secs(4);

struct Held {
    /// Name on the bus.
    service: String,
    /// Number of the connection behind it.
    number: usize,
    browser: bool,
    face: Face,
    title: String,
    playing: bool,
    stopped: Option<Instant>,
    /// When it last started playing.
    since: Option<Instant>,
    /// Position the player last reported, and when it was reported.
    position: f64,
    at: Instant,
    /// This is Yandex Music's MPRIS entry, which PulseSync speaks for.
    yandex: bool,
}

/// Wakes the PulseSync poller at once when a player reports a change.
#[derive(Default)]
struct PulseWake {
    marked: std::sync::Mutex<bool>,
    cond: std::sync::Condvar,
}

impl PulseWake {
    fn notify(&self) {
        if let Ok(mut marked) = self.marked.lock() {
            *marked = true;
            self.cond.notify_all();
        }
    }

    /// Waits until `timeout`, or less if woken a little before.
    fn wait(&self, timeout: Duration) {
        if timeout.is_zero() {
            return;
        }
        if let Ok(mut marked) = self.marked.lock() {
            if !*marked {
                let (guard, _) = self
                    .cond
                    .wait_timeout(marked, timeout)
                    .unwrap_or_else(|e| e.into_inner());
                marked = guard;
            }
            *marked = false;
        }
    }
}

/// `side` and `icon` are the artwork and app icon sizes to decode, in pixels.
pub fn start(side: u32, icon: u32, favourite: Option<String>) -> Sender<Command> {
    live::start();
    let (send, receive) = channel();
    let watcher = send.clone();
    let wake = Arc::new(PulseWake::default());
    let waking = wake.clone();
    std::thread::spawn(move || poll_pulse(watcher, waking));
    let me = send.clone();
    std::thread::spawn(move || {
        let Some(bus) = bus::session() else { return };
        // Listening starts before the first look, so nothing falls between.
        listen(me, wake);
        let mut desk = Desk {
            bus,
            side,
            browsers: Browsers::load(),
            faces: Faces::new(icon),
            held: vec![],
            pulse: None,
            pulse_held: None,
            checked: Instant::now(),
            shown: None,
            wishes: Wishes { favourite, ..Default::default() },
            art: None,
            art_url: String::new(),
        };
        desk.sync();
        desk.report(true);
        loop {
            // Players fire several events per change, so gather them. While
            // Yandex Music plays, wake up now and then to take its real
            // position again: the music stalls while it buffers, and a clock
            // counted on from one reading would run ahead of the sound.
            let beat = desk.beat();
            let wait = match (desk.grace(), beat) {
                (Some(grace), Some(beat)) => Some(grace.min(beat)),
                (Some(grace), None) => Some(grace),
                (None, Some(beat)) => Some(beat),
                (None, None) => None,
            };
            let (mut next, timed_out) = match wait {
                Some(wait) => match receive.recv_timeout(wait) {
                    Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => (None, true),
                    Ok(c) => (Some(c), false),
                },
                None => match receive.recv() {
                    Ok(c) => (Some(c), false),
                    Err(_) => return,
                },
            };
            let mut song = false;
            while let Some(command) = next {
                song |= desk.handle(command);
                next = receive.recv_timeout(Duration::from_millis(60)).ok();
            }
            if timed_out {
                desk.check();
                desk.reanchor();
                desk.report(false);
            } else {
                desk.report(song);
            }
        }
    });
    send
}

/// Turns signals from players into commands for the media thread.
fn listen(tell: Sender<Command>, wake: Arc<PulseWake>) {
    let rules = [
        MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .path(PATH)
            .map(|b| b.build()),
        MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.DBus")
            .and_then(|b| b.member("NameOwnerChanged"))
            .and_then(|b| b.arg0ns("org.mpris.MediaPlayer2"))
            .map(|b| b.build()),
    ];
    for rule in rules.into_iter().flatten() {
        let Some(bus) = bus::session() else { return };
        let Ok(signals) = MessageIterator::for_match_rule(rule, &bus, Some(64)) else { continue };
        let tell = tell.clone();
        let wake = wake.clone();
        std::thread::spawn(move || {
            for message in signals.flatten() {
                let header = message.header();
                let member = header.member().map(|m| m.as_str()).unwrap_or_default();
                let number = header.sender().map(|s| number(s.as_str())).unwrap_or_default();
                let command = match member {
                    "NameOwnerChanged" => Some(Command::Sessions),
                    "Seeked" => Some(Command::Refresh(number, What::Time)),
                    "PropertiesChanged" => {
                        let body = message.body();
                        let changed: Option<(String, HashMap<String, OwnedValue>, Vec<String>)> = body.deserialize().ok();
                        changed.map(|(_, changed, _)| {
                            let what = if changed.contains_key("Metadata") {
                                What::Song
                            } else if changed.contains_key("PlaybackStatus") {
                                What::State
                            } else {
                                What::Time
                            };
                            Command::Refresh(number, what)
                        })
                    }
                    _ => None,
                };
                if let Some(command) = command {
                    // A player just changed state or track; read PulseSync now
                    // instead of waiting for its next poll.
                    if matches!(member, "PropertiesChanged" | "Seeked") {
                        wake.notify();
                    }
                    if tell.send(command).is_err() {
                        return;
                    }
                }
            }
        });
    }
}

/// A connection name such as ":1.42" as a number.
fn number(unique: &str) -> usize {
    unique.rsplit('.').next().and_then(|n| n.parse().ok()).unwrap_or(0)
}

/// True for the MPRIS entry of Yandex Music, by its process or identity.
fn is_yandex_service(bus: &Connection, service: &str) -> bool {
    if owner(bus, service).is_some_and(|(pid, _)| {
        exe(pid).is_some_and(|path| path.to_ascii_lowercase().contains("yandexmusic"))
    }) {
        return true;
    }
    bus::proxy(bus, service, PATH, "org.mpris.MediaPlayer2")
        .is_some_and(|p| p.get_property::<String>("Identity").is_ok_and(|id| id.to_ascii_lowercase().contains("yandex")))
}

/// Polls PulseSync's local API and reports only when something changed.
fn poll_pulse(tell: Sender<Command>, wake: Arc<PulseWake>) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_millis(800)))
        .timeout_connect(Some(Duration::from_millis(250)))
        .http_status_as_error(false)
        .user_agent("island-client/1.0")
        .build()
        .into();
    let mut last: Option<Pulse> = None;
    loop {
        let interval = match &last {
            Some(p) if p.playing => Duration::from_millis(900),
            Some(_) => Duration::from_millis(1500),
            None => Duration::from_millis(2000),
        };
        let started = Instant::now();
        let current = read_pulse(&agent);
        let changed = match (&current, &last) {
            (Some(new), Some(old)) => pulse_changed(new, old),
            (Some(_), None) | (None, Some(_)) => true,
            (None, None) => false,
        };
        if changed {
            let mut sent = current.clone();
            if let Some(p) = &mut sent {
                p.at = Instant::now();
            }
            if tell.send(Command::Pulse(current.clone().map(Box::new))).is_err() {
                return;
            }
            last = sent;
        }
        if let Some(rest) = interval.checked_sub(started.elapsed()) {
            // An MPRIS change wakes it early, so play and pause show up at once.
            wake.wait(rest);
        }
    }
}

/// Whether the new reading differs enough from the last one sent to tell the UI.
fn pulse_changed(new: &Pulse, old: &Pulse) -> bool {
    if new.id != old.id
        || new.title != old.title
        || new.artist != old.artist
        || new.art != old.art
        || (new.length - old.length).abs() > 0.5
        || new.playing != old.playing
    {
        return true;
    }
    // PulseSync's position may stand still for a whole song while it plays and
    // catch up only when something changes. The island moves the position on
    // by itself between readings, so only a move of the reading itself counts.
    (new.position - old.position).abs() > 0.25
}

fn read_pulse(agent: &ureq::Agent) -> Option<Pulse> {
    let mut answer = agent.get(PULSE_URL).call().ok()?;
    if !answer.status().is_success() {
        return None;
    }
    let bytes = answer.body_mut().with_config().limit(1 << 20).read_to_vec().ok()?;
    parse_pulse(&bytes)
}

/// Reads `/get_track` from PulseSync. None when no track is there.
fn parse_pulse(bytes: &[u8]) -> Option<Pulse> {
    let all: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let track = all.get("track")?;
    let title = track.get("title")?.as_str()?.trim();
    if title.is_empty() {
        return None;
    }
    let artist = track
        .get("artists")
        .and_then(|a| a.as_array())
        .map(|list| {
            list.iter().filter_map(|a| a.get("name").and_then(|n| n.as_str())).collect::<Vec<_>>().join(", ")
        })
        .unwrap_or_default();
    let cover = track
        .get("coverUri")
        .and_then(|v| v.as_str())
        .or_else(|| track.pointer("/albums/0/coverUri").and_then(|v| v.as_str()))
        .unwrap_or("");
    let art = if cover.is_empty() {
        String::new()
    } else {
        let sized = cover.replace("%%", "400x400");
        if sized.starts_with("http://") || sized.starts_with("https://") { sized } else { format!("https://{sized}") }
    };
    let id = ["realId", "id"]
        .iter()
        .find_map(|key| {
            track.get(*key).and_then(|v| match v {
                serde_json::Value::String(s) => Some(s.clone()),
                serde_json::Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
        })
        .unwrap_or_else(|| title.to_string());
    let length = all
        .pointer("/progress/duration")
        .and_then(|v| v.as_f64())
        .or_else(|| track.get("durationMs").and_then(|v| v.as_f64()).map(|ms| ms / 1000.0))
        .unwrap_or(0.0)
        .max(0.0);
    let position = all.pointer("/progress/position").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0);
    let playing = all
        .get("isPlaying")
        .and_then(|v| v.as_bool())
        .or_else(|| all.get("status").and_then(|v| v.as_str()).map(|s| s.eq_ignore_ascii_case("playing")))
        .unwrap_or(false);
    Some(Pulse { id, title: title.to_string(), artist, art, length, position, playing, at: Instant::now() })
}

/// Every player and the one on show. Lives on the media thread.
struct Desk {
    bus: Connection,
    side: u32,
    browsers: Browsers,
    faces: Faces,
    held: Vec<(String, Held)>,
    pulse: Option<Box<Pulse>>,
    pulse_held: Option<(String, Held)>,
    /// When the players and their clock were last checked from scratch.
    checked: Instant,
    shown: Option<String>,
    wishes: Wishes,
    art: Option<Arc<Art>>,
    art_url: String,
}

/// The pid behind a name on the bus, and the number of its connection.
fn owner(bus: &Connection, service: &str) -> Option<(u32, usize)> {
    let dbus = bus::proxy(bus, "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus")?;
    let unique: String = dbus.call("GetNameOwner", &(service,)).ok()?;
    let pid: u32 = dbus.call("GetConnectionUnixProcessID", &(&unique,)).ok()?;
    Some((pid, number(&unique)))
}

/// Player id from its bus name, without the part that tells runs apart.
pub(crate) fn player_id(service: &str) -> String {
    let name = service.strip_prefix(PREFIX).unwrap_or(service);
    name.split(".instance").next().unwrap_or(name).into()
}

fn players(bus: &Connection) -> Vec<String> {
    let dbus = bus::proxy(bus, "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus");
    let names: Option<Vec<String>> = dbus.and_then(|d| d.call("ListNames", &()).ok());
    let mut all = names.unwrap_or_default();
    // The last of these only repeats what another player says.
    all.retain(|n| n.starts_with(PREFIX) && !n.ends_with(".playerctld"));
    all.sort();
    all
}

impl Desk {
    /// Follows every player that exists now, and only those.
    fn sync(&mut self) {
        let mut old = std::mem::take(&mut self.held);
        for service in players(&self.bus) {
            let Some((pid, number)) = owner(&self.bus, &service) else { continue };
            let base = player_id(&service);
            let mut id = base.clone();
            let mut twin = 1;
            while self.held.iter().any(|(i, _)| *i == id) {
                twin += 1;
                id = format!("{base}.{twin}");
            }
            let before = old.iter().position(|(_, h)| h.service == service).map(|i| old.remove(i).1);
            let (face, yandex) = match &before {
                Some(b) => (b.face.clone(), b.yandex),
                None => self.face(&service, &base, pid),
            };
            let mut held = Held {
                browser: self.browsers.has(&base),
                face,
                number,
                title: before.as_ref().map(|b| b.title.clone()).unwrap_or_default(),
                playing: before.as_ref().is_some_and(|b| b.playing),
                stopped: before.as_ref().and_then(|b| b.stopped),
                since: before.as_ref().and_then(|b| b.since),
                position: 0.0,
                at: Instant::now(),
                yandex,
                service,
            };
            held.look(&self.bus, true);
            if held.yandex {
                held.anchor(&self.bus);
            }
            self.held.push((id, held));
        }
        let gone = |id: &String| !self.held.iter().any(|(i, _)| i == id);
        if self.wishes.clicked.as_ref().is_some_and(gone) {
            self.wishes.clicked = None;
        }
    }

    fn face(&mut self, service: &str, id: &str, pid: u32) -> (Face, bool) {
        let said: Option<(String, String)> = bus::proxy(&self.bus, service, PATH, "org.mpris.MediaPlayer2").map(|p| {
            let get = |name| p.get_property::<String>(name).unwrap_or_default();
            (get("DesktopEntry"), get("Identity"))
        });
        let (entry, name) = said.unwrap_or_default();
        let path = exe(pid);
        let yandex = name.to_ascii_lowercase().contains("yandex")
            || entry.to_ascii_lowercase().contains("yandex")
            || path.as_deref().is_some_and(|p| p.to_ascii_lowercase().contains("yandexmusic"));
        let mut face = self.faces.get(if entry.is_empty() { id } else { &entry }, path.as_deref());
        if !name.is_empty() {
            face.name = name;
        }
        (face, yandex)
    }

    fn yandex_face(&mut self) -> Face {
        let mut face = self.faces.get(PULSE_ID, Some("/opt/yandex-music/yandexmusic"));
        face.name = "Яндекс Музыка".into();
        face
    }

    /// The Yandex Music MPRIS service controls go to while PulseSync speaks for it.
    fn yandex_service(&self) -> Option<String> {
        self.held
            .iter()
            .find(|(_, h)| h.yandex && !h.service.is_empty())
            .map(|(_, h)| h.service.clone())
            .or_else(|| players(&self.bus).into_iter().find(|s| is_yandex_service(&self.bus, s)))
    }

    fn set_pulse(&mut self, pulse: Option<Box<Pulse>>) {
        let Some(p) = pulse else {
            self.pulse = None;
            self.pulse_held = None;
            return;
        };
        let now = Instant::now();
        let face = match self.pulse_held.as_ref() {
            Some((_, h)) => h.face.clone(),
            None => self.yandex_face(),
        };
        let old = self.pulse_held.as_ref().map(|(_, h)| h);
        let playing = p.playing;
        let mut stopped = old.and_then(|h| h.stopped);
        let mut since = old.and_then(|h| h.since);
        match old {
            None => {
                since = Some(now);
                stopped = (!playing).then_some(now);
            }
            Some(h) if h.playing != playing => {
                if playing {
                    if stopped.is_none_or(|s| s.elapsed() > GRACE) {
                        since = Some(now);
                    }
                    stopped = None;
                } else {
                    stopped = Some(now);
                }
            }
            Some(_) => {}
        }
        let title = p.title.clone();
        self.pulse = Some(p);
        self.pulse_held = Some((
            PULSE_ID.to_string(),
            Held {
                service: String::new(),
                number: 0,
                browser: false,
                face,
                title,
                playing,
                stopped,
                since,
                position: 0.0,
                at: now,
                yandex: true,
            },
        ));
    }

    /// Players that can be shown now: MPRIS ones, without a duplicate Yandex
    /// entry while PulseSync speaks for it, plus the synthetic one.
    fn visible(&self) -> Vec<(&String, &Held)> {
        let mut all: Vec<(&String, &Held)> = self
            .held
            .iter()
            .filter(|(_, h)| !(self.pulse_held.is_some() && h.yandex))
            .map(|(id, h)| (id, h))
            .collect();
        if let Some((id, h)) = &self.pulse_held {
            all.push((id, h));
        }
        all
    }

    /// Returns true when the song on show may have changed.
    fn handle(&mut self, command: Command) -> bool {
        match command {
            Command::Pulse(pulse) => {
                self.set_pulse(pulse);
                return true;
            }
            Command::Sessions => {
                self.sync();
                return true;
            }
            Command::Refresh(number, what) => {
                let mut shown = false;
                let bus = &self.bus;
                for (id, held) in self.held.iter_mut().filter(|(_, h)| h.number == number) {
                    if what != What::Time {
                        held.look(bus, what == What::Song);
                    }
                    if held.yandex {
                        // The player itself knows its position best: anchor it
                        // now and let the island count on from there.
                        held.anchor(bus);
                    }
                    shown |= self.shown.as_ref() == Some(id);
                }
                // The synthetic entry follows Yandex's play state at once.
                let yandex = self
                    .held
                    .iter()
                    .find(|(_, h)| h.yandex)
                    .map(|(_, h)| (h.playing, h.stopped, h.since));
                if let (Some((_, pulse)), Some((playing, stopped, since))) = (self.pulse_held.as_mut(), yandex) {
                    pulse.playing = playing;
                    pulse.stopped = stopped;
                    pulse.since = since;
                }
                return what == What::Song && shown;
            }
            Command::Show(id) => {
                self.wishes.touched = None;
                self.wishes.clicked = Some(id);
            }
            Command::ShowNext => {
                let all = self.visible();
                let named: Vec<_> = all.iter().filter(|(_, h)| !h.title.is_empty()).map(|(id, _)| (*id).clone()).collect();
                let at = named.iter().position(|id| Some(id) == self.shown.as_ref()).map_or(0, |i| i + 1);
                self.wishes.touched = None;
                self.wishes.clicked = named.get(at % named.len().max(1)).cloned();
            }
            Command::Favour(id) => {
                let same = self.wishes.favourite.as_ref() == Some(&id);
                self.wishes.favourite = (!same).then_some(id);
                self.wishes.fav_ack.user_rev = self.wishes.fav_ack.user_rev.wrapping_add(1);
            }
            Command::SetFavourite(id, seq) => {
                if seq >= self.wishes.fav_ack.set_seq {
                    self.wishes.favourite = id;
                    self.wishes.fav_ack.set_seq = seq;
                }
            }
            Command::ToggleIn(id) => {
                if id == PULSE_ID && self.pulse_held.is_some() {
                    if let Some(service) = self.yandex_service() {
                        control(&self.bus, &service, Command::Toggle);
                    }
                } else if let Some((_, held)) = self.held.iter().find(|(i, _)| *i == id) {
                    control(&self.bus, &held.service, Command::Toggle);
                }
            }
            command => {
                let Some(id) = self.shown.clone() else { return false };
                if id == PULSE_ID && self.pulse_held.is_some() {
                    if let Some(service) = self.yandex_service() {
                        control(&self.bus, &service, command);
                    }
                    self.wishes.touched = Some((id, Instant::now()));
                } else if let Some((_, held)) = self.held.iter().find(|(i, _)| *i == id) {
                    control(&self.bus, &held.service, command);
                    // Pausing from the island must not swap the player away.
                    self.wishes.touched = Some((id, Instant::now()));
                }
            }
        }
        false
    }

    /// How long to sleep until the next fresh look at Yandex's own position.
    fn beat(&self) -> Option<Duration> {
        let music = self.pulse_held.is_some() || self.held.iter().any(|(_, h)| h.yandex);
        music.then(|| SYNC.saturating_sub(self.checked.elapsed()))
    }

    /// Every few seconds, reads the players and their clock from scratch so a
    /// missed event or a paused track cannot leave the lyrics out of step.
    fn check(&mut self) {
        if self.checked.elapsed() < SYNC {
            return;
        }
        self.checked = Instant::now();
        self.sync();
    }

    /// Takes Yandex Music's position again while it plays. Unlike its playing
    /// status, this keeps up with buffering pauses, so the lyrics stay in step.
    fn reanchor(&mut self) {
        let bus = &self.bus;
        for (_, held) in self.held.iter_mut().filter(|(_, h)| h.yandex && !h.service.is_empty()) {
            held.anchor(bus);
        }
    }

    /// Time until a player that just stopped counts as stopped.
    fn grace(&self) -> Option<Duration> {
        let left = |h: &Held| GRACE.checked_sub(h.stopped?.elapsed());
        self.held
            .iter()
            .map(|(_, h)| h)
            .chain(self.pulse_held.iter().map(|(_, h)| h))
            .filter_map(left)
            .min()
            .map(|d| d + Duration::from_millis(10))
    }

    fn report(&mut self, song: bool) {
        let yandex_seekable = if self.pulse_held.is_some() {
            if let Some(service) = self.yandex_service() {
                match bus::proxy(&self.bus, &service, PATH, PLAYER) {
                    Some(player) => player.get_property::<bool>("CanSeek").unwrap_or(false),
                    None => false,
                }
            } else {
                false
            }
        } else {
            false
        };
        // The player's own position and play state are fresher than PulseSync's.
        let yandex_pos = self
            .held
            .iter()
            .find(|(_, h)| h.yandex && !h.service.is_empty())
            .map(|(_, h)| (h.playing, h.position()));
        let mut all: Vec<(&String, &Held)> = self
            .held
            .iter()
            .filter(|(_, h)| !(self.pulse_held.is_some() && h.yandex))
            .map(|(id, h)| (id, h))
            .collect();
        if let Some((id, h)) = &self.pulse_held {
            all.push((id, h));
        }
        let named: Vec<(&String, &Held)> = all.into_iter().filter(|(_, h)| !h.title.is_empty()).collect();
        let choices: Vec<_> = named
            .iter()
            .map(|(id, h)| Choice {
                id: id.as_str(),
                playing: h.playing || h.stopped.is_some_and(|s| s.elapsed() < GRACE),
                browser: h.browser,
                since: h.since,
            })
            .collect();
        let at = pick(&choices, &self.wishes, self.shown.as_deref());
        let shown = at.map(|i| named[i]);
        let new = shown.map(|(id, _)| (*id).clone());
        let fresh = song || new != self.shown;
        self.shown = new;
        let favourite = self.wishes.favourite.clone();
        let track = shown.and_then(|(id, h)| {
            if id == PULSE_ID && self.pulse_held.is_some() {
                let pulse = self.pulse.as_ref()?;
                if fresh && (pulse.art != self.art_url || self.art.is_none()) {
                    self.art = picture(&pulse.art, self.side).ok().map(Arc::new);
                    self.art_url.clone_from(&pulse.art);
                }
                let (playing, position) = match live::current().filter(|r| live::belongs(r, &pulse.id, &pulse.title)) {
                    Some(reading) => (reading.playing, reading.position),
                    None => match yandex_pos {
                        Some((playing, position)) => (playing, position),
                        None => {
                            let position = pulse.position
                                + if pulse.playing { pulse.at.elapsed().as_secs_f64() } else { 0.0 };
                            (h.playing, position)
                        }
                    },
                };
                let position = if pulse.length > 0.0 { position.min(pulse.length) } else { position };
                return Some(Box::new(Track {
                    title: pulse.title.clone(),
                    artist: pulse.artist.clone(),
                    app: id.clone(),
                    source_id: pulse.id.clone(),
                    playing,
                    seekable: yandex_seekable,
                    length: pulse.length,
                    position,
                    at: Instant::now(),
                    public: true,
                    art: self.art.clone(),
                }));
            }
            let player = bus::proxy(&self.bus, &h.service, PATH, PLAYER)?;
            let song = Song::read(&player)?;
            if fresh && (song.art != self.art_url || self.art.is_none()) {
                self.art = picture(&song.art, self.side).ok().map(Arc::new);
                self.art_url.clone_from(&song.art);
            }
            let position = player.get_property::<i64>("Position").unwrap_or(0).max(0) as f64 / 1e6;
            Some(Box::new(Track {
                title: song.title,
                artist: song.artist,
                app: id.clone(),
                source_id: String::new(),
                playing: h.playing,
                seekable: player.get_property::<bool>("CanSeek").unwrap_or(false),
                length: song.length,
                position,
                at: Instant::now(),
                // Titles of web videos are nobody else's business.
                public: !h.browser || favourite.as_ref() == Some(id),
                art: self.art.clone(),
            }))
        });
        let players = named
            .iter()
            .map(|(id, h)| Player {
                id: (*id).clone(),
                name: h.face.name.clone(),
                icon: h.face.icon.clone(),
                title: h.title.clone(),
                playing: h.playing,
                shown: self.shown.as_ref() == Some(*id),
                favourite: favourite.as_ref() == Some(*id),
            })
            .collect();
        post(Event::Media(track, players, favourite, self.wishes.fav_ack));
    }
}

impl Held {
    /// Reads the player's own position, to count on from locally.
    fn anchor(&mut self, bus: &Connection) {
        let Some(player) = bus::proxy(bus, &self.service, PATH, PLAYER) else { return };
        if let Ok(at) = player.get_property::<i64>("Position") {
            self.position = at.max(0) as f64 / 1e6;
            self.at = Instant::now();
        }
    }

    fn position(&self) -> f64 {
        self.position + if self.playing { self.at.elapsed().as_secs_f64() } else { 0.0 }
    }

    fn look(&mut self, bus: &Connection, song: bool) {
        let Some(player) = bus::proxy(bus, &self.service, PATH, PLAYER) else { return };
        if song {
            if let Some(song) = Song::read(&player) {
                self.title = song.title;
            }
        }
        let playing = player.get_property::<String>("PlaybackStatus").is_ok_and(|s| s == "Playing");
        if playing != self.playing {
            let now = Instant::now();
            if playing {
                // Back within the grace time is still the same run.
                if self.stopped.is_none_or(|s| s.elapsed() > GRACE) {
                    self.since = Some(now);
                }
                self.stopped = None;
            } else {
                self.stopped = Some(now);
            }
            self.playing = playing;
        }
    }
}

/// What a player says about the current song.
#[derive(Default)]
struct Song {
    title: String,
    artist: String,
    /// Address of the artwork.
    art: String,
    /// Seconds.
    length: f64,
    /// The song's own name on the bus, needed to jump within it.
    id: String,
}

impl Song {
    fn read(player: &Proxy) -> Option<Self> {
        let all: HashMap<String, OwnedValue> = player.get_property("Metadata").ok()?;
        let text = |key: &str| all.get(key).and_then(bus::text).unwrap_or_default();
        Some(Self {
            title: text("xesam:title"),
            artist: all.get("xesam:artist").and_then(bus::list).unwrap_or_default(),
            art: text("mpris:artUrl"),
            length: all.get("mpris:length").and_then(bus::number).unwrap_or(0).max(0) as f64 / 1e6,
            id: text("mpris:trackid"),
        })
    }
}

fn control(bus: &Connection, service: &str, command: Command) {
    let Some(player) = bus::proxy(bus, service, PATH, PLAYER) else { return };
    let _ = match command {
        Command::Toggle => player.call_method("PlayPause", &()),
        Command::Next => player.call_method("Next", &()),
        Command::Previous => player.call_method("Previous", &()),
        Command::Seek(to) => {
            let to = (to * 1e6) as i64;
            let id = Song::read(&player).map(|s| s.id).unwrap_or_default();
            match ObjectPath::try_from(id.as_str()) {
                Ok(id) => player.call_method("SetPosition", &(id, to)),
                Err(_) => {
                    let at = player.get_property::<i64>("Position").unwrap_or(0);
                    player.call_method("Seek", &(to - at,))
                }
            }
        }
        _ => return,
    };
}

/// The bus name of the player called `id`.
fn service(bus: &Connection, id: &str) -> Option<String> {
    let base = id.split('.').next().unwrap_or(id);
    let all = players(bus);
    if let Some(found) = all.iter().find(|s| player_id(s) == base) {
        return Some(found.clone());
    }
    if base == PULSE_ID {
        return all.into_iter().find(|s| is_yandex_service(bus, s));
    }
    None
}

/// The process of the player called `id`.
pub fn pid(id: &str) -> Option<u32> {
    let bus = bus::session()?;
    let service = service(&bus, id)?;
    owner(&bus, &service).map(|o| o.0)
}

/// Asks the player called `id` to show itself. False when there is none.
pub fn raise(id: &str) -> bool {
    let Some(bus) = bus::session() else { return false };
    let Some(service) = service(&bus, id) else { return false };
    let player = bus::proxy(&bus, &service, PATH, "org.mpris.MediaPlayer2");
    player.is_some_and(|p| p.call_method("Raise", &()).is_ok())
}

/// The picture behind an address a player gave.
fn picture(url: &str, side: u32) -> Result<Art> {
    let bytes = if let Some(path) = url.strip_prefix("file://") {
        std::fs::read(unescape(path))?
    } else if url.starts_with("https://") || url.starts_with("http://") {
        web::request(url, None)?
    } else {
        return Err(Error::new("no artwork"));
    };
    decode(&bytes, side)
}

/// A path as it was before it went into an address.
fn unescape(path: &str) -> std::path::PathBuf {
    use std::os::unix::ffi::OsStringExt;
    let raw = path.as_bytes();
    let (mut out, mut i) = (vec![], 0);
    while i < raw.len() {
        let code = (raw[i] == b'%')
            .then(|| path.get(i + 1..i + 3))
            .flatten()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match code {
            Some(byte) => (out.push(byte), i += 3),
            None => (out.push(raw[i]), i += 1),
        };
    }
    std::ffi::OsString::from_vec(out).into()
}

/// Decodes at display size, cropped to a centred square.
pub fn decode(bytes: &[u8], side: u32) -> Result<Art> {
    use image::imageops::FilterType;
    let full = image::load_from_memory(bytes).map_err(Error::new)?;
    let square = full.resize_to_fill(side, side, FilterType::CatmullRom).into_rgba8();
    Ok(art(square.into_raw(), side, false))
}

/// Makes `Art` of square RGBA pixels.
pub fn art(mut pixels: Vec<u8>, side: u32, premultiplied: bool) -> Art {
    for p in pixels.chunks_exact_mut(4) {
        p.swap(0, 2);
        if !premultiplied {
            let a = p[3] as u32;
            for c in &mut p[..3] {
                *c = ((*c as u32 * a + 127) / 255) as u8;
            }
        }
    }
    let accent = accent(&pixels);
    Art { pixels, side, accent }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_addresses_are_read() {
        assert_eq!(player_id("org.mpris.MediaPlayer2.firefox.instance_1_23"), "firefox");
        assert_eq!(player_id("org.mpris.MediaPlayer2.spotify"), "spotify");
        assert_eq!(unescape("/a%20b/%E2%99%AA%").to_str(), Some("/a b/\u{266a}%"));
        assert_eq!(number(":1.42"), 42);
    }

    #[test]
    fn pulsesync_track_is_read() {
        let sample = br#"{
            "status": "playing", "isPlaying": true,
            "progress": {"duration": 121.0, "position": 10.5},
            "track": {"realId": "100872954", "title": "Song", "durationMs": 121000,
                "artists": [{"name": "One"}, {"name": "Two"}],
                "coverUri": "avatars.yandex.net/cover/%%"}
        }"#;
        let p = parse_pulse(sample).unwrap();
        assert_eq!((p.id.as_str(), p.title.as_str(), p.artist.as_str()), ("100872954", "Song", "One, Two"));
        assert_eq!(p.art, "https://avatars.yandex.net/cover/400x400");
        assert_eq!((p.length, p.position, p.playing), (121.0, 10.5, true));
        assert!(parse_pulse(br#"{"status":"paused","track":null}"#).is_none());
        // Paused tracks still show, and the track id may be a number.
        let paused = parse_pulse(br#"{"status":"paused","track":{"id":7,"title":"Other"}}"#).unwrap();
        assert_eq!((paused.id.as_str(), paused.playing, paused.length), ("7", false, 0.0));
        assert!(!pulse_changed(&paused, &parse_pulse(br#"{"status":"paused","track":{"id":7,"title":"Other"}}"#).unwrap()));
        // A reading that stands still while the song plays is still the same.
        let playing = parse_pulse(sample).unwrap();
        let mut later = parse_pulse(sample).unwrap();
        assert!(!pulse_changed(&later, &playing));
        later.position = 12.0;
        assert!(pulse_changed(&later, &playing));
        later.position = 10.5;
        later.playing = false;
        assert!(pulse_changed(&later, &playing));
    }
}
