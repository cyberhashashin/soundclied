//! Queue and playback orchestration: ties the api client, the ad filter and
//! the mpv controller together so the UI only deals with high-level actions.

use std::time::Duration;

use tokio::sync::{mpsc, watch};

use crate::adblock::{self, Playability};
use crate::api::{ApiError, Client, Track};
#[cfg(any(target_os = "macos", windows))]
use crate::drm::{DrmCommand, DrmEvent, DrmPlayer};
use crate::player::{MpvPlayer, PlayerError, PlayerEvent};
use thiserror::Error;

/// How to get mpv on this platform, for the "mpv unavailable" message.
const MPV_INSTALL: &str = if cfg!(windows) {
    "winget install shinchiro.mpv (or scoop install extras/mpv)"
} else if cfg!(target_os = "macos") {
    "brew install mpv"
} else {
    "your package manager (apt/dnf/pacman install mpv)"
};

/// An ordered list of tracks with a cursor.
#[derive(Debug, Clone, Default)]
pub struct Queue {
    pub tracks: Vec<Track>,
    pub current: Option<usize>,
}

impl Queue {
    pub fn new(tracks: Vec<Track>) -> Self {
        Self {
            tracks,
            current: None,
        }
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn current_track(&self) -> Option<&Track> {
        self.current.and_then(|i| self.tracks.get(i))
    }

    pub fn next_index(&self) -> Option<usize> {
        let current = self.current?;
        let next = current + 1;
        (next < self.tracks.len()).then_some(next)
    }

    pub fn prev_index(&self) -> Option<usize> {
        let current = self.current?;
        current.checked_sub(1)
    }

    /// Move the cursor to `index`; returns the track when in bounds.
    pub fn jump(&mut self, index: usize) -> Option<&Track> {
        if index < self.tracks.len() {
            self.current = Some(index);
            self.tracks.get(index)
        } else {
            None
        }
    }
}

/// Queue repeat mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepeatMode {
    /// Stop at the end of the queue.
    #[default]
    Off,
    /// Loop back to the start when the queue ends.
    All,
    /// Repeat the current track.
    One,
}

impl RepeatMode {
    /// Off → All → One → Off.
    pub fn cycle(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::All => "all",
            Self::One => "one",
        }
    }
}

/// Remove `index` from the queue, keeping the cursor and the shuffle bag
/// consistent. Returns whether the removed entry was the current track (the
/// caller must then re-play the new cursor). Pure helper, unit-testable.
fn remove_from_queue(queue: &mut Queue, shuffle_bag: &mut Vec<usize>, index: usize) -> bool {
    if index >= queue.tracks.len() {
        return false;
    }
    let was_current = queue.current == Some(index);
    queue.tracks.remove(index);
    // Keep the shuffle bag valid: drop the removed index, shift the rest.
    shuffle_bag.retain(|i| *i != index);
    for i in shuffle_bag.iter_mut() {
        if *i > index {
            *i -= 1;
        }
    }
    match queue.current {
        Some(current) if current > index => queue.current = Some(current - 1),
        Some(current) if current == index => {
            if queue.is_empty() {
                queue.current = None;
            } else {
                // Keep the cursor in bounds; the caller re-plays it.
                queue.current = Some(current.min(queue.tracks.len() - 1));
            }
        }
        _ => {}
    }
    was_current
}

/// A shuffled list of every queue index except `current` (so the current
/// track isn't immediately replayed). Pure helper, unit-testable.
fn shuffled_indices(len: usize, current: Option<usize>) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..len).filter(|i| Some(*i) != current).collect();
    crate::rng::Rng::from_entropy().shuffle(&mut indices);
    indices
}

