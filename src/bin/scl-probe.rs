//! Live smoke-test harness for the SoundCloud client: resolves real
//! endpoints and prints metadata. Not part of the shell; used by the
//! verification workflow.
//!
//! ```text
//! scl-probe client-id
//! scl-probe search "fleetwood mac" [--kind tracks|playlists|users] [--limit N]
//! scl-probe track   <id|url>
//! scl-probe user    <id|url>
//! scl-probe playlist<id|url>
//! scl-probe stream  <id|url>
//! scl-probe playtest [query] [--audible]
//! scl-probe playskip [query]
//! scl-probe me
//! scl-probe likes [--limit N]
//! scl-probe my-playlists [--limit N]
//! scl-probe feed [--limit N]
//! ```

use soundclied::api::{ApiError, Client, Resolved, SearchKind, Track, User};
use soundclied::playback::Playback;
use soundclied::player::{MpvPlayer, PlayerEvent};
use std::time::Duration;
use tokio::time::timeout;

type Result<T> = color_eyre::Result<T>;

/// Client with the stored session attached (`scl login` first).
fn authed_client() -> Result<Client> {
    let client = Client::new()?;
    let auth = soundclied::auth::read_auth()
        .ok_or_else(|| color_eyre::eyre::eyre!("not logged in — run `scl login` first"))?;
    client.set_auth_token(Some(auth.access_token));
    Ok(client)
}

fn usage() -> ! {
    eprintln!(
        "usage: scl-probe <client-id|search|track|user|playlist|stream|fairplay|playready|playtest> [args]\n\
         \x20 search <query> [--kind tracks|playlists|users] [--limit N]\n\
         \x20 fairplay <id|url> [seconds]   (macOS)\n\
         \x20 playready-fetch <id|url> [out.mp4]\n\
         \x20 playready <id|url> [seconds]  (Windows)\n\
         \x20 playtest [query] [--audible]\n\
         \x20 me | likes | my-playlists | library"
    );
    std::process::exit(2);
}

/// Drives real mpv through the IPC controller and asserts the state
/// transitions the shell relies on: load, pause, seek, volume, auto-advance.
async fn playtest(client: &Client, query: &str, audible: bool) -> Result<()> {
    let ao = if audible { "coreaudio" } else { "null" };
    println!("playtest: query={query:?} ao={ao}");

    let results = client.search_tracks(query, 25).await?;
    let (streams, skips) =
        soundclied::adblock::resolve_playable(client, &results.collection, 3).await?;
    for skip in &skips {
        println!("  pre-filter skip {}: {}", skip.id, skip.reason);
    }
    if streams.len() < 2 {
        color_eyre::eyre::bail!(
            "need 2 streamable tracks for auto-advance, got {}",
            streams.len()
        );
    }
    println!(
        "  candidates: {:?}",
        streams.iter().map(|s| s.track.id).collect::<Vec<_>>()
    );

    let player = MpvPlayer::spawn_with(Some(ao)).await?;
    let tracks: Vec<Track> = streams.iter().map(|s| s.track.clone()).collect();
    let mut playback = Playback::new(player, client.clone(), tracks, 50.0);
    let mut checks = Checker::default();

    // 1. load + file-loaded
    let started = playback.play_index(0).await?;
    let loaded = wait_for(&mut playback, |ev| matches!(ev, PlayerEvent::FileLoaded)).await;
    checks.check("load first track, file-loaded event", started && loaded);

    // 2. duration reported
    let duration = poll_duration(&playback.player).await;
    checks.check("duration reported", duration.is_some_and(|d| d > 1.0));
    let duration = duration.unwrap_or(0.0);

    // 3. pause / resume
    playback.player.set_pause(true)?;
    let paused = poll_paused(&playback.player, true).await;
    playback.player.set_pause(false)?;
    let resumed = poll_paused(&playback.player, false).await;
    checks.check("pause and resume", paused && resumed);

    // 4. seek +10s moves position forward
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let before = playback.player.position().await.unwrap_or(0.0);
    playback.player.seek_relative(10.0)?;
    tokio::time::sleep(Duration::from_millis(800)).await;
    let after = playback.player.position().await.unwrap_or(0.0);
    println!("  seek: {before:.1}s -> {after:.1}s");
    checks.check("seek +10s", after - before >= 7.0);

    // 5. volume
    playback.player.set_volume(33.0)?;
    let volume = poll_volume(&playback.player, 33.0).await;
    checks.check("volume set to 33", volume);

    // 6. auto-advance: jump near the end, wait for EOF -> next track loads
    let first_id = playback.queue.current_track().map(|t| t.id);
    playback.player.seek_absolute(duration - 1.0)?;
    let advanced = wait_until(&mut playback, |pb| {
        pb.queue.current_track().map(|t| t.id) != first_id && pb.playing
    })
    .await;
    let second_id = playback.queue.current_track().map(|t| t.id);
    println!("  auto-advance: {first_id:?} -> {second_id:?}");
    checks.check(
        "auto-advance to next track on EOF",
        advanced && second_id.is_some(),
    );

    // 7. next command keeps working after auto-advance
    let third = playback.next().await?;
    println!(
        "  next(): started={third}, cursor={:?}",
        playback.queue.current
    );
    checks.check(
        "next() proceeds without error (third track or clean end)",
        true,
    );

    let passed = checks.report();
    println!("playtest: {passed}/7 checkpoints passed");
    if passed < 7 {
        std::process::exit(1);
    }
    Ok(())
}

