//! Ad / unplayable-entry filtering for SoundCloud tracks.
//!
//! # Why this exists
//!
//! api-v2 does **not** deliver audio ads to anonymous third-party clients.
//! SoundCloud monetizes through the official clients: `AD_SUPPORTED` tracks
//! either resolve to a plain progressive file whose duration matches the
//! advertised track duration exactly (no stitched ad), or their media
//! endpoints refuse to resolve for anonymous listeners (`404` / `{}`), in
//! which case there is simply nothing ad-shaped to play.
//!
//! The filter therefore has two stages:
//!
//! 1. **static** ([`classify`]): drop entries that can never play correctly
//!    for an anonymous listener — Go+ snippets, region/label blocks, tracks
//!    without a plain (non-DRM) transcoding. Tracks that merely carry an
//!    `AD_SUPPORTED`/`MONETIZE` marker are **kept**: many stream fine and
//!    dropping them would block legitimate plays.
//! 2. **runtime** ([`resolve_playable`]): try to resolve each stream and
//!    silently skip the ones whose media endpoint fails; the queue simply
//!    never reaches an ad or a dead entry.
//!
//! `docs/ads.md` records the sampled marker matrix and verification method.

use crate::api::{ApiError, Client, Policy, Track};

/// Why a track was dropped before it ever reached the player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// `policy: BLOCK` — region or label restriction.
    Blocked,
    /// `snipped: true` — only a Go+ 30-second preview is offered.
    GoPlusPreview,
    /// `streamable: false`.
    NotStreamable,
    /// No `media.transcodings` at all.
    NoTranscodings,
    /// Only DRM-encrypted transcodings (`cbc-/ctr-encrypted-hls`).
    DrmOnly,
}

impl SkipReason {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Blocked => "blocked in this region",
            Self::GoPlusPreview => "Go+ preview only",
            Self::NotStreamable => "not streamable",
            Self::NoTranscodings => "no audio transcodings",
            Self::DrmOnly => "DRM (Widevine) only",
        }
    }
}

/// Static verdict for a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Playability {
    Playable,
    Skip(SkipReason),
}

impl Playability {
    pub const fn is_playable(self) -> bool {
        matches!(self, Self::Playable)
    }
}

/// Decide whether a track is worth trying to stream, using only metadata.
pub fn classify(track: &Track) -> Playability {
    use Playability::{Playable, Skip};

    if track.policy == Some(Policy::Block) {
        return Skip(SkipReason::Blocked);
    }
    if track.streamable == Some(false) {
        return Skip(SkipReason::NotStreamable);
    }

    let Some(media) = &track.media else {
        return Skip(SkipReason::NoTranscodings);
    };
    if media.transcodings.is_empty() {
        return Skip(SkipReason::NoTranscodings);
    }

    let plain: Vec<&crate::api::Transcoding> = media
        .transcodings
        .iter()
        .filter(|t| {
            t.format
                .as_ref()
                .and_then(|f| f.protocol.as_deref())
                .is_some_and(|p| p == "progressive" || p == "hls")
        })
        .collect();

    if plain.is_empty() {
        return Skip(SkipReason::DrmOnly);
    }
    // A clean (non-snipped) plain transcoding means the full track can play;
    // a SNIP policy with a full clean stream is still playable.
    if plain.iter().any(|t| t.snipped != Some(true)) {
        return Playable;
    }
    // Every plain transcoding is a Go+ snippet.
    Skip(SkipReason::GoPlusPreview)
}

/// A queue filtered down to tracks worth attempting.
#[derive(Debug, Clone, Default)]
pub struct FilteredQueue {
    pub playable: Vec<Track>,
    pub skipped: Vec<(u64, SkipReason)>,
}

impl FilteredQueue {
    pub fn skipped_count(&self) -> usize {
        self.skipped.len()
    }
}

/// Split a list of tracks into statically playable ones and skipped entries,
/// preserving order.
pub fn partition(tracks: &[Track]) -> FilteredQueue {
    let mut queue = FilteredQueue::default();
    for track in tracks {
        match classify(track) {
            Playability::Playable => queue.playable.push(track.clone()),
            Playability::Skip(reason) => queue.skipped.push((track.id, reason)),
        }
    }
    queue
}

/// A track whose stream URL resolved successfully.
#[derive(Debug, Clone)]
pub struct PlayableStream {
    pub track: Track,
    pub url: String,
}

/// A track dropped at stream-resolution time.
#[derive(Debug, Clone)]
pub struct RuntimeSkip {
    pub id: u64,
    pub reason: String,
}

