//! mpv control over its JSON IPC socket (a Unix socket, or a named pipe on
//! Windows).
//!
//! A single mpv process (`--idle=yes --no-video`) is spawned on demand and
//! driven with newline-delimited JSON commands; events (file loaded, end of
//! file, property changes) come back on the same socket and are forwarded as
//! [`PlayerEvent`]s so the UI thread never blocks on playback.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixStream as IpcStream;
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeClient as IpcStream;
use tokio::sync::{Mutex, mpsc, oneshot};

/// How long to wait for mpv to create its IPC socket.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub enum PlayerError {
    #[error("could not start mpv: {0}")]
    Spawn(String),
    #[error("mpv IPC socket did not appear in time")]
    SocketTimeout,
    #[error("mpv IPC connection closed")]
    Closed,
    #[error("mpv request failed: {0}")]
    Request(String),
}

/// Events pushed from the mpv reader task.
#[derive(Debug, Clone, PartialEq)]
pub enum PlayerEvent {
    /// A file finished loading and playback can start.
    FileLoaded,
    /// Playback reached the natural end of the current file.
    EndOfFile,
    /// The current file failed to play (mpv `end-file` reason `error`).
    Failed(String),
    PauseChanged(bool),
    PositionChanged(f64),
    DurationChanged(f64),
    VolumeChanged(f64),
    /// The IPC connection went away (mpv quit or crashed).
    Exited,
}

