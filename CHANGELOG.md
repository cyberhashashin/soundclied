# Changelog

## Unreleased

### Login
- `scl login` uses your default browser on macOS, Linux and Windows. On Linux
  and Windows, Chrome and its relatives open a separate window just for
  signing in, which closes by itself and whose data is deleted.
- Safari works, and `scl` says so when macOS blocks it from reading a browser.
- Vivaldi, Opera and Arc are recognized.

### Playback
- mpv uses far less memory on macOS: about 32 MB while playing, down from
  140 to 235 MB.

## 0.1.0

The first public release.

### Interface
- A full-screen terminal UI: a tab bar (home, trending, explore, likes,
  profile, help), the current view, a prompt and a player line. Opening a
  tab or list replaces the view. Pages (settings, queue, profiles…) open on
  top of it and give it back when closed.
- Mouse support throughout. Click to play, right-click to queue, wheel to
  scroll. Hovered text lights up, and the seek bar shows a knob and the time
  under the mouse.
- Type a song to search. `/` opens a menu of every command, and `@` finds
  people.
- 8 color themes, `NO_COLOR` support, and a plain line mode for pipes.

### Music
- Search tracks, albums, playlists and people, with filters for track search.
- Your likes, playlists, following feed, personalized home and mixes (Your
  Mix, Daily Drops, Weekly Wave) once logged in.
- Trending, SoundCloud's editorial rows, genre charts and similar-tracks
  radio.
- Profiles with an ASCII avatar and banner, and tabs for tracks, albums,
  playlists, likes and your own history.

### Playback
- Plays through `mpv`: queue, shuffle, repeat, play-next, seek, volume,
  history, and resuming your last session.
- An animated now-playing view with album art.
- DRM-only tracks play through the system's licensed player: FairPlay on
  macOS, PlayReady on Windows (experimental).

### Platforms
- macOS (Apple silicon and Intel), Linux and Windows 10/11.
- Ready-made downloads: one for every Mac, Linux on x86_64 and ARM64, and
  Windows. A one-line installer for macOS and Linux sets everything up,
  mpv included.
- Login without a password: browser sign-in or a pasted token. The token
  stays on your machine and goes only to SoundCloud.