#[derive(Debug, Error)]
pub enum PlaybackError {
    #[error(transparent)]
    Player(#[from] PlayerError),
    #[error(transparent)]
    Api(#[from] ApiError),
    #[cfg(any(target_os = "macos", windows))]
    #[error("DRM player: {0}")]
    Drm(String),
}

/// A track that was skipped, with the human-readable reason.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SkipNote {
    pub id: u64,
    pub title: String,
    pub reason: String,
}

/// High-level playback state used by the shell.
pub struct Playback {
    pub player: MpvPlayer,
    pub queue: Queue,
    pub client: Client,
    pub volume: f64,
    pub playing: bool,
    pub paused: bool,
    /// Human-readable status for the status bar (skips, errors, now playing).
    pub status: String,
    /// Every entry skipped during the last play attempt, in order.
    pub skipped: Vec<SkipNote>,
    /// Most recent position/duration, updated from player events.
    pub position: f64,
    pub duration: f64,
    /// Advance through the queue in random order.
    pub shuffle: bool,
    /// Repeat behavior at the end of the queue / current track.
    pub repeat: RepeatMode,
    /// Remaining indices to play in shuffle mode (a "bag" so each track plays
    /// once before any repeats).
    shuffle_bag: Vec<usize>,
    /// Whether the current track was already re-resolved once after a stream
    /// failure (signed URLs expire; one fresh retry is worth trying).
    retried_current: bool,
    /// Lazily started system-DRM player for DRM-only tracks (FairPlay helper
    /// on macOS, PlayReady on Windows).
    #[cfg(any(target_os = "macos", windows))]
    drm: Option<DrmPlayer>,
    /// Whether the current track is playing through the DRM player
    /// rather than mpv.
    #[cfg(any(target_os = "macos", windows))]
    drm_active: bool,
}

impl Playback {
    pub fn new(player: MpvPlayer, client: Client, tracks: Vec<Track>, volume: f64) -> Self {
        Self {
            player,
            queue: Queue::new(tracks),
            client,
            volume: volume.clamp(0.0, 130.0),
            playing: false,
            paused: false,
            status: String::new(),
            skipped: Vec::new(),
            position: 0.0,
            duration: 0.0,
            shuffle: false,
            repeat: RepeatMode::Off,
            shuffle_bag: Vec::new(),
            retried_current: false,
            #[cfg(any(target_os = "macos", windows))]
            drm: None,
            #[cfg(any(target_os = "macos", windows))]
            drm_active: false,
        }
    }

    pub fn current_track(&self) -> Option<&Track> {
        self.queue.current_track()
    }

    /// Play from `start`, skipping statically-unplayable tracks and streams
    /// that fail to resolve (DRM, region, dead media). Returns whether
    /// playback started.
    pub async fn play_index(&mut self, start: usize) -> Result<bool, PlaybackError> {
        self.play_from(start, false).await
    }

    /// [`Self::play_index`], searching backwards past unplayable tracks when
    /// `backward` (going to the previous song must not land forward again).
    async fn play_from(&mut self, start: usize, backward: bool) -> Result<bool, PlaybackError> {
        self.skipped.clear();
        let order: Vec<usize> = if backward {
            (0..=start.min(self.queue.len().saturating_sub(1)))
                .rev()
                .take(self.queue.len())
                .collect()
        } else {
            (start..self.queue.len()).collect()
        };
        for index in order {
            let track = self.queue.tracks[index].clone();

            if let Playability::Skip(reason) = adblock::classify(&track) {
                #[cfg(any(target_os = "macos", windows))]
                if reason == crate::adblock::SkipReason::DrmOnly {
                    match self.play_drm(&track, index).await {
                        Ok(true) => return Ok(true),
                        Ok(false) => continue,
                        Err(err) => return Err(err),
                    }
                }
                self.status = format!("skipped “{}”: {}", track.title, reason.label());
                self.skipped.push(SkipNote {
                    id: track.id,
                    title: track.title.clone(),
                    reason: reason.label().to_string(),
                });
                continue;
            }

            // macOS/Windows: route a DRM-only track to the system DRM before asking
            // api-v2 for a plain stream (which can only fail).
            #[cfg(any(target_os = "macos", windows))]
            if matches!(
                adblock::classify(&track),
                Playability::Skip(crate::adblock::SkipReason::DrmOnly)
            ) {
                match self.play_drm(&track, index).await {
                    Ok(true) => return Ok(true),
                    Ok(false) => continue,
                    Err(err) => return Err(err),
                }
            }

            match self.client.stream_url(&track).await {
                Ok(url) => {
                    #[cfg(any(target_os = "macos", windows))]
                    self.stop_drm();
                    self.player.load(&url)?;
                    self.player.set_volume(self.volume)?;
                    self.queue.current = Some(index);
                    self.position = 0.0;
                    self.duration = 0.0;
                    self.retried_current = false;
                    self.status = format!("playing {} — {}", track.title, track.artist());
                    return Ok(true);
                }
                Err(ApiError::Unplayable { reason, .. }) => {
                    #[cfg(any(target_os = "macos", windows))]
                    if matches!(
                        adblock::classify(&track),
                        Playability::Skip(crate::adblock::SkipReason::DrmOnly)
                    ) {
                        match self.play_drm(&track, index).await {
                            Ok(true) => return Ok(true),
                            Ok(false) => continue,
                            Err(err) => return Err(err),
                        }
                    }
                    self.status = format!(
                        "skipped “{}”: {reason} — press o to play it in your browser, or A for an alternate upload",
                        track.title
                    );
                    self.skipped.push(SkipNote {
                        id: track.id,
                        title: track.title.clone(),
                        reason,
                    });
                }
                Err(err) => return Err(err.into()),
            }
        }

        self.queue.current = None;
        self.playing = false;
        self.status = "end of queue".into();
        Ok(false)
    }

