# Native FairPlay playback (macOS)

`scl` can play SoundCloud's DRM-gated tracks on macOS through a small native
helper. It uses **Apple's FairPlay CDM**, which ships with macOS, via
`AVPlayer` + `AVContentKeySession`. There is no WebView, no Electron, no
Widevine, and no key extraction.

## Why this is allowed

SoundCloud serves two encrypted variants for gated tracks: Widevine
(`ctr-encrypted-hls`) and FairPlay (`cbc-encrypted-hls`). The macOS helper asks
SoundCloud's own FairPlay endpoint for the content key and hands the encrypted
CKC to Apple's CDM. That is the licensed playback path Apple and SoundCloud
designed; `scl` never sees a content key, never decrypts, and never downloads
the track.

## How it works

```
scl (Rust shell)
  └─ scl-fairplay (Swift, ~57 MB while playing)
        ├─ AVPlayer → cbc-encrypted HLS
        └─ AVContentKeySession(.fairPlayStreaming)
              ├─ GET  license.media-streaming.soundcloud.cloud/playback/fairplay   (certificate)
              ├─ SPC  (makeStreamingContentKeyRequestData)
              ├─ POST …/playback/fairplay   spc=…&assetId=…                       (CKC)
              └─ processContentKeyResponse → AVPlayer decrypts
```

1. Rust resolves the track's `cbc-encrypted-hls` transcoding through api-v2,
   follows the signed media URL, fetches the playlist and reads the
   `skd://<asset-id>` key URI.
2. Rust lazily spawns `scl-fairplay` and sends
   `{"cmd":"load","playlist":…,"asset_id":…}` over stdin.
3. The helper fetches the certificate, generates an SPC, exchanges it for a CKC,
   and plays. It emits `position`/`state`/`ended`/`error` events as JSON lines.
4. The Rust shell keeps the queue and the status line in sync
   (play/pause/seek/volume). The helper is killed when playback switches to
   mpv, so idle memory is zero.

## Build

`build.rs` compiles `native/fairplay/main.swift` with `swiftc` and copies the
binary next to `scl` (`target/<profile>/scl-fairplay`). It needs the Xcode
Command Line Tools (the same SDK the rest of the project uses). If `swiftc` is
missing, the build still succeeds; DRM tracks then fall back to the old
`⊘`/`web` behavior.

## Memory

Measured on a Mac (2026-11-11, two gated tracks):

| | RSS |
|---|---|
| `scl-fairplay` while playing | 55.5–56.9 MB |
| `scl-fairplay` when switched to mpv | 0 (process killed) |

For comparison, a hidden WKWebView + SoundCloud widget measured ~313 MB total;
native FairPlay is ~5× smaller and uses no WebKit page.

## Limits

- **macOS only.** Linux/Windows keep the `⊘` marker and the `web`/`alt` workarounds
  until a browser fallback is added.
- Go+ previews are still previews (subscription), regardless of CDM.
- FairPlay is streaming-only here; no offline/persistent licenses.
- SoundCloud can change the FairPlay endpoint or the `skd://` shape; the helper
  reports a clear error and the queue continues.

## Source

- `native/fairplay/main.swift`: the helper.
- `src/fairplay.rs`: starts the helper and talks to it.
