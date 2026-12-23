# Ad filtering in soundclied

soundclied plays SoundCloud through `api-v2.soundcloud.com` as an anonymous
client and uses mpv for audio only. This document explains how "ads" appear
(or rather: do not appear) on that path, what the in-CLI filter drops, and
how that is verified.

Browser filtering (Firefox + AdGuard, etc.) stays with the browser; it is a
separate tool and this client does not touch it.

## How monetization shows up in api-v2

A track object carries the relevant markers:

| Field | Values seen | Meaning |
| --- | --- | --- |
| `policy` | `ALLOW`, `SNIP`, `BLOCK`, `MONETIZE` | rights/availability policy |
| `monetization_model` | `NOT_APPLICABLE`, `AD_SUPPORTED`, `SUB_HIGH_TIER`, `SUB_HIGH_TIER_AD_SUPPORTED`, `BLACKBOX` | how the track earns money |
| `streamable` | `true` / `false` | whether media can be streamed at all |
| `media.transcodings[].format.protocol` | `progressive`, `hls`, `cbc-encrypted-hls`, `ctr-encrypted-hls` | delivery format; encrypted variants are DRM |
| `media.transcodings[].snipped` | `true` / `false` | Go+ preview (usually 30 s) instead of the full track |

Audio ads are **not** injected into api-v2 responses for anonymous clients.
SoundCloud monetizes inside its official clients (authenticated sessions,
DRM/HLS paths); a third-party client that only uses plain progressive streams
never receives an ad segment to play.

## Sampled marker matrix

Collected from 80 tracks over 10 search queries (anonymous client, macOS,
Feb 2026). "playable" = the progressive or
plain-HLS endpoint returned a media URL.

| policy | monetization_model | n | playable | snippets | DRM-only |
| --- | --- | ---: | ---: | ---: | ---: |
| `MONETIZE` | `BLACKBOX` | 53 | 53 | 0 | 0 |
| `MONETIZE` | `AD_SUPPORTED` | 22 | 10 | 0 | 0 |
| `ALLOW` | `NOT_APPLICABLE` | 3 | 3 | 0 | 0 |
| `SNIP` | `SUB_HIGH_TIER` | 2 | 2 *(snippets)* | 2 | 0 |

Observations:

* `BLACKBOX` monetized tracks (typical for independent/creator uploads) play
  fine. Blocking them would break most of the catalogue, so the filter keeps
  them.
* Unplayable `AD_SUPPORTED` tracks are the major-label/DRM ones: their
  progressive and HLS endpoints answer `404`/`{}` for anonymous listeners.
  There is no ad to skip — playback simply is not available, and soundclied
  reports it as "unplayable" and moves on.
* Plain HLS answered `HTTP 404` for **every** sampled track; progressive is
  the only protocol that works anonymously. soundclied therefore prefers
  progressive and only falls back to plain HLS.
* Every stream that resolved had an mpv-reported duration equal to the API
  duration (Δ = 0.00 s over 10 live plays, see below): the progressive file is
  the full track, no pre-roll or stitched ad.

## Filter rules

Static (`soundclied::adblock::classify`, metadata only):

| Condition | Verdict |
| --- | --- |
| `policy == BLOCK` | skip — "blocked in this region" |
| `streamable == false` | skip |
| no `media` / no transcodings | skip |
| only encrypted transcodings | skip — "DRM (Widevine) only" (macOS: playable via FairPlay) |
| every plain transcoding `snipped == true` | skip — "Go+ preview only" |
| otherwise (incl. `AD_SUPPORTED`, `BLACKBOX`, `MONETIZE`) | **try to play** |

On macOS the shell treats DRM-only entries as playable, because the FairPlay
helper can play them (`docs/fairplay.md`); the static `⊘` rule below still
applies on other platforms.

Runtime (`soundclied::adblock::resolve_playable`): each candidate's stream URL
is resolved in queue order; entries that fail (`404`, empty `{}`, DRM) are
dropped with their reason and the next track plays. A queue can therefore
never stall on, or fall through to, an ad or a dead entry.

## Verification

* Fixture tests — `cargo test adblock` (offline):
  * a normal track and every track of a real playlist survive the filter;
  * a Go+ snippet is dropped (`GoPlusPreview`);
  * synthetic `BLOCK`, `streamable=false` and missing-media variants are
    dropped with the right reason;
  * an `AD_SUPPORTED` track with a valid progressive transcoding is kept —
    monetization markers alone never block playback.
* Live smoke — `scripts/adcheck.sh [query] [count]` searches through the
  filter, streams tracks with mpv and compares the mpv duration with the API
  duration (tolerance 1.5 s). Ads, pre-rolls and Go+ snippets all change the
  duration, so a match proves nothing ad-shaped was inserted:

  ```
  $ scripts/adcheck.sh nujabes 5      # 5/5, Δ=0.00s (DRM entries skipped)
  $ scripts/adcheck.sh "lofi hip hop" 5   # 5/5, Δ=0.00s (incl. two 1–2 h mixes)
  ```

## Limits

* DRM (`cbc-/ctr-encrypted-hls`), Go+ snippets and region blocks are respected,
  never bypassed. Those tracks show a clear "unplayable" message instead.
* If SoundCloud ever starts serving ad-stitched progressive streams, the
  duration check in `scripts/adcheck.sh` fails — that is the regression alarm.
