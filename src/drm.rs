//! Playback of SoundCloud's DRM-gated tracks through the DRM the operating
//! system ships: FairPlay on macOS ([`crate::fairplay`], a small Swift
//! helper) and PlayReady on Windows ([`crate::playready`], in-process through
//! the Windows media stack). Both take licenses from SoundCloud's own license
//! server, exactly like the web player does; nothing is extracted or
//! decrypted by us. Linux has no system DRM, so those tracks stay
//! browser-only there.
//!
//! The command/event protocol is shared so `playback` drives either one the
//! same way; this module also holds the platform-neutral pieces (license
//! URL, HLS playlist parsing) so they are unit-tested everywhere.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

#[cfg(target_os = "macos")]
pub use crate::fairplay::FairplayPlayer as DrmPlayer;
#[cfg(windows)]
pub use crate::playready::PlayreadyPlayer as DrmPlayer;

/// The DRM system this build plays protected tracks with, for messages.
#[cfg(target_os = "macos")]
pub const NAME: &str = "FairPlay";
#[cfg(windows)]
pub const NAME: &str = "PlayReady";
#[cfg(not(any(target_os = "macos", windows)))]
pub const NAME: &str = "none";

/// Whether this build can play DRM-only tracks at all.
pub const SUPPORTED: bool = cfg!(any(target_os = "macos", windows));

/// SoundCloud's license server (the web player's `licenseUrl` base).
pub const LICENSE_HOST: &str = "https://license.media-streaming.soundcloud.cloud";

/// A command for the DRM player. Serialized as one JSON line for the macOS
/// helper (`{"cmd":"load","playlist":…}`).
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "lowercase")]
pub enum DrmCommand {
    Load {
        /// The encrypted HLS media playlist.
        playlist: String,
        /// FairPlay: the `skd://` asset id.
        #[serde(skip_serializing_if = "Option::is_none")]
        asset_id: Option<String>,
        /// The `licenseAuthToken` the media endpoint hands out with the
        /// playlist; the web player sends it as `?license_token=`.
        #[serde(skip_serializing_if = "Option::is_none")]
        license_token: Option<String>,
        autoplay: bool,
    },
    Play,
    Pause,
    Seek {
        ms: u64,
    },
    Volume {
        value: f64,
    },
    Stop,
    Quit,
}

/// What the DRM player reports back.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(tag = "ev", rename_all = "lowercase")]
pub enum DrmEvent {
    Ready,
    Loaded,
    Key {
        #[serde(default)]
        bytes: Option<u64>,
    },
    State {
        paused: bool,
    },
    Position {
        ms: i64,
        #[serde(default)]
        duration_ms: Option<i64>,
        #[serde(default)]
        paused: bool,
    },
    Ended,
    Error {
        message: String,
    },
}

/// The license request URL for `system` (`fairplay`, `playready`,
/// `widevine`), with the playlist's token the way the web player adds it.
pub fn license_url(system: &str, token: Option<&str>) -> String {
    let base = format!("{LICENSE_HOST}/playback/{system}");
    match token.filter(|token| !token.is_empty()) {
        Some(token) => {
            let mut url = reqwest::Url::parse(&base).expect("static license URL");
            url.query_pairs_mut().append_pair("license_token", token);
            url.to_string()
        }
        None => base,
    }
}

/// The pieces of an fMP4 HLS media playlist, as absolute URLs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsMedia {
    /// The `EXT-X-MAP` init segment (`ftyp` + `moov`, with the `pssh` boxes).
    pub init: String,
    /// Media segments (`moof` + `mdat`), in order.
    pub segments: Vec<String>,
    /// Sum of the `EXTINF` durations.
    pub duration_ms: u64,
}

/// Parse an fMP4 HLS media playlist. `None` when the playlist has no init
/// segment or no media (a master playlist, say).
pub fn hls_media(playlist: &str, base: &str) -> Option<HlsMedia> {
    let base = reqwest::Url::parse(base).ok()?;
    let absolute = |reference: &str| base.join(reference).ok().map(String::from);
    let mut init = None;
    let mut segments = Vec::new();
    let mut seconds = 0.0_f64;
    for line in playlist.lines().map(str::trim) {
        if let Some(attributes) = line.strip_prefix("#EXT-X-MAP:") {
            init = attribute(attributes, "URI").and_then(|uri| absolute(&uri));
        } else if let Some(info) = line.strip_prefix("#EXTINF:") {
            let length = info.split(',').next().unwrap_or_default().trim();
            seconds += length.parse::<f64>().unwrap_or(0.0).max(0.0);
        } else if !line.is_empty() && !line.starts_with('#') {
            segments.push(absolute(line)?);
        }
    }
    (!segments.is_empty()).then_some(())?;
    Some(HlsMedia {
        init: init?,
        segments,
        duration_ms: (seconds * 1000.0).round() as u64,
    })
}

