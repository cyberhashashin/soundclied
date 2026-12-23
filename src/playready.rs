//! Windows PlayReady playback for SoundCloud's DRM-only tracks.
//!
//! Windows ships PlayReady the way macOS ships FairPlay, so this mirrors the
//! macOS helper, but in-process: a `Windows.Media.Playback.MediaPlayer` with a
//! `MediaProtectionManager` on a dedicated thread. The track's
//! `ctr-encrypted-hls` playlist is standard Common Encryption (fMP4, AES-CTR,
//! a PlayReady `pssh`); Windows asks for a license, we hand its challenge to
//! SoundCloud's PlayReady license server (the same request the web player
//! makes in Edge) and give the answer back to Windows. Decryption happens
//! inside the OS's protected media path: nothing is extracted or decrypted
//! by us.
//!
//! Two ways to hand Windows the media, tried in order (`SCL_PLAYREADY_MODE=
//! mp4` or `hls` forces one, for testing):
//! - `mp4`: fetch the init segment and every media segment and play them as
//!   one fragmented MP4 from memory. The most widely supported path.
//! - `hls`: give the playlist to `AdaptiveMediaSource` and let Windows stream
//!   it.
//!
//! Errors carry the Windows error text and the license server's HTTP status,
//! so a report from a tester says which step failed.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Foundation::Collections::PropertySet;
use windows::Foundation::{IPropertyValue, PropertyValue, TimeSpan, TypedEventHandler, Uri};
use windows::Media::Core::MediaSource;
use windows::Media::Playback::{
    MediaPlaybackState, MediaPlayer, MediaPlayerAudioCategory, MediaPlayerError,
    MediaPlayerFailedEventArgs,
};
use windows::Media::Protection::PlayReady::{
    PlayReadyIndividualizationServiceRequest, PlayReadyLicenseAcquisitionServiceRequest,
    PlayReadySoapMessage, PlayReadyStatics,
};
use windows::Media::Protection::{
    ComponentLoadFailedEventHandler, MediaProtectionManager, ServiceRequestedEventHandler,
};
use windows::Media::Streaming::Adaptive::{AdaptiveMediaSource, AdaptiveMediaSourceCreationStatus};
use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::{AgileReference, HSTRING, IInspectable, Interface};

use crate::drm::{self, DrmCommand, DrmEvent};

/// PlayReady's protection system id.
const PLAYREADY_SYSTEM_ID: &str = "{F4637010-03C3-42CD-B932-B48ADF3A6A54}";
/// The protected container (PIFF / Common Encryption) PlayReady decrypts.
const PLAYREADY_CONTAINER: &str = "{9A04F079-9840-4286-AB92-E65BE0885F95}";
/// The SOAP action of a PlayReady license request, quotes included.
const ACQUIRE_LICENSE: &str =
    "\"http://schemas.microsoft.com/DRM/2007/03/protocols/AcquireLicense\"";