    /// Attempt a track even if the static ad filter would skip it. Used by
    /// the `F` key / Enter on a marked entry; the runtime resolution still
    /// decides and reports a clear error when the stream cannot be built.
    pub async fn force_play(&mut self, track: Track) -> Result<bool, PlaybackError> {
        self.skipped.clear();
        #[cfg(any(target_os = "macos", windows))]
        if matches!(
            adblock::classify(&track),
            Playability::Skip(crate::adblock::SkipReason::DrmOnly)
        ) {
            let index = match self.queue.tracks.iter().position(|t| t.id == track.id) {
                Some(index) => index,
                None => {
                    self.queue = Queue::new(vec![track.clone()]);
                    0
                }
            };
            return self.play_drm(&track, index).await;
        }
        match self.client.stream_url(&track).await {
            Ok(url) => {
                #[cfg(any(target_os = "macos", windows))]
                self.stop_drm();
                self.player.load(&url)?;
                self.player.set_volume(self.volume)?;
                let index = self.queue.tracks.iter().position(|t| t.id == track.id);
                match index {
                    Some(index) => self.queue.current = Some(index),
                    None => {
                        self.queue = Queue::new(vec![track.clone()]);
                        self.queue.current = Some(0);
                    }
                }
                self.position = 0.0;
                self.duration = 0.0;
                self.retried_current = false;
                self.status = format!("playing (forced) {} — {}", track.title, track.artist());
                Ok(true)
            }
            Err(ApiError::Unplayable { reason, .. }) => {
                self.playing = false;
                self.status = format!(
                    "“{}” really is unplayable: {reason} — press o to play it in your browser, or A for an alternate upload",
                    track.title
                );
                self.skipped.push(SkipNote {
                    id: track.id,
                    title: track.title.clone(),
                    reason,
                });
                Ok(false)
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Advance to the next track (auto-advance uses this too), honoring
    /// shuffle and repeat.
    pub async fn next(&mut self) -> Result<bool, PlaybackError> {
        if self.repeat == RepeatMode::One
            && let Some(index) = self.queue.current
        {
            return self.play_index(index).await;
        }
        let index = if self.shuffle {
            self.next_shuffle_index()
        } else {
            self.queue
                .next_index()
                .or_else(|| (self.repeat == RepeatMode::All && !self.queue.is_empty()).then_some(0))
        };
        let Some(index) = index else {
            self.playing = false;
            self.status = "end of queue".into();
            return Ok(false);
        };
        self.play_index(index).await
    }

    /// Next index in shuffle mode, drawn from a bag of remaining indices so
    /// every track plays once before any repeats. Refills when the bag empties.
    fn next_shuffle_index(&mut self) -> Option<usize> {
        if self.queue.is_empty() {
            return None;
        }
        if self.shuffle_bag.is_empty() {
            let current = self.queue.current;
            let indices = shuffled_indices(self.queue.len(), current);
            if indices.is_empty() {
                return current; // single-track queue: replay it
            }
            self.shuffle_bag = indices;
        }
        self.shuffle_bag.pop()
    }

    /// Insert a track to play right after the current one without interrupting
    /// playback. Starts playback if nothing is playing.
    pub async fn play_next(&mut self, track: Track) -> Result<bool, PlaybackError> {
        let insert_at = self.queue.current.map(|i| i + 1).unwrap_or(0);
        self.queue.tracks.insert(insert_at, track);
        // Keep shuffle indices valid after the insert, and make this track next.
        for i in self.shuffle_bag.iter_mut() {
            if *i >= insert_at {
                *i += 1;
            }
        }
        if self.shuffle {
            self.shuffle_bag.push(insert_at);
        }
        if self.queue.current.is_none() {
            return self.play_index(insert_at).await;
        }
        Ok(false)
    }

    /// Append a track to the end of the queue. Starts playback if idle.
    pub async fn enqueue(&mut self, track: Track) -> Result<bool, PlaybackError> {
        let was_idle = self.queue.current.is_none();
        self.queue.tracks.push(track);
        if was_idle {
            return self.play_index(self.queue.tracks.len() - 1).await;
        }
        Ok(false)
    }

    /// Go back to the previous song in the queue (the first song restarts,
    /// or wraps to the last with repeat all). Always the previous song: a
    /// "restart if past 3 s" rule made ⏮ only ever restart DRM tracks, which
    /// take longer than that to start.
    pub async fn previous(&mut self) -> Result<bool, PlaybackError> {
        if self.queue.is_empty() {
            return Ok(false);
        }
        let Some(current) = self.queue.current else {
            return self.play_index(0).await;
        };
        match self.queue.prev_index() {
            Some(index) => self.play_from(index, true).await,
            None if self.repeat == RepeatMode::All && self.queue.len() > 1 => {
                self.play_from(self.queue.len() - 1, true).await
            }
            None => self.play_index(current).await,
        }
    }

    pub fn toggle_pause(&mut self) -> Result<(), PlaybackError> {
        #[cfg(any(target_os = "macos", windows))]
        if self.drm_active {
            let paused = self.paused;
            let helper = self
                .drm
                .as_mut()
                .ok_or_else(|| PlaybackError::Drm("helper gone".into()))?;
            let command = if paused {
                DrmCommand::Play
            } else {
                DrmCommand::Pause
            };
            helper.send(&command).map_err(PlaybackError::Drm)?;
            self.paused = !paused;
            return Ok(());
        }
        self.player.toggle_pause()?;
        Ok(())
    }

    pub fn seek_relative(&mut self, seconds: f64) -> Result<(), PlaybackError> {
        #[cfg(any(target_os = "macos", windows))]
        if self.drm_active {
            let target = (self.position + seconds).max(0.0);
            let helper = self
                .drm
                .as_mut()
                .ok_or_else(|| PlaybackError::Drm("helper gone".into()))?;
            helper
                .send(&DrmCommand::Seek {
                    ms: (target * 1000.0) as u64,
                })
                .map_err(PlaybackError::Drm)?;
            return Ok(());
        }
        self.player.seek_relative(seconds)?;
        Ok(())
    }

    /// Seek to an absolute position in seconds.
    pub fn seek_absolute(&mut self, seconds: f64) -> Result<(), PlaybackError> {
        let target = seconds.max(0.0);
        #[cfg(any(target_os = "macos", windows))]
        if self.drm_active {
            let helper = self
                .drm
                .as_mut()
                .ok_or_else(|| PlaybackError::Drm("helper gone".into()))?;
            helper
                .send(&DrmCommand::Seek {
                    ms: (target * 1000.0) as u64,
                })
                .map_err(PlaybackError::Drm)?;
            self.position = target;
            return Ok(());
        }
        self.player.seek_absolute(target)?;
        self.position = target;
        Ok(())
    }

    /// Remove a queue entry without interrupting playback. Removing the
    /// current track advances to the next one (or stops when the queue is
    /// empty). Returns whether the removed entry was the current track.
    pub fn remove_at(&mut self, index: usize) -> bool {
        remove_from_queue(&mut self.queue, &mut self.shuffle_bag, index)
    }

    /// Drop the whole queue and stop playback.
    pub fn clear_queue(&mut self) {
        self.queue = Queue::new(Vec::new());
        self.shuffle_bag.clear();
        self.playing = false;
        self.paused = false;
        self.position = 0.0;
        self.duration = 0.0;
        self.status = "queue cleared".into();
        let _ = self.player.stop();
        #[cfg(any(target_os = "macos", windows))]
        self.stop_drm();
    }

    /// Adjust volume by `delta` mpv units, clamped to 0..=130.
    pub fn adjust_volume(&mut self, delta: f64) -> Result<f64, PlaybackError> {
        self.volume = (self.volume + delta).clamp(0.0, 130.0);
        self.apply_volume()?;
        Ok(self.volume)
    }

    pub fn set_volume(&mut self, volume: f64) -> Result<f64, PlaybackError> {
        self.volume = volume.clamp(0.0, 130.0);
        self.apply_volume()?;
        Ok(self.volume)
    }

    fn apply_volume(&mut self) -> Result<(), PlaybackError> {
        #[cfg(any(target_os = "macos", windows))]
        if self.drm_active {
            let value = self.volume.clamp(0.0, 100.0);
            let helper = self
                .drm
                .as_mut()
                .ok_or_else(|| PlaybackError::Drm("helper gone".into()))?;
            helper
                .send(&DrmCommand::Volume { value })
                .map_err(PlaybackError::Drm)?;
            return Ok(());
        }
        self.player.set_volume(self.volume)?;
        Ok(())
    }

    /// Feed a player event into the state machine. Returns whether a new
    /// track auto-started.
    pub async fn handle_event(&mut self, event: PlayerEvent) -> Result<bool, PlaybackError> {
        #[cfg(any(target_os = "macos", windows))]
        if self.drm_active {
            // mpv was stopped for this track; ignore its trailing events.
            return Ok(false);
        }
        match event {
            PlayerEvent::FileLoaded => {
                self.playing = true;
                self.paused = false;
                Ok(false)
            }
            PlayerEvent::EndOfFile => {
                self.playing = false;
                self.next().await
            }
            PlayerEvent::Failed(reason) => {
                // The stream died mid-flight (expired signed URL, network
                // hiccup, server-side block). A signed URL that expired while
                // paused is the common case, so re-resolve once before
                // giving up on the track.
                self.playing = false;
                if !self.retried_current
                    && let Some(track) = self.queue.current_track().cloned()
                    && let Ok(url) = self.client.stream_url(&track).await
                {
                    self.retried_current = true;
                    self.player.load(&url)?;
                    self.status = format!("reloading “{}” with a fresh stream URL…", track.title);
                    return Ok(true);
                }
                if let Some(track) = self.queue.current_track() {
                    let note = SkipNote {
                        id: track.id,
                        title: track.title.clone(),
                        reason: format!("stream failed ({reason})"),
                    };
                    self.status = format!("skipping “{}”: {}", note.title, note.reason);
                    self.skipped.push(note);
                } else {
                    self.status = format!("stream failed ({reason})");
                }
                self.next().await
            }
            PlayerEvent::PauseChanged(paused) => {
                self.paused = paused;
                Ok(false)
            }
            PlayerEvent::PositionChanged(position) => {
                self.position = position;
                Ok(false)
            }
            PlayerEvent::DurationChanged(duration) => {
                self.duration = duration;
                Ok(false)
            }
            PlayerEvent::VolumeChanged(volume) => {
                self.volume = volume;
                Ok(false)
            }
            PlayerEvent::Exited => {
                self.playing = false;
                self.status = "mpv exited".into();
                Ok(false)
            }
        }
    }

    /// What the DRM player needs to load `track`: FairPlay's playlist and
    /// `skd://` asset id on macOS.
    #[cfg(target_os = "macos")]
    async fn drm_load(client: &Client, track: &Track) -> Result<DrmCommand, ApiError> {
        let source = client.fairplay_source(track).await?;
        Ok(DrmCommand::Load {
            playlist: source.playlist_url,
            asset_id: Some(source.asset_id),
            license_token: None,
            autoplay: true,
        })
    }

    /// What the DRM player needs to load `track`: the PlayReady-capable
    /// playlist and its license token on Windows.
    #[cfg(windows)]
    async fn drm_load(client: &Client, track: &Track) -> Result<DrmCommand, ApiError> {
        let source = client.playready_source(track).await?;
        Ok(DrmCommand::Load {
            playlist: source.playlist_url,
            asset_id: None,
            license_token: source.license_token,
            autoplay: true,
        })
    }

    /// Start (or switch to) the system-DRM player for a DRM-gated track.
    #[cfg(any(target_os = "macos", windows))]
    async fn play_drm(&mut self, track: &Track, index: usize) -> Result<bool, PlaybackError> {
        let load = match Self::drm_load(&self.client, track).await {
            Ok(load) => load,
            Err(ApiError::Unplayable { reason, .. }) => {
                self.status = format!("skipped “{}”: {reason}", track.title);
                self.skipped.push(SkipNote {
                    id: track.id,
                    title: track.title.clone(),
                    reason,
                });
                return Ok(false);
            }
            Err(err) => return Err(err.into()),
        };

        if self.drm.is_none() {
            match DrmPlayer::spawn() {
                Ok(helper) => self.drm = Some(helper),
                Err(err) => {
                    self.status = format!("{} unavailable: {err} — press o or A", crate::drm::NAME);
                    self.skipped.push(SkipNote {
                        id: track.id,
                        title: track.title.clone(),
                        reason: err,
                    });
                    return Ok(false);
                }
            }
        }

        self.player.stop()?;
        let volume = self.volume.clamp(0.0, 100.0);
        let helper = self.drm.as_mut().expect("helper just spawned");
        helper.send(&load).map_err(PlaybackError::Drm)?;
        helper
            .send(&DrmCommand::Volume { value: volume })
            .map_err(PlaybackError::Drm)?;

        self.queue.current = Some(index);
        self.position = 0.0;
        // Until the DRM player reports the real length.
        self.duration = track.duration.unwrap_or(0) as f64 / 1000.0;
        self.playing = true;
        self.paused = false;
        self.drm_active = true;
        self.retried_current = false;
        self.status = format!(
            "playing ({}) {} — {}",
            crate::drm::NAME,
            track.title,
            track.artist()
        );
        Ok(true)
    }

    /// Drive the DRM player from its queued events. Called from the
    /// playback task's ticker; may auto-advance the queue.
    #[cfg(any(target_os = "macos", windows))]
    pub async fn poll_drm(&mut self) -> Result<bool, PlaybackError> {
        if !self.drm_active {
            return Ok(false);
        }
        while let Some(event) = self.drm.as_ref().and_then(DrmPlayer::try_recv) {
            match event {
                DrmEvent::Position {
                    ms,
                    duration_ms,
                    paused,
                } => {
                    self.position = ms.max(0) as f64 / 1000.0;
                    if let Some(duration) = duration_ms {
                        self.duration = duration.max(0) as f64 / 1000.0;
                    }
                    self.paused = paused;
                    self.playing = !paused;
                }
                DrmEvent::State { paused } => {
                    self.paused = paused;
                    self.playing = !paused;
                }
                DrmEvent::Ended => {
                    self.drm_active = false;
                    self.playing = false;
                    return self.next().await;
                }
                DrmEvent::Error { message } => {
                    self.drm_active = false;
                    self.playing = false;
                    let (id, title) = self
                        .queue
                        .current_track()
                        .map(|track| (track.id, track.title.clone()))
                        .unwrap_or((0, String::new()));
                    self.status = format!("{} failed for “{title}”: {message}", crate::drm::NAME);
                    self.skipped.push(SkipNote {
                        id,
                        title,
                        reason: message,
                    });
                    return self.next().await;
                }
                DrmEvent::Ready | DrmEvent::Loaded | DrmEvent::Key { .. } => {}
            }
        }

        // The helper should only exit on Quit, which flips drm_active
        // first. Anything else is a crash; report it and move on.
        let exited = self
            .drm
            .as_mut()
            .map(DrmPlayer::has_exited)
            .unwrap_or(false);
        if exited {
            self.drm_active = false;
            self.playing = false;
            let (id, title) = self
                .queue
                .current_track()
                .map(|track| (track.id, track.title.clone()))
                .unwrap_or((0, String::new()));
            self.status = format!("{} player exited while playing “{title}”", crate::drm::NAME);
            self.skipped.push(SkipNote {
                id,
                title,
                reason: format!("{} player exited", crate::drm::NAME),
            });
            return self.next().await;
        }
        Ok(false)
    }

    #[cfg(any(target_os = "macos", windows))]
    fn stop_drm(&mut self) {
        // Drop the helper (Quit + kill in Drop) so no ~57 MB process lingers
        // while mpv plays. The next DRM track respawns it in well under a
        // second.
        if let Some(mut helper) = self.drm.take() {
            let _ = helper.send(&DrmCommand::Quit);
        }
        self.drm_active = false;
    }

    /// Cheap clone of the state the UI needs to draw.
    pub fn snapshot(&self) -> PlayerSnapshot {
        PlayerSnapshot {
            now_playing: self.queue.current_track().cloned(),
            playing: self.playing,
            paused: self.paused,
            position: self.position,
            duration: self.duration,
            volume: self.volume,
            status: self.status.clone(),
            queue: self.queue.tracks.clone(),
            queue_index: self.queue.current,
            skipped: self.skipped.clone(),
            shuffle: self.shuffle,
            repeat: self.repeat,
        }
    }
}

/// Everything the UI needs to draw the player, cheaply clonable.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PlayerSnapshot {
    pub now_playing: Option<Track>,
    pub playing: bool,
    pub paused: bool,
    pub position: f64,
    pub duration: f64,
    pub volume: f64,
    pub status: String,
    pub queue: Vec<Track>,
    pub queue_index: Option<usize>,
    pub skipped: Vec<SkipNote>,
    pub shuffle: bool,
    pub repeat: RepeatMode,
}

/// Commands accepted by the background playback task.
#[derive(Debug, Clone)]
pub enum PlaybackCmd {
    /// Replace the queue and start playing at `start`.
    SetQueue {
        tracks: Vec<Track>,
        start: usize,
    },
    /// Play a track even if the static filter marks it unplayable.
    ForcePlay(Box<Track>),
    Next,
    Previous,
    TogglePause,
    SeekRelative(f64),
    /// Seek to an absolute position in seconds.
    SeekAbsolute(f64),
    /// Remove a queue entry; advances when the current track is removed.
    RemoveAt(usize),
    /// Drop the whole queue and stop.
    ClearQueue,
    SetVolume(f64),
    AdjustVolume(f64),
    /// Turn shuffle on/off.
    SetShuffle(bool),
    /// Set the repeat mode.
    SetRepeat(RepeatMode),
    /// Insert a track to play right after the current one.
    PlayNext(Box<Track>),
    /// Append a track to the end of the queue.
    Enqueue(Box<Track>),
}

/// UI-side handle to the playback task. Sending never blocks; state is read
/// from a watch channel updated by the task. Cheap to clone.
#[derive(Clone)]
pub struct PlaybackHandle {
    cmd_tx: mpsc::UnboundedSender<PlaybackCmd>,
    snapshot_rx: watch::Receiver<PlayerSnapshot>,
}

impl PlaybackHandle {
    /// Start the background task. mpv itself is spawned lazily on the first
    /// playback command, so browsing works without mpv installed.
    pub fn spawn(client: Client, volume: f64) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (snapshot_tx, snapshot_rx) = watch::channel(PlayerSnapshot::default());
        tokio::spawn(playback_task(client, volume, cmd_rx, snapshot_tx));
        Self {
            cmd_tx,
            snapshot_rx,
        }
    }

    pub fn send(&self, cmd: PlaybackCmd) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn snapshot(&self) -> PlayerSnapshot {
        self.snapshot_rx.borrow().clone()
    }
}

async fn playback_task(
    client: Client,
    initial_volume: f64,
    mut cmd_rx: mpsc::UnboundedReceiver<PlaybackCmd>,
    snapshot_tx: watch::Sender<PlayerSnapshot>,
) {
    let mut playback: Option<Playback> = None;
    let mut volume = initial_volume;
    // Modes set before mpv starts (session restore, the player bar) are kept
    // here and applied when it does, instead of being dropped.
    let mut modes = (false, RepeatMode::Off);
    let mut startup_status = String::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(150));

