//! Public SoundCloud api-v2 client.
//!
//! No API keys live in the binary: the web player's public `client_id` is
//! discovered at runtime from soundcloud.com assets and cached in the config
//! directory (0600). `SOUNDCLOUD_CLIENT_ID` overrides discovery.

pub mod models;

pub use models::*;
use std::sync::Arc;

use tokio::sync::Mutex;

use regex::Regex;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue, LOCATION, USER_AGENT};
use reqwest::redirect::Policy as RedirectPolicy;
use std::time::Duration;

const API_BASE: &str = "https://api-v2.soundcloud.com";
const WEB_HOME: &str = "https://soundcloud.com/";
const ASSET_RE: &str = r#"https://a-v2\.sndcdn\.com/assets/[a-zA-Z0-9._-]+\.js"#;
const CLIENT_ID_RE: &str = r#"client_id\s*[:=]\s*"([a-zA-Z0-9]{32})""#;
const MAX_ASSETS: usize = 24;
const DEFAULT_LIMIT: u32 = 20;

/// Why a DRM-gated track cannot play here. Names the browser component so the
/// user does not have to rediscover it.
const DRM_ONLY_REASON: &str = "DRM-protected (Widevine CDM only): only encrypted streams are \
served and mpv has no CDM — not bypassed";

/// Methods on [`Client`] take this kind for search endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchKind {
    Tracks,
    Playlists,
    Users,
}

impl SearchKind {
    fn path(self) -> &'static str {
        match self {
            Self::Tracks => "tracks",
            Self::Playlists => "playlists",
            Self::Users => "users",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid URL: {0}")]
    Url(String),
    #[error("api returned status {status} for {url}")]
    Status { status: u16, url: String },
    #[error("could not discover SoundCloud client_id: {0}")]
    ClientIdDiscovery(String),
    #[error("track {id} is not playable for anonymous listeners: {reason}")]
    Unplayable { id: u64, reason: String },
    #[error("session expired or invalid — run `scl login` again")]
    Unauthorized,
    #[error(
        "SoundCloud rejected the public client_id (HTTP 401) — it may have rotated; retry, \
         or set SOUNDCLOUD_CLIENT_ID explicitly"
    )]
    ClientIdRejected,
}

pub type Result<T, E = ApiError> = std::result::Result<T, E>;

/// Optional filters for [`Client::search_tracks_filtered`]. api-v2 accepts
/// plain genre names (`techno`, not a `soundcloud:genres:...` urn), and the
/// other values below are the only ones the endpoint accepts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchFilters {
    /// Plain genre text, e.g. `techno`, `hip-hop`, `jazz`.
    pub genre: Option<String>,
    /// `short`, `medium` or `long`.
    pub duration: Option<String>,
    /// `to_share` or `to_modify_commercially`.
    pub license: Option<String>,
    /// `last_day`, `last_week`, `last_month` or `last_year`.
    pub created_at: Option<String>,
    /// `created_at` (newest), `hot` or `relevance`.
    pub sort: Option<String>,
}

impl SearchFilters {
    pub fn is_empty(&self) -> bool {
        self.genre.is_none()
            && self.duration.is_none()
            && self.license.is_none()
            && self.created_at.is_none()
            && self.sort.is_none()
    }

    /// Query parameters in api-v2's shape (`filter.genre`, `filter.duration`,
    /// …). Unknown values are passed through so the API decides.
    fn params(&self) -> Vec<(&'static str, String)> {
        let mut params = Vec::new();
        if let Some(genre) = self.genre.as_deref().filter(|v| !v.is_empty()) {
            params.push(("filter.genre", genre.to_string()));
        }
        if let Some(duration) = self.duration.as_deref().filter(|v| !v.is_empty()) {
            params.push(("filter.duration", duration.to_string()));
        }
        if let Some(license) = self.license.as_deref().filter(|v| !v.is_empty()) {
            params.push(("filter.license", license.to_string()));
        }
        if let Some(created_at) = self.created_at.as_deref().filter(|v| !v.is_empty()) {
            params.push(("filter.created_at", created_at.to_string()));
        }
        if let Some(sort) = self.sort.as_deref().filter(|v| !v.is_empty()) {
            params.push(("sort", sort.to_string()));
        }
        params
    }
}

/// Everything the macOS FairPlay helper needs for one track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FairplaySource {
    pub playlist_url: String,
    pub asset_id: String,
}

/// Everything the Windows PlayReady player needs for one track: the
/// `ctr-encrypted-hls` playlist (its keys name PlayReady and Widevine) and the
/// token for the license request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayreadySource {
    pub playlist_url: String,
    pub license_token: Option<String>,
}

/// A resolved transcoding: the playable URL, plus the license token the media
/// endpoint hands out with encrypted playlists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMedia {
    pub url: String,
    pub license_token: Option<String>,
}

/// SoundCloud api-v2 client. Cheap to clone; clones share the underlying
/// HTTP pool and the discovered client_id.
#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    client_id: Arc<std::sync::RwLock<Option<String>>>,
    /// Serialises rediscovery when several requests hit HTTP 401 at once.
    refresh_lock: Arc<Mutex<()>>,
    /// `OAuth` session token when the user is logged in. Shared by clones.
    auth: Arc<std::sync::RwLock<Option<String>>>,
    /// SoundCloud rejected the session token (a public request only
    /// succeeded without it), so it was dropped. Shared by clones.
    session_expired: Arc<std::sync::atomic::AtomicBool>,
}

/// One `/me/play-history/tracks` entry; deleted tracks come back without
/// a `track`.
#[derive(serde::Deserialize)]
struct PlayedTrack {
    #[serde(default)]
    track: Option<Track>,
}

/// Per-request 401 handling. An expired session token makes *every* endpoint
/// answer 401, public ones included, which used to look like a rotated
/// client id and took the whole app down. So the first 401 with a token is
/// retried once without it; if that works the token is dead and is dropped.
#[derive(Default)]
struct AuthRetry {
    /// The next attempt goes out without the session token.
    anonymous: bool,
    tried: bool,
}

impl AuthRetry {
    /// After a 401: should the request be retried signed out?
    fn try_anonymous(&mut self, has_token: bool) -> bool {
        if self.tried || !has_token {
            return false;
        }
        self.tried = true;
        self.anonymous = true;
        true
    }
}

/// `SOUNDCLOUD_CLIENT_ID`, when set to something non-empty.
fn env_client_id() -> Option<String> {
    std::env::var("SOUNDCLOUD_CLIENT_ID")
        .ok()
        .filter(|v| !v.trim().is_empty())
}

