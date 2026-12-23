//! Typed models for the public SoundCloud api-v2 responses.
//!
//! The API is loose: most fields can be absent depending on endpoint and
//! object kind, so everything non-essential is `Option`. Unknown enum values
//! fall back to `Other` rather than failing the whole parse.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub enum Policy {
    #[serde(rename = "ALLOW")]
    Allow,
    #[serde(rename = "SNIP")]
    Snip,
    #[serde(rename = "BLOCK")]
    Block,
    #[serde(rename = "MONETIZE")]
    Monetize,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub enum MonetizationModel {
    #[serde(rename = "NOT_APPLICABLE")]
    NotApplicable,
    #[serde(rename = "AD_SUPPORTED")]
    AdSupported,
    #[serde(rename = "SUB_HIGH_TIER")]
    SubHighTier,
    #[serde(rename = "SUB_HIGH_TIER_AD_SUPPORTED")]
    SubHighTierAdSupported,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct User {
    pub id: u64,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub username: String,
    /// Subscription tier reported by `/me` when logged in (e.g. "free", "pro").
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default)]
    pub permalink: Option<String>,
    #[serde(default)]
    pub permalink_url: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub followers_count: Option<u64>,
    #[serde(default)]
    pub followings_count: Option<u64>,
    #[serde(default)]
    pub track_count: Option<u64>,
    #[serde(default)]
    pub playlist_count: Option<u64>,
    #[serde(default)]
    pub likes_count: Option<u64>,
    #[serde(default)]
    pub verified: Option<bool>,
    /// Real name as set on the profile (`username` is the display name).
    #[serde(default)]
    pub full_name: Option<String>,
    #[serde(default)]
    pub city: Option<String>,
    #[serde(default)]
    pub country_code: Option<String>,
    /// The bio.
    #[serde(default)]
    pub description: Option<String>,
    /// Profile header/banner visuals. The API nests them:
    /// `{ "visuals": [{ "visual_url": ... }] }`. Kept flexible (and null for
    /// users without a banner); extract the URL with [`Self::header_url`].
    #[serde(default)]
    pub visuals: serde_json::Value,
}