/// Translate one mpv IPC message into a player event.
///
/// `end-file` reasons `stop`, `redirect` and `quit` are ignored: they are the
/// normal result of replacing the current file with `loadfile <url> replace`,
/// and treating them as failures left stale "playback stopped" states.
/// Only `error` marks the current file as failed.
pub fn parse_event(value: &Value) -> Option<PlayerEvent> {
    if value.get("request_id").is_some() {
        return None;
    }
    match value.get("event").and_then(Value::as_str) {
        Some("file-loaded") => Some(PlayerEvent::FileLoaded),
        Some("end-file") => {
            let reason = value
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            match reason {
                "eof" => Some(PlayerEvent::EndOfFile),
                "error" => {
                    // `file_error` carries the useful detail ("Failed to
                    // open", "403 Forbidden", ...); fall back to the reason.
                    let detail = value
                        .get("file_error")
                        .and_then(Value::as_str)
                        .unwrap_or(reason);
                    Some(PlayerEvent::Failed(detail.to_string()))
                }
                _ => None,
            }
        }
        Some("property-change") => {
            let name = value.get("name").and_then(Value::as_str).unwrap_or("");
            let data = value.get("data").cloned().unwrap_or(Value::Null);
            match name {
                "pause" => data.as_bool().map(PlayerEvent::PauseChanged),
                "time-pos" => data.as_f64().map(PlayerEvent::PositionChanged),
                "duration" => data.as_f64().map(PlayerEvent::DurationChanged),
                "volume" => data.as_f64().map(PlayerEvent::VolumeChanged),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Handle to a running mpv process plus its IPC channels.
pub struct MpvPlayer {
    cmd_tx: mpsc::UnboundedSender<Value>,
    events: mpsc::UnboundedReceiver<PlayerEvent>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    next_id: AtomicU64,
    child: Child,
    #[cfg_attr(windows, allow(dead_code))]
    socket: PathBuf,
}

/// Where mpv usually lives when it isn't on `PATH`: a fresh Homebrew is not
/// on the `PATH` until the shell is set up for it, and the macOS app bundle
/// never is.
#[cfg(target_os = "macos")]
const MPV_LOCATIONS: &[&str] = &[
    "/opt/homebrew/bin/mpv",
    "/usr/local/bin/mpv",
    "/Applications/mpv.app/Contents/MacOS/mpv",
];
#[cfg(not(target_os = "macos"))]
const MPV_LOCATIONS: &[&str] = &[];

/// Binary to launch: `SOUNDCLIED_MPV`, else `mpv` from `PATH`, else the
/// first of the usual install locations that exists.
pub fn mpv_binary() -> String {
    if let Ok(path) = std::env::var("SOUNDCLIED_MPV") {
        return path;
    }
    find_mpv(std::env::var_os("PATH"), MPV_LOCATIONS)
}

fn find_mpv(path: Option<std::ffi::OsString>, locations: &[&str]) -> String {
    let name = if cfg!(windows) { "mpv.exe" } else { "mpv" };
    let on_path =
        path.is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(name).is_file()));
    if on_path {
        return "mpv".to_string();
    }
    locations
        .iter()
        .find(|location| Path::new(location).is_file())
        .map_or_else(|| "mpv".to_string(), |location| (*location).to_string())
}

#[cfg(unix)]
fn socket_path() -> PathBuf {
    // Keep the path short (sun_path is 104 bytes on macOS).
    std::env::temp_dir().join(format!("soundclied-mpv-{}.sock", std::process::id()))
}

/// mpv's `--input-ipc-server` takes a named pipe on Windows.
#[cfg(windows)]
fn socket_path() -> PathBuf {
    PathBuf::from(format!(r"\\.\pipe\soundclied-mpv-{}", std::process::id()))
}

/// Windows: end mpv when `scl` ends, however it ends. mpv.exe is not tied to
/// the terminal, so closing the window (or a crash, or Task Manager) would
/// leave it playing, and `Drop` never runs then. A job object that kills its
/// processes when its last handle closes does it instead: Windows closes
/// `scl`'s handle when `scl` exits.
#[cfg(windows)]
mod job {
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use std::sync::OnceLock;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows::core::PCWSTR;

    /// The job every mpv goes into. Its handle stays open until `scl` exits.
    static JOB: OnceLock<Option<usize>> = OnceLock::new();

    /// A job that kills its processes when its last handle closes.
    pub(super) fn create() -> Option<HANDLE> {
        // SAFETY: plain Win32 calls; `limits` outlives the call that reads it.
        unsafe {
            let job = CreateJobObjectW(None, PCWSTR::null()).ok()?;
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .ok()?;
            Some(job)
        }
    }

    pub(super) fn assign(job: HANDLE, child: &Child) -> bool {
        // SAFETY: both handles are open: the job's for the life of `scl` (or
        // the test), the child's for the life of `child`.
        unsafe { AssignProcessToJobObject(job, HANDLE(child.as_raw_handle())).is_ok() }
    }

    /// Make `child` end when `scl` does. Best effort: if Windows refuses,
    /// `Drop` still stops it on a normal quit.
    pub(super) fn end_with_scl(child: &Child) {
        let job = JOB.get_or_init(|| create().map(|job| job.0 as usize));
        if let Some(job) = *job {
            assign(HANDLE(job as *mut _), child);
        }
    }
}

/// Extract the owning pid from a `soundclied-mpv-<pid>.sock` file name.
pub fn pid_from_socket_name(name: &str) -> Option<i32> {
    let rest = name
        .strip_prefix("soundclied-mpv-")?
        .strip_suffix(".sock")?;
    rest.parse().ok()
}

/// Kill mpv processes orphaned by a previous `scl` that was killed (SIGKILL
/// gives no chance to run Drop). Sockets whose owning pid is still alive are
/// left alone so a second `scl` cannot disturb a running session. (On
/// Windows, [`job`] makes mpv end with `scl`, so there is nothing to reap.)
#[cfg(unix)]
pub fn reap_stale_mpv() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(pid) = pid_from_socket_name(&name) else {
            continue;
        };
        if process_alive(pid) {
            continue;
        }
        let path = entry.path();
        // pkill -f matches the full command line: only the mpv that was
        // started with this exact socket.
        let _ = std::process::Command::new("pkill")
            .args(["-f", &format!("input-ipc-server={}", path.display())])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(unix)]
fn process_alive(pid: i32) -> bool {
    // Quiet: `kill -0` on a dead pid prints "No such process", which would
    // land on top of the full-screen UI.
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(true)
}

/// The command that starts mpv, before its arguments.
fn mpv_command() -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(mpv_binary());
    // mpv allocates and frees a buffer of about 800 KB for every bit of audio
    // it converts. macOS keeps such freed blocks around for reuse, and they
    // pile up to hundreds of MB while a song plays. This tells its allocator
    // to hand them back, which keeps mpv near 40 MB.
    #[cfg(target_os = "macos")]
    command.env("MallocSpaceEfficient", "1");
    command
}