/// The first variant of an HLS master playlist, as an absolute URL; `None`
/// for a media playlist.
pub fn hls_first_variant(playlist: &str, base: &str) -> Option<String> {
    let base = reqwest::Url::parse(base).ok()?;
    let mut lines = playlist.lines().map(str::trim);
    lines.find(|line| line.starts_with("#EXT-X-STREAM-INF"))?;
    let variant = lines.find(|line| !line.is_empty() && !line.starts_with('#'))?;
    base.join(variant).ok().map(String::from)
}

/// Segments fetched at once by [`download_fmp4`].
const PARALLEL_SEGMENTS: usize = 6;

/// Fetch the media playlist (following a master playlist), then the init
/// segment and every media segment, concatenated into one fragmented MP4
/// (the Windows player's `mp4` path). Returns the bytes and the length.
pub async fn download_fmp4(
    http: &reqwest::Client,
    playlist: &str,
) -> Result<(Vec<u8>, u64), String> {
    let mut url = playlist.to_string();
    let mut text = fetch_text(http, &url).await?;
    if let Some(variant) = hls_first_variant(&text, &url) {
        text = fetch_text(http, &variant).await?;
        url = variant;
    }
    let media = hls_media(&text, &url).ok_or("the playlist has no fMP4 segments")?;
    let urls: Vec<String> = std::iter::once(media.init).chain(media.segments).collect();

    let limit = Arc::new(tokio::sync::Semaphore::new(PARALLEL_SEGMENTS));
    let mut tasks = tokio::task::JoinSet::new();
    for (index, url) in urls.iter().cloned().enumerate() {
        let http = http.clone();
        let limit = Arc::clone(&limit);
        tasks.spawn(async move {
            let _permit = limit.acquire_owned().await;
            (index, fetch_bytes(&http, &url).await)
        });
    }
    let mut parts: Vec<Option<Vec<u8>>> = vec![None; urls.len()];
    while let Some(joined) = tasks.join_next().await {
        let (index, part) = joined.map_err(|e| format!("download task: {e}"))?;
        parts[index] = Some(part.map_err(|e| {
            let what = if index == 0 {
                "init segment"
            } else {
                "segment"
            };
            format!("{what} {index}: {e}")
        })?);
    }
    let mut bytes = Vec::new();
    for (index, part) in parts.into_iter().flatten().enumerate() {
        if index == 0 {
            bytes.extend_from_slice(&part);
        } else {
            bytes.extend_from_slice(&fragment_boxes(&part));
        }
    }
    Ok((bytes, media.duration_ms))
}

/// A CMAF media segment's `moof` + `mdat` pairs, without the `styp`/`sidx`
/// boxes that only index the segment itself: stitched together, those would
/// describe a single segment as if it were the whole file. Sample offsets
/// are relative to each `moof`, so dropping them moves nothing. Unparsable
/// input comes back unchanged.
pub fn fragment_boxes(segment: &[u8]) -> Vec<u8> {
    let mut kept = Vec::with_capacity(segment.len());
    let mut at = 0;
    while at < segment.len() {
        let Some(header) = segment.get(at..at + 8) else {
            return segment.to_vec();
        };
        let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let size = match size32 {
            0 => segment.len() - at,
            1 => match segment.get(at + 8..at + 16) {
                Some(large) => u64::from_be_bytes(large.try_into().expect("8 bytes")) as usize,
                None => return segment.to_vec(),
            },
            size => size,
        };
        if size < 8 || at + size > segment.len() {
            return segment.to_vec();
        }
        if !matches!(&header[4..8], b"styp" | b"sidx") {
            kept.extend_from_slice(&segment[at..at + size]);
        }
        at += size;
    }
    kept
}

async fn fetch_text(http: &reqwest::Client, url: &str) -> Result<String, String> {
    let bytes = fetch_bytes(http, url).await?;
    String::from_utf8(bytes).map_err(|_| "the playlist is not text".to_string())
}