    loop {
        let event_fut = async {
            match playback.as_mut() {
                Some(pb) => pb.player.recv().await,
                None => std::future::pending().await,
            }
        };

        tokio::select! {
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { break };
                match cmd {
                    PlaybackCmd::SetQueue { tracks, start } => {
                        ensure_player(&mut playback, &client, volume, modes, &mut startup_status).await;
                        if let Some(pb) = playback.as_mut() {
                            pb.queue = Queue::new(tracks);
                            pb.shuffle_bag.clear();
                            let _ = pb.play_index(start).await;
                        }
                    }
                    PlaybackCmd::ForcePlay(track) => {
                        ensure_player(&mut playback, &client, volume, modes, &mut startup_status).await;
                        if let Some(pb) = playback.as_mut() {
                            let _ = pb.force_play(*track).await;
                        }
                    }
                    PlaybackCmd::Next => {
                        if let Some(pb) = playback.as_mut() {
                            let _ = pb.next().await;
                        }
                    }
                    PlaybackCmd::Previous => {
                        if let Some(pb) = playback.as_mut() {
                            let _ = pb.previous().await;
                        }
                    }
                    PlaybackCmd::TogglePause => {
                        if let Some(pb) = playback.as_mut() {
                            let _ = pb.toggle_pause();
                        }
                    }
                    PlaybackCmd::SeekRelative(seconds) => {
                        if let Some(pb) = playback.as_mut() {
                            let _ = pb.seek_relative(seconds);
                        }
                    }
                    PlaybackCmd::SeekAbsolute(seconds) => {
                        if let Some(pb) = playback.as_mut() {
                            let _ = pb.seek_absolute(seconds);
                        }
                    }
                    PlaybackCmd::RemoveAt(index) => {
                        if let Some(pb) = playback.as_mut() {
                            let was_current = pb.remove_at(index);
                            if was_current {
                                if let Some(current) = pb.queue.current {
                                    let _ = pb.play_index(current).await;
                                } else {
                                    pb.playing = false;
                                    let _ = pb.player.stop();
                                    #[cfg(any(target_os = "macos", windows))]
                                    pb.stop_drm();
                                    pb.status = "end of queue".into();
                                }
                            }
                        }
                    }
                    PlaybackCmd::ClearQueue => {
                        if let Some(pb) = playback.as_mut() {
                            pb.clear_queue();
                        }
                    }
                    PlaybackCmd::SetVolume(value) => {
                        volume = value.clamp(0.0, 130.0);
                        if let Some(pb) = playback.as_mut() {
                            let _ = pb.set_volume(volume);
                        }
                    }
                    PlaybackCmd::AdjustVolume(delta) => {
                        // Step from what the player reports, so a nudge never
                        // jumps back to a stale task-side value.
                        let base = playback.as_ref().map_or(volume, |pb| pb.volume);
                        volume = (base + delta).clamp(0.0, 130.0);
                        if let Some(pb) = playback.as_mut() {
                            let _ = pb.set_volume(volume);
                        }
                    }
                    PlaybackCmd::SetShuffle(on) => {
                        modes.0 = on;
                        if let Some(pb) = playback.as_mut() {
                            pb.shuffle = on;
                            pb.shuffle_bag.clear();
                        }
                    }
                    PlaybackCmd::SetRepeat(mode) => {
                        modes.1 = mode;
                        if let Some(pb) = playback.as_mut() {
                            pb.repeat = mode;
                        }
                    }
                    PlaybackCmd::PlayNext(track) => {
                        ensure_player(&mut playback, &client, volume, modes, &mut startup_status).await;
                        if let Some(pb) = playback.as_mut() {
                            let _ = pb.play_next(*track).await;
                        }
                    }
                    PlaybackCmd::Enqueue(track) => {
                        ensure_player(&mut playback, &client, volume, modes, &mut startup_status).await;
                        if let Some(pb) = playback.as_mut() {
                            let _ = pb.enqueue(*track).await;
                        }
                    }
                }
            }
            event = event_fut => {
                if let (Some(pb), Some(event)) = (playback.as_mut(), event) {
                    let _ = pb.handle_event(event).await;
                }
            }
            _ = ticker.tick() => {
                #[cfg(any(target_os = "macos", windows))]
                if let Some(pb) = playback.as_mut() {
                    let _ = pb.poll_drm().await;
                }
            }
        }