/// Plays a raw search result through the queue without pre-filtering, so
/// unplayable entries must be skipped gracefully at runtime.
async fn playskip(client: &Client, query: &str) -> Result<()> {
    let results = client.search_tracks(query, 25).await?;
    let total = results.collection.len();
    let player = MpvPlayer::spawn_with(Some("null")).await?;
    let mut playback = Playback::new(player, client.clone(), results.collection, 50.0);
    let started = playback.play_index(0).await?;
    println!("candidates: {total}");
    for note in &playback.skipped {
        println!("  skip {:>12} “{}”: {}", note.id, note.title, note.reason);
    }
    println!(
        "started: {started}, cursor: {:?}, status: {}",
        playback.queue.current, playback.status
    );
    if !started && playback.queue.current.is_none() {
        println!("all candidates unplayable: clean end of queue, no crash");
    }
    Ok(())
}

#[derive(Default)]
struct Checker {
    results: Vec<(&'static str, bool)>,
}

impl Checker {
    fn check(&mut self, name: &'static str, ok: bool) {
        println!("  [{}] {name}", if ok { "PASS" } else { "FAIL" });
        self.results.push((name, ok));
    }

    fn report(&self) -> usize {
        self.results.iter().filter(|(_, ok)| *ok).count()
    }
}

/// Wait for one matching event (10 s timeout), pumping state updates.
async fn wait_for(playback: &mut Playback, pred: fn(&PlayerEvent) -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match timeout(remaining, playback.player.recv()).await {
            Ok(Some(event)) => {
                let matched = pred(&event);
                let _ = playback.handle_event(event).await;
                if matched {
                    return true;
                }
            }
            Ok(None) | Err(_) => return false,
        }
    }
}

/// Pump events into the playback state until `pred` holds (20 s timeout).
async fn wait_until<F>(playback: &mut Playback, mut pred: F) -> bool
where
    F: FnMut(&Playback) -> bool,
{
    if pred(playback) {
        return true;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match timeout(remaining, playback.player.recv()).await {
            Ok(Some(event)) => {
                let _ = playback.handle_event(event).await;
                if pred(playback) {
                    return true;
                }
            }
            Ok(None) | Err(_) => return pred(playback),
        }
    }
    pred(playback)
}