impl MpvPlayer {
    /// Spawn mpv in idle mode and connect to its IPC socket.
    pub async fn spawn() -> Result<Self, PlayerError> {
        #[cfg(unix)]
        reap_stale_mpv();
        Self::spawn_with(None).await
    }

    /// Spawn with an explicit audio output (e.g. `null` for scripted tests,
    /// `coreaudio` to actually listen). Falls back to `SOUNDCLIED_MPV_AO`.
    pub async fn spawn_with(ao: Option<&str>) -> Result<Self, PlayerError> {
        let socket = socket_path();
        #[cfg(unix)]
        let _ = std::fs::remove_file(&socket);

        let mut args: Vec<String> = [
            "--no-video",
            "--no-config",
            "--idle=yes",
            "--terminal=no",
            "--input-terminal=no",
            "--audio-display=no",
            "--keep-open=no",
            "--msg-level=all=error",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        args.push(format!("--input-ipc-server={}", socket.display()));
        if let Some(ao) = ao
            .map(str::to_string)
            .or_else(|| std::env::var("SOUNDCLIED_MPV_AO").ok())
        {
            args.push(format!("--ao={ao}"));
        }

        let child = mpv_command()
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| PlayerError::Spawn(e.to_string()))?;
        #[cfg(windows)]
        job::end_with_scl(&child);

        let stream = Self::connect(&socket).await?;
        let (read_half, mut write_half) = tokio::io::split(stream);

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Value>();
        let (event_tx, events) = mpsc::unbounded_channel::<PlayerEvent>();
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        tokio::spawn(async move {
            while let Some(value) = cmd_rx.recv().await {
                let mut line = value.to_string();
                line.push('\n');
                if write_half.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
        });

        let reader_pending = Arc::clone(&pending);
        tokio::spawn(async move {
            let mut lines = BufReader::new(read_half).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };

                if let Some(id) = value.get("request_id").and_then(Value::as_u64) {
                    if let Some(tx) = reader_pending.lock().await.remove(&id) {
                        let _ = tx.send(value);
                    }
                    continue;
                }

                let event = parse_event(&value);
                if let Some(event) = event
                    && event_tx.send(event).is_err()
                {
                    break;
                }
            }
            let _ = event_tx.send(PlayerEvent::Exited);
        });

        let player = Self {
            cmd_tx,
            events,
            pending,
            next_id: AtomicU64::new(10),
            child,
            socket,
        };

        // Property observations feed the event stream.
        for (id, name) in [
            (1_u64, "pause"),
            (2, "time-pos"),
            (3, "duration"),
            (4, "volume"),
        ] {
            player.send_raw(json!({
                "command": ["observe_property", id, name],
            }))?;
        }