async fn fetch_bytes(http: &reqwest::Client, url: &str) -> Result<Vec<u8>, String> {
    let response = http
        .get(url)
        .send()
        .await
        .map_err(|e| format!("download failed: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("download answered HTTP {}", status.as_u16()));
    }
    response
        .bytes()
        .await
        .map(|bytes| bytes.to_vec())
        .map_err(|e| format!("download failed: {e}"))
}

/// A quoted or bare attribute from an HLS attribute list.
fn attribute(list: &str, name: &str) -> Option<String> {
    let mut rest = list;
    while !rest.is_empty() {
        let (key, after) = rest.split_once('=')?;
        let key = key.trim().trim_start_matches(',').trim();
        let (value, tail) = if let Some(quoted) = after.strip_prefix('"') {
            let end = quoted.find('"')?;
            (&quoted[..end], &quoted[end + 1..])
        } else {
            match after.find(',') {
                Some(end) => (&after[..end], &after[end..]),
                None => (after, ""),
            }
        };
        if key == name {
            return Some(value.to_string());
        }
        rest = tail.trim_start_matches(',');
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn license_url_carries_the_token_like_the_web_player() {
        assert_eq!(
            license_url("playready", None),
            "https://license.media-streaming.soundcloud.cloud/playback/playready"
        );
        assert_eq!(
            license_url("playready", Some("a b+c")),
            "https://license.media-streaming.soundcloud.cloud/playback/playready?license_token=a+b%2Bc"
        );
        assert_eq!(
            license_url("fairplay", Some("")),
            "https://license.media-streaming.soundcloud.cloud/playback/fairplay"
        );
    }

    #[test]
    fn load_serializes_for_the_fairplay_helper() {
        let load = DrmCommand::Load {
            playlist: "https://x/p.m3u8".into(),
            asset_id: Some("abc".into()),
            license_token: None,
            autoplay: true,
        };
        let json = serde_json::to_string(&load).unwrap();
        assert_eq!(
            json,
            r#"{"cmd":"load","playlist":"https://x/p.m3u8","asset_id":"abc","autoplay":true}"#
        );
        assert_eq!(
            serde_json::to_string(&DrmCommand::Quit).unwrap(),
            r#"{"cmd":"quit"}"#
        );
        let event: DrmEvent =
            serde_json::from_str(r#"{"ev":"position","ms":1500,"duration_ms":9000}"#).unwrap();
        assert_eq!(
            event,
            DrmEvent::Position {
                ms: 1500,
                duration_ms: Some(9000),
                paused: false
            }
        );
    }

    #[test]
    fn hls_segments_read_the_init_and_media_segments() {
        // The shape SoundCloud serves for `ctr-encrypted-hls` (trimmed).
        let playlist = r#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="data:text/plain;base64,AAAA",KEYFORMAT="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",KEYFORMATVERSIONS="1"
#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,URI="data:text/plain;charset=UTF-16;base64,BBBB",KEYFORMAT="com.microsoft.playready",KEYFORMATVERSIONS="1"
#EXT-X-MAP:URI="https://cdn.example/cenc/x/init.mp4?expires=1&Signature=a~b"
#EXTINF:5.0,
https://cdn.example/cenc/x/1.m4s?expires=1
#EXTINF:5.0,
2.m4s?expires=1
#EXT-X-ENDLIST
"#;
        let media = hls_media(playlist, "https://cdn.example/cenc/x/playlist.m3u8").unwrap();
        assert_eq!(
            media.init,
            "https://cdn.example/cenc/x/init.mp4?expires=1&Signature=a~b"
        );
        assert_eq!(
            media.segments,
            [
                "https://cdn.example/cenc/x/1.m4s?expires=1",
                "https://cdn.example/cenc/x/2.m4s?expires=1"
            ]
        );
        assert_eq!(media.duration_ms, 10_000);
        assert_eq!(hls_first_variant(playlist, "https://cdn.example/"), None);
        // A playlist without an init segment is not fMP4.
        assert!(hls_media("#EXTM3U\na.ts\n", "https://cdn.example/").is_none());
        assert!(
            hls_media(
                "#EXTM3U\n#EXT-X-MAP:URI=\"i.mp4\"\n",
                "https://cdn.example/"
            )
            .is_none()
        );
    }

    #[test]
    fn master_playlists_lead_to_their_first_variant() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=160000,CODECS=\"mp4a.40.2\"\nmedia/160.m3u8?x=1\n#EXT-X-STREAM-INF:BANDWIDTH=96000\nmedia/96.m3u8\n";
        assert_eq!(
            hls_first_variant(master, "https://cdn.example/cenc/master.m3u8").as_deref(),
            Some("https://cdn.example/cenc/media/160.m3u8?x=1")
        );
        assert!(hls_media(master, "https://cdn.example/").is_none());
    }

    fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn segments_keep_only_their_fragments() {
        let moof = mp4_box(b"moof", &[1, 2, 3]);
        let mdat = mp4_box(b"mdat", &[9; 16]);
        let segment = [
            mp4_box(b"styp", b"msdh"),
            mp4_box(b"sidx", &[0; 12]),
            moof.clone(),
            mdat.clone(),
        ]
        .concat();
        assert_eq!(
            fragment_boxes(&segment),
            [moof.clone(), mdat.clone()].concat()
        );
        // Already bare: unchanged.
        let bare = [moof, mdat].concat();
        assert_eq!(fragment_boxes(&bare), bare);
        // Truncated or corrupt: passed through rather than mangled.
        let truncated = &segment[..segment.len() - 3];
        assert_eq!(fragment_boxes(truncated), truncated);
        assert_eq!(fragment_boxes(&[0, 0, 0, 4, b'x']), [0, 0, 0, 4, b'x']);
    }

    #[test]
    fn hls_attributes_parse_quoted_and_bare_values() {
        let list = r#"METHOD=SAMPLE-AES-CTR,URI="data:a,b=c",KEYFORMATVERSIONS="1",BYTERANGE=10@0"#;
        assert_eq!(attribute(list, "METHOD").as_deref(), Some("SAMPLE-AES-CTR"));
        assert_eq!(attribute(list, "URI").as_deref(), Some("data:a,b=c"));
        assert_eq!(attribute(list, "BYTERANGE").as_deref(), Some("10@0"));
        assert_eq!(attribute(list, "MISSING"), None);
    }
}