impl User {
    /// The profile header (banner) image URL, if the API returned one.
    pub fn header_url(&self) -> Option<&str> {
        self.visuals
            .get("visuals")?
            .as_array()?
            .first()?
            .get("visual_url")?
            .as_str()
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Format {
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Transcoding {
    pub url: String,
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default)]
    pub snipped: Option<bool>,
    #[serde(default)]
    pub format: Option<Format>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Media {
    #[serde(default)]
    pub transcodings: Vec<Transcoding>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Track {
    pub id: u64,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub user: Option<User>,
    #[serde(default)]
    pub permalink_url: Option<String>,
    /// Duration in milliseconds.
    #[serde(default)]
    pub duration: Option<u64>,
    #[serde(default)]
    pub artwork_url: Option<String>,
    #[serde(default)]
    pub genre: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub tag_list: Option<String>,
    /// Anonymous playback token minted per request; the web player forwards it
    /// on media requests (and it is a top-level track field, not part of the
    /// transcoding URLs).
    #[serde(default)]
    pub track_authorization: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub playback_count: Option<u64>,
    #[serde(default)]
    pub likes_count: Option<u64>,
    #[serde(default)]
    pub streamable: Option<bool>,
    #[serde(default)]
    pub downloadable: Option<bool>,
    #[serde(default)]
    pub policy: Option<Policy>,
    #[serde(default)]
    pub monetization_model: Option<MonetizationModel>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub media: Option<Media>,
}

impl Track {
    /// Human-readable duration in at most 5 columns, so it fits the time
    /// column of every list: `m:ss` up to 99:59, then `1h58m`, then `12h`.
    pub fn duration_label(&self) -> String {
        let secs = self.duration.unwrap_or(0) / 1000;
        let (hours, minutes) = (secs / 3600, secs / 60 % 60);
        if secs < 100 * 60 {
            format!("{}:{:02}", secs / 60, secs % 60)
        } else if hours < 10 {
            format!("{hours}h{minutes:02}m")
        } else {
            format!("{hours}h")
        }
    }

    pub fn artist(&self) -> &str {
        self.user
            .as_ref()
            .map_or("unknown artist", |u| u.username.as_str())
    }

    /// Artwork with SoundCloud's size suffix swapped in, falling back to the
    /// uploader avatar, then nothing.
    pub fn cover_url(&self, size: &str) -> Option<String> {
        if let Some(art) = &self.artwork_url {
            return Some(art.replace("-large", &format!("-{size}")));
        }
        self.user
            .as_ref()
            .and_then(|u| u.avatar_url.as_ref())
            .map(|avatar| avatar.replace("-large", &format!("-{size}")))
    }

    /// Preferred progressive (non-HLS) transcoding, if the API offers one.
    pub fn progressive_transcoding(&self) -> Option<&Transcoding> {
        self.media.as_ref()?.transcodings.iter().find(|t| {
            t.format
                .as_ref()
                .and_then(|f| f.protocol.as_deref())
                .is_some_and(|p| p == "progressive")
        })
    }

    pub fn hls_transcoding(&self) -> Option<&Transcoding> {
        self.media.as_ref()?.transcodings.iter().find(|t| {
            t.format
                .as_ref()
                .and_then(|f| f.protocol.as_deref())
                .is_some_and(|p| p == "hls")
        })
    }

    /// Best transcoding available: progressive first (it is a plain file and
    /// avoids HLS ad stitching), otherwise HLS.
    pub fn best_transcoding(&self) -> Option<&Transcoding> {
        self.progressive_transcoding()
            .or_else(|| self.hls_transcoding())
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Playlist {
    pub id: u64,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub title: String,
    /// Set on albums (`is_album: true`), used by the library view.
    #[serde(default)]
    pub is_album: bool,
    #[serde(default)]
    pub user: Option<User>,
    #[serde(default)]
    pub permalink_url: Option<String>,
    #[serde(default)]
    pub artwork_url: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub genre: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub track_count: Option<u64>,
    #[serde(default)]
    pub tracks: Vec<Track>,
}

/// One entry of `/charts`: api-v2 wraps the track.
#[derive(Debug, Clone, Deserialize)]
pub struct ChartItem {
    #[serde(default)]
    pub track: Option<Track>,
}

/// One entry of `/tracks/{id}/comments` (`threaded=0`).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Comment {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub created_at: Option<String>,
    /// Playhead position (ms) the comment was posted at.
    #[serde(default)]
    pub timestamp: Option<u64>,
    #[serde(default)]
    pub user: Option<User>,
}

/// One entry of `/search/queries` (search autocomplete).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct QuerySuggestion {
    #[serde(default)]
    pub query: String,
}

/// One entry of `/me/likes/tracks`. api-v2 has shipped both the bare track
/// object and a `{ track: … }` wrapper over time, so accept both.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum LikedItem {
    Track(Box<Track>),
    Wrapped(Box<LikedWrap>),
}

#[derive(Debug, Clone, Deserialize)]
pub struct LikedWrap {
    #[serde(default)]
    pub track: Option<Track>,
}

impl LikedItem {
    pub fn into_track(self) -> Option<Track> {
        match self {
            Self::Track(track) => Some(*track),
            Self::Wrapped(wrap) => wrap.track,
        }
    }
}

/// One entry of `/me/library/all`: a saved playlist/album, a liked track or a
/// system playlist. Only the playlist-bearing entries render as lists here.
#[derive(Debug, Clone, Deserialize)]
pub struct LibraryItem {
    #[serde(rename = "type", default)]
    pub item_type: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub playlist: Option<Playlist>,
    #[serde(default)]
    pub track: Option<Track>,
}

impl LibraryItem {
    /// Title for display: playlist title, track title or a type label.
    pub fn title(&self) -> String {
        if let Some(playlist) = &self.playlist {
            return playlist.title.clone();
        }
        if let Some(track) = &self.track {
            return track.title.clone();
        }
        match self.item_type.as_deref() {
            Some("system-playlist-like") => "System playlist".into(),
            Some(other) => other.to_string(),
            None => "Untitled".into(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(bound(deserialize = "T: serde::de::Deserialize<'de>"))]
pub struct SearchCollection<T> {
    #[serde(default)]
    pub collection: Vec<T>,
    #[serde(default)]
    pub next_href: Option<String>,
    #[serde(default)]
    pub total_results: Option<u64>,
}

/// One entry of the unified `/search` endpoint. api-v2 tags each result with
/// its `kind`, so one request can mix tracks, users and playlists (albums are
/// playlists with `is_album: true`).
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SearchItem {
    Track(Box<Track>),
    Playlist(Box<Playlist>),
    User(Box<User>),
    #[serde(other)]
    Other,
}

impl SearchItem {
    /// `"track"`, `"playlist"`, `"user"` or `"other"`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Track(_) => "track",
            Self::Playlist(_) => "playlist",
            Self::User(_) => "user",
            Self::Other => "other",
        }
    }

    pub fn track(self) -> Option<Track> {
        match self {
            Self::Track(track) => Some(*track),
            _ => None,
        }
    }

    pub fn playlist(self) -> Option<Playlist> {
        match self {
            Self::Playlist(playlist) => Some(*playlist),
            _ => None,
        }
    }

    pub fn user(self) -> Option<User> {
        match self {
            Self::User(user) => Some(*user),
            _ => None,
        }
    }
}

/// A track stub inside a system playlist (`/resolve` on a `discover/sets/...`
/// URL). Only the id and playback policy are present; hydrate the rest with
/// [`crate::api::Client::tracks_by_ids`].
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct TrackStub {
    pub id: u64,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub policy: Option<Policy>,
    #[serde(default)]
    pub monetization_model: Option<MonetizationModel>,
}

/// SoundCloud's editorial / system playlist (`kind: "system-playlist"`), e.g.
/// the `trending-by-genre` sets behind the web player's genre pages. It is
/// not a normal [`Playlist`]: tracks are stubs and it has a `urn` instead of a
/// numeric id.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SystemPlaylist {
    #[serde(default)]
    pub urn: String,
    #[serde(default)]
    pub permalink: Option<String>,
    #[serde(default)]
    pub permalink_url: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub short_title: Option<String>,
    #[serde(default)]
    pub short_description: Option<String>,
    #[serde(default)]
    pub tracking_feature_name: Option<String>,
    #[serde(default)]
    pub playlist_type: Option<String>,
    #[serde(default)]
    pub track_count: Option<u64>,
    #[serde(default)]
    pub artwork_url: Option<String>,
    #[serde(default)]
    pub calculated_artwork_url: Option<String>,
    #[serde(default)]
    pub tracks: Vec<TrackStub>,
}

impl SystemPlaylist {
    /// Cover art, preferring the API-calculated image.
    pub fn cover_url(&self) -> Option<&str> {
        self.calculated_artwork_url
            .as_deref()
            .or(self.artwork_url.as_deref())
    }

    /// Track ids in playlist order, ready for [`crate::api::Client::tracks_by_ids`].
    pub fn track_ids(&self) -> Vec<u64> {
        self.tracks.iter().map(|track| track.id).collect()
    }
}

/// One entry of `/mixed-selections` (the web home page's editorial rows).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Selection {
    #[serde(default)]
    pub urn: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub tracking_feature_name: Option<String>,
    #[serde(default)]
    pub items: SearchCollection<SelectionItem>,
}

/// A card inside a [`Selection`]: a normal playlist/album or a system
/// playlist (genre rows).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(tag = "kind")]
pub enum SelectionItem {
    #[serde(rename = "playlist")]
    Playlist(Box<Playlist>),
    #[serde(rename = "system-playlist")]
    SystemPlaylist(Box<SystemPlaylist>),
    #[serde(rename = "user")]
    User(Box<User>),
    #[default]
    #[serde(other)]
    Other,
}

impl SelectionItem {
    pub fn playlist(self) -> Option<Playlist> {
        match self {
            Self::Playlist(playlist) => Some(*playlist),
            _ => None,
        }
    }