        Ok(player)
    }

    async fn connect(socket: &Path) -> Result<IpcStream, PlayerError> {
        let deadline = tokio::time::Instant::now() + SOCKET_TIMEOUT;
        loop {
            #[cfg(unix)]
            let attempt = IpcStream::connect(socket).await;
            // Not found until mpv creates it; busy while another client
            // connects. Both clear up within the retry window.
            #[cfg(windows)]
            let attempt =
                tokio::net::windows::named_pipe::ClientOptions::new().open(socket.as_os_str());
            match attempt {
                Ok(stream) => return Ok(stream),
                Err(_) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(_) => return Err(PlayerError::SocketTimeout),
            }
        }
    }

    fn send_raw(&self, value: Value) -> Result<(), PlayerError> {
        self.cmd_tx.send(value).map_err(|_| PlayerError::Closed)
    }

    fn command(&self, args: Value) -> Result<(), PlayerError> {
        self.send_raw(json!({ "command": args }))
    }

    /// Send a command and await its response.
    pub async fn request(&self, args: Value) -> Result<Value, PlayerError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        self.send_raw(json!({ "command": args, "request_id": id }))?;
        rx.await.map_err(|_| PlayerError::Closed)
    }

    /// Load a URL, replacing whatever is playing.
    pub fn load(&self, url: &str) -> Result<(), PlayerError> {
        self.command(json!(["loadfile", url, "replace"]))
    }

    /// Append a URL to mpv's internal playlist.
    pub fn load_append(&self, url: &str) -> Result<(), PlayerError> {
        self.command(json!(["loadfile", url, "append"]))
    }

    pub fn set_pause(&self, paused: bool) -> Result<(), PlayerError> {
        self.command(json!(["set_property", "pause", paused]))
    }

    pub fn toggle_pause(&self) -> Result<(), PlayerError> {
        self.command(json!(["cycle", "pause"]))
    }

    /// Seek by `seconds` relative to the current position (negative = back).
    pub fn seek_relative(&self, seconds: f64) -> Result<(), PlayerError> {
        self.command(json!(["seek", seconds, "relative"]))
    }

    /// Seek to an absolute position.
    pub fn seek_absolute(&self, seconds: f64) -> Result<(), PlayerError> {
        self.command(json!(["seek", seconds, "absolute"]))
    }

    /// Set volume in mpv units (100 = normal).
    pub fn set_volume(&self, volume: f64) -> Result<(), PlayerError> {
        self.command(json!(["set_property", "volume", volume]))
    }

    pub fn stop(&self) -> Result<(), PlayerError> {
        self.command(json!(["stop"]))
    }

    pub async fn get_property(&self, name: &str) -> Result<Value, PlayerError> {
        let response = self.request(json!(["get_property", name])).await?;
        match response.get("error").and_then(Value::as_str) {
            Some("success") => Ok(response.get("data").cloned().unwrap_or(Value::Null)),
            Some(other) => Err(PlayerError::Request(other.to_string())),
            None => Err(PlayerError::Request("malformed response".into())),
        }
    }

    pub async fn is_paused(&self) -> Result<bool, PlayerError> {
        Ok(self.get_property("pause").await?.as_bool().unwrap_or(false))
    }

    pub async fn position(&self) -> Result<f64, PlayerError> {
        Ok(self.get_property("time-pos").await?.as_f64().unwrap_or(0.0))
    }

    pub async fn duration(&self) -> Result<f64, PlayerError> {
        Ok(self.get_property("duration").await?.as_f64().unwrap_or(0.0))
    }

    pub async fn volume(&self) -> Result<f64, PlayerError> {
        Ok(self.get_property("volume").await?.as_f64().unwrap_or(100.0))
    }

    /// Next pending event, if any (non-blocking).
    pub fn try_recv(&mut self) -> Option<PlayerEvent> {
        self.events.try_recv().ok()
    }

    /// Await the next event.
    pub async fn recv(&mut self) -> Option<PlayerEvent> {
        self.events.recv().await
    }
}

impl Drop for MpvPlayer {
    fn drop(&mut self) {
        let _ = self.command(json!(["quit"]));
        let _ = self.child.kill();
        let _ = self.child.wait();
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.socket);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_path_is_short() {
        assert!(socket_path().as_os_str().len() < 100);
    }

    #[test]
    fn socket_names_map_to_pids() {
        assert_eq!(pid_from_socket_name("soundclied-mpv-1234.sock"), Some(1234));
        assert_eq!(pid_from_socket_name("soundclied-mpv-abc.sock"), None);
        assert_eq!(pid_from_socket_name("other.sock"), None);
        assert_eq!(pid_from_socket_name("soundclied-mpv-12.sock.tmp"), None);
    }

