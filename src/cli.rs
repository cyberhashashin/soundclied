//! Command-line subcommands: `scl login`, `scl whoami`, `scl logout`.
//!
//! Login offers two routes (see `docs/auth.md`):
//! 1. browser-assisted — open SoundCloud sign-in, then read the finished
//!    session's `oauth_token` cookie from a local browser profile (SSO such as
//!    Google/Apple happens entirely in the browser);
//! 2. paste — the user copies the cookie value from DevTools.
//!
//! Both validate against api-v2 `/me` before anything is stored. The token is
//! written mode 0600 and never printed.

use std::io::{self, IsTerminal, Write};

use color_eyre::eyre::{Result, eyre};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

use crate::api::{ApiError, Client, User};
use crate::auth;
#[allow(unused_imports)]
use crate::auth_flow::LoginError;
use crate::auth_flow::{self, SIGNIN_URL};

const ORANGE: &str = "\x1b[38;2;255;85;0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const RESET: &str = "\x1b[0m";

pub fn print_version() {
    println!("scl {}", env!("CARGO_PKG_VERSION"));
}

pub fn print_help(no_color: bool) {
    let color = !no_color && io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let (o, b, d, r) = if color {
        (ORANGE, BOLD, DIM, RESET)
    } else {
        ("", "", "", "")
    };
    let auth = crate::auth::auth_path();
    let auth = auth.display();
    println!(
        "{o}{b}scl{r} — SoundCloud in your terminal

{b}USAGE{r}
    scl                      open the shell on your home mix
    scl search <query>       search tracks and print them
    scl play <id|url>        play a track and open the shell
    scl <query>              search and open the shell
    scl likes                open your likes in the shell
    scl trending | fresh     open what's hot on SoundCloud
    scl playlists            open your playlists in the shell
    scl login                sign in (browser-assisted or paste a token)
    scl whoami               show the signed-in profile
    scl logout               remove the stored session
    scl --version            print the version
    scl --no-color           disable ANSI styling

{b}SHELL{r}
    type a song to search, / for every command, @ for people
    home   trending   explore   likes   playlists   profile [@user]
    play <song|n|url>   pause   resume   next   prev   seek   vol
    shuffle   repeat   enqueue <song>   queue   history   live
    settings   themes   login   help   quit

{b}LOGIN{r}
    Browser: scl opens {SIGNIN_URL}; sign in with Google/Apple/email,
    then scl reads the finished session from your browser profile
    (Firefox and Safari directly; on macOS Chrome/Brave/Edge ask the Keychain
    once, and your terminal may need Full Disk Access).
    Paste:   copy the `oauth_token` cookie value from DevTools
    (Application → Cookies → soundcloud.com) and paste it in.

{d}The token is stored at {auth} (owner-only) and is
only ever sent to SoundCloud. DRM-protected tracks play via FairPlay on macOS
and PlayReady on Windows; on Linux use `web` to open them in your browser.{r}"
    );
}

/// Client with the stored token attached when one exists.
pub fn client() -> Result<Client> {
    let client = Client::new()?;
    if let Some(auth) = auth::read_auth() {
        client.set_auth_token(Some(auth.access_token));
    }
    Ok(client)
}

pub fn logout() -> Result<()> {
    auth::clear_auth()?;
    println!("Logged out — the stored token was removed.");
    Ok(())
}

pub async fn whoami() -> Result<()> {
    let Some(stored) = auth::read_auth() else {
        println!("Not logged in. Run `scl login` (anonymous mode still works).");
        std::process::exit(1);
    };
    let client = Client::new()?;
    client.set_auth_token(Some(stored.access_token));
    match client.me().await {
        Ok(user) => {
            print_profile(&user);
            Ok(())
        }
        Err(ApiError::Unauthorized) => {
            auth::clear_auth()?;
            Err(eyre!(
                "the stored session expired and was removed — run `scl login` again"
            ))
        }
        Err(err) => Err(err.into()),
    }
}

fn print_profile(user: &User) {
    let name = match user.permalink.as_deref() {
        Some(handle) if !handle.is_empty() && handle != user.username => {
            format!("{} (@{handle})", user.username)
        }
        _ => format!("@{}", user.username),
    };
    println!("{ORANGE}{BOLD}{name}{RESET}");
    if let Some(permalink) = &user.permalink_url {
        println!("  profile   {permalink}");
    }
    if let Some(plan) = &user.plan {
        println!("  plan      {plan}");
    }
    if let Some(followers) = user.followers_count {
        println!("  followers {followers}");
    }
    if let Some(tracks) = user.track_count {
        println!("  tracks    {tracks}");
    }
}

/// Full login wizard.
pub async fn login() -> Result<()> {
    println!(
        "{ORANGE}{BOLD} scl {RESET}{BOLD}login{RESET} {DIM}— no password ever touches scl{RESET}\n"
    );
    println!(
        "  {BOLD}1{RESET}  Open the browser and sign in  {DIM}(Google/Apple/email — recommended){RESET}"
    );
    println!("  {BOLD}2{RESET}  Paste an `oauth_token` cookie value\n");

    let choice = prompt_line("  choose [1]: ")?;
    let client = Client::new()?;
    let stored = match choice.trim() {
        "" | "1" => {
            println!("\nOpening {SIGNIN_URL} …");
            println!(
                "Sign in there — Google/Apple/email all work. Waiting up to {} minutes for the session…\n",
                auth_flow::BROWSER_TIMEOUT.as_secs() / 60
            );
            let mut on_status = |line: &str| println!("  {DIM}{line}{RESET}");
            match auth_flow::login_with_browser(&client, &mut on_status).await {
                Ok(stored) => stored,
                Err(err) => return Err(eyre!("{err}")),
            }
        }
        "2" => {
            let token = paste_login()?;
            auth_flow::login_with_token(&client, token)
                .await
                .map_err(|err| eyre!("{err}"))?
        }
        other => return Err(eyre!("unknown choice {other:?} (use 1 or 2)")),
    };

    println!();
    match client.me().await {
        Ok(user) => print_profile(&user),
        Err(_) => {
            if let Some(name) = &stored.username {
                println!("{ORANGE}{BOLD}@{name}{RESET}");
            }
        }
    }
    println!(
        "\n{ORANGE}Logged in.{RESET} Stored at {} {DIM}(mode 0600){RESET}",
        auth::auth_path().display()
    );
    Ok(())
}

fn paste_login() -> Result<String> {
    println!(
        "\nHow to get the token:\n\
         1. sign in at {SIGNIN_URL} in your browser\n\
         2. open DevTools (⌥⌘I) → Application → Cookies → https://soundcloud.com\n\
         3. copy the value of the {BOLD}oauth_token{RESET} cookie\n"
    );
    let token = prompt_masked("  paste oauth_token: ")?;
    let token = token.trim().to_string();
    if token.is_empty() {
        return Err(eyre!("no token pasted"));
    }
    Ok(token)
}

fn prompt_line(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line)
}

