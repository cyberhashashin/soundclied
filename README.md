<p align="center">
  <img src="docs/images/logo.png" alt="soundcli" width="520">
</p>

<h3 align="center">The SoundCloud CLI</h3>

<p align="center">
  Stream, search and browse SoundCloud from your terminal: your likes,
  playlists and mixes, with full mouse support.
</p>

<p align="center">
  <a href="https://cyberhashashin.github.io/soundclied/"><b>See the website</b></a>
</p>

<p align="center">
  <img src="docs/images/demo.gif" alt="A short demo: the home screen, searching for a song and playing it, hovering and clicking the seek bar, an artist's profile, and the now-playing view with cover art" width="900">
</p>

```sh
curl -fsSL https://raw.githubusercontent.com/cyberhashashin/soundclied/main/install.sh | sh
```

<p align="center">
  Installs on macOS and Linux, mpv included. Windows and other ways are under <a href="#install">Install</a>.
</p>

The project is called soundclied, and the binary is `scl`. On macOS and
Windows even DRM-protected tracks play, through the system's own FairPlay or
PlayReady.

## Highlights

- **A full-screen, mouse-friendly UI.** Tabs for home, trending, explore,
  likes, your profile and help. Click a song to play it, right-click to queue
  it, and hover the progress bar to see where a click would seek.
- **Type to search.** Type a song and press Enter. `/` opens a menu of every
  command, and `@name` finds people.
- **Your SoundCloud:** likes, playlists, the feed from people you follow,
  Your Mix, Daily Drops and stations, recently played, and profiles with an
  ASCII avatar and banner.
- **Discovery:** trending, SoundCloud's editorial rows, genre charts, and
  `play <song>` radio that keeps adding similar tracks.
- **A real player:** queue, shuffle, repeat, play-next, seek, volume, an
  animated now-playing view with album art, and resuming your last session.
- **DRM tracks play natively.** Official label uploads are DRM-only. `scl`
  hands them to the OS's licensed player: FairPlay on macOS, PlayReady on
  Windows (experimental). Nothing is decrypted or bypassed.
- **Light and private.** One small binary plus `mpv`. No account is needed to
  start, and there is no telemetry. Your login token never leaves your machine
  except to go to SoundCloud.
- **8 color themes**, `NO_COLOR` support, and a plain line mode for pipes and
  scripts.

## Screenshots

<table>
  <tr>
    <td><img src="docs/images/search.png" alt="Search results, with the hovered row lit up"></td>
    <td><img src="docs/images/profile.png" alt="An artist profile with an ASCII avatar and banner"></td>
  </tr>
  <tr>
    <td align="center">Search: the row under the mouse lights up</td>
    <td align="center">Profiles with an ASCII avatar and banner</td>
  </tr>
  <tr>
    <td><img src="docs/images/live.png" alt="The live view with album art, level bars and progress"></td>
    <td><img src="docs/images/menu.png" alt="The / command menu with descriptions"></td>
  </tr>
  <tr>
    <td align="center">The live view, with the album art</td>
    <td align="center">Type <code>/</code> for every command</td>
  </tr>
</table>

## Install

### macOS and Linux

Open a terminal and paste:

```sh
curl -fsSL https://raw.githubusercontent.com/cyberhashashin/soundclied/main/install.sh | sh
```

Then open a new terminal window and type `scl`.