        let snapshot = match playback.as_ref() {
            Some(pb) => pb.snapshot(),
            None => PlayerSnapshot {
                volume,
                status: startup_status.clone(),
                shuffle: modes.0,
                repeat: modes.1,
                ..Default::default()
            },
        };
        let _ = snapshot_tx.send(snapshot);
    }
}

async fn ensure_player(
    playback: &mut Option<Playback>,
    client: &Client,
    volume: f64,
    (shuffle, repeat): (bool, RepeatMode),
    startup_status: &mut String,
) {
    if playback.is_some() {
        return;
    }
    match MpvPlayer::spawn().await {
        Ok(player) => {
            let mut pb = Playback::new(player, client.clone(), Vec::new(), volume);
            pb.shuffle = shuffle;
            pb.repeat = repeat;
            *playback = Some(pb);
            startup_status.clear();
        }
        Err(err) => {
            *startup_status = format!("mpv unavailable: {err} — install with: {MPV_INSTALL}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracks(n: usize) -> Vec<Track> {
        (0..n)
            .map(|i| Track {
                id: i as u64,
                title: format!("track {i}"),
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn next_and_prev_follow_the_cursor() {
        let mut queue = Queue::new(tracks(3));
        assert_eq!(queue.next_index(), None);
        queue.jump(0);
        assert_eq!(queue.next_index(), Some(1));
        queue.jump(1);
        assert_eq!(queue.next_index(), Some(2));
        assert_eq!(queue.prev_index(), Some(0));
        queue.jump(2);
        assert_eq!(queue.next_index(), None);
        assert_eq!(queue.prev_index(), Some(1));
    }

    #[test]
    fn jump_out_of_bounds_does_not_move() {
        let mut queue = Queue::new(tracks(2));
        queue.jump(1);
        assert!(queue.jump(5).is_none());
        assert_eq!(queue.current, Some(1));
    }

    #[test]
    fn current_track_tracks_the_cursor() {
        let mut queue = Queue::new(tracks(2));
        assert!(queue.current_track().is_none());
        queue.jump(1);
        assert_eq!(queue.current_track().unwrap().id, 1);
    }

    #[test]
    fn empty_queue_has_no_moves() {
        let queue = Queue::new(Vec::new());
        assert!(queue.is_empty());
        assert_eq!(queue.next_index(), None);
        assert_eq!(queue.prev_index(), None);
    }

    #[test]
    fn repeat_mode_cycles_off_all_one() {
        assert_eq!(RepeatMode::default(), RepeatMode::Off);
        assert_eq!(RepeatMode::Off.cycle(), RepeatMode::All);
        assert_eq!(RepeatMode::All.cycle(), RepeatMode::One);
        assert_eq!(RepeatMode::One.cycle(), RepeatMode::Off);
    }

    #[test]
    fn shuffled_indices_exclude_current_and_cover_the_rest() {
        let indices = shuffled_indices(5, Some(2));
        assert_eq!(indices.len(), 4);
        assert!(!indices.contains(&2));
        let mut sorted = indices.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 3, 4]);
    }

    #[test]
    fn shuffled_indices_single_track_is_empty() {
        assert!(shuffled_indices(1, Some(0)).is_empty());
        assert!(shuffled_indices(0, None).is_empty());
    }

    #[test]
    fn remove_shifts_the_cursor_and_bag() {
        let mut queue = Queue::new(tracks(5));
        queue.current = Some(3);
        let mut bag = vec![0, 2, 4];
        assert!(!remove_from_queue(&mut queue, &mut bag, 1)); // not current
        assert_eq!(queue.tracks.len(), 4);
        assert_eq!(queue.current, Some(2), "cursor follows its track");
        assert_eq!(bag, vec![0, 1, 3], "bag indices shift down");
        assert!(
            !remove_from_queue(&mut queue, &mut bag, 99),
            "out of bounds"
        );
    }

    #[test]
    fn remove_current_keeps_cursor_in_bounds() {
        let mut queue = Queue::new(tracks(3));
        queue.current = Some(2);
        let mut bag = Vec::new();
        assert!(
            remove_from_queue(&mut queue, &mut bag, 2),
            "current removed"
        );
        assert_eq!(queue.current, Some(1), "cursor clamps to the last track");
        assert!(remove_from_queue(&mut queue, &mut bag, 1));
        assert!(remove_from_queue(&mut queue, &mut bag, 0));
        assert_eq!(queue.current, None, "empty queue has no cursor");
    }

    #[test]
    fn remove_drops_the_index_from_the_bag() {
        let mut queue = Queue::new(tracks(4));
        queue.current = Some(0);
        let mut bag = vec![1, 2, 3];
        assert!(!remove_from_queue(&mut queue, &mut bag, 2));
        assert_eq!(bag, vec![1, 2], "removed index dropped, higher shifted");
    }
}
