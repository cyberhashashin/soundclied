//! `scl` — SoundCloud in your terminal.

use std::io::IsTerminal;

use color_eyre::eyre::{Context, Result, eyre};

use soundclied::api::Client;
use soundclied::config::Config;
use soundclied::playback::PlaybackHandle;
use soundclied::shell::{self, Initial};
use soundclied::theme::Theme;

/// The stack `scl` runs on: Linux's default. Windows gives the main thread
/// only 1 MiB, which the shell's futures overflow.
const STACK_SIZE: usize = 8 * 1024 * 1024;

fn main() -> Result<()> {
    color_eyre::install()?;
    let worker = std::thread::Builder::new()
        .name("main".into())
        .stack_size(STACK_SIZE)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(run())
        })?;
    worker
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

async fn run() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let no_color = args.iter().any(|arg| arg == "--no-color");
    args.retain(|arg| arg != "--no-color");

    match args.first().map(String::as_str) {
        Some("login") => soundclied::cli::login().await,
        Some("logout") => soundclied::cli::logout(),
        Some("whoami") => soundclied::cli::whoami().await,
        Some("--version" | "-V") => {
            soundclied::cli::print_version();
            Ok(())
        }
        Some("help" | "--help" | "-h") => {
            soundclied::cli::print_help(no_color);
            Ok(())
        }
        Some("search") => {
            let query = args[1..].join(" ");
            let client = client()?;
            let theme = theme(no_color);
            shell::search_once(&client, &theme, &query).await
        }
        Some("play") => {
            let arg = args
                .get(1)
                .ok_or_else(|| eyre!("usage: scl play <id|url>"))?;
            let client = client()?;
            let track = shell::resolve_track(&client, arg).await?;
            run_shell(client, Initial::Track(Box::new(track)), no_color).await
        }
        Some("likes") => {
            let client = client()?;
            run_shell(client, Initial::Command("likes".into()), no_color).await
        }
        Some("trending" | "fresh") => {
            let client = client()?;
            run_shell(client, Initial::Command("trending".into()), no_color).await
        }
        Some("playlists") => {
            let client = client()?;
            run_shell(client, Initial::Command("playlists".into()), no_color).await
        }
        Some("queue") => {
            let client = client()?;
            run_shell(client, Initial::Command("queue".into()), no_color).await
        }
        None => {
            let client = client()?;
            run_shell(client, Initial::None, no_color).await
        }
        Some(query) => {
            let client = client()?;
            run_shell(client, Initial::Query(query.to_string()), no_color).await
        }
    }
}

fn client() -> Result<Client> {
    soundclied::cli::client().wrap_err("failed to initialise SoundCloud client")
}

fn theme(no_color: bool) -> Theme {
    let config = Config::load();
    let mut theme = config.theme();
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    theme.set_enabled(interactive && !no_color);
    theme
}

async fn run_shell(client: Client, initial: Initial, no_color: bool) -> Result<()> {
    let config = Config::load();
    let mut theme = config.theme();
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    theme.set_enabled(interactive && !no_color);

    let playback = PlaybackHandle::spawn(client.clone(), config.player.volume);
    shell::run(client, playback, theme, initial).await
}
