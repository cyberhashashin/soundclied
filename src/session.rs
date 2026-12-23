//! Session persistence: the play queue, position and modes are saved so a new
//! run can pick up where the last one left off (`restore`), and a short
//! "recently played" history is kept (`history`). Stored as JSON under the
//! config directory; a missing or corrupt file simply means "no session".

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::api::{Playlist, Track};
use crate::config::config_dir;
use crate::playback::{PlayerSnapshot, RepeatMode};

/// How many recently-played tracks to keep by default.
pub(crate) const HISTORY_CAP: usize = 50;

/// How many recently opened playlists to keep for the "recent playlists"
/// home tab. This is local history, independent of the SoundCloud API.
pub(crate) const RECENT_PLAYLISTS_CAP: usize = 20;

/// A playlist the user has opened in this app. Stored separately from the
/// playback session so the session saver can never clobber it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentPlaylist {
    pub id: u64,
    pub title: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub artwork_url: Option<String>,
    #[serde(default)]
    pub track_count: u64,
    #[serde(default)]
    pub is_album: bool,
    /// Unix seconds when it was last opened.
    pub opened_at: u64,
}

impl RecentPlaylist {
    pub fn from_playlist(playlist: &Playlist) -> Self {
        Self {
            id: playlist.id,
            title: playlist.title.clone(),
            owner: playlist
                .user
                .as_ref()
                .map(|user| user.username.clone())
                .unwrap_or_default(),
            artwork_url: playlist.artwork_url.clone().or_else(|| {
                playlist
                    .tracks
                    .first()
                    .and_then(|track| track.artwork_url.clone())
            }),
            track_count: playlist.track_count.unwrap_or(playlist.tracks.len() as u64),
            is_album: playlist.is_album,
            opened_at: now_secs(),
        }
    }
}

fn recent_playlists_path() -> PathBuf {
    config_dir().join("recent_playlists.json")
}

/// The recently opened playlists, most recent first.
pub fn recent_playlists() -> Vec<RecentPlaylist> {
    let Ok(raw) = fs::read_to_string(recent_playlists_path()) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Record a playlist as recently opened and persist the list (best-effort).
pub fn remember_playlist(playlist: &Playlist) {
    let mut list = recent_playlists();
    push_recent_playlist(&mut list, playlist, RECENT_PLAYLISTS_CAP);
    let dir = config_dir();
    let _ = fs::create_dir_all(&dir);
    if let Ok(json) = serde_json::to_string_pretty(&list) {
        let _ = fs::write(recent_playlists_path(), json);
    }
}

/// Push a playlist onto a recent list, moving a repeat to the front and
/// capping the length. Pure so ordering/dedup is testable without disk I/O.
pub fn push_recent_playlist(list: &mut Vec<RecentPlaylist>, playlist: &Playlist, cap: usize) {
    if cap == 0 {
        list.clear();
        return;
    }
    if let Some(index) = list.iter().position(|entry| entry.id == playlist.id) {
        list.remove(index);
    }
    list.insert(0, RecentPlaylist::from_playlist(playlist));
    list.truncate(cap);
}

/// One recently-played track.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub id: u64,
    pub title: String,
    pub artist: String,
    /// Unix seconds when it started playing.
    pub played_at: u64,
    /// Track length in ms (absent in older sessions).
    #[serde(default)]
    pub duration: Option<u64>,
}

/// The persisted session.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Session {
    #[serde(default)]
    pub queue: Vec<Track>,
    #[serde(default)]
    pub current: Option<usize>,
    #[serde(default)]
    pub position: f64,
    #[serde(default)]
    pub volume: f64,
    #[serde(default)]
    pub shuffle: bool,
    #[serde(default)]
    pub repeat: RepeatMode,
    #[serde(default)]
    pub history: Vec<HistoryEntry>,
}

pub fn session_path() -> PathBuf {
    config_dir().join("session.json")
}