    pub fn system_playlist(self) -> Option<SystemPlaylist> {
        match self {
            Self::SystemPlaylist(playlist) => Some(*playlist),
            _ => None,
        }
    }

    pub fn user(self) -> Option<User> {
        match self {
            Self::User(user) => Some(*user),
            _ => None,
        }
    }

    /// Display title for any card kind.
    pub fn title(&self) -> String {
        match self {
            Self::Playlist(playlist) => playlist.title.clone(),
            Self::SystemPlaylist(playlist) => playlist.title.clone(),
            Self::User(user) => user.username.clone(),
            Self::Other => "Untitled".into(),
        }
    }
}

/// One entry of `/users/{urn}/web-profiles`: a social link on a profile.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct WebProfile {
    #[serde(default)]
    pub network: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
}

/// A `/resolve` response: whatever kind of entity the URL pointed at.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Resolved {
    Track(Track),
    Playlist(Playlist),
    User(User),
    /// Editorial/genre sets (`soundcloud.com/discover/sets/...`).
    #[serde(rename = "system-playlist")]
    SystemPlaylist(Box<SystemPlaylist>),
    #[serde(other)]
    Other,
}

/// Rewrites a SoundCloud URL to its `-large` artwork variant when possible.
pub fn artwork_large(url: Option<&str>) -> Option<String> {
    url.map(|u| u.replace("-large", "-t500x500"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn durations_fit_five_columns() {
        let label = |secs: u64| {
            Track {
                duration: Some(secs * 1000),
                ..Default::default()
            }
            .duration_label()
        };
        assert_eq!(label(0), "0:00");
        assert_eq!(label(4 * 60 + 7), "4:07");
        assert_eq!(label(99 * 60 + 59), "99:59");
        assert_eq!(label(118 * 60 + 29), "1h58m");
        assert_eq!(label(12 * 3600 + 5 * 60), "12h");
        for secs in [0, 59, 599, 5999, 6000, 35999, 36000, 359_999] {
            assert!(label(secs).chars().count() <= 5, "{secs}: {}", label(secs));
        }
    }

    use super::*;

    #[test]
    fn playlist_fixture_parses() {
        let raw = include_str!("../../tests/fixtures/playlist.json");
        let playlist: Playlist = serde_json::from_str(raw).unwrap();
        assert_eq!(playlist.kind.as_deref(), Some("playlist"));
        assert_eq!(playlist.track_count, Some(13));
        assert!(!playlist.tracks.is_empty());
        assert!(playlist.tracks[0].best_transcoding().is_some());
    }

    #[test]
    fn duration_and_artist() {
        let raw = include_str!("../../tests/fixtures/track.json");
        let track: Track = serde_json::from_str(raw).unwrap();
        assert_eq!(track.id, 21_559_550);
        assert_eq!(track.title, "Nujabes - Aruarian Dance");
        assert_eq!(track.duration_label(), "4:10");
        assert_eq!(track.artist(), "tetsujin");
        assert_eq!(track.policy, Some(Policy::Monetize));
        assert_eq!(track.monetization_model, Some(MonetizationModel::Other));
        assert!(track.progressive_transcoding().is_some());
        assert!(track.hls_transcoding().is_some());
    }
}