The [installer](install.sh) downloads the right build for your computer
(any Mac, or Linux on x86_64 or ARM), checks it against the release's
checksums and puts `scl` in `~/.local/bin`. `scl` plays audio through
[mpv](https://mpv.io), and the installer offers to install that too. Run it
again any time to update.

### Windows

1. Install mpv: `winget install shinchiro.mpv` (or `scoop install extras/mpv`).
2. Download `scl-windows-amd64.zip` from the [latest release](../../releases/latest)
   and unzip it.
3. Run `scl.exe` from Windows Terminal or PowerShell.

### Download it yourself

Every [release](../../releases) has `scl-macos-universal.tar.gz` (any Mac),
`scl-linux-amd64.tar.gz`, `scl-linux-arm64.tar.gz` and
`scl-windows-amd64.zip`, plus their `SHA256SUMS`. Unpack one and put `scl`
somewhere on your `PATH`. On macOS, keep `scl-fairplay` next to it, and since
macOS blocks programs downloaded with a browser, clear that first:
`xattr -d com.apple.quarantine scl scl-fairplay`.

Install mpv yourself too:

| OS | mpv |
|---|---|
| macOS | `brew install mpv` |
| Debian / Ubuntu | `sudo apt install mpv` |
| Fedora | `sudo dnf install mpv` |
| Arch | `sudo pacman -S mpv` |
| Windows | `winget install shinchiro.mpv` (or `scoop install extras/mpv`) |

To uninstall, delete `scl` (and `scl-fairplay`) from where you put them,
`~/.local/bin` for the installer. Your settings and login live in
`~/.config/soundclied` (`%APPDATA%\soundclied` on Windows).

### From source

You need Rust (stable, from [rustup.rs](https://rustup.rs)).

```sh
git clone https://github.com/cyberhashashin/soundclied.git
cd soundclied
cargo build --release
./target/release/scl
```

On macOS the build also compiles the small FairPlay helper (`scl-fairplay`)
with `swiftc`. If you don't have it yet, run `xcode-select --install`.
Without Swift the build still works, and DRM tracks just stay unplayable. On
Windows, the Visual Studio C++ build tools that rustup offers are enough (no
NASM needed).

## Getting started

```sh
scl            # opens on the home mix
scl login      # optional: your likes, playlists, feed and mixes
```

Then type a song name and press Enter, or click anything on screen.

## Logging in

You don't need an account to search, play, browse trending, explore and use
genres, radio, the queue and themes. Logging in adds your **likes,
playlists, feed, personalized home and mixes** (Your Mix, Daily Drops,
Weekly Wave). `account` shows what your login unlocks.

```sh
scl login      # browser sign-in, or paste a token
scl whoami     # who is signed in
scl logout     # forget the session
```

- **Browser sign-in (recommended).** `scl` opens SoundCloud's sign-in page in
  your default browser. You log in however you like (Google, Apple or email,
  all in your browser), and `scl` picks the session up from there. It never
  sees your password.
  - **Firefox**, on every system: `scl` reads the session from your profile.
  - **Chrome, Edge, Brave, Vivaldi, Opera, Helium or Chromium on Linux and
    Windows:** these don't let other programs read their cookies, so `scl`
    opens a separate window just for signing in. You sign in there once, even
    if you're signed in in your usual window. It closes by itself, and its
    data is deleted.
  - **The same browsers on macOS** ask once for Keychain access.
  - **Safari:** macOS blocks `scl` from reading it at first. Allow your
    terminal under System Settings → Privacy & Security → Full Disk Access and
    reopen it.
- **Paste a token.** In your browser's DevTools, under Application → Cookies →
  `soundcloud.com`, copy the `oauth_token` value and paste it into
  `scl login`.

The token is stored in `~/.config/soundclied/auth.json` (owner-only;
`%APPDATA%\soundclied` on Windows), is sent only to SoundCloud, and is
removed by `scl logout`. [docs/auth.md](docs/auth.md) explains why a
SoundCloud developer app isn't used: those require a paid Artist Pro
subscription.

## Using it

The screen has a **tab bar** on top, the current view in the middle, a
**prompt** and the **player line** at the bottom. Opening a tab or a list
replaces the view. Pages like settings, the queue or a profile open on top of
it and give it back when you close them.

**Mouse.** Click a song to play it, with the rest of its list queued.
Right-click a song to add it to the queue. Click playlists to open them,
people to see their profile, and help rows to fill the prompt. The player
line is a control strip: ⏮ ⏯ ⏭, the seek bar, ⇄ shuffle, ↻ repeat and
− / + volume. The title opens the live view. The wheel scrolls; over the seek
bar it seeks, and over the volume it changes the volume. To select text, hold
Shift (Option in iTerm2 and Terminal.app) while dragging. You can turn the
mouse off in `/settings`.

**Keys.** Enter runs the prompt, Tab completes, ↑/↓ walk your history and
Esc cancels. Space on an empty prompt pauses. Ctrl-N and Ctrl-P go to the
next and previous track, PgUp/PgDn scroll, and `?` lists every shortcut.
Ctrl-C twice (or Ctrl-D) quits.

### Commands

Every command also works with a leading `/`.

| command | what it does |
|---|---|
| `search <query>` | find tracks (or just type the song) |
| `find <tracks\|albums\|playlists\|users\|all> <query>` | search one kind, or all at once; track search takes `genre:` `duration:` `after:` `sort:` filters |
| `home` · `trending` · `explore` | your mix · what's hot · SoundCloud's editorial rows |
| `likes` · `playlists` · `stream` | your likes · your playlists · new from people you follow |
| `genres` · `mix <name>` | genre charts · Your Mix, Daily Drops, stations |
| `profile [@user]` | a profile: tracks, albums, playlists, likes (and your history) |
| `play <song\|n\|url>` | play; a song name starts a similar-tracks radio |
| `pause` · `resume` · `next` · `prev` | playback |
| `seek <±s\|m:ss>` · `vol <0-100\|±n>` | e.g. `seek 1:12`, `vol +5` |
| `shuffle` · `repeat [off\|all\|one]` | play order |
| `enqueue <song>` · `playnext <song>` | add to the end of the queue · right after this one |
| `queue` · `history` · `restore` | the queue · recently played · resume your last session |
| `live` · `cover` | animated now-playing view · the album art |
| `info` · `comments` · `likers` · `appears` | about the current track |
| `alt` · `web` | other uploads of this track · open it in your browser |
| `settings` · `themes` | preferences · color themes |
| `login` · `logout` · `account` | your session |
| `help` · `clear` · `quit` | |

### From the shell

```sh
scl search nujabes       # print results and exit
scl nujabes              # search, then open the UI on the results
scl play <id|url>        # play a track or SoundCloud link
scl likes                # also: trending, playlists
printf 'search nujabes\nquit\n' | scl   # line mode over a pipe
```

## Settings and themes

`/settings` toggles the player bar, live suggestions, the shimmer effect,
cover art, radio auto-extend, the home mix at launch and the mouse. It also
sets history length, startup volume and search result count. `/themes`
previews and applies a theme: `soundcloud` (default), `dracula`, `nord`,
`gruvbox`, `monokai`, `solarized`, `matrix` or `mono`.

Everything is saved to `~/.config/soundclied/config.toml`:

```toml
[theme]
name = "soundcloud"
accent = "#FF5500"     # optional accent override

[player]
volume = 50.0          # startup volume

[settings]
player_bar = true
suggestions = true
shimmer = true
cover_art = true
radio = true
home_on_launch = true
mouse = true
history_cap = 50       # 10-500
search_limit = 25      # 10-50
```

Your queue, position and history are kept in `session.json` in the same
folder, so `restore` picks up where you left off.

Environment variables:

| variable | what it does |
|---|---|
| `NO_COLOR` | turns colors off (same as `--no-color`) |
| `SOUNDCLIED_MPV` | path to `mpv` if it isn't on your `PATH` |
| `SOUNDCLIED_MPV_AO` | an mpv audio output to use |
| `SOUNDCLOUD_CLIENT_ID` | use this web `client_id` instead of the discovered one |

## What plays

Most tracks stream directly. Some don't, and `scl` marks those `⊘` with the
reason:

- **DRM-only tracks** (official label uploads) play through FairPlay on
  macOS and PlayReady on Windows. Linux has no system DRM, so use `web` to
  open them in a browser, or `alt` to find another upload.
- **Go+ previews** need a SoundCloud Go+ account for the full track.
- **Region-blocked** tracks aren't served where you are.

PlayReady on Windows is new and hasn't been widely tested. If a DRM track
fails, the status line says which step failed; please include it in a bug
report. More in [docs/playback-restrictions.md](docs/playback-restrictions.md)
and [docs/fairplay.md](docs/fairplay.md).

**Likes and playlists are read-only.** SoundCloud only allows writes for paid
developer apps, so `like` opens the track in your browser to like it there.

`scl` uses the same public web API as soundcloud.com. It finds the web
player's `client_id` at startup and refreshes it when SoundCloud rotates
it. Streams that SoundCloud serves are never filtered
([docs/ads.md](docs/ads.md)).

## Development

```sh
cargo test                                   # unit, fixture and CLI tests (offline)
cargo clippy --all-targets -- -D warnings
cargo fmt --check
scripts/pty-smoke.sh                         # the full-screen UI under a real pty
python3 scripts/pty_resize_check.py          # resizes, pages, mouse and layout checks
bash scripts/adcheck.sh nujabes 5            # live: streams decode at full length
cargo run --bin scl-probe -- search nujabes  # dev probe for the API
```

Where things live:

| path | what |
|---|---|
| `src/shell.rs` | commands, views, the pipe mode |
| `src/shell/ui.rs` | the interactive UI: tabs, prompt, `/` menu, pages, mouse |
| `src/tui.rs` | screen diffing, click targets, input |
| `src/api/` | the SoundCloud api-v2 client and models |
| `src/playback.rs`, `src/player.rs` | the queue and `mpv` control |
| `src/drm.rs`, `src/fairplay.rs`, `src/playready.rs` | DRM playback |
| `native/fairplay/main.swift` | the macOS FairPlay helper |

## Disclaimer

soundclied is an unofficial client. It is not affiliated with or endorsed by
SoundCloud. It plays what SoundCloud serves to its own web player, without
bypassing DRM, subscriptions or region locks. Please support the artists
you listen to.

## License

[MIT](LICENSE)