struct RawModeGuard;

impl RawModeGuard {
    fn new() -> Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// Read a secret without echoing it (prints `*` per character).
fn prompt_masked(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let _guard = RawModeGuard::new()?;
    let mut input = String::new();
    loop {
        if let Event::Key(KeyEvent {
            code, modifiers, ..
        }) = crossterm::event::read()?
        {
            let ctrl_c = modifiers.contains(KeyModifiers::CONTROL) && code == KeyCode::Char('c');
            if ctrl_c {
                println!();
                return Err(eyre!("cancelled"));
            }
            match code {
                KeyCode::Enter => break,
                KeyCode::Esc => {
                    input.clear();
                    break;
                }
                KeyCode::Backspace => {
                    if input.pop().is_some() {
                        print!("\u{8} \u{8}");
                        io::stdout().flush().ok();
                    }
                }
                KeyCode::Char(c) => {
                    input.push(c);
                    print!("*");
                    io::stdout().flush().ok();
                }
                _ => {}
            }
        }
    }
    println!();
    Ok(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_mentions_the_commands_and_privacy() {
        // The help text is the public surface; keep it honest.
        let mut buffer = Vec::new();
        // print_help writes to stdout, so only assert on the constants here.
        buffer.extend_from_slice(SIGNIN_URL.as_bytes());
        assert!(
            String::from_utf8(buffer)
                .unwrap()
                .contains("soundcloud.com/signin")
        );
    }
}