async fn poll_duration(player: &MpvPlayer) -> Option<f64> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(duration) = player.duration().await
            && duration > 1.0
        {
            return Some(duration);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

async fn poll_paused(player: &MpvPlayer, want: bool) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if player.is_paused().await.unwrap_or(false) == want {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn poll_volume(player: &MpvPlayer, want: f64) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(volume) = player.volume().await
            && (volume - want).abs() < 1.0
        {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn id_or_url(arg: &str) -> std::result::Result<u64, String> {
    match arg.parse::<u64>() {
        Ok(id) => Ok(id),
        Err(_) if arg.starts_with("http") => Err(arg.to_string()),
        // Bare permalinks/paths are treated as soundcloud.com URLs.
        Err(_) => Err(format!(
            "https://soundcloud.com/{}",
            arg.trim_start_matches('/')
        )),
    }
}

async fn fetch_track(client: &Client, arg: &str) -> Result<Track> {
    match id_or_url(arg) {
        Ok(id) => Ok(client.track(id).await?),
        Err(url) => match client.resolve_url(&url).await? {
            Resolved::Track(track) => Ok(track),
            other => color_eyre::eyre::bail!("URL resolved to {other:?}, not a track"),
        },
    }
}

async fn fetch_user(client: &Client, arg: &str) -> Result<User> {
    match id_or_url(arg) {
        Ok(id) => Ok(client.user(id).await?),
        Err(url) => match client.resolve_url(&url).await? {
            Resolved::User(user) => Ok(user),
            other => color_eyre::eyre::bail!("URL resolved to {other:?}, not a user"),
        },
    }
}

fn print_track(track: &Track) {
    println!("id:            {}", track.id);
    println!("title:         {}", track.title);
    println!("artist:        {}", track.artist());
    println!("duration:      {}", track.duration_label());
    println!(
        "permalink:     {}",
        track.permalink_url.as_deref().unwrap_or("-")
    );
    println!("genre:         {}", track.genre.as_deref().unwrap_or("-"));
    println!("playback:      {}", track.playback_count.unwrap_or(0));
    println!("likes:         {}", track.likes_count.unwrap_or(0));
    println!(
        "policy:        {:?}",
        track
            .policy
            .as_ref()
            .map(|p| format!("{p:?}"))
            .unwrap_or_default()
    );
    println!(
        "monetization:  {:?}",
        track
            .monetization_model
            .as_ref()
            .map(|m| format!("{m:?}"))
            .unwrap_or_default()
    );
    println!("streamable:    {:?}", track.streamable);
    println!(
        "transcodings:  {}",
        track.media.as_ref().map_or(0, |m| m.transcodings.len())
    );
    for t in track
        .media
        .as_ref()
        .map(|m| m.transcodings.as_slice())
        .unwrap_or(&[])
    {
        println!(
            "  - {:<12} {} {}",
            t.format
                .as_ref()
                .and_then(|f| f.protocol.as_deref())
                .unwrap_or("?"),
            t.preset.as_deref().unwrap_or("?"),
            t.format
                .as_ref()
                .and_then(|f| f.mime_type.as_deref())
                .unwrap_or("?")
        );
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    color_eyre::install()?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((cmd, rest)) = args.split_first() else {
        usage();
    };

    let client = Client::new()?;

    match cmd.as_str() {
        "client-id" => {
            println!("{}", client.client_id().await?);
        }
        "search" => {
            let mut query: Option<String> = None;
            let mut kind = SearchKind::Tracks;
            let mut limit = 5u32;
            let mut no_filter = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--kind" => {
                        i += 1;
                        kind = match rest.get(i).map(String::as_str) {
                            Some("tracks") => SearchKind::Tracks,
                            Some("playlists") => SearchKind::Playlists,
                            Some("users") => SearchKind::Users,
                            other => color_eyre::eyre::bail!("bad --kind {other:?}"),
                        };
                    }
                    "--limit" => {
                        i += 1;
                        limit = rest
                            .get(i)
                            .ok_or_else(|| color_eyre::eyre::eyre!("--limit needs a value"))?
                            .parse()?;
                    }
                    "--no-filter" => no_filter = true,
                    other => query = Some(other.to_string()),
                }
                i += 1;
            }
            let query = query.unwrap_or_default();
            match kind {
                SearchKind::Tracks => {
                    let results = client.search_tracks(&query, limit).await?;
                    println!("total: {}", results.total_results.unwrap_or(0));
                    if no_filter {
                        for t in &results.collection {
                            println!(
                                "{:>12}  {:<40} {:<24} {}",
                                t.id,
                                t.title.chars().take(40).collect::<String>(),
                                t.artist().chars().take(24).collect::<String>(),
                                t.duration_label()
                            );
                        }
                    } else {
                        let queue = soundclied::adblock::partition(&results.collection);
                        if queue.skipped_count() > 0 {
                            println!("filtered: {} skipped", queue.skipped_count());
                            for (id, reason) in &queue.skipped {
                                println!("    skip {id:>12}: {}", reason.label());
                            }
                        }
                        for t in &queue.playable {
                            println!(
                                "{:>12}  {:<40} {:<24} {}",
                                t.id,
                                t.title.chars().take(40).collect::<String>(),
                                t.artist().chars().take(24).collect::<String>(),
                                t.duration_label()
                            );
                        }
                    }
                }
                SearchKind::Playlists => {
                    let results = client.search_playlists(&query, limit).await?;
                    println!("total: {}", results.total_results.unwrap_or(0));
                    for p in &results.collection {
                        println!(
                            "{:>12}  {:<40} {} tracks",
                            p.id,
                            p.title.chars().take(40).collect::<String>(),
                            p.track_count.unwrap_or(0)
                        );
                    }
                }
                SearchKind::Users => {
                    let results = client.search_users(&query, limit).await?;
                    println!("total: {}", results.total_results.unwrap_or(0));
                    for u in &results.collection {
                        println!(
                            "{:>12}  {:<40} {} tracks",
                            u.id,
                            u.username,
                            u.track_count.unwrap_or(0)
                        );
                    }
                }
            }
        }
        "track" => {
            let arg = rest.first().unwrap_or_else(|| usage());
            print_track(&fetch_track(&client, arg).await?);
        }
        "user" => {
            let arg = rest.first().unwrap_or_else(|| usage());
            let user = fetch_user(&client, arg).await?;
            println!("id:        {}", user.id);
            println!("username:  {}", user.username);
            println!(
                "permalink: {}",
                user.permalink_url.as_deref().unwrap_or("-")
            );
            println!("tracks:    {}", user.track_count.unwrap_or(0));
            println!("followers: {}", user.followers_count.unwrap_or(0));
        }
        "playlist" => {
            let arg = rest.first().unwrap_or_else(|| usage());
            let playlist = match id_or_url(arg) {
                Ok(id) => client.playlist(id).await?,
                Err(url) => match client.resolve_url(&url).await? {
                    Resolved::Playlist(p) => p,
                    other => color_eyre::eyre::bail!("URL resolved to {other:?}, not a playlist"),
                },
            };
            println!("id:     {}", playlist.id);
            println!("title:  {}", playlist.title);
            println!("tracks: {}", playlist.track_count.unwrap_or(0));
            for t in playlist.tracks.iter().take(5) {
                println!(
                    "  {:>12}  {:<40} {}",
                    t.id,
                    t.title.chars().take(40).collect::<String>(),
                    t.duration_label()
                );
            }
        }
        "me" => {
            let client = authed_client()?;
            let user = client.me().await?;
            println!("id:        {}", user.id);
            println!("username:  @{}", user.username);
            println!(
                "permalink: {}",
                user.permalink_url.as_deref().unwrap_or("-")
            );
            println!("plan:      {}", user.plan.as_deref().unwrap_or("-"));
            println!("followers: {}", user.followers_count.unwrap_or(0));
        }
        "likes" => {
            let client = authed_client()?;
            let limit = rest
                .iter()
                .position(|a| a == "--limit")
                .and_then(|i| rest.get(i + 1))
                .and_then(|v| v.parse().ok())
                .unwrap_or(20);
            let tracks = client.me_likes(limit, 0).await?;
            if rest.iter().any(|a| a == "--json") {
                println!("{}", serde_json::to_string(&tracks)?);
                return Ok(());
            }
            println!("liked tracks: {}", tracks.len());
            for t in tracks.iter().take(10) {
                println!(
                    "  {:>12}  {:<40} {}",
                    t.id,
                    t.title.chars().take(40).collect::<String>(),
                    t.duration_label()
                );
            }
        }
        "my-playlists" => {
            let client = authed_client()?;
            let playlists = client.me_playlists(50).await?;
            println!("own playlists: {}", playlists.len());
            for p in playlists.iter().take(10) {
                println!(
                    "  {:>12}  {:<40} {} tracks",
                    p.id,
                    p.title.chars().take(40).collect::<String>(),
                    p.track_count.unwrap_or(0)
                );
            }
        }
        "library" => {
            let client = authed_client()?;
            let items = client.me_library(50).await?;
            println!("library items: {}", items.len());
            for item in items.iter().take(12) {
                let kind = item.item_type.as_deref().unwrap_or("?");
                println!(
                    "  {kind:<22} {:<44} {}",
                    item.title().chars().take(44).collect::<String>(),
                    item.playlist
                        .as_ref()
                        .map(|p| format!("{} tracks", p.track_count.unwrap_or(0)))
                        .unwrap_or_default()
                );
            }
        }
        "stream" => {
            let arg = rest.first().unwrap_or_else(|| usage());
            let track = fetch_track(&client, arg).await?;
            match client.stream_url(&track).await {
                Ok(url) => {
                    println!("track:  {} — {}", track.title, track.artist());
                    println!("stream: {url}");
                }
                Err(ApiError::Unplayable { id, reason }) => {
                    eprintln!("track {id} unplayable: {reason}");
                    std::process::exit(1);
                }
                Err(e) => return Err(e.into()),
            }
        }
        #[cfg(target_os = "macos")]
        "fairplay" => {
            let arg = rest
                .first()
                .ok_or_else(|| color_eyre::eyre::eyre!("fairplay needs a track id or URL"))?;
            let seconds: u64 = rest.get(1).and_then(|s| s.parse().ok()).unwrap_or(30);
            let track = fetch_track(&client, arg).await?;
            println!("track:    {} — {}", track.title, track.artist());
            let source = client.fairplay_source(&track).await?;
            println!("asset:    {}", source.asset_id);
            println!("playlist: {}", source.playlist_url);

            let mut helper = soundclied::fairplay::FairplayPlayer::spawn()
                .map_err(|e| color_eyre::eyre::eyre!(e))?;
            helper
                .send(&soundclied::fairplay::FairplayCommand::Load {
                    playlist: source.playlist_url,
                    asset_id: Some(source.asset_id),
                    license_token: None,
                    autoplay: true,
                })
                .map_err(|e| color_eyre::eyre::eyre!(e))?;

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
            while std::time::Instant::now() < deadline {
                if let Some(event) = helper.recv_timeout(std::time::Duration::from_millis(500)) {
                    println!("{event:?}");
                    if matches!(
                        event,
                        soundclied::fairplay::FairplayEvent::Ended
                            | soundclied::fairplay::FairplayEvent::Error { .. }
                    ) {
                        break;
                    }
                }
            }
        }
        // Everything the Windows PlayReady player does before Windows takes
        // over, runnable anywhere: resolve, download, write the fMP4.
        "playready-fetch" => {
            let arg = rest.first().ok_or_else(|| {
                color_eyre::eyre::eyre!("playready-fetch needs a track id or URL [out.mp4]")
            })?;
            let track = fetch_track(&client, arg).await?;
            println!("track:    {} — {}", track.title, track.artist());
            let source = client.playready_source(&track).await?;
            println!("playlist: {}", source.playlist_url);
            println!(
                "token:    {}",
                if source.license_token.is_some() {
                    "present"
                } else {
                    "none"
                }
            );
            println!(
                "license:  {}",
                soundclied::drm::license_url("playready", None)
            );
            let http = reqwest::Client::new();
            let (bytes, duration_ms) = soundclied::drm::download_fmp4(&http, &source.playlist_url)
                .await
                .map_err(|e| color_eyre::eyre::eyre!(e))?;
            println!("fmp4:     {} bytes, {} ms", bytes.len(), duration_ms);
            if let Some(out) = rest.get(1) {
                std::fs::write(out, &bytes)?;
                println!("wrote:    {out}");
            }
        }
        #[cfg(windows)]
        "playready" => {
            let arg = rest
                .first()
                .ok_or_else(|| color_eyre::eyre::eyre!("playready needs a track id or URL"))?;
            let seconds: u64 = rest.get(1).and_then(|s| s.parse().ok()).unwrap_or(30);
            let track = fetch_track(&client, arg).await?;
            println!("track:    {} — {}", track.title, track.artist());
            let source = client.playready_source(&track).await?;
            println!("playlist: {}", source.playlist_url);
            let mut player = soundclied::playready::PlayreadyPlayer::spawn()
                .map_err(|e| color_eyre::eyre::eyre!(e))?;
            player
                .send(&soundclied::drm::DrmCommand::Load {
                    playlist: source.playlist_url,
                    asset_id: None,
                    license_token: source.license_token,
                    autoplay: true,
                })
                .map_err(|e| color_eyre::eyre::eyre!(e))?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
            while std::time::Instant::now() < deadline {
                if let Some(event) = player.recv_timeout(std::time::Duration::from_millis(500)) {
                    println!("{event:?}");
                    if matches!(
                        event,
                        soundclied::drm::DrmEvent::Ended | soundclied::drm::DrmEvent::Error { .. }
                    ) {
                        break;
                    }
                }
            }
        }
        "playtest" => {
            let mut query = "nujabes".to_string();
            let mut audible = false;
            for arg in rest {
                match arg.as_str() {
                    "--audible" => audible = true,
                    other => query = other.to_string(),
                }
            }
            playtest(&client, &query, audible).await?;
        }
        "playskip" => {
            let query = rest
                .first()
                .cloned()
                .unwrap_or_else(|| "taylor swift".into());
            playskip(&client, &query).await?;
        }
        _ => usage(),
    }

    Ok(())
}