/// Static filter + runtime resolution: returns up to `want` tracks whose
/// streams really resolve, silently skipping dead entries (including any
/// ad-shaped ones). Go+ snippets in the input never make it through.
pub async fn resolve_playable(
    client: &Client,
    tracks: &[Track],
    want: usize,
) -> Result<(Vec<PlayableStream>, Vec<RuntimeSkip>), ApiError> {
    let filtered = partition(tracks);
    let mut streams = Vec::new();
    let mut runtime_skips = Vec::new();

    for track in filtered.playable {
        if streams.len() >= want {
            break;
        }
        match client.stream_url(&track).await {
            Ok(url) => streams.push(PlayableStream { track, url }),
            Err(ApiError::Unplayable { reason, .. }) => runtime_skips.push(RuntimeSkip {
                id: track.id,
                reason,
            }),
            Err(err) => return Err(err),
        }
    }

    runtime_skips.extend(
        filtered
            .skipped
            .into_iter()
            .map(|(id, reason)| RuntimeSkip {
                id,
                reason: reason.label().to_string(),
            }),
    );

    Ok((streams, runtime_skips))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture(name: &str) -> Track {
        let raw = match name {
            "track" => include_str!("../tests/fixtures/track.json"),
            "snipped" => include_str!("../tests/fixtures/snipped_go_plus.json"),
            "drm" => include_str!("../tests/fixtures/unplayable_drm.json"),
            other => panic!("unknown fixture {other}"),
        };
        serde_json::from_str(raw).unwrap()
    }

    fn with_field(name: &str, key: &str, value: serde_json::Value) -> Track {
        let raw = match name {
            "track" => include_str!("../tests/fixtures/track.json"),
            other => panic!("unknown fixture {other}"),
        };
        let mut value_map: serde_json::Value = serde_json::from_str(raw).unwrap();
        value_map[key] = value;
        serde_json::from_value(value_map).unwrap()
    }

    #[test]
    fn normal_track_is_kept() {
        assert_eq!(classify(&fixture("track")), Playability::Playable);
    }

    #[test]
    fn monetized_ad_supported_track_is_not_blocked() {
        // Monetization markers alone must never block playback: only the
        // media endpoint can tell whether it streams.
        let track =
            serde_json::from_str::<Track>(include_str!("../tests/fixtures/unplayable_drm.json"))
                .unwrap();
        assert!(classify(&track).is_playable());
    }

    #[test]
    fn drm_label_names_widevine() {
        assert!(SkipReason::DrmOnly.label().contains("Widevine"));
    }

    #[test]
    fn go_plus_snippet_is_skipped() {
        assert_eq!(
            classify(&fixture("snipped")),
            Playability::Skip(SkipReason::GoPlusPreview)
        );
    }

    #[test]
    fn block_policy_is_skipped() {
        let track = with_field("track", "policy", json!("BLOCK"));
        assert_eq!(classify(&track), Playability::Skip(SkipReason::Blocked));
    }

    #[test]
    fn not_streamable_is_skipped() {
        let track = with_field("track", "streamable", json!(false));
        assert_eq!(
            classify(&track),
            Playability::Skip(SkipReason::NotStreamable)
        );
    }

    #[test]
    fn missing_media_is_skipped() {
        let track = with_field("track", "media", serde_json::Value::Null);
        assert_eq!(
            classify(&track),
            Playability::Skip(SkipReason::NoTranscodings)
        );
    }

    #[test]
    fn partition_keeps_normal_tracks_drops_ads() {
        let tracks = vec![
            fixture("track"),
            fixture("snipped"),
            with_field("track", "policy", json!("BLOCK")),
        ];
        let queue = partition(&tracks);
        assert_eq!(queue.playable.len(), 1);
        assert_eq!(queue.playable[0].id, 21_559_550);
        assert_eq!(queue.skipped_count(), 2);
        assert_eq!(queue.skipped[0].1, SkipReason::GoPlusPreview);
        assert_eq!(queue.skipped[1].1, SkipReason::Blocked);
    }

    #[test]
    fn playlist_tracks_survive_the_filter() {
        let playlist: crate::api::Playlist =
            serde_json::from_str(include_str!("../tests/fixtures/playlist.json")).unwrap();
        let queue = partition(&playlist.tracks);
        assert_eq!(queue.playable.len(), playlist.tracks.len());
        assert!(queue.skipped.is_empty());
    }
}
