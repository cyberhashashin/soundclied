//! macOS FairPlay playback helper.
//!
//! `scl-fairplay` is a small Swift process (built by `build.rs`) that owns
//! `AVPlayer` + `AVContentKeySession(.fairPlayStreaming)`. This module spawns
//! it, sends JSON commands and receives JSON events. The FairPlay CDM ships
//! with macOS; SoundCloud provides the certificate and license endpoints.
//! Nothing is extracted or decrypted by us.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

pub use crate::drm::{DrmCommand as FairplayCommand, DrmEvent as FairplayEvent};

/// A running `scl-fairplay` child. One helper is reused for every DRM track.
pub struct FairplayPlayer {
    child: Child,
    stdin: ChildStdin,
    events: Receiver<FairplayEvent>,
}

impl FairplayPlayer {
    pub fn spawn() -> Result<Self, String> {
        let helper = helper_path()
            .ok_or_else(|| "scl-fairplay not found (build with Swift toolchain)".to_string())?;
        let mut child = Command::new(&helper)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(crate::tui::child_stderr())
            .spawn()
            .map_err(|e| format!("spawn {}: {e}", helper.display()))?;
        let stdin = child.stdin.take().ok_or("scl-fairplay stdin unavailable")?;
        let stdout = child
            .stdout
            .take()
            .ok_or("scl-fairplay stdout unavailable")?;

        let (tx, events) = mpsc::channel();
        std::thread::Builder::new()
            .name("scl-fairplay-events".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    match serde_json::from_str::<FairplayEvent>(&line) {
                        Ok(event) => {
                            if tx.send(event).is_err() {
                                break;
                            }
                        }
                        Err(err) if !crate::tui::active() => {
                            eprintln!("scl-fairplay: {line} ({err})");
                        }
                        Err(_) => {}
                    }
                }
            })
            .map_err(|e| format!("event thread: {e}"))?;

        Ok(Self {
            child,
            stdin,
            events,
        })
    }

    pub fn send(&mut self, command: &FairplayCommand) -> Result<(), String> {
        let line = serde_json::to_string(command).map_err(|e| e.to_string())?;
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|()| self.stdin.write_all(b"\n"))
            .and_then(|()| self.stdin.flush())
            .map_err(|e| format!("write to scl-fairplay: {e}"))
    }

    pub fn try_recv(&self) -> Option<FairplayEvent> {
        self.events.try_recv().ok()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Option<FairplayEvent> {
        self.events.recv_timeout(timeout).ok()
    }

    /// Whether the child process has exited (crash or unexpected quit).
    pub fn has_exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }
}

impl Drop for FairplayPlayer {
    fn drop(&mut self) {
        let _ = self.send(&FairplayCommand::Quit);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(crate) fn helper_path() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let candidate = dir.join("scl-fairplay");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let built = PathBuf::from(env!("SCL_FAIRPLAY_BUILD_PATH"));
    built.is_file().then_some(built)
}