impl Client {
    /// Build a client with browser-ish headers and no auto-redirect (media
    /// resolves must not silently download the audio).
    pub fn new() -> Result<Self> {
        let mut headers = HeaderMap::new();
        headers.insert(
            USER_AGENT,
            HeaderValue::from_static(
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 \
                 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36",
            ),
        );
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/plain, */*"),
        );

        let http = reqwest::Client::builder()
            .default_headers(headers)
            .redirect(RedirectPolicy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()?;

        Ok(Self {
            http,
            client_id: Arc::new(std::sync::RwLock::new(env_client_id())),
            refresh_lock: Arc::new(Mutex::new(())),
            auth: Arc::new(std::sync::RwLock::new(None)),
            session_expired: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }

    /// A pinned id that must not be replaced by rediscovery: the
    /// environment, or `[api] client_id` in config.toml.
    fn pinned_client_id(&self) -> Option<String> {
        env_client_id().or_else(crate::config::read_api_client_id)
    }

    /// Attach (or clear) the session token used as `Authorization: OAuth …`.
    pub fn set_auth_token(&self, token: Option<String>) {
        if let Ok(mut auth) = self.auth.write() {
            *auth = token.filter(|t| !t.trim().is_empty());
        }
        self.session_expired
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// The stored session token stopped working and requests now go out
    /// signed out. Public endpoints keep working; `login` again to restore
    /// the signed-in ones.
    pub fn session_expired(&self) -> bool {
        self.session_expired
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A request 401'd with the token and succeeded without it: the token is
    /// dead. Drop it so later requests don't each pay for a failed attempt.
    fn expire_session(&self) {
        if let Ok(mut auth) = self.auth.write() {
            *auth = None;
        }
        self.session_expired
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn has_auth_token(&self) -> bool {
        self.auth.read().map(|auth| auth.is_some()).unwrap_or(false)
    }

    fn with_auth(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.auth.read().ok().and_then(|auth| auth.clone()) {
            Some(token) => request.header(AUTHORIZATION, format!("OAuth {token}")),
            None => request,
        }
    }

    /// The logged-in user's profile (`/me`); requires a session token.
    pub async fn me(&self) -> Result<User> {
        self.get_json("/me", &[]).await
    }

    /// The logged-in user's liked tracks. api-v2 exposes `/me/likes/tracks`;
    /// older deployments only had `/users/{id}/likes`, so fall back on 404.
    pub async fn me_likes(&self, limit: u32, offset: u32) -> Result<Vec<Track>> {
        let params = [
            ("limit", limit.min(200).to_string()),
            ("offset", offset.to_string()),
        ];
        let collection: SearchCollection<LikedItem> =
            match self.get_json("/me/likes/tracks", &params).await {
                Ok(collection) => collection,
                Err(ApiError::Status { status: 404, .. }) => {
                    let me = self.me().await?;
                    self.get_json(&format!("/users/{}/likes", me.id), &params)
                        .await?
                }
                Err(err) => return Err(err),
            };
        Ok(collection
            .collection
            .into_iter()
            .filter_map(LikedItem::into_track)
            .collect())
    }

    /// The logged-in user's own playlists (`/me/playlists` does not exist on
    /// api-v2; the public profile listing is the working endpoint).
    pub async fn me_playlists(&self, limit: u32) -> Result<Vec<Playlist>> {
        let me = self.me().await?;
        let collection: SearchCollection<Playlist> = self
            .get_json(
                &format!("/users/{}/playlists", me.id),
                &[("limit", limit.min(200).to_string())],
            )
            .await?;
        Ok(collection.collection)
    }

    /// A user's playlists, albums excluded (the profile's Playlists tab).
    /// Older deployments only had `/users/{id}/playlists`; fall back on 404.
    pub async fn user_playlists(&self, user_id: u64, limit: u32) -> Result<Vec<Playlist>> {
        let params = [("limit", limit.min(200).to_string())];
        let collection: SearchCollection<Playlist> = match self
            .get_json(
                &format!("/users/{user_id}/playlists_without_albums"),
                &params,
            )
            .await
        {
            Ok(collection) => collection,
            Err(ApiError::Status { status: 404, .. }) => {
                self.get_json(&format!("/users/{user_id}/playlists"), &params)
                    .await?
            }
            Err(err) => return Err(err),
        };
        Ok(collection.collection)
    }

    /// The signed-in user's listening history as SoundCloud keeps it, across
    /// devices (`/me/play-history/tracks`), newest first.
    pub async fn me_play_history(&self, limit: u32) -> Result<Vec<Track>> {
        if !self.has_auth_token() {
            return Err(ApiError::Unauthorized);
        }
        let collection: SearchCollection<PlayedTrack> = self
            .get_json(
                "/me/play-history/tracks",
                &[("limit", limit.min(200).to_string())],
            )
            .await?;
        Ok(collection
            .collection
            .into_iter()
            .filter_map(|played| played.track)
            .collect())
    }

    /// The logged-in user's library (`/me/library/all`): saved albums and
    /// playlists, liked tracks and system playlists. SoundCloud's activity
    /// *feed* is GraphQL-only for the web app and is not part of the public
    /// api-v2 surface, so the library is the reachable equivalent.
    pub async fn me_library(&self, limit: u32) -> Result<Vec<LibraryItem>> {
        Ok(self.me_library_page(limit).await?.collection)
    }

    /// First page of the library, with its cursor (the `offset` parameter is
    /// an opaque cursor token here, not a count).
    pub async fn me_library_page(&self, limit: u32) -> Result<SearchCollection<LibraryItem>> {
        self.get_json("/me/library/all", &[("limit", limit.min(200).to_string())])
            .await
    }

    /// The web-player client id, discovered once and cached on disk. SoundCloud
    /// rotates it; [`Self::refresh_client_id`] handles a rejected cached value.
    pub async fn client_id(&self) -> Result<String> {
        if let Some(cached) = self.cached_client_id() {
            return Ok(cached);
        }
        // First use: one discovery even when several requests start together.
        let _guard = self.refresh_lock.lock().await;
        if let Some(cached) = self.cached_client_id() {
            return Ok(cached);
        }
        let discovered = self.load_client_id().await?;
        self.store_client_id(&discovered);
        Ok(discovered)
    }

    fn cached_client_id(&self) -> Option<String> {
        self.client_id.read().ok().and_then(|id| id.clone())
    }

    fn store_client_id(&self, id: &str) {
        if let Ok(mut slot) = self.client_id.write() {
            *slot = Some(id.to_string());
        }
    }

    /// Pinned id (runtime override, env, `[api] client_id`), then the on-disk
    /// cache, then live discovery.
    async fn load_client_id(&self) -> Result<String> {
        if let Some(id) = self.pinned_client_id() {
            return Ok(id);
        }
        if let Some(cached) = crate::config::read_client_id() {
            return Ok(cached);
        }
        let discovered = discover_client_id(&self.http).await?;
        crate::config::write_client_id(&discovered)?;
        Ok(discovered)
    }

    /// Rediscover after SoundCloud rejected `stale` with HTTP 401. Serialised
    /// so concurrent failures trigger a single discovery.
    pub async fn refresh_client_id(&self, stale: &str) -> Result<String> {
        let _guard = self.refresh_lock.lock().await;
        if let Some(current) = self.cached_client_id()
            && current != stale
        {
            return Ok(current);
        }
        if self.pinned_client_id().is_some() {
            return Err(ApiError::ClientIdDiscovery(
                "a client_id is pinned (SOUNDCLOUD_CLIENT_ID or [api] client_id) but \
                 SoundCloud rejected it; fix or clear the pin to allow rediscovery"
                    .into(),
            ));
        }
        let discovered = discover_client_id(&self.http).await?;
        crate::config::write_client_id(&discovered)?;
        self.store_client_id(&discovered);
        Ok(discovered)
    }

    /// HTTP 401 means an expired session when we hold (or just dropped) a
    /// token, and a rejected public client id when we do not.
    fn rejection_error(&self) -> ApiError {
        if self.has_auth_token() || self.session_expired() {
            ApiError::Unauthorized
        } else {
            ApiError::ClientIdRejected
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{API_BASE}{path}")
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<T> {
        let url = self.url(path);
        self.get_json_url(&url, query).await
    }

    /// Fetch a JSON document from an absolute URL. The current `client_id` is
    /// always appended (the API's `next_href` cursors sometimes carry a stale
    /// one), and a 401 triggers the same single rediscovery as `get_json`.
    async fn get_json_url<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        query: &[(&str, String)],
    ) -> Result<T> {
        let mut client_id = self.client_id().await?;
        let mut refreshed = false;
        let mut retry = AuthRetry::default();
        loop {
            let request = self
                .http
                .get(url)
                .query(query)
                .query(&[("client_id", client_id.as_str())]);
            let request = if retry.anonymous {
                request
            } else {
                self.with_auth(request)
            };
            let resp = request.send().await?;

            let status = resp.status();
            if status.as_u16() == 401 {
                if retry.try_anonymous(self.has_auth_token()) {
                    continue;
                }
                // The token was already proven dead (and the client id fine)
                // by another request: this endpoint simply needs a session.
                if refreshed || self.session_expired() {
                    return Err(self.rejection_error());
                }
                refreshed = true;
                retry.anonymous = false;
                client_id = self.refresh_client_id(&client_id).await?;
                continue;
            }
            if !status.is_success() {
                return Err(ApiError::Status {
                    status: status.as_u16(),
                    url: url.to_string(),
                });
            }
            if retry.anonymous {
                self.expire_session();
            }
            let body = resp.text().await?;
            return Ok(serde_json::from_str(&body)?);
        }
    }

    /// Follow a pagination cursor (`next_href`) returned by any collection
    /// endpoint. User tracks, followers, likes and the library are cursor
    /// based on api-v2 — a plain `offset` returns an empty page — so this is
    /// the only correct way to page past the first result.
    pub async fn page<T: serde::de::DeserializeOwned>(
        &self,
        next_href: &str,
    ) -> Result<SearchCollection<T>> {
        let (base, pairs) = cursor_parts(next_href)?;
        let query: Vec<(&str, String)> = pairs
            .iter()
            .map(|(key, value)| (key.as_str(), value.clone()))
            .collect();
        self.get_json_url(&base, &query).await
    }

    // --- endpoints -------------------------------------------------------

    /// Search tracks/playlists/users.
    pub async fn search<T: serde::de::DeserializeOwned>(
        &self,
        kind: SearchKind,
        query: &str,
        limit: u32,
    ) -> Result<SearchCollection<T>> {
        self.get_json(
            &format!("/search/{}", kind.path()),
            &[
                ("q", query.to_string()),
                ("limit", limit.min(200).to_string()),
            ],
        )
        .await
    }

    /// Trending tracks from `/charts` — the landing page's "trending now".
    /// Only `soundcloud:genres:all-music` is still served: genre-scoped and
    /// `kind=top` charts answer `{}` (verified 2026-11), so variety on the
    /// home page comes from [`Self::search_tracks_from`] instead.
    pub async fn charts(&self, limit: u32) -> Result<Vec<Track>> {
        let collection: SearchCollection<ChartItem> = self
            .get_json(
                "/charts",
                &[
                    ("kind", "trending".to_string()),
                    ("genre", "soundcloud:genres:all-music".to_string()),
                    ("limit", limit.min(200).to_string()),
                ],
            )
            .await?;
        Ok(collection
            .collection
            .into_iter()
            .filter_map(|item| item.track)
            .collect())
    }

    /// The following feed (`/stream`): the newest tracks from people you follow.
    /// api-v2 wraps each entry as `{ track: … }` (playlists are dropped).
    pub async fn stream(&self, limit: u32) -> Result<Vec<Track>> {
        let collection: SearchCollection<ChartItem> = self
            .get_json("/stream", &[("limit", limit.min(200).to_string())])
            .await?;
        Ok(collection
            .collection
            .into_iter()
            .filter_map(|item| item.track)
            .collect())
    }

    pub async fn search_tracks(&self, query: &str, limit: u32) -> Result<SearchCollection<Track>> {
        self.search(SearchKind::Tracks, query, limit).await
    }

    /// Search tracks starting at `offset`. The home page's rotating "fresh
    /// finds" section uses a time-picked seed and offset so every launch
    /// surfaces different uploads.
    pub async fn search_tracks_from(
        &self,
        query: &str,
        limit: u32,
        offset: u32,
    ) -> Result<SearchCollection<Track>> {
        self.get_json(
            "/search/tracks",
            &[
                ("q", query.to_string()),
                ("limit", limit.min(200).to_string()),
                ("offset", offset.to_string()),
            ],
        )
        .await
    }

    pub async fn search_playlists(
        &self,
        query: &str,
        limit: u32,
    ) -> Result<SearchCollection<Playlist>> {
        self.search(SearchKind::Playlists, query, limit).await
    }

    pub async fn search_users(&self, query: &str, limit: u32) -> Result<SearchCollection<User>> {
        self.search(SearchKind::Users, query, limit).await
    }

    /// Unified search (`/search`): tracks, users and playlists in one ranked
    /// list. This is what SoundCloud's own search box calls; it is the only
    /// endpoint that returns mixed kinds.
    pub async fn search_all(
        &self,
        query: &str,
        limit: u32,
        offset: u32,
    ) -> Result<SearchCollection<SearchItem>> {
        self.get_json(
            "/search",
            &[
                ("q", query.to_string()),
                ("limit", limit.min(200).to_string()),
                ("offset", offset.to_string()),
            ],
        )
        .await
    }

    /// Album search (`/search/albums`). Albums are playlist objects with
    /// `is_album: true`; open one with [`Self::playlist`].
    pub async fn search_albums(
        &self,
        query: &str,
        limit: u32,
    ) -> Result<SearchCollection<Playlist>> {
        self.get_json(
            "/search/albums",
            &[
                ("q", query.to_string()),
                ("limit", limit.min(200).to_string()),
            ],
        )
        .await
    }

    /// Track search with api-v2's filters. `offset` is only needed for the
    /// rare deep page; normal callers pass 0.
    pub async fn search_tracks_filtered(
        &self,
        query: &str,
        limit: u32,
        offset: u32,
        filters: &SearchFilters,
    ) -> Result<SearchCollection<Track>> {
        let mut params = vec![
            ("q", query.to_string()),
            ("limit", limit.min(200).to_string()),
            ("offset", offset.to_string()),
        ];
        params.extend(filters.params());
        self.get_json("/search/tracks", &params).await
    }

    pub async fn track(&self, id: u64) -> Result<Track> {
        self.get_json(&format!("/tracks/{id}"), &[]).await
    }

    /// Tracks SoundCloud considers related to `id` — the seed for `/play`
    /// "radio" mode. api-v2 returns a bare array; some deployments wrap it in a
    /// collection, so try both shapes.
    pub async fn related_tracks(&self, id: u64, limit: u32) -> Result<Vec<Track>> {
        let path = format!("/tracks/{id}/related");
        let params = [("limit", limit.min(200).to_string())];
        if let Ok(tracks) = self.get_json::<Vec<Track>>(&path, &params).await {
            return Ok(tracks);
        }
        let collection: SearchCollection<Track> = self.get_json(&path, &params).await?;
        Ok(collection.collection)
    }

    pub async fn user(&self, id: u64) -> Result<User> {
        self.get_json(&format!("/users/{id}"), &[]).await
    }

    pub async fn playlist(&self, id: u64) -> Result<Playlist> {
        self.get_json(&format!("/playlists/{id}"), &[]).await
    }

    pub async fn user_tracks(&self, user_id: u64, limit: u32, offset: u32) -> Result<Vec<Track>> {
        Ok(self
            .user_tracks_page(user_id, limit, offset)
            .await?
            .collection)
    }

    /// First page of a user's uploads, keeping the `next_href` cursor. api-v2
    /// switched this endpoint to cursor pagination: `offset=20` returns an
    /// empty page, so deeper pages must follow this cursor with
    /// [`Self::page`].
    pub async fn user_tracks_page(
        &self,
        user_id: u64,
        limit: u32,
        offset: u32,
    ) -> Result<SearchCollection<Track>> {
        self.get_json(
            &format!("/users/{user_id}/tracks"),
            &[
                ("limit", limit.min(200).to_string()),
                ("offset", offset.to_string()),
            ],
        )
        .await
    }

    /// A user's followers (`/users/{id}/followers`), with its cursor.
    pub async fn user_followers_page(
        &self,
        user_id: u64,
        limit: u32,
    ) -> Result<SearchCollection<User>> {
        self.get_json(
            &format!("/users/{user_id}/followers"),
            &[("limit", limit.min(200).to_string())],
        )
        .await
    }

    pub async fn user_followers(&self, user_id: u64, limit: u32, offset: u32) -> Result<Vec<User>> {
        if offset > 0 {
            // Offset is a cursor on this endpoint; callers that need page 2+
            // should use `user_followers_page` + `page`.
            return Ok(Vec::new());
        }
        Ok(self.user_followers_page(user_id, limit).await?.collection)
    }

    /// The users a user follows (`/users/{id}/followings`), with its cursor.
    pub async fn user_followings_page(
        &self,
        user_id: u64,
        limit: u32,
    ) -> Result<SearchCollection<User>> {
        self.get_json(
            &format!("/users/{user_id}/followings"),
            &[("limit", limit.min(200).to_string())],
        )
        .await
    }

    /// The users a user follows (`/users/{id}/followings`).
    pub async fn user_followings(
        &self,
        user_id: u64,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<User>> {
        if offset > 0 {
            return Ok(Vec::new());
        }
        Ok(self.user_followings_page(user_id, limit).await?.collection)
    }

    /// A user's liked tracks (`/users/{id}/likes`). Entries wrap the track.
    pub async fn user_likes(&self, user_id: u64, limit: u32, offset: u32) -> Result<Vec<Track>> {
        if offset > 0 {
            return Ok(Vec::new());
        }
        Ok(self.user_likes_page(user_id, limit).await?.collection)
    }

    /// First page of a user's likes, with its cursor (`next_href`).
    pub async fn user_likes_page(
        &self,
        user_id: u64,
        limit: u32,
    ) -> Result<SearchCollection<Track>> {
        let collection: SearchCollection<LikedItem> = self
            .get_json(
                &format!("/users/{user_id}/likes"),
                &[("limit", limit.min(200).to_string())],
            )
            .await?;
        Ok(SearchCollection {
            collection: collection
                .collection
                .into_iter()
                .filter_map(LikedItem::into_track)
                .collect(),
            next_href: collection.next_href,
            total_results: collection.total_results,
        })
    }

    /// A user's top tracks by play count (`/users/{id}/toptracks`).
    pub async fn user_toptracks(&self, user_id: u64, limit: u32) -> Result<Vec<Track>> {
        let collection: SearchCollection<Track> = self
            .get_json(
                &format!("/users/{user_id}/toptracks"),
                &[("limit", limit.min(200).to_string())],
            )
            .await?;
        Ok(collection.collection)
    }

    /// A user's albums (`/users/{id}/albums`). Albums are playlists with
    /// `is_album: true`; fetch one with [`Self::playlist`].
    pub async fn user_albums(&self, user_id: u64, limit: u32) -> Result<Vec<Playlist>> {
        Ok(self.user_albums_page(user_id, limit).await?.collection)
    }

    /// First page of a user's albums, with its cursor.
    pub async fn user_albums_page(
        &self,
        user_id: u64,
        limit: u32,
    ) -> Result<SearchCollection<Playlist>> {
        self.get_json(
            &format!("/users/{user_id}/albums"),
            &[("limit", limit.min(200).to_string())],
        )
        .await
    }

    /// A user's pinned tracks (`/users/{id}/spotlight`). Artists can pin
    /// either tracks or playlists, so this returns the mixed [`SearchItem`].
    pub async fn user_spotlight(&self, user_id: u64, limit: u32) -> Result<Vec<SearchItem>> {
        let collection: SearchCollection<SearchItem> = self
            .get_json(
                &format!("/users/{user_id}/spotlight"),
                &[("limit", limit.min(200).to_string())],
            )
            .await?;
        Ok(collection.collection)
    }

    /// Comments a user posted (`/users/{id}/comments`).
    pub async fn user_comments(&self, user_id: u64, limit: u32) -> Result<Vec<Comment>> {
        let collection: SearchCollection<Comment> = self
            .get_json(
                &format!("/users/{user_id}/comments"),
                &[("limit", limit.min(200).to_string())],
            )
            .await?;
        Ok(collection.collection)
    }

    /// Social links on a profile (`/users/{urn}/web-profiles`). The endpoint
    /// wants the `soundcloud:users:{id}` urn, not the bare numeric id.
    pub async fn user_web_profiles(&self, user_id: u64) -> Result<Vec<WebProfile>> {
        let collection: SearchCollection<WebProfile> = self
            .get_json(
                &format!("/users/soundcloud:users:{user_id}/web-profiles"),
                &[],
            )
            .await?;
        Ok(collection.collection)
    }

    /// The users who liked a track (`/tracks/{id}/likers`).
    pub async fn track_likers(&self, track_id: u64, limit: u32) -> Result<Vec<User>> {
        let collection: SearchCollection<User> = self
            .get_json(
                &format!("/tracks/{track_id}/likers"),
                &[("limit", limit.min(200).to_string())],
            )
            .await?;
        Ok(collection.collection)
    }

    /// The users who reposted a track (`/tracks/{id}/reposters`).
    pub async fn track_reposters(&self, track_id: u64, limit: u32) -> Result<Vec<User>> {
        let collection: SearchCollection<User> = self
            .get_json(
                &format!("/tracks/{track_id}/reposters"),
                &[("limit", limit.min(200).to_string())],
            )
            .await?;
        Ok(collection.collection)
    }

    /// Playlists (and albums) that contain a track (`/tracks/{id}/playlists`).
    /// This powers the "appears in" section of the track page.
    pub async fn track_playlists(
        &self,
        track_id: u64,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Playlist>> {
        let collection: SearchCollection<Playlist> = self
            .get_json(
                &format!("/tracks/{track_id}/playlists"),
                &[
                    ("limit", limit.min(200).to_string()),
                    ("offset", offset.to_string()),
                ],
            )
            .await?;
        Ok(collection.collection)
    }

    /// Albums that contain a track (`/tracks/{id}/albums`).
    pub async fn track_albums(&self, track_id: u64, limit: u32) -> Result<Vec<Playlist>> {
        let collection: SearchCollection<Playlist> = self
            .get_json(
                &format!("/tracks/{track_id}/albums"),
                &[("limit", limit.min(200).to_string())],
            )
            .await?;
        Ok(collection.collection)
    }

    /// The users who liked a playlist/album (`/playlists/{id}/likers`).
    pub async fn playlist_likers(&self, playlist_id: u64, limit: u32) -> Result<Vec<User>> {
        let collection: SearchCollection<User> = self
            .get_json(
                &format!("/playlists/{playlist_id}/likers"),
                &[("limit", limit.min(200).to_string())],
            )
            .await?;
        Ok(collection.collection)
    }

    /// The users who reposted a playlist/album (`/playlists/{id}/reposters`).
    pub async fn playlist_reposters(&self, playlist_id: u64, limit: u32) -> Result<Vec<User>> {
        let collection: SearchCollection<User> = self
            .get_json(
                &format!("/playlists/{playlist_id}/reposters"),
                &[("limit", limit.min(200).to_string())],
            )
            .await?;
        Ok(collection.collection)
    }

    /// Hydrate track ids in one request (`/tracks?ids=…`). System playlists
    /// only carry stubs, so this is how a genre row becomes playable tracks.
    /// The endpoint accepts at most 50 ids per call and does **not** preserve
    /// the requested order, so the result is re-sorted to match `ids`.
    pub async fn tracks_by_ids(&self, ids: &[u64]) -> Result<Vec<Track>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut tracks = Vec::new();
        for chunk in ids.chunks(50) {
            let joined = chunk
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let batch: Vec<Track> = self.get_json("/tracks", &[("ids", joined)]).await?;
            tracks.extend(batch);
        }
        Ok(order_tracks_by_ids(ids, tracks))
    }

    /// A track's comments (`/tracks/{id}/comments`). The endpoint requires
    /// `threaded=0`, otherwise it answers with a missing-params error.
    pub async fn track_comments(&self, track_id: u64, limit: u32) -> Result<Vec<Comment>> {
        let collection: SearchCollection<Comment> = self
            .get_json(
                &format!("/tracks/{track_id}/comments"),
                &[
                    ("limit", limit.min(200).to_string()),
                    ("threaded", "0".to_string()),
                ],
            )
            .await?;
        Ok(collection.collection)
    }

    /// Search autocomplete suggestions (`/search/queries`).
    pub async fn search_queries(&self, query: &str, limit: u32) -> Result<Vec<String>> {
        let collection: SearchCollection<QuerySuggestion> = self
            .get_json(
                "/search/queries",
                &[
                    ("q", query.to_string()),
                    ("limit", limit.min(200).to_string()),
                ],
            )
            .await?;
        Ok(collection
            .collection
            .into_iter()
            .map(|suggestion| suggestion.query)
            .filter(|query| !query.is_empty())
            .collect())
    }

    /// Resolve a soundcloud.com URL to its entity.
    pub async fn resolve_url(&self, url: &str) -> Result<Resolved> {
        self.get_json("/resolve", &[("url", url.to_string())]).await
    }

    /// The web home page's editorial rows (`/mixed-selections`): "Artists to
    /// watch", "Curated by SoundCloud", "Editors' Picks", "Trending by genre"
    /// and campaign rows. Anonymous, no login needed.
    pub async fn mixed_selections(&self) -> Result<Vec<Selection>> {
        let collection: SearchCollection<Selection> =
            self.get_json("/mixed-selections", &[]).await?;
        Ok(collection.collection)
    }

    /// Resolve a `soundcloud.com/discover/sets/...` URL to its system
    /// playlist (genre rows). Hydrate the stubs with [`Self::tracks_by_ids`].
    pub async fn system_playlist(&self, url: &str) -> Result<SystemPlaylist> {
        match self.resolve_url(url).await? {
            Resolved::SystemPlaylist(playlist) => Ok(*playlist),
            other => Err(ApiError::Url(format!(
                "that URL is not a system playlist: {other:?}"
            ))),
        }
    }

    /// Resolve a transcoding endpoint (api-v2 `/media/...`) to a playable
    /// URL. Returns `Ok(None)` for the api-v2 quirk where the media endpoint
    /// answers `{}` (rights-restricted) instead of a URL.
    pub async fn resolve_transcoding(
        &self,
        transcoding: &Transcoding,
        track_authorization: Option<&str>,
    ) -> Result<Option<String>> {
        Ok(self
            .resolve_media(transcoding, track_authorization)
            .await?
            .map(|media| media.url))
    }

    /// [`Self::resolve_transcoding`], keeping the `licenseAuthToken` that
    /// comes with an encrypted playlist.
    pub async fn resolve_media(
        &self,
        transcoding: &Transcoding,
        track_authorization: Option<&str>,
    ) -> Result<Option<ResolvedMedia>> {
        let mut client_id = self.client_id().await?;
        let mut refreshed = false;
        let mut retry = AuthRetry::default();
        let resp = loop {
            let url = media_request_url(&transcoding.url, &client_id, track_authorization);
            let request = self.http.get(&url);
            let request = if retry.anonymous {
                request
            } else {
                self.with_auth(request)
            };
            let resp = request.send().await?;
            if resp.status().as_u16() == 401 {
                if retry.try_anonymous(self.has_auth_token()) {
                    continue;
                }
                // The token was already proven dead (and the client id fine)
                // by another request: this endpoint simply needs a session.
                if refreshed || self.session_expired() {
                    return Err(self.rejection_error());
                }
                refreshed = true;
                retry.anonymous = false;
                client_id = self.refresh_client_id(&client_id).await?;
                continue;
            }
            if retry.anonymous && (resp.status().is_success() || resp.status().is_redirection()) {
                self.expire_session();
            }
            break resp;
        };

        if resp.status().is_redirection()
            && let Some(location) = resp.headers().get(LOCATION)
        {
            let url = location
                .to_str()
                .map(str::to_string)
                .map_err(|_| ApiError::ClientIdDiscovery("invalid redirect location".into()))?;
            return Ok(Some(ResolvedMedia {
                url,
                license_token: None,
            }));
        }

        let status = resp.status();
        if !status.is_success() {
            return Err(ApiError::Status {
                status: status.as_u16(),
                url: transcoding.url.clone(),
            });
        }

        let value: serde_json::Value = serde_json::from_str(&resp.text().await?)?;
        Ok(media_from_json(&value))
    }

    /// Best playable stream URL for a track: progressive first (plain file,
    /// no HLS), then plain HLS. Encrypted/DRM and snipped (Go+) variants are
    /// never used; when nothing is playable a clear error names the reason.
    pub async fn stream_url(&self, track: &Track) -> Result<String> {
        let mut candidates: Vec<&Transcoding> = Vec::new();
        if let Some(t) = track.progressive_transcoding() {
            candidates.push(t);
        }
        if let Some(t) = track.hls_transcoding()
            && !candidates.iter().any(|c| c.url == t.url)
        {
            candidates.push(t);
        }

        if candidates.is_empty() {
            let reason = match self.drm_only_reason(track).await? {
                Some(reason) => reason,
                None => {
                    "no progressive or plain-HLS transcoding (Go+ preview or unsupported format)"
                        .into()
                }
            };
            return Err(ApiError::Unplayable {
                id: track.id,
                reason,
            });
        }

        let mut last_reason = String::from("no playable transcoding");
        let track_authorization = track.track_authorization.as_deref();
        for transcoding in candidates {
            if transcoding.snipped == Some(true) {
                last_reason = "only a snipped Go+ preview is offered".into();
                continue;
            }
            match self
                .resolve_transcoding(transcoding, track_authorization)
                .await
            {
                Ok(Some(url)) => return Ok(url),
                Ok(None) => {
                    last_reason = "media endpoint returned no URL (rights-restricted)".into()
                }
                Err(ApiError::Status { status, .. }) => {
                    last_reason = format!("media endpoint answered HTTP {status}");
                }
                Err(err) => return Err(err),
            }
        }

        if let Some(reason) = self.drm_only_reason(track).await? {
            return Err(ApiError::Unplayable {
                id: track.id,
                reason,
            });
        }

        Err(ApiError::Unplayable {
            id: track.id,
            reason: last_reason,
        })
    }

    /// Default page size used by the shell.
    pub const fn default_limit() -> u32 {
        DEFAULT_LIMIT
    }

    /// Whether any encrypted (DRM) transcoding resolves for this track. Used
    /// only to produce a precise error message — encrypted streams are never
    /// played or decrypted by `scl`.
    async fn drm_only_reason(&self, track: &Track) -> Result<Option<String>> {
        let Some(media) = track.media.as_ref() else {
            return Ok(None);
        };
        let Some(encrypted) = media.transcodings.iter().find(|t| {
            t.format
                .as_ref()
                .and_then(|f| f.protocol.as_deref())
                .is_some_and(|p| p.contains("encrypted"))
        }) else {
            return Ok(None);
        };
        match self
            .resolve_transcoding(encrypted, track.track_authorization.as_deref())
            .await
        {
            Ok(Some(_)) => Ok(Some(DRM_ONLY_REASON.into())),
            Ok(None) => Ok(None),
            Err(ApiError::Unauthorized) => Err(ApiError::Unauthorized),
            Err(ApiError::ClientIdRejected) => Err(ApiError::ClientIdRejected),
            Err(_) => Ok(None),
        }
    }

    /// Resolve the FairPlay (`cbc-encrypted-hls`) playlist and the `skd://`
    /// asset id for a DRM-gated track. Used by the macOS helper only.
    pub async fn fairplay_source(&self, track: &Track) -> Result<FairplaySource> {
        let Some(transcoding) = track.media.as_ref().and_then(|media| {
            media.transcodings.iter().find(|t| {
                t.format
                    .as_ref()
                    .and_then(|f| f.protocol.as_deref())
                    .is_some_and(|p| p == "cbc-encrypted-hls")
            })
        }) else {
            return Err(ApiError::Unplayable {
                id: track.id,
                reason: "no FairPlay (cbc-encrypted-hls) transcoding".into(),
            });
        };

        let Some(playlist_url) = self
            .resolve_transcoding(transcoding, track.track_authorization.as_deref())
            .await?
        else {
            return Err(ApiError::Unplayable {
                id: track.id,
                reason: "FairPlay playlist did not resolve".into(),
            });
        };

        let resp = self.http.get(&playlist_url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(ApiError::Status {
                status: status.as_u16(),
                url: playlist_url,
            });
        }
        let playlist = resp.text().await?;
        let Some(asset_id) = parse_skd_asset_id(&playlist) else {
            return Err(ApiError::Unplayable {
                id: track.id,
                reason: "no skd:// key in the FairPlay playlist".into(),
            });
        };

        Ok(FairplaySource {
            playlist_url,
            asset_id,
        })
    }

    /// Resolve the PlayReady-capable (`ctr-encrypted-hls`) playlist and its
    /// license token for a DRM-gated track. Used by the Windows player.
    pub async fn playready_source(&self, track: &Track) -> Result<PlayreadySource> {
        let Some(transcoding) = playready_transcoding(track) else {
            return Err(ApiError::Unplayable {
                id: track.id,
                reason: "no PlayReady (ctr-encrypted-hls) transcoding".into(),
            });
        };
        let Some(media) = self
            .resolve_media(transcoding, track.track_authorization.as_deref())
            .await?
        else {
            return Err(ApiError::Unplayable {
                id: track.id,
                reason: "PlayReady playlist did not resolve".into(),
            });
        };
        Ok(PlayreadySource {
            playlist_url: media.url,
            license_token: media.license_token,
        })
    }
}

/// The media endpoint's answer: `{"url": …, "licenseAuthToken": …}`. `{}` is
/// the rights-restricted answer.
fn media_from_json(value: &serde_json::Value) -> Option<ResolvedMedia> {
    let text = |key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    Some(ResolvedMedia {
        url: text("url")?,
        license_token: text("licenseAuthToken"),
    })
}

/// The `ctr-encrypted-hls` transcoding PlayReady plays: the fMP4 AAC media
/// playlist, best quality first (the `audio/mpegurl` variant is a master
/// playlist).
fn playready_transcoding(track: &Track) -> Option<&Transcoding> {
    let candidates: Vec<&Transcoding> = track
        .media
        .as_ref()?
        .transcodings
        .iter()
        .filter(|t| {
            t.format
                .as_ref()
                .and_then(|f| f.protocol.as_deref())
                .is_some_and(|p| p == "ctr-encrypted-hls")
        })
        .collect();
    let is_mp4 = |t: &&Transcoding| {
        t.format
            .as_ref()
            .and_then(|f| f.mime_type.as_deref())
            .is_some_and(|m| m.starts_with("audio/mp4"))
    };
    let preset = |t: &&Transcoding, name: &str| t.preset.as_deref() == Some(name);
    candidates
        .iter()
        .find(|t| is_mp4(t) && preset(t, "aac_160k"))
        .or_else(|| candidates.iter().find(|t| is_mp4(t)))
        .or_else(|| candidates.first())
        .copied()
}

/// Extract the FairPlay asset id from an HLS playlist's `skd://` key URI.
fn parse_skd_asset_id(playlist: &str) -> Option<String> {
    let marker = "URI=\"skd://";
    let start = playlist.find(marker)? + marker.len();
    let rest = &playlist[start..];
    let end = rest.find('"')?;
    (!rest[..end].is_empty()).then(|| rest[..end].to_string())
}

/// Split an api-v2 `next_href` into a base URL and query pairs, dropping any
/// embedded `client_id` so the caller can append the current one. Pure so the
/// cursor shape is unit-tested.
fn cursor_parts(next_href: &str) -> Result<(String, Vec<(String, String)>)> {
    let mut url = reqwest::Url::parse(next_href).map_err(|e| ApiError::Url(e.to_string()))?;
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| key != "client_id")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.set_query(None);
    Ok((url.to_string(), pairs))
}

/// `/tracks?ids=` does not preserve the requested order; restore it so a
/// system playlist renders in its curated order. Duplicate ids collapse.
fn order_tracks_by_ids(ids: &[u64], tracks: Vec<Track>) -> Vec<Track> {
    let mut by_id: std::collections::HashMap<u64, Track> =
        tracks.into_iter().map(|track| (track.id, track)).collect();
    ids.iter()
        .filter_map(|id| by_id.remove(id))
        .collect::<Vec<_>>()
}

/// Fetch the SoundCloud homepage, look through its JS assets and pull the
/// public web-player `client_id` out of them.
async fn discover_client_id(http: &reqwest::Client) -> Result<String> {
    let home = http
        .get(WEB_HOME)
        .send()
        .await
        .map_err(|e| ApiError::ClientIdDiscovery(format!("homepage request failed: {e}")))?
        .text()
        .await?;

    let asset_re = Regex::new(ASSET_RE).expect("valid asset regex");
    let id_re = Regex::new(CLIENT_ID_RE).expect("valid client id regex");

    let mut seen = std::collections::HashSet::new();
    let assets: Vec<&str> = asset_re
        .find_iter(&home)
        .map(|m| m.as_str())
        .filter(|url| seen.insert(*url))
        .take(MAX_ASSETS)
        .collect();

    if assets.is_empty() {
        return Err(ApiError::ClientIdDiscovery(
            "no a-v2.sndcdn.com script assets on homepage".into(),
        ));
    }

    for asset in assets {
        let Ok(js) = http.get(asset).send().await else {
            continue;
        };
        let Ok(body) = js.text().await else {
            continue;
        };
        if let Some(caps) = id_re.captures(&body)
            && let Some(id) = caps.get(1)
        {
            return Ok(id.as_str().to_string());
        }
    }

    Err(ApiError::ClientIdDiscovery(format!(
        "no client_id found in {} assets",
        MAX_ASSETS
    )))
}

/// Media request URL exactly as the logged-out web player builds it:
/// the transcoding URL plus `client_id`, plus `track_authorization` when the
/// track object carries one. Pure so the shape is unit-tested.
pub fn media_request_url(
    transcoding_url: &str,
    client_id: &str,
    track_authorization: Option<&str>,
) -> String {
    let sep = if transcoding_url.contains('?') {
        '&'
    } else {
        '?'
    };
    let mut url = format!("{transcoding_url}{sep}client_id={client_id}");
    if let Some(token) = track_authorization {
        url.push_str("&track_authorization=");
        url.push_str(token);
    }
    url
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn likes_fixture_handles_both_shapes() {
        let raw = include_str!("../../tests/fixtures/likes_tracks.json");
        let collection: SearchCollection<LikedItem> = serde_json::from_str(raw).unwrap();
        let tracks: Vec<Track> = collection
            .collection
            .into_iter()
            .filter_map(LikedItem::into_track)
            .collect();
        assert_eq!(tracks.len(), 2, "bare and wrapped entries both parse");
        assert_eq!(tracks[0].title, "Liked (bare shape)");
        assert_eq!(tracks[1].title, "Liked (wrapped shape)");
    }

    #[test]
    fn me_playlists_fixture_parses() {
        let raw = include_str!("../../tests/fixtures/me_playlists.json");
        let collection: SearchCollection<Playlist> = serde_json::from_str(raw).unwrap();
        assert_eq!(collection.collection.len(), 2);
        assert_eq!(collection.collection[0].track_count, Some(12));
    }

    #[test]
    fn library_fixture_parses_every_entry_type() {
        let raw = include_str!("../../tests/fixtures/me_library.json");
        let collection: SearchCollection<LibraryItem> = serde_json::from_str(raw).unwrap();
        assert_eq!(collection.collection.len(), 4);
        let playlists: Vec<&Playlist> = collection
            .collection
            .iter()
            .filter_map(|item| item.playlist.as_ref())
            .collect();
        assert_eq!(playlists.len(), 2, "two saved albums");
        assert_eq!(playlists[0].title, "Modal Soul");
        assert!(playlists[0].is_album);
        assert_eq!(collection.collection[2].title(), "System playlist");
        assert_eq!(collection.collection[3].title(), "Aruarian Dance");
    }

    #[test]
    fn play_history_entries_keep_their_tracks_and_skip_deleted_ones() {
        let raw = r#"{"collection":[
            {"played_at":1700000000000,"track":{"id":7,"title":"lady brown"}},
            {"played_at":1690000000000,"track_id":8}
        ],"next_href":null}"#;
        let page: SearchCollection<PlayedTrack> = serde_json::from_str(raw).unwrap();
        let tracks: Vec<Track> = page
            .collection
            .into_iter()
            .filter_map(|p| p.track)
            .collect();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "lady brown");
    }

    #[test]
    fn a_401_with_a_token_is_retried_once_signed_out() {
        let mut retry = AuthRetry::default();
        assert!(!retry.try_anonymous(false), "no token: nothing to drop");
        assert!(retry.try_anonymous(true));
        assert!(retry.anonymous);
        assert!(!retry.try_anonymous(true), "only once per request");
    }

    #[test]
    fn an_expired_session_is_dropped_and_still_reported_as_a_session_error() {
        let client = Client::new().unwrap();
        client.set_auth_token(Some("token".into()));
        client.expire_session();
        assert!(!client.has_auth_token());
        assert!(client.session_expired());
        assert!(matches!(client.rejection_error(), ApiError::Unauthorized));
        // Signing in again clears it.
        client.set_auth_token(Some("fresh".into()));
        assert!(!client.session_expired());
    }

    #[test]
    fn client_id_rejection_maps_to_session_only_when_authed() {
        let client = Client::new().unwrap();
        assert!(
            matches!(client.rejection_error(), ApiError::ClientIdRejected),
            "anonymous 401 must blame the public client_id, not the session"
        );
        client.set_auth_token(Some("token".into()));
        assert!(matches!(client.rejection_error(), ApiError::Unauthorized));
    }

    #[test]
    fn chart_items_unwrap_tracks() {
        let raw = r#"{"collection":[{"track":{"id":1,"title":"trending"}},{"track":null}]}"#;
        let collection: SearchCollection<ChartItem> = serde_json::from_str(raw).unwrap();
        let tracks: Vec<Track> = collection
            .collection
            .into_iter()
            .filter_map(|item| item.track)
            .collect();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, 1);
    }

    #[test]
    fn fairplay_asset_id_parses_from_playlist() {
        let playlist = "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,\
                        URI=\"skd://e5b1d506fbfa536b9778af3621e90080\",\
                        KEYFORMAT=\"com.apple.streamingkeydelivery\"\n";
        assert_eq!(
            parse_skd_asset_id(playlist).as_deref(),
            Some("e5b1d506fbfa536b9778af3621e90080")
        );
        assert_eq!(parse_skd_asset_id("#EXTM3U"), None);
    }

    #[test]
    fn drm_reason_names_the_missing_component() {
        assert!(DRM_ONLY_REASON.contains("Widevine"));
        assert!(DRM_ONLY_REASON.contains("mpv"));
        assert!(DRM_ONLY_REASON.contains("not bypassed"));
    }

    #[test]
    fn media_request_url_matches_web_player_shape() {
        assert_eq!(
            media_request_url(
                "https://api-v2.soundcloud.com/media/soundcloud:tracks:1/x/stream/progressive",
                "cid",
                None
            ),
            "https://api-v2.soundcloud.com/media/soundcloud:tracks:1/x/stream/progressive?client_id=cid"
        );
        // URLs that already carry a query keep it, and track_authorization is
        // appended exactly like the logged-out web player does.
        assert_eq!(
            media_request_url(
                "https://api-v2.soundcloud.com/media/x/stream/hls?foo=bar",
                "cid",
                Some("jwt")
            ),
            "https://api-v2.soundcloud.com/media/x/stream/hls?foo=bar&client_id=cid&track_authorization=jwt"
        );
    }

    #[test]
    fn track_authorization_field_parses() {
        let raw = include_str!("../../tests/fixtures/track.json");
        // The real fixture carries a token minted for anonymous playback; the
        // model must keep it so media requests can forward it.
        let track: Track = serde_json::from_str(raw).unwrap();
        assert!(track.track_authorization.is_some());
        assert!(!track.track_authorization.unwrap().is_empty());

        let mut value: serde_json::Value = serde_json::from_str(raw).unwrap();
        value.as_object_mut().unwrap().remove("track_authorization");
        let track: Track = serde_json::from_value(value).unwrap();
        assert!(track.track_authorization.is_none(), "field is optional");
    }

    #[test]
    fn search_fixture_parses() {
        let raw = include_str!("../../tests/fixtures/search_tracks.json");
        let results: SearchCollection<Track> = serde_json::from_str(raw).unwrap();
        assert!(!results.collection.is_empty());
        assert!(results.total_results.unwrap() > 0);
    }

    #[test]
    fn resolve_fixture_parses() {
        let raw = include_str!("../../tests/fixtures/resolve_track.json");
        let resolved: Resolved = serde_json::from_str(raw).unwrap();
        assert!(matches!(resolved, Resolved::Track(_)));
    }

    #[test]
    fn discovery_regexes_match_asset_js() {
        let js = r#"window.__sc_hydration = [{"hydratable":"user"}];var s={client_id:"a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6",foo:1};"#;
        let re = Regex::new(CLIENT_ID_RE).unwrap();
        let caps = re.captures(js).unwrap();
        assert_eq!(&caps[1], "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6");
    }

    #[test]
    fn mixed_search_fixture_parses_every_kind() {
        let raw = include_str!("../../tests/fixtures/search_mixed.json");
        let results: SearchCollection<SearchItem> = serde_json::from_str(raw).unwrap();
        let kinds: Vec<&str> = results.collection.iter().map(SearchItem::kind).collect();
        assert!(kinds.contains(&"track"), "kinds: {kinds:?}");
        assert!(kinds.contains(&"playlist"), "kinds: {kinds:?}");
        assert!(kinds.contains(&"user"), "kinds: {kinds:?}");
        assert!(results.total_results.unwrap() > 0);

        let tracks: Vec<Track> = results
            .collection
            .iter()
            .filter_map(|item| item.clone().track())
            .collect();
        assert!(!tracks.is_empty());
        assert!(!tracks[0].title.is_empty());
    }

    #[test]
    fn album_search_fixture_parses() {
        let raw = include_str!("../../tests/fixtures/search_albums.json");
        let results: SearchCollection<Playlist> = serde_json::from_str(raw).unwrap();
        assert!(!results.collection.is_empty());
        assert!(results.collection.iter().all(|album| album.is_album));
        assert!(results.collection[0].track_count.unwrap_or(0) > 0);
    }

    #[test]
    fn mixed_selections_fixture_parses_both_card_kinds() {
        let raw = include_str!("../../tests/fixtures/mixed_selections.json");
        let sections: Vec<Selection> = serde_json::from_str::<SearchCollection<Selection>>(raw)
            .unwrap()
            .collection;
        assert!(!sections.is_empty());
        let items: Vec<SelectionItem> = sections
            .into_iter()
            .flat_map(|section| section.items.collection)
            .collect();
        assert!(
            items
                .iter()
                .any(|item| matches!(item, SelectionItem::Playlist(_))),
            "playlist cards"
        );
        assert!(
            items
                .iter()
                .any(|item| matches!(item, SelectionItem::SystemPlaylist(_))),
            "system playlist cards"
        );
        assert!(items.iter().all(|item| !item.title().is_empty()));
    }

    #[test]
    fn system_playlist_fixture_parses_and_exposes_ids() {
        let raw = include_str!("../../tests/fixtures/system_playlist.json");
        let playlist: SystemPlaylist = serde_json::from_str(raw).unwrap();
        assert_eq!(playlist.title, "Trap");
        assert_eq!(playlist.track_ids().len(), 5);
        assert!(playlist.cover_url().is_some());
    }

    #[test]
    fn track_playlists_fixture_parses() {
        let raw = include_str!("../../tests/fixtures/track_playlists.json");
        let results: SearchCollection<Playlist> = serde_json::from_str(raw).unwrap();
        assert_eq!(results.collection.len(), 2);
        assert!(results.collection[0].track_count.unwrap_or(0) > 0);
    }

    #[test]
    fn tracks_batch_fixture_parses() {
        let raw = include_str!("../../tests/fixtures/tracks_batch.json");
        let tracks: Vec<Track> = serde_json::from_str(raw).unwrap();
        assert_eq!(tracks.len(), 2);
        assert!(tracks.iter().all(|track| !track.title.is_empty()));
    }

    #[test]
    fn cursor_parts_strips_client_id_and_keeps_cursor_params() {
        let (base, pairs) = cursor_parts(
            "https://api-v2.soundcloud.com/users/1/tracks?offset=2011-08-21T02%3A10%3A35.000Z%2Ctracks%2C42&limit=5&client_id=stale",
        )
        .unwrap();
        assert_eq!(base, "https://api-v2.soundcloud.com/users/1/tracks");
        assert!(
            pairs.iter().all(|(key, _)| key != "client_id"),
            "stale client id must be dropped: {pairs:?}"
        );
        assert!(pairs.iter().any(|(key, _)| key == "offset"));
        assert!(pairs.iter().any(|(key, _)| key == "limit"));
    }

    #[test]
    fn order_tracks_by_ids_restores_requested_order() {
        let make = |id: u64| Track {
            id,
            title: format!("track {id}"),
            ..Default::default()
        };
        let ordered = order_tracks_by_ids(&[3, 1, 2], vec![make(1), make(2), make(3)]);
        assert_eq!(
            ordered.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![3, 1, 2]
        );
        // Missing ids are skipped rather than leaving holes.
        let ordered = order_tracks_by_ids(&[9, 1], vec![make(1)]);
        assert_eq!(ordered.iter().map(|t| t.id).collect::<Vec<_>>(), vec![1]);
    }

    #[test]
    fn search_filters_build_api_params() {
        let filters = SearchFilters {
            genre: Some("techno".into()),
            duration: Some("long".into()),
            license: Some("to_share".into()),
            created_at: Some("last_month".into()),
            sort: Some("created_at".into()),
        };
        let params = filters.params();
        assert!(params.contains(&("filter.genre", "techno".to_string())));
        assert!(params.contains(&("filter.duration", "long".to_string())));
        assert!(params.contains(&("filter.license", "to_share".to_string())));
        assert!(params.contains(&("filter.created_at", "last_month".to_string())));
        assert!(params.contains(&("sort", "created_at".to_string())));
        assert!(SearchFilters::default().is_empty());
    }
}