/// Load the saved session, or `None` when missing/unreadable/corrupt.
pub fn load() -> Option<Session> {
    let raw = fs::read_to_string(session_path()).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Persist the session (best-effort; errors are ignored by callers).
pub fn save(session: &Session) -> std::io::Result<()> {
    let dir = config_dir();
    fs::create_dir_all(&dir)?;
    let json = serde_json::to_string_pretty(session).map_err(std::io::Error::other)?;
    fs::write(session_path(), json)
}

/// Build a session from the current player state, keeping the given history.
pub fn from_snapshot(snapshot: &PlayerSnapshot, history: Vec<HistoryEntry>) -> Session {
    Session {
        queue: snapshot.queue.clone(),
        current: snapshot.queue_index,
        position: snapshot.position,
        volume: snapshot.volume,
        shuffle: snapshot.shuffle,
        repeat: snapshot.repeat,
        history,
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Record a track in the history (most recent first), skipping an immediate
/// repeat of the same track and capping the length at `cap`.
pub fn push_history_capped(history: &mut Vec<HistoryEntry>, track: &Track, cap: usize) {
    if history.first().map(|h| h.id) == Some(track.id) {
        return;
    }
    history.insert(
        0,
        HistoryEntry {
            id: track.id,
            title: track.title.clone(),
            artist: track.artist().to_string(),
            played_at: now_secs(),
            duration: track.duration,
        },
    );
    history.truncate(cap);
}

/// Record a track with the default cap ([settings] `history_cap` overrides
/// this at the call site).
pub fn push_history(history: &mut Vec<HistoryEntry>, track: &Track) {
    push_history_capped(history, track, HISTORY_CAP);
}

/// Remove all history entries and persist the session (best-effort).
pub fn clear_history(session: &mut Session) {
    session.history.clear();
    let _ = save(session);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: u64, title: &str) -> Track {
        Track {
            id,
            title: title.into(),
            ..Default::default()
        }
    }

    #[test]
    fn push_history_dedupes_consecutive_and_caps() {
        let mut history = Vec::new();
        push_history(&mut history, &track(1, "a"));
        push_history(&mut history, &track(1, "a")); // immediate repeat ignored
        assert_eq!(history.len(), 1);
        push_history(&mut history, &track(2, "b"));
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].id, 2, "most recent first");
        for i in 0..(HISTORY_CAP + 10) {
            push_history(&mut history, &track(100 + i as u64, "x"));
        }
        assert_eq!(history.len(), HISTORY_CAP);
    }

    #[test]
    fn push_history_capped_respects_the_setting() {
        // A smaller cap trims an existing history on the next push.
        let mut history = (0..30)
            .map(|i| HistoryEntry {
                id: i,
                title: format!("t{i}"),
                artist: "a".into(),
                played_at: i,
                duration: None,
            })
            .collect::<Vec<_>>();
        push_history_capped(&mut history, &track(999, "new"), 10);
        assert_eq!(history.len(), 10, "shrinking cap trims old entries");
        assert_eq!(history[0].id, 999, "the new track leads");
        // Zero cap: history is recorded nowhere.
        push_history_capped(&mut history, &track(1000, "gone"), 0);
        assert!(history.is_empty(), "cap 0 drops everything");
    }

    #[test]
    fn clear_history_empties() {
        let mut session = Session {
            history: vec![HistoryEntry {
                id: 7,
                title: "t".into(),
                artist: "a".into(),
                played_at: 1,
                duration: None,
            }],
            ..Default::default()
        };
        clear_history(&mut session);
        assert!(session.history.is_empty());
    }

    fn playlist(id: u64, title: &str) -> Playlist {
        Playlist {
            id,
            title: title.into(),
            user: Some(crate::api::User {
                username: "owner".into(),
                ..Default::default()
            }),
            artwork_url: Some(format!("https://example.test/{id}.jpg")),
            track_count: Some(12),
            ..Default::default()
        }
    }

    #[test]
    fn recent_playlists_dedupe_move_to_front_and_cap() {
        let mut list = Vec::new();
        push_recent_playlist(&mut list, &playlist(1, "one"), 3);
        push_recent_playlist(&mut list, &playlist(2, "two"), 3);
        push_recent_playlist(&mut list, &playlist(1, "one again"), 3);
        assert_eq!(list.len(), 2, "repeat replaced, not duplicated");
        assert_eq!(list[0].id, 1, "repeat moves to the front");
        assert_eq!(list[0].title, "one again");
        assert_eq!(list[0].owner, "owner");
        assert_eq!(list[0].track_count, 12);
        assert!(list[0].artwork_url.as_deref().unwrap().contains("1.jpg"));

        for id in 3..=8 {
            push_recent_playlist(&mut list, &playlist(id, "x"), 3);
        }
        assert_eq!(list.len(), 3, "capped");
        assert_eq!(list[0].id, 8);

        // Cap 0 drops everything.
        push_recent_playlist(&mut list, &playlist(99, "gone"), 0);
        assert!(list.is_empty());
    }

    #[test]
    fn session_roundtrips_through_json() {
        let session = Session {
            queue: vec![track(7, "lady brown")],
            current: Some(0),
            position: 42.0,
            volume: 50.0,
            shuffle: true,
            repeat: RepeatMode::All,
            history: vec![HistoryEntry {
                id: 7,
                title: "lady brown".into(),
                artist: "Nujabes".into(),
                played_at: 123,
                duration: None,
            }],
        };
        let json = serde_json::to_string(&session).unwrap();
        let back: Session = serde_json::from_str(&json).unwrap();
        assert_eq!(back.queue.len(), 1);
        assert_eq!(back.current, Some(0));
        assert_eq!(back.position, 42.0);
        assert!(back.shuffle);
        assert_eq!(back.repeat, RepeatMode::All);
        assert_eq!(back.history.len(), 1);
    }

    #[test]
    fn empty_json_is_a_valid_default_session() {
        let session: Session = serde_json::from_str("{}").unwrap();
        assert!(session.queue.is_empty());
        assert_eq!(session.repeat, RepeatMode::Off);
    }
}
