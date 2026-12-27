//! soundclied — a personal terminal client for SoundCloud.

pub mod adblock;
pub mod api;
pub mod art;
pub mod auth;
pub mod auth_flow;
pub mod browsers;
pub mod cli;
pub mod config;
pub mod default_browser;
pub mod drm;
#[cfg(target_os = "macos")]
pub mod fairplay;
pub mod playback;
pub mod player;
#[cfg(windows)]
pub mod playready;
pub mod rng;
pub mod session;
pub mod shell;
pub mod sign_in_window;
pub mod theme;
pub mod tui;
