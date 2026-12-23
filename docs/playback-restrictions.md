# Why some SoundCloud tracks don't play

`scl` plays what SoundCloud serves to its own web player, and nothing more.
When a track doesn't play, SoundCloud's API refused the stream (HTTP 404 or
an empty answer). No filter on the `scl` side is involved. Tracks fall into
these groups:

| group | what SoundCloud serves | what `scl` does |
|---|---|---|
| **plays** | a plain progressive or HLS stream | plays it with `mpv` |
| **DRM-gated** | only encrypted HLS (FairPlay `cbc`, Widevine/PlayReady `ctr`) | macOS: FairPlay helper ([fairplay.md](fairplay.md)) · Windows: PlayReady through the system media player · Linux: marked `⊘`, use `web` or `alt` |
| **Go+ preview** | a 30-second snippet (`snipped: true`) | skips it; full playback needs a Go+ account |
| **region-blocked** | nothing in your country | marked `⊘` |

## DRM-gated tracks

These are usually official label uploads (`policy=MONETIZE`). Their plain
streams answer 404 even with a logged-in session. Browsers play them through
a content-decryption module (CDM), and `mpv` has none. `scl` never decrypts
anything itself. It hands the encrypted stream to the operating system's own
licensed player:

- **macOS:** Apple's FairPlay through `AVPlayer` in the small `scl-fairplay`
  helper, built along with `scl`.
- **Windows:** Microsoft PlayReady through the WinRT `MediaPlayer`.
- **Linux:** no system CDM is available. `web` opens the track in your
  browser, and `alt` searches for another upload of it.

## Go+ previews

Logging in doesn't change these unless your account has Go+. Then the full
stream is served and `scl` plays it.

## What `scl` does when a stream fails

- It forwards the `track_authorization` token on media requests, as the web
  player does.
- A stream that dies mid-play (an expired signed URL) is resolved again once
  before the track is skipped.
- Unplayable tracks show `⊘` with the reason, and the queue moves on.
  `force <n>` retries a marked entry.
- The public `client_id` rotates every so often. A 401 makes `scl` fetch the
  current one and retry, so this never shows up as a login error.
