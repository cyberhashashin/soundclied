# How login works

Goal: let anyone log `scl` into their own SoundCloud account without a paid
SoundCloud developer app, and without `scl` ever seeing a password. The
findings below were checked in September 2026.

## Why we cannot ship our own OAuth app

From SoundCloud's current docs (`developers.soundcloud.com/docs/api/register-app`):

> **Artist Pro subscription required** — You need a SoundCloud Artist Pro
> subscription to register API applications and receive credentials.

So registering our own `client_id`/secret (and a localhost redirect URI) costs
money per user, which is unacceptable for a GitHub tool.

## Why the public web client_id cannot do a normal OAuth redirect

The web player itself logs in with the public web `client_id` and PKCE, but its
redirect URI is fixed. Verified directly:

```
$ POST https://api-auth.soundcloud.com/oauth/authorize
  {"client_id": "<public web client_id>", "response_type": "code",
   "redirect_uri": "http://127.0.0.1:1717/callback", ...}
→ HTTP 400 {"error":"redirect_uri_mismatch"}
```

The player's own call (`56-8f6be88b.js`) uses
`redirect_uri=https://soundcloud.com/signin/callback` and returns the callback
URL **in the response body** (it is a same-origin fetch with the browser's
session cookies, not a redirect the CLI could receive). Conclusion: no
loopback/device-code flow is available with the public client_id.

## Chosen approaches (both shipped, user picks)

1. **Browser-assisted (recommended, works with Google/Apple/email SSO).**
   `scl` opens `https://soundcloud.com/signin` in the user's browser, the user
   signs in however they like (SSO happens entirely in the browser), and `scl`
   gets the `oauth_token` cookie from the browser, validates it against api-v2
   `/me`, and stores it. The page opens in the default browser
   (`src/default_browser.rs`). Where that browser's cookies can be read, `scl`
   reads its profile; otherwise it uses a window of its own (below).
2. **Paste token.**
   The user copies the `oauth_token` cookie value from DevTools
   (Application → Cookies → `soundcloud.com`) and pastes it into the wizard.

Both routes end in the same validation + storage path; both work on any
platform (route 1 is best-effort per browser).

## Cookie facts

- Session cookie name: **`oauth_token`** on `.soundcloud.com`
  (confirmed by yt-dlp's SoundCloud extractor, which reads exactly this cookie,
  and by `oauth_token` references in SoundCloud's player bundles).

### Firefox (plain, easiest)

- `~/Library/Application Support/Firefox/Profiles/<profile>/cookies.sqlite`
- table `moz_cookies`, columns `name`, `host`, `value` (plain text),
  `expiry` (unix seconds). Multiple profiles → scan all.
- The DB may be locked while Firefox runs; copy it to a temp file first,
  together with `cookies.sqlite-wal`: a sign-in from a moment ago is only there.

### Chromium family (Chrome / Brave / Helium / Edge)

- macOS data dirs (one per browser): `~/Library/Application Support/<dir>/Default/Cookies`
  - Chrome: `Google/Chrome`, Brave: `BraveSoftware/Brave-Browser`,
    Edge: `Microsoft Edge`, Helium: `net.imput.helium`
- SQLite table `cookies`; value is encrypted (`encrypted_value`, `v10` prefix):
  - key = PBKDF2-HMAC-SHA1(password = Keychain item `"<Browser> Safe Storage"`,
    salt = `saltysalt`, iterations = 1003, key length = 16)
  - cipher = AES-128-CBC, IV = 0x20 × 16
  - the Keychain read (`security find-generic-password -w -s "<Browser> Safe Storage"`)
    triggers a one-time macOS permission prompt — expected and documented.
  - from cookie schema 24 (`meta.version`, Chrome 130), the decrypted value
    starts with the 32-byte SHA-256 of the cookie's host; drop it.
- Windows seals the key to the browser itself, and Linux keeps it in the
  desktop's keyring. `scl` does not try to open either: it uses its own window.

### A window of its own (Chromium family on Windows and Linux)

`src/sign_in_window.rs` starts the default browser with an empty, temporary
profile (`--user-data-dir`) and `--remote-debugging-port`, and polls
`Storage.getCookies` over the DevTools protocol until the user has signed in.
Then it closes the browser and deletes the profile.

- The everyday profile is never touched. Chrome 136 and later refuse remote
  debugging on it anyway.
- The port only listens on 127.0.0.1, and only while the window is open.
- `scl` picks the port. With port 0 Chrome picks one, but then sets
  `navigator.webdriver`, and Google refuses to sign people in to such a
  browser (checked with Chrome 159: `true` with port 0, `false` otherwise).
- Snap and Flatpak browsers may only write inside their own folders, so the
  profile goes there: `~/snap/<name>/common` or `~/.var/app/<id>/data`.
- `cargo test --lib real_browser -- --ignored` runs the round trip with an
  installed Chrome and a made-up cookie. CI runs it on all three systems.

### Folders macOS blocks

macOS refuses other apps Safari's data, and can refuse them the Firefox and
Chrome data folders too (seen on 27.3.1): listing them fails with `Operation
not permitted`, logged by the kernel as `System Policy: scl deny
file-read-data`. `scl login` names the blocked browsers. The way in is Full
Disk Access for the terminal, or a pasted token.

### Safari

`~/Library/Containers/com.apple.Safari/Data/Library/Cookies/Cookies.binarycookies`
is a small binary format (layout in `safari_token`, `src/browsers.rs`). Values
are plain text, so there is no Keychain prompt, but the folder needs Full Disk
Access. Only Safari's default profile is read; for others, paste the token.

## Using the token

- Every api-v2 request then carries `Authorization: OAuth <token>` **and** the
  usual `client_id` query parameter (what the web player sends).
- Validation: `GET /me` → profile (`username`, `permalink`, `plan` when present).
- A 401 first triggers one web-player `client_id` refresh and a retry (the id
  rotates). If it persists while a token is attached, the session expired →
  `scl login` again; never crash.
- Token storage: `~/.config/soundclied/auth.json`, mode 0600, never logged,
  never committed; `scl logout` deletes it.

## What login does and does not change

- Unlocks: profile, likes, own playlists, feed, subscription tier.
- Go+ tracks: full streams only if the account actually has Go+ (previews
  otherwise — unchanged `snipped` handling).
- DRM-gated tracks (e.g. official label uploads): login is not needed. They
  play through FairPlay on macOS and PlayReady on Windows; on Linux they stay
  unplayable in `scl`. See [fairplay.md](fairplay.md) and
  [playback-restrictions.md](playback-restrictions.md).