/// The browser SoundCloud's license server sees for PlayReady: Edge.
const EDGE_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                       (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36 Edg/134.0.0.0";

/// How often position is reported while playing.
const TICK: Duration = Duration::from_millis(250);
/// Give up on a source that has not opened by then (a license that never
/// arrives, a stream Windows silently stalls on).
const OPEN_TIMEOUT: Duration = Duration::from_secs(45);

/// One running PlayReady player. Same surface as the macOS FairPlay helper.
pub struct PlayreadyPlayer {
    inbox: Sender<Msg>,
    events: Receiver<DrmEvent>,
    thread: JoinHandle<()>,
}

impl PlayreadyPlayer {
    pub fn spawn() -> Result<Self, String> {
        let (inbox, messages) = mpsc::channel();
        let (event_tx, events) = mpsc::channel();
        let (ready_tx, ready) = mpsc::channel();
        let thread_inbox = inbox.clone();
        let thread = std::thread::Builder::new()
            .name("scl-playready".into())
            .spawn(move || run(thread_inbox, messages, event_tx, ready_tx))
            .map_err(|e| format!("PlayReady thread: {e}"))?;
        match ready.recv_timeout(Duration::from_secs(15)) {
            Ok(Ok(())) => Ok(Self {
                inbox,
                events,
                thread,
            }),
            Ok(Err(err)) => Err(err),
            Err(_) => Err("PlayReady player did not start".into()),
        }
    }

    pub fn send(&mut self, command: &DrmCommand) -> Result<(), String> {
        self.inbox
            .send(Msg::Command(command.clone()))
            .map_err(|_| "PlayReady player stopped".to_string())
    }

    pub fn try_recv(&self) -> Option<DrmEvent> {
        self.events.try_recv().ok()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Option<DrmEvent> {
        self.events.recv_timeout(timeout).ok()
    }

    /// Whether the player thread has ended (only Quit or a crash end it).
    pub fn has_exited(&mut self) -> bool {
        self.thread.is_finished()
    }
}

impl Drop for PlayreadyPlayer {
    fn drop(&mut self) {
        // Not joined: the thread may be mid-download, and it closes the
        // MediaPlayer itself as soon as it sees Quit.
        let _ = self.inbox.send(Msg::Command(DrmCommand::Quit));
    }
}

/// Everything the player thread reacts to: our commands and what Windows
/// reports from its own threads.
enum Msg {
    Command(DrmCommand),
    Opened,
    Ended,
    Failed(String),
    License(Result<(), String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Mp4,
    Hls,
}

impl Mode {
    fn label(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Hls => "hls",
        }
    }
}

/// The ways to try, in order: `SCL_PLAYREADY_MODE` forces one.
fn modes() -> Vec<Mode> {
    match std::env::var("SCL_PLAYREADY_MODE").as_deref() {
        Ok("mp4") => vec![Mode::Mp4],
        Ok("hls") => vec![Mode::Hls],
        _ => vec![Mode::Mp4, Mode::Hls],
    }
}

/// The track being played.
struct Current {
    playlist: String,
    autoplay: bool,
    /// Ways still to try if the current one fails.
    remaining: Vec<Mode>,
    mode: Mode,
    /// Why earlier ways failed, for the final error.
    failures: Vec<String>,
    license_error: Option<String>,
    opened: bool,
    started: Instant,
    /// From the playlist, for when Windows reports no duration.
    duration_ms: Option<u64>,
}

fn run(
    inbox: Sender<Msg>,
    messages: Receiver<Msg>,
    events: Sender<DrmEvent>,
    ready: Sender<Result<(), String>>,
) {
    // SAFETY: initializes WinRT for this thread only, once, before any call.
    if let Err(err) = unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
        let _ = ready.send(Err(format!("RoInitialize: {err}")));
        return;
    }
    let mut session = match Session::new(inbox, events.clone()) {
        Ok(session) => session,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    let _ = events.send(DrmEvent::Ready);

    let mut last_tick = Instant::now();
    loop {
        match messages.recv_timeout(TICK) {
            Ok(message) => {
                if !session.handle(message) {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if last_tick.elapsed() >= TICK {
            last_tick = Instant::now();
            session.tick();
        }
    }
    session.close();
}

struct Session {
    player: MediaPlayer,
    events: Sender<DrmEvent>,
    /// The token for the next license request (set per track).
    license_token: Arc<Mutex<Option<String>>>,
    runtime: tokio::runtime::Runtime,
    http: reqwest::Client,
    current: Option<Current>,
}

impl Session {
    fn new(inbox: Sender<Msg>, events: Sender<DrmEvent>) -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("runtime: {e}"))?;
        let http = reqwest::Client::builder()
            .user_agent(EDGE_UA)
            .build()
            .map_err(|e| format!("http client: {e}"))?;
        let license_token = Arc::new(Mutex::new(None));
        let player = create_player(&inbox, &license_token)?;
        Ok(Self {
            player,
            events,
            license_token,
            runtime,
            http,
            current: None,
        })
    }

    /// React to one message; `false` ends the thread.
    fn handle(&mut self, message: Msg) -> bool {
        match message {
            Msg::Command(command) => return self.command(command),
            Msg::Opened => {
                if let Some(current) = self.current.as_mut() {
                    current.opened = true;
                    let _ = self.events.send(DrmEvent::Loaded);
                    if current.autoplay {
                        let _ = self.player.Play();
                    }
                }
            }
            Msg::Ended => {
                if self.current.take().is_some() {
                    let _ = self.events.send(DrmEvent::Ended);
                }
            }
            Msg::Failed(message) => self.failed(message),
            Msg::License(Ok(())) => {
                let _ = self.events.send(DrmEvent::Key { bytes: None });
            }
            Msg::License(Err(message)) => {
                if let Some(current) = self.current.as_mut() {
                    current.license_error = Some(message);
                }
            }
        }
        true
    }

    fn command(&mut self, command: DrmCommand) -> bool {
        match command {
            DrmCommand::Load {
                playlist,
                license_token,
                autoplay,
                ..
            } => {
                let _ = self.player.Pause();
                *self.license_token.lock().unwrap_or_else(|e| e.into_inner()) = license_token;
                let mut remaining = modes();
                let mode = remaining.remove(0);
                self.current = Some(Current {
                    playlist,
                    autoplay,
                    remaining,
                    mode,
                    failures: Vec::new(),
                    license_error: None,
                    opened: false,
                    started: Instant::now(),
                    duration_ms: None,
                });
                self.open();
            }
            DrmCommand::Play => {
                if self.current.is_some() {
                    let _ = self.player.Play();
                    let _ = self.events.send(DrmEvent::State { paused: false });
                }
            }
            DrmCommand::Pause => {
                let _ = self.player.Pause();
                let _ = self.events.send(DrmEvent::State { paused: true });
            }
            DrmCommand::Seek { ms } => {
                if let Ok(session) = self.player.PlaybackSession() {
                    let _ = session.SetPosition(TimeSpan {
                        duration: (ms as i64).saturating_mul(10_000),
                    });
                }
            }
            DrmCommand::Volume { value } => {
                let _ = self.player.SetVolume((value / 100.0).clamp(0.0, 1.0));
            }
            DrmCommand::Stop => {
                let _ = self.player.Pause();
                self.current = None;
            }
            DrmCommand::Quit => return false,
        }
        true
    }

    /// Hand the current track to Windows the current way; on an error right
    /// away, move on to the next way.
    fn open(&mut self) {
        loop {
            let Some(current) = self.current.as_mut() else {
                return;
            };
            current.opened = false;
            current.license_error = None;
            current.started = Instant::now();
            let mode = current.mode;
            let playlist = current.playlist.clone();
            let opened = match mode {
                Mode::Mp4 => self.open_mp4(&playlist),
                Mode::Hls => open_hls(&playlist),
            };
            match opened.and_then(|source| {
                self.player
                    .SetSource(&source)
                    .map_err(|e| format!("set source: {}", describe(&e)))
            }) {
                Ok(()) => return,
                Err(message) => {
                    if !self.next_mode(message) {
                        return;
                    }
                }
            }
        }
    }

    /// Fetch the whole track and play it as one fragmented MP4 from memory.
    fn open_mp4(&mut self, playlist: &str) -> Result<MediaSource, String> {
        let (bytes, duration_ms) = self
            .runtime
            .block_on(drm::download_fmp4(&self.http, playlist))?;
        if let Some(current) = self.current.as_mut() {
            current.duration_ms = Some(duration_ms).filter(|ms| *ms > 0);
        }
        let stream =
            memory_stream(&bytes).map_err(|e| format!("memory stream: {}", describe(&e)))?;
        MediaSource::CreateFromStream(&stream, &HSTRING::from("audio/mp4"))
            .map_err(|e| format!("media source: {}", describe(&e)))
    }

    /// Windows could not play the source: try the next way, or report.
    fn failed(&mut self, message: String) {
        if self.current.is_some() && self.next_mode(message) {
            self.open();
        }
    }

    /// Record why the current way failed. `true` when another way is left
    /// (now current); otherwise the error is reported and the track dropped.
    fn next_mode(&mut self, message: String) -> bool {
        let Some(current) = self.current.as_mut() else {
            return false;
        };
        let mut why = format!("{}: {message}", current.mode.label());
        if let Some(license) = current.license_error.take() {
            why.push_str(&format!(" (license: {license})"));
        }
        current.failures.push(why);
        if current.remaining.is_empty() {
            let message = current.failures.join("; ");
            self.current = None;
            let _ = self.player.Pause();
            let _ = self.events.send(DrmEvent::Error { message });
            return false;
        }
        current.mode = current.remaining.remove(0);
        true
    }

    /// Report the position; time out a source that never opens.
    fn tick(&mut self) {
        let Some(current) = self.current.as_ref() else {
            return;
        };
        if !current.opened {
            if current.started.elapsed() >= OPEN_TIMEOUT {
                let message = match current.license_error.as_deref() {
                    Some(_) => "timed out waiting for the track to open".to_string(),
                    None => {
                        "timed out waiting for the track to open (no license arrived)".to_string()
                    }
                };
                self.failed(message);
            }
            return;
        }
        let Ok(session) = self.player.PlaybackSession() else {
            return;
        };
        let ms = session.Position().map(|t| t.duration / 10_000).unwrap_or(0);
        let duration_ms = session
            .NaturalDuration()
            .map(|t| t.duration / 10_000)
            .ok()
            .filter(|ms| *ms > 0)
            .or(current.duration_ms.map(|ms| ms as i64));
        let paused = session
            .PlaybackState()
            .map(|state| state == MediaPlaybackState::Paused)
            .unwrap_or(false);
        let _ = self.events.send(DrmEvent::Position {
            ms,
            duration_ms,
            paused,
        });
    }

    fn close(self) {
        let _ = self.player.Pause();
        let _ = self.player.Close();
    }
}

/// The MediaPlayer, wired to report back through `inbox` and to fetch
/// PlayReady licenses from SoundCloud.
fn create_player(
    inbox: &Sender<Msg>,
    license_token: &Arc<Mutex<Option<String>>>,
) -> Result<MediaPlayer, String> {
    let step = |what: &str| {
        let what = what.to_string();
        move |e: windows::core::Error| format!("{what}: {}", describe(&e))
    };
    let player = MediaPlayer::new().map_err(step("MediaPlayer"))?;
    let _ = player.SetAudioCategory(MediaPlayerAudioCategory::Media);
    let _ = player.SetAutoPlay(false);

    let tx = inbox.clone();
    player
        .MediaOpened(&TypedEventHandler::<MediaPlayer, IInspectable>::new(
            move |_, _| {
                let _ = tx.send(Msg::Opened);
                Ok(())
            },
        ))
        .map_err(step("MediaOpened"))?;
    let tx = inbox.clone();
    player
        .MediaEnded(&TypedEventHandler::<MediaPlayer, IInspectable>::new(
            move |_, _| {
                let _ = tx.send(Msg::Ended);
                Ok(())
            },
        ))
        .map_err(step("MediaEnded"))?;
    let tx = inbox.clone();
    player
        .MediaFailed(
            &TypedEventHandler::<MediaPlayer, MediaPlayerFailedEventArgs>::new(move |_, args| {
                let message = args
                    .as_ref()
                    .map(failure_message)
                    .unwrap_or_else(|| "playback failed".into());
                let _ = tx.send(Msg::Failed(message));
                Ok(())
            }),
        )
        .map_err(step("MediaFailed"))?;

    let protection = protection_manager(inbox, license_token).map_err(step("PlayReady setup"))?;
    player
        .SetProtectionManager(&protection)
        .map_err(step("SetProtectionManager"))?;
    Ok(player)
}

/// A protection manager that routes PlayReady content to the system's
/// PlayReady and answers its service requests.
fn protection_manager(
    inbox: &Sender<Msg>,
    license_token: &Arc<Mutex<Option<String>>>,
) -> windows::core::Result<MediaProtectionManager> {
    let manager = MediaProtectionManager::new()?;

    let tx = inbox.clone();
    manager.ComponentLoadFailed(&ComponentLoadFailedEventHandler::new(move |_, args| {
        if let Some(args) = args.as_ref() {
            let _ = args.Completion()?.Complete(false);
        }
        let _ = tx.send(Msg::License(Err(
            "a PlayReady component failed to load (protected media path)".into(),
        )));
        Ok(())
    }))?;

    let tx = inbox.clone();
    let token = Arc::clone(license_token);
    manager.ServiceRequested(&ServiceRequestedEventHandler::new(move |_, args| {
        let args = args.ok()?;
        let request = args.Request()?;
        let completion = args.Completion()?;
        let kind = request.Type()?;
        if kind == PlayReadyStatics::IndividualizationServiceRequestType()? {
            // First use on this PC: Windows fetches its own PlayReady
            // identity from Microsoft.
            let request: PlayReadyIndividualizationServiceRequest = request.cast()?;
            let tx = tx.clone();
            request.BeginServiceRequest()?.when(move |result| {
                let _ = completion.Complete(result.is_ok());
                if let Err(err) = result {
                    let _ = tx.send(Msg::License(Err(format!(
                        "PlayReady individualization failed: {}",
                        describe(&err)
                    ))));
                }
            })?;
        } else if kind == PlayReadyStatics::LicenseAcquirerServiceRequestType()? {
            let request: PlayReadyLicenseAcquisitionServiceRequest = request.cast()?;
            let request = AgileReference::new(&request)?;
            let token = token.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let tx = tx.clone();
            // The request is answered from another thread: the HTTP round
            // trip must not hold up Windows' event thread.
            let spawned = std::thread::Builder::new()
                .name("scl-playready-license".into())
                .spawn({
                    let completion = completion.clone();
                    move || {
                        let outcome = acquire_license(&request, token.as_deref());
                        let _ = completion.Complete(outcome.is_ok());
                        let _ = tx.send(Msg::License(outcome));
                    }
                });
            if spawned.is_err() {
                completion.Complete(false)?;
            }
        } else {
            completion.Complete(false)?;
        }
        Ok(())
    }))?;

    let properties = manager.Properties()?;
    let mapping = PropertySet::new()?;
    mapping.Insert(
        &HSTRING::from(PLAYREADY_SYSTEM_ID),
        &PropertyValue::CreateString(&HSTRING::from(
            "Windows.Media.Protection.PlayReady.PlayReadyWinRTTrustedInput",
        ))?,
    )?;
    properties.Insert(
        &HSTRING::from("Windows.Media.Protection.MediaProtectionSystemIdMapping"),
        &mapping,
    )?;
    properties.Insert(
        &HSTRING::from("Windows.Media.Protection.MediaProtectionSystemId"),
        &PropertyValue::CreateString(&HSTRING::from(PLAYREADY_SYSTEM_ID))?,
    )?;
    properties.Insert(
        &HSTRING::from("Windows.Media.Protection.MediaProtectionContainerGuid"),
        &PropertyValue::CreateString(&HSTRING::from(PLAYREADY_CONTAINER))?,
    )?;
    // Software DRM: hardware (SL3000) DRM is for video and missing on many
    // PCs. `SCL_PLAYREADY_HWDRM=1` leaves the choice to Windows.
    if std::env::var_os("SCL_PLAYREADY_HWDRM").is_none() {
        properties.Insert(
            &HSTRING::from("Windows.Media.Protection.UseSoftwareProtectionLayer"),
            &PropertyValue::CreateBoolean(true)?,
        )?;
    }
    Ok(manager)
}

/// One license round trip: Windows' challenge to SoundCloud, the answer back
/// to Windows. Runs on its own thread.
fn acquire_license(
    request: &AgileReference<PlayReadyLicenseAcquisitionServiceRequest>,
    token: Option<&str>,
) -> Result<(), String> {
    // SAFETY: initializes WinRT for this new thread before any call.
    let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    let request = request
        .resolve()
        .map_err(|e| format!("license request: {}", describe(&e)))?;
    let challenge = request
        .GenerateManualEnablingChallenge()
        .map_err(|e| format!("license challenge: {}", describe(&e)))?;
    let body = challenge
        .GetMessageBody()
        .map_err(|e| format!("license challenge body: {}", describe(&e)))?
        .to_vec();
    let soap_action = soap_action(&challenge);
    let url = drm::license_url("playready", token);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("runtime: {e}"))?;
    let response = runtime.block_on(post_license(&url, body, &soap_action))?;

    let result = request
        .ProcessManualEnablingResponse(&response)
        .map_err(|e| format!("license response: {}", describe(&e)))?;
    result
        .ok()
        .map_err(|e| format!("PlayReady refused the license: {}", describe(&e)))
}

/// The SOAPAction header Windows wants sent with its challenge.
fn soap_action(challenge: &PlayReadySoapMessage) -> String {
    challenge
        .MessageHeaders()
        .ok()
        .and_then(|headers| headers.Lookup(&HSTRING::from("SOAPAction")).ok())
        .and_then(|value| value.cast::<IPropertyValue>().ok())
        .and_then(|value| value.GetString().ok())
        .map(|value| value.to_string_lossy())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| ACQUIRE_LICENSE.to_string())
}

async fn post_license(url: &str, body: Vec<u8>, soap_action: &str) -> Result<Vec<u8>, String> {
    let client = reqwest::Client::builder()
        .user_agent(EDGE_UA)
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let response = client
        .post(url)
        .header("Content-Type", "text/xml; charset=utf-8")
        .header("SOAPAction", soap_action)
        .header("Origin", "https://soundcloud.com")
        .header("Referer", "https://soundcloud.com/")
        .body(body)
        .send()
        .await
        .map_err(|e| format!("license server unreachable: {e}"))?;
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .map_err(|e| format!("license response: {e}"))?;
    if !status.is_success() {
        let text = String::from_utf8_lossy(&bytes);
        let excerpt: String = text.chars().take(160).collect();
        return Err(format!(
            "license server answered HTTP {}: {}",
            status.as_u16(),
            excerpt.trim()
        ));
    }
    Ok(bytes.to_vec())
}

/// Stream the playlist through `AdaptiveMediaSource`.
fn open_hls(playlist: &str) -> Result<MediaSource, String> {
    let uri =
        Uri::CreateUri(&HSTRING::from(playlist)).map_err(|e| format!("uri: {}", describe(&e)))?;
    let created = AdaptiveMediaSource::CreateFromUriAsync(&uri)
        .and_then(|operation| operation.join())
        .map_err(|e| format!("adaptive source: {}", describe(&e)))?;
    let status = created
        .Status()
        .map_err(|e| format!("adaptive source: {}", describe(&e)))?;
    if status != AdaptiveMediaSourceCreationStatus::Success {
        let detail = created
            .ExtendedError()
            .ok()
            .filter(|hr| hr.is_err())
            .map(|hr| format!(", {}", describe(&windows::core::Error::from(hr))))
            .unwrap_or_default();
        return Err(format!(
            "adaptive source refused the playlist (status {}{detail})",
            status.0
        ));
    }
    let source = created
        .MediaSource()
        .map_err(|e| format!("adaptive source: {}", describe(&e)))?;
    MediaSource::CreateFromAdaptiveMediaSource(&source)
        .map_err(|e| format!("media source: {}", describe(&e)))
}

/// The bytes in a seekable in-memory stream, rewound.
fn memory_stream(bytes: &[u8]) -> windows::core::Result<InMemoryRandomAccessStream> {
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    writer.WriteBytes(bytes)?;
    writer.StoreAsync()?.join()?;
    writer.FlushAsync()?.join()?;
    writer.DetachStream()?;
    stream.Seek(0)?;
    Ok(stream)
}

/// A MediaFailed report as text: the kind, Windows' message and the code.
fn failure_message(args: &MediaPlayerFailedEventArgs) -> String {
    let kind = match args.Error() {
        Ok(MediaPlayerError::Aborted) => "aborted",
        Ok(MediaPlayerError::NetworkError) => "network error",
        Ok(MediaPlayerError::DecodingError) => "decoding error",
        Ok(MediaPlayerError::SourceNotSupported) => "source not supported",
        _ => "playback failed",
    };
    let message = args
        .ErrorMessage()
        .map(|text| text.to_string_lossy())
        .unwrap_or_default();
    let code = args
        .ExtendedErrorCode()
        .map(|hr| format!("{:#010x}", hr.0 as u32))
        .unwrap_or_default();
    let message = message.trim();
    match (message.is_empty(), code.is_empty()) {
        (false, false) => format!("{kind}: {message} ({code})"),
        (false, true) => format!("{kind}: {message}"),
        (true, false) => format!("{kind} ({code})"),
        (true, true) => kind.to_string(),
    }
}

/// A Windows error as `message (0x…)`.
fn describe(error: &windows::core::Error) -> String {
    let code = format!("{:#010x}", error.code().0 as u32);
    let message = error.message();
    let message = message.trim();
    if message.is_empty() {
        code
    } else {
        format!("{message} ({code})")
    }
}
