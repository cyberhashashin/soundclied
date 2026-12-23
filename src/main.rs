//! `scl` — SoundCloud in your terminal.

use std::io::IsTerminal;

use color_eyre::eyre::{Context, Result, eyre};

use soundclied::api::Client;
use soundclied::config::Config;
use soundclied::playback::PlaybackHandle;
use soundclied::shell::{self, Initial};
use soundclied::theme::Theme;

#[tokio::main]
async fn main() -> Result<()> {
    color_eyre::install()?;

    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let no_color = args.iter().any(|arg| arg == "--no-color");
    args.retain(|arg| arg != "--no-color");

    match args.first().map(String::as_str) {
        Some("login") => return soundclied::cli::login().await,
        Some("logout") => return soundclied::cli::logout(),
        Some("whoami") => return soundclied::cli::whoami().await,
        Some("--version" | "-V") => {
            soundclied::cli::print_version();
            return Ok(());
        }
        Some("help" | "--help" | "-h") => {
            soundclied::cli::print_help(no_color);
            return Ok(());
        }
        Some("search") => {
            let query = args[1..].join(" ");
            let client = client()?;
            let theme = theme(no_color);
            return shell::search_once(&client, &theme, &query).await;
        }
        Some("play") => {
            let arg = args
                .get(1)
                .ok_or_else(|| eyre!("usage: scl play <id|url>"))?;
            let client = client()?;
            let track = shell::resolve_track(&client, arg).await?;
            return run_shell(client, Initial::Track(Box::new(track)), no_color).await;
        }
        Some("likes") => {
            let client = client()?;
            return run_shell(client, Initial::Command("likes".into()), no_color).await;
        }
        Some("trending" | "fresh") => {
            let client = client()?;
            return run_shell(client, Initial::Command("trending".into()), no_color).await;
        }
        Some("playlists") => {
            let client = client()?;
            return run_shell(client, Initial::Command("playlists".into()), no_color).await;
        }
        Some("queue") => {
            let client = client()?;
            return run_shell(client, Initial::Command("queue".into()), no_color).await;
        }
        None => {
            let client = client()?;
            return run_shell(client, Initial::None, no_color).await;
        }
        Some(query) => {
            let client = client()?;
            return run_shell(client, Initial::Query(query.to_string()), no_color).await;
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