    #[test]
    fn mpv_binary_defaults_to_mpv() {
        // Cannot set env safely in parallel tests; just ensure the helper works.
        let bin = mpv_binary();
        assert!(!bin.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mpv_starts_with_the_space_saving_allocator() {
        let command = mpv_command();
        assert!(command.get_envs().any(|(name, value)| {
            name == "MallocSpaceEfficient" && value == Some("1".as_ref())
        }));
    }

    #[cfg(windows)]
    #[test]
    fn a_process_in_the_job_ends_when_the_job_closes() {
        let mut child = Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn ping");
        let job = job::create().expect("create a job object");
        assert!(job::assign(job, &child), "assign ping to the job");
        // What happens to the real job when `scl` exits.
        // SAFETY: `job` is open and closed once, here.
        unsafe { windows::Win32::Foundation::CloseHandle(job) }.expect("close the job");

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while child.try_wait().expect("poll ping").is_none() {
            if std::time::Instant::now() > deadline {
                let _ = child.kill();
                panic!("ping outlived its job");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn mpv_on_the_path_wins_then_the_usual_locations() {
        let dir = std::env::temp_dir().join(format!("scl-find-mpv-{}", std::process::id()));
        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let name = if cfg!(windows) { "mpv.exe" } else { "mpv" };
        let app = dir.join("mpv.app-mpv");
        std::fs::write(&app, "").unwrap();
        let app = app.to_str().unwrap();
        let empty = std::env::join_paths([dir.join("nothing-here")]).unwrap();
        let with_mpv = std::env::join_paths([bin_dir.clone()]).unwrap();

        // Not on PATH: the first location that exists.
        let missing = dir.join("missing");
        let missing = missing.to_str().unwrap();
        assert_eq!(find_mpv(Some(empty.clone()), &[missing, app]), app);
        // Nowhere at all: plain `mpv`, so the error names it.
        assert_eq!(find_mpv(Some(empty), &[missing]), "mpv");
        assert_eq!(find_mpv(None, &[]), "mpv");
        // On PATH: `mpv`, whatever the locations say.
        std::fs::write(bin_dir.join(name), "").unwrap();
        assert_eq!(find_mpv(Some(with_mpv), &[app]), "mpv");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn end_file_eof_advances_but_replace_events_are_ignored() {
        use serde_json::json;
        assert_eq!(
            parse_event(&json!({"event": "end-file", "reason": "eof"})),
            Some(PlayerEvent::EndOfFile)
        );
        assert_eq!(
            parse_event(&json!({"event": "end-file", "reason": "error"})),
            Some(PlayerEvent::Failed("error".into()))
        );
        assert_eq!(
            parse_event(&json!({
                "event": "end-file",
                "reason": "error",
                "file_error": "Failed to open https://x"
            })),
            Some(PlayerEvent::Failed("Failed to open https://x".into())),
            "mpv's own error text is surfaced"
        );
        // `loadfile ... replace` ends the previous file like this; it must not
        // clobber the newly loaded track's state.
        for reason in ["stop", "redirect", "quit", "unknown"] {
            assert_eq!(
                parse_event(&json!({"event": "end-file", "reason": reason})),
                None,
                "reason {reason} should be ignored"
            );
        }
    }

    #[test]
    fn parses_file_loaded_and_properties() {
        use serde_json::json;
        assert_eq!(
            parse_event(&json!({"event": "file-loaded"})),
            Some(PlayerEvent::FileLoaded)
        );
        assert_eq!(
            parse_event(&json!({"event": "property-change", "name": "pause", "data": true})),
            Some(PlayerEvent::PauseChanged(true))
        );
        assert_eq!(
            parse_event(&json!({"event": "property-change", "name": "time-pos", "data": 12.5})),
            Some(PlayerEvent::PositionChanged(12.5))
        );
        assert_eq!(
            parse_event(&json!({"event": "property-change", "name": "duration", "data": 250.0})),
            Some(PlayerEvent::DurationChanged(250.0))
        );
        assert_eq!(
            parse_event(&json!({"event": "property-change", "name": "volume", "data": 50.0})),
            Some(PlayerEvent::VolumeChanged(50.0))
        );
        assert_eq!(
            parse_event(&json!({"event": "property-change", "name": "mute", "data": false})),
            None
        );
        assert_eq!(parse_event(&json!({"event": "other"})), None);
        assert_eq!(
            parse_event(&json!({"request_id": 7, "event": "end-file", "reason": "eof"})),
            None,
            "command replies are routed by request_id, not parsed as events"
        );
    }
}
