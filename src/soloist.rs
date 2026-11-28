//! Supervisor and local WebSocket client for the Spotify Soloist daemon.
//!
//! Playback runs in Spotify's official headless client, [Soloist], instead of
//! an embedded librespot session: riddim spawns the `soloist` binary, drives
//! it through its local WebSocket API, and observes its event stream. The
//! daemon owns the Spotify Connect session (paired once from any Spotify
//! app) and the audio output; riddim is a remote control plus UI.
//!
//! # Trust model
//!
//! The managed daemon is downloaded over TLS from Spotify's CDN, which
//! publishes no signatures or checksum files for the release archives (the
//! URL is unversioned and updated in place), so TLS is the only integrity
//! control; the smoke check proves the binary executes, not where it came
//! from. Two further limitations are inherent to the daemon's CLI, not
//! riddim: the API key can only be passed as a command-line argument, and
//! the WebSocket API has no authentication. `/proc/<pid>/cmdline` is
//! readable by every local user, so once the daemon is up riddim overwrites
//! the key in the child's argument memory (see [`scrub_argument`]). That
//! leaves it visible only for the second or so of startup. Local same-user
//! processes stay within the trust boundary. Revisit all three if Spotify
//! ever ships signed manifests or auth options.
//!
//! [Soloist]: https://developer.spotify.com/documentation/soloist

use std::{
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context as _, Result, anyhow};
use flate2::read::GzDecoder;
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tar::Archive;
use tokio::{
    io::AsyncWriteExt as _,
    process::{Child, Command as ProcessCommand},
    sync::{mpsc, watch},
};
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// Soloist builds expire 90 days after their build date and exit with this
/// code (per the official docs); a dead daemon must not be respawned forever.
const EXPIRED_BUILD_EXIT_CODE: i32 = 10;

/// The daemon exited with [`EXPIRED_BUILD_EXIT_CODE`]: its build is past
/// Spotify's 90-day lifetime. A typed error, so the connection loop can tell
/// it apart from other failures without matching on message text.
#[derive(Debug)]
struct ExpiredBuild;

impl std::fmt::Display for ExpiredBuild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the Spotify Soloist build has expired")
    }
}

impl std::error::Error for ExpiredBuild {}
/// How long to wait for the daemon to publish its WebSocket endpoint.
const ENDPOINT_TIMEOUT: Duration = Duration::from_secs(15);
/// Backoff bounds between WebSocket reconnect attempts.
const RECONNECT_MIN: Duration = Duration::from_millis(500);
const RECONNECT_MAX: Duration = Duration::from_secs(30);
/// Where Spotify publishes Soloist release archives.
const DOWNLOAD_BASE: &str = "https://soloist-builds.spotifycdn.com";
/// Managed builds are proactively refreshed well inside the 90-day expiry so
/// playback never dies of old age at runtime.
const REFRESH_AFTER: Duration = Duration::from_secs(60 * 24 * 60 * 60);
/// Minimum spacing between reactive refresh attempts, so a network outage on
/// the reconnect backoff does not hammer Spotify's download server.
const REFRESH_RETRY_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Whole-download budget for fetching a release archive.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// Upper bound on a release archive's size. The real archives are tens of
/// MiB; the cap stops a broken server (or a rerouted one) from streaming
/// unbounded data onto disk before extraction is ever attempted.
const MAX_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;
/// Where the daemon publishes its WebSocket address and port once it is up.
const ENDPOINT_FILES: [&str; 2] = ["ws.addr", "ws.port"];

/// A running Soloist daemon: either spawned by this process (owned, killed on
/// drop) or adopted from a previous run that died without cleaning up.
struct Daemon {
    child: Option<Child>,
    data_dir: PathBuf,
    api_key: String,
    binary_path: PathBuf,
    /// True when `binary_path` is riddim's managed copy, which can be
    /// replaced with a fresh download when it expires.
    managed_binary: bool,
    last_refresh: Option<Instant>,
}

impl Daemon {
    /// Starts (or adopts) the daemon and waits for its WebSocket endpoint.
    async fn start(api_key: &str) -> Result<Self> {
        let data_dir = crate::storage::data_dir()?.join("soloist");
        std::fs::create_dir_all(&data_dir)
            .context("could not create the Soloist data directory")?;
        // Resolving the binary may download one on first run; do it before
        // anything else so a missing daemon fails with a clear message.
        let binary_path = resolve_binary().await?;
        let managed_binary = managed_binary_path().is_ok_and(|managed| managed == binary_path);
        let mut daemon = Self {
            child: None,
            data_dir,
            api_key: api_key.to_owned(),
            binary_path,
            managed_binary,
            last_refresh: None,
        };
        if let Some((addr, port)) = daemon.endpoint_files() {
            // A daemon killed without cleanup (riddim replacing a session, a
            // crash) leaves its endpoint files behind. Adopt only one that
            // still answers.
            if tokio::net::TcpStream::connect((addr.as_str(), port))
                .await
                .is_ok()
            {
                log::info!("soloist: adopting already-running daemon");
                daemon.restrict_endpoint_files();
                return Ok(daemon);
            }
            log::info!("soloist: clearing a dead daemon's endpoint files");
            daemon.remove_endpoint_files();
        }
        daemon.spawn().await?;
        daemon.wait_for_endpoint().await?;
        Ok(daemon)
    }

    async fn spawn(&mut self) -> Result<()> {
        let child = ProcessCommand::new(&self.binary_path)
            .arg("--device-name")
            .arg("Riddim")
            // The daemon's CLI accepts the API key only as an argument; no
            // environment-variable, file, or stdin path exists. It is
            // scrubbed from the process's arguments once the daemon is up
            // (see the module trust model).
            .arg("--api-key")
            .arg(&self.api_key)
            // Port 0 lets the OS pick a free port; the daemon writes the real
            // endpoint into the data directory for discovery.
            .arg("--ws")
            .arg("127.0.0.1:0")
            .arg("--data-dir")
            .arg(&self.data_dir)
            .arg("--cache-dir")
            .arg(self.data_dir.join("cache"))
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => anyhow!(
                    "the Spotify Soloist daemon ({}) does not exist or is not executable",
                    self.binary_path.display()
                ),
                _ => anyhow!("could not start the Spotify Soloist daemon: {error}"),
            })?;
        log::info!("soloist: spawned daemon (pid {:?})", child.id());
        self.child = Some(child);
        Ok(())
    }

    /// Reads `ws.addr` and `ws.port`, which the daemon writes once its
    /// WebSocket server is up and removes on shutdown.
    fn endpoint_files(&self) -> Option<(String, u16)> {
        let addr = std::fs::read_to_string(self.data_dir.join("ws.addr")).ok()?;
        let port = std::fs::read_to_string(self.data_dir.join("ws.port")).ok()?;
        Some((addr.trim().to_owned(), port.trim().parse().ok()?))
    }

    fn remove_endpoint_files(&self) {
        for name in ENDPOINT_FILES {
            let _ = std::fs::remove_file(self.data_dir.join(name));
        }
    }

    async fn wait_for_endpoint(&mut self) -> Result<()> {
        let deadline = tokio::time::Instant::now() + ENDPOINT_TIMEOUT;
        loop {
            if self.endpoint_files().is_some() {
                self.restrict_endpoint_files();
                self.scrub_api_key();
                return Ok(());
            }
            if let Some(status) = self.try_wait_child().await? {
                return Err(self.exit_error(status));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(anyhow!(
                    "the Spotify Soloist daemon did not report a WebSocket endpoint"
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Non-blocking child exit check; `None` while still running or adopted.
    async fn try_wait_child(&mut self) -> Result<Option<std::process::ExitStatus>> {
        match self.child.as_mut() {
            Some(child) => Ok(child.try_wait()?),
            None => Ok(None),
        }
    }

    /// Tightens the endpoint files to owner-only. The daemon writes them
    /// world-readable; they name an unauthenticated localhost API, so other
    /// local users should not learn the port from them (the OS-assigned port
    /// is not a secret, but locking the files down is free).
    fn restrict_endpoint_files(&self) {
        for name in ENDPOINT_FILES {
            let path = self.data_dir.join(name);
            if let Ok(metadata) = std::fs::metadata(&path) {
                let mut permissions = metadata.permissions();
                permissions.set_mode(0o600);
                let _ = std::fs::set_permissions(&path, permissions);
            }
        }
    }

    /// Hides the API key from the spawned daemon's command line. The daemon
    /// parsed its arguments long before it published an endpoint, so the
    /// argument memory is no longer read.
    fn scrub_api_key(&self) {
        let Some(pid) = self.child.as_ref().and_then(Child::id) else {
            return;
        };
        if let Err(error) = scrub_argument(pid, &self.api_key) {
            log::warn!("soloist: could not hide the API key from the process list: {error:#}");
        }
    }

    fn exit_error(&self, status: std::process::ExitStatus) -> anyhow::Error {
        if status.code() == Some(EXPIRED_BUILD_EXIT_CODE) {
            return anyhow::Error::new(ExpiredBuild);
        }
        anyhow!("the Spotify Soloist daemon exited unexpectedly ({status})")
    }

    /// Reacts to the daemon dying of build expiry by fetching a fresh managed
    /// build. Rate-limited so repeated attempts ride the reconnect backoff
    /// without hammering Spotify's download server.
    async fn refresh_after_expiry(&mut self) -> ExpiryOutcome {
        if !self.managed_binary {
            return ExpiryOutcome::Unrecoverable;
        }
        if self
            .last_refresh
            .is_some_and(|at| at.elapsed() < REFRESH_RETRY_INTERVAL)
        {
            return ExpiryOutcome::Waiting;
        }
        self.last_refresh = Some(Instant::now());
        match tokio::time::timeout(DOWNLOAD_TIMEOUT, refresh_managed(&self.binary_path)).await {
            Ok(Ok(())) => {
                log::info!("soloist: installed a fresh daemon build");
                ExpiryOutcome::Refreshed
            }
            Ok(Err(error)) => {
                log::warn!("soloist: could not refresh the expired daemon: {error:#}");
                ExpiryOutcome::Waiting
            }
            Err(_) => {
                log::warn!("soloist: daemon refresh timed out");
                ExpiryOutcome::Waiting
            }
        }
    }

    /// Connects to the daemon's WebSocket API, respawning the daemon first if
    /// it died since the last connection.
    async fn connect(&mut self) -> Result<tokio_tungstenite::WebSocketStream<MaybeTlsStream>> {
        if let Some(status) = self.try_wait_child().await? {
            log::warn!("soloist: daemon died ({status}); respawning");
            self.child = None;
            // A stale endpoint pair would point at the dead daemon.
            self.remove_endpoint_files();
            self.spawn().await?;
            self.wait_for_endpoint().await?;
        } else if self.child.is_none() && self.endpoint_files().is_none() {
            // Nothing to adopt and nothing alive: start from scratch.
            self.spawn().await?;
            self.wait_for_endpoint().await?;
        }
        let (addr, port) = self
            .endpoint_files()
            .context("the Spotify Soloist daemon is not publishing a WebSocket endpoint")?;
        let (stream, _) = connect_async(format!("ws://{addr}:{port}"))
            .await
            .with_context(|| {
                format!("could not reach the Soloist WebSocket API at {addr}:{port}")
            })?;
        Ok(stream)
    }

    /// Stops the daemon. Nothing in the WebSocket API logs out or shuts down,
    /// so the process is the only lever.
    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
        }
        // An adopted daemon cannot be killed as a child; it keeps running and
        // the next launch adopts it again.
    }

    /// Tears down all daemon state so the next [`Self::connect`] spawns fresh.
    /// A daemon killed without cleanup leaves its endpoint files behind, and
    /// connecting against them fails forever unless they are removed.
    async fn reset(&mut self) {
        self.stop();
        self.remove_endpoint_files();
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

type MaybeTlsStream = tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>;

/// A control connection to the Soloist daemon: send [`Command`]s, receive
/// [`Event`]s, and watch liveness. Clones share one connection.
#[derive(Clone)]
pub struct Soloist {
    commands: mpsc::UnboundedSender<Command>,
    connected: watch::Receiver<bool>,
}

impl Soloist {
    /// Starts the daemon and its connection task, returning the event stream.
    /// The task lives until every `Soloist` handle is dropped, then kills the
    /// daemon.
    pub async fn start(api_key: &str) -> Result<(Self, mpsc::UnboundedReceiver<Event>)> {
        let daemon = Daemon::start(api_key).await?;
        let (commands, command_receiver) = mpsc::unbounded_channel();
        let (events, event_receiver) = mpsc::unbounded_channel();
        let (connected, connected_receiver) = watch::channel(false);
        tokio::spawn(connection_loop(daemon, command_receiver, events, connected));
        Ok((
            Self {
                commands,
                connected: connected_receiver,
            },
            event_receiver,
        ))
    }

    /// True while the WebSocket to the daemon is up, whether or not the
    /// Spotify Connect session is paired yet.
    pub fn is_connected(&self) -> bool {
        *self.connected.borrow()
    }

    /// True until the connection task has exited for good: every handle
    /// dropped, or an unrecoverable daemon failure. Brief WebSocket outages
    /// do not count. The task reconnects those itself, with backoff.
    pub fn is_running(&self) -> bool {
        !self.commands.is_closed()
    }

    pub fn command(&self, command: Command) {
        // A failed send means the connection task is gone; the watch already
        // reports the connection as lost.
        let _ = self.commands.send(command);
    }
}

async fn connection_loop(
    mut daemon: Daemon,
    mut commands: mpsc::UnboundedReceiver<Command>,
    events: mpsc::UnboundedSender<Event>,
    connected: watch::Sender<bool>,
) {
    let mut backoff = RECONNECT_MIN;
    loop {
        match daemon.connect().await {
            Ok(stream) => {
                log::info!("soloist: WebSocket connected");
                backoff = RECONNECT_MIN;
                let (mut sink, mut stream) = futures::StreamExt::split(stream);
                // Ask for the daemon's current state up front, so riddim can
                // follow an in-progress session instead of assuming the
                // engine came up empty. The queue comes with it: the daemon
                // answers with a queue_changed carrying the full upcoming
                // list, which seeds the drawer's mirror of its queue.
                if sink
                    .send(Message::text(Command::GetState.to_message()))
                    .await
                    .is_err()
                {
                    let _ = connected.send(false);
                    continue;
                }
                if sink
                    .send(Message::text(
                        Command::GetQueue { limit: None }.to_message(),
                    ))
                    .await
                    .is_err()
                {
                    let _ = connected.send(false);
                    continue;
                }
                let closed = loop {
                    tokio::select! {
                        command = commands.recv() => {
                            let Some(command) = command else {
                                // Every handle is gone: shut the daemon down.
                                break ConnectionEnd::Shutdown;
                            };
                            if let Err(error) = sink.send(Message::text(command.to_message())).await {
                                log::warn!("soloist: command send failed: {error}");
                                break ConnectionEnd::Lost;
                            }
                        }
                        message = stream.next() => {
                            let Some(message) = message else {
                                break ConnectionEnd::Lost;
                            };
                            match message {
                                Ok(Message::Text(text)) => {
                                    if let Some(event) = parse_event(&text)
                                        && events.send(event).is_err()
                                    {
                                        // No listeners left; keep serving commands.
                                    }
                                }
                                Ok(Message::Close(_)) => break ConnectionEnd::Lost,
                                Ok(_) => {}
                                Err(error) => {
                                    log::warn!("soloist: WebSocket error: {error}");
                                    break ConnectionEnd::Lost;
                                }
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_secs(20)) => {
                            // Liveness probe: the API has no ping of its own;
                            // a state query fails when the socket is dead.
                            if sink.send(Message::text(Command::GetState.to_message())).await.is_err() {
                                break ConnectionEnd::Lost;
                            }
                        }
                    }
                    // Live means the daemon is reachable and paired accounts
                    // can stream; pairing state is reported separately via
                    // auth_state events. An unpaired-but-running daemon must
                    // not trip the backend's respawn logic.
                    connected.send_if_modified(|live| !std::mem::replace(live, true));
                };
                let _ = connected.send(false);
                match closed {
                    ConnectionEnd::Shutdown => {
                        daemon.stop();
                        return;
                    }
                    ConnectionEnd::Lost => {}
                }
            }
            Err(error) => {
                log::warn!("soloist: {error:#}");
                if error.chain().any(|cause| cause.is::<ExpiredBuild>()) {
                    // An expired build is recoverable while riddim manages
                    // the binary: fetch a fresh one and come right back.
                    match daemon.refresh_after_expiry().await {
                        ExpiryOutcome::Refreshed => {
                            daemon.reset().await;
                            continue;
                        }
                        ExpiryOutcome::Waiting => daemon.reset().await,
                        ExpiryOutcome::Unrecoverable => {
                            let _ = events.send(Event::Error {
                                message: error.to_string(),
                            });
                            let _ = connected.send(false);
                            return;
                        }
                    }
                } else {
                    // Whatever answered (or not) at that endpoint is not
                    // usable: clear the way for a fresh spawn next attempt.
                    daemon.reset().await;
                }
            }
        }
        log::info!("soloist: reconnecting in {backoff:?}");
        tokio::select! {
            command = commands.recv() => {
                if command.is_none() {
                    daemon.stop();
                    return;
                }
                // Commands arriving during the outage are dropped; the
                // backend's is_connected watch keeps it from relying on them.
                continue;
            }
            _ = tokio::time::sleep(backoff) => {
                backoff = (backoff * 2).min(RECONNECT_MAX);
            }
        }
    }
}

enum ConnectionEnd {
    Shutdown,
    Lost,
}

/// What happened when an expired build was detected.
enum ExpiryOutcome {
    /// A fresh build was installed: reconnect immediately.
    Refreshed,
    /// The refresh could not run just now (rate limit or network): back off
    /// and try again on a later cycle.
    Waiting,
    /// The binary is not riddim-managed and cannot be self-updated.
    Unrecoverable,
}

/// A control message for the daemon. Serialized per the WebSocket API's
/// `{ "type": "command", "command": … }` envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Play {
        uri: Option<String>,
    },
    Pause,
    SkipNext,
    SkipPrev,
    Seek {
        position_ms: u32,
    },
    SetVolume {
        volume: u8,
    },
    /// Shuffled progression within the playing context.
    SetShuffle {
        enabled: bool,
    },
    /// Repeats the whole context. With [`Command::SetRepeatTrack`] this
    /// drives Spotify's three-way repeat switch: context off and track off
    /// is no repeat, context on is context repeat, both on is track repeat.
    SetRepeatContext {
        enabled: bool,
    },
    /// Repeats the current track (implies the context repeating too).
    SetRepeatTrack {
        enabled: bool,
    },
    AddToQueue {
        uri: String,
    },
    Activate,
    GetState,
    GetQueue {
        limit: Option<u32>,
    },
}

impl Command {
    fn to_message(&self) -> String {
        let mut message = json!({ "type": "command" });
        let object = message.as_object_mut().expect("fresh json object");
        match self {
            Self::Play { uri } => {
                object.insert("command".into(), "play".into());
                if let Some(uri) = uri {
                    object.insert("uri".into(), uri.clone().into());
                }
            }
            Self::Pause => {
                object.insert("command".into(), "pause".into());
            }
            Self::SkipNext => {
                object.insert("command".into(), "skip_next".into());
            }
            Self::SkipPrev => {
                object.insert("command".into(), "skip_prev".into());
            }
            Self::Seek { position_ms } => {
                object.insert("command".into(), "seek".into());
                object.insert("position_ms".into(), (*position_ms).into());
            }
            Self::SetVolume { volume } => {
                object.insert("command".into(), "set_volume".into());
                object.insert("volume".into(), (*volume).into());
            }
            Self::SetShuffle { enabled } => {
                object.insert("command".into(), "set_shuffle".into());
                object.insert("enabled".into(), (*enabled).into());
            }
            Self::SetRepeatContext { enabled } => {
                object.insert("command".into(), "set_repeat_context".into());
                object.insert("enabled".into(), (*enabled).into());
            }
            Self::SetRepeatTrack { enabled } => {
                object.insert("command".into(), "set_repeat_track".into());
                object.insert("enabled".into(), (*enabled).into());
            }
            Self::AddToQueue { uri } => {
                object.insert("command".into(), "add_to_queue".into());
                object.insert("uri".into(), uri.clone().into());
            }
            Self::Activate => {
                object.insert("command".into(), "activate".into());
            }
            Self::GetState => {
                object.insert("command".into(), "get_state".into());
            }
            Self::GetQueue { limit } => {
                object.insert("command".into(), "get_queue".into());
                if let Some(limit) = limit {
                    object.insert("limit".into(), (*limit).into());
                }
            }
        }
        message.to_string()
    }
}

/// An entity in Soloist's common envelope: a playable item plus optional
/// decorations. Only what riddim renders is parsed; the rest is ignored.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Entity {
    #[serde(default)]
    pub uri: String,
    #[serde(default)]
    pub entity_type: String,
    #[serde(default)]
    pub decorations: Decorations,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct Decorations {
    #[serde(default)]
    pub identity: Option<Identity>,
    #[serde(default)]
    pub playback: Option<PlaybackDecorations>,
    #[serde(default)]
    pub visual_identity: Option<VisualIdentity>,
    #[serde(default)]
    pub creators: Vec<Creator>,
    #[serde(default)]
    pub parent: Option<Parent>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct Identity {
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PlaybackDecorations {
    #[serde(default)]
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct VisualIdentity {
    #[serde(default)]
    pub cover: Vec<CoverImage>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct CoverImage {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub size: String,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct Creator {
    /// Boxed: entities nest decorations, which nest creators.
    #[serde(default)]
    pub entity: Option<Box<Entity>>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct Parent {
    #[serde(default)]
    pub entity: Option<Box<Entity>>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackStatus {
    Idle,
    Playing,
    Paused,
    Buffering,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq)]
pub struct Position {
    pub position_ms: u64,
    pub timestamp_ms: u64,
    pub speed: f64,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PlaybackState {
    #[serde(default)]
    pub status: Option<PlaybackStatus>,
    #[serde(default)]
    pub item: Option<Entity>,
    #[serde(default)]
    pub position: Option<Position>,
    #[serde(default)]
    pub volume: Option<u8>,
    #[serde(default)]
    pub is_active: bool,
    #[serde(default)]
    pub options: Option<PlaybackOptions>,
}

/// How the daemon repeats a context. Spotify's cycle is off → context →
/// track, driven by two flags the daemon keeps (see
/// [`Command::SetRepeatContext`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatMode {
    Off,
    Context,
    Track,
}

impl RepeatMode {
    /// The mode a `repeat` field names. Anything else — a mode a newer
    /// daemon added, say — reads as absent rather than fatal.
    fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "context" => Some(Self::Context),
            "track" => Some(Self::Track),
            _ => None,
        }
    }
}

/// The playback modifiers as a daemon report carries them. Parsing is
/// lenient: a field the report leaves out stays out, and a malformed one
/// reads as absent, because a newer daemon may say more or less than this
/// build knows. Absence is the caller's signal to keep whatever it already
/// believes; an empty action list means the daemon named no restrictions.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlaybackOptions {
    pub shuffle: Option<bool>,
    pub repeat: Option<RepeatMode>,
    /// The actions the daemon currently permits (`shuffle`, `repeat`,
    /// `skip_next`, …). Empty: the daemon said nothing, so nothing is
    /// restricted.
    pub available_actions: Vec<String>,
}

impl PlaybackOptions {
    /// Extracts the fields this build knows from a raw payload. Total:
    /// malformed or unknown content leaves the corresponding field out
    /// instead of failing the whole report.
    pub fn parse(value: serde_json::Value) -> Self {
        let mut options = Self::default();
        if let Some(shuffle) = value.get("shuffle").and_then(serde_json::Value::as_bool) {
            options.shuffle = Some(shuffle);
        }
        if let Some(repeat) = value
            .get("repeat")
            .and_then(serde_json::Value::as_str)
            .and_then(RepeatMode::parse)
        {
            options.repeat = Some(repeat);
        }
        if let Some(actions) = value
            .get("available_actions")
            .and_then(serde_json::Value::as_array)
        {
            options.available_actions = actions
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect();
        }
        options
    }

    /// Folds a report onto the running state: what it names replaces what
    /// is believed, what it leaves out changes nothing.
    pub fn merge(&mut self, other: Self) {
        if other.shuffle.is_some() {
            self.shuffle = other.shuffle;
        }
        if other.repeat.is_some() {
            self.repeat = other.repeat;
        }
        if !other.available_actions.is_empty() {
            self.available_actions = other.available_actions;
        }
    }

    /// Whether the daemon permits `action`. A daemon that reports no
    /// action list permits everything.
    pub fn allows(&self, action: &str) -> bool {
        self.available_actions.is_empty() || self.available_actions.iter().any(|a| a == action)
    }
}

// PlaybackOptions parses raw payloads the same lenient way `parse_event`
// does, so its deserialization is the parse; a struct derive would reject
// the unknown shapes the parse is built to absorb.
impl<'de> Deserialize<'de> for PlaybackOptions {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::parse(serde_json::Value::deserialize(deserializer)?))
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct QueueEntry {
    #[serde(default)]
    pub uid: String,
    pub item: Entity,
}

/// One server-to-client message. Built dynamically because the API grows
/// event types over time: unknown types are dropped rather than fatal.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    AuthState {
        logged_in: bool,
        is_active: bool,
        device_name: Option<String>,
    },
    PlaybackState(PlaybackState),
    TrackChanged {
        item: Entity,
    },
    PlaybackChanged {
        status: PlaybackStatus,
    },
    VolumeChanged {
        volume: u8,
    },
    DeviceChanged {
        is_active: bool,
        device_name: Option<String>,
    },
    ContextChanged {
        context: Entity,
    },
    OptionsChanged {
        options: PlaybackOptions,
    },
    PositionSync {
        position: Position,
    },
    QueueChanged {
        previous: Vec<QueueEntry>,
        upcoming: Vec<QueueEntry>,
    },
    CommandResult {
        command: String,
    },
    Error {
        message: String,
    },
}

fn parse_event(text: &str) -> Option<Event> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let kind = value.get("type")?.as_str()?;
    let event = match kind {
        "auth_state" => Event::AuthState {
            logged_in: value.get("logged_in")?.as_bool()?,
            is_active: value.get("is_active").and_then(bool_ok).unwrap_or(false),
            device_name: value
                .get("device_name")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
        },
        "playback_state" => Event::PlaybackState(serde_json::from_value(value).ok()?),
        "track_changed" => Event::TrackChanged {
            item: serde_json::from_value(value.get("item").cloned().unwrap_or_default()).ok()?,
        },
        "playback_changed" => Event::PlaybackChanged {
            status: serde_json::from_value(value.get("status").cloned().unwrap_or_default())
                .ok()?,
        },
        "volume_changed" => Event::VolumeChanged {
            volume: value.get("volume")?.as_u64()? as u8,
        },
        "device_changed" => Event::DeviceChanged {
            is_active: value.get("is_active").and_then(bool_ok).unwrap_or(false),
            device_name: value
                .get("device_name")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
        },
        "context_changed" => Event::ContextChanged {
            context: serde_json::from_value(value.get("context").cloned().unwrap_or_default())
                .ok()?,
        },
        "options_changed" => Event::OptionsChanged {
            options: value
                .get("options")
                .map_or_else(PlaybackOptions::default, |options| {
                    PlaybackOptions::parse(options.clone())
                }),
        },
        "position_sync" => Event::PositionSync {
            position: serde_json::from_value(value.get("position").cloned().unwrap_or_default())
                .ok()?,
        },
        "queue_changed" => Event::QueueChanged {
            previous: value
                .get("previous")
                .map(parse_queue_entries)
                .unwrap_or_default(),
            upcoming: value
                .get("upcoming")
                .map(parse_queue_entries)
                .unwrap_or_default(),
        },
        "command_result" => Event::CommandResult {
            command: value
                .get("command")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        },
        "error" => Event::Error {
            message: value
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown Soloist error")
                .to_owned(),
        },
        // Forward compatibility: ignore events riddim does not know yet.
        _ => {
            log::debug!("soloist: ignoring unknown event type {kind}");
            return None;
        }
    };
    Some(event)
}

fn parse_queue_entries(value: &serde_json::Value) -> Vec<QueueEntry> {
    value
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| serde_json::from_value(entry.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

fn bool_ok(value: &serde_json::Value) -> Option<bool> {
    value.as_bool()
}

// ---------------------------------------------------------------------------
// Managed daemon binary: riddim downloads and updates Soloist itself, so
// users never install one. Spotify's builds expire 90 days after their build
// date, so the managed copy is refreshed on age and on the expiry exit code.

/// The managed daemon binary. Lives beside, not inside, the daemon's data
/// directory: signing out resets the Connect session, not the program.
fn managed_binary_path() -> Result<PathBuf> {
    Ok(crate::storage::data_dir()?.join("bin").join("soloist"))
}

/// Which release archive Spotify publishes for this platform.
fn archive_name(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Some("soloist_release_x86_64.tar.gz"),
        ("linux", "aarch64") => Some("soloist_release_arm64.tar.gz"),
        ("linux", "arm") => Some("soloist_release_arm32.tar.gz"),
        ("macos", "aarch64") => Some("soloist_release_osx_arm64.tar.gz"),
        _ => None,
    }
}

/// True when a managed binary last written before `modified` is old enough
/// to be worth proactively refreshing.
fn binary_is_stale(modified: Option<SystemTime>, now: SystemTime) -> bool {
    let Some(modified) = modified else {
        return true;
    };
    now.duration_since(modified)
        .is_ok_and(|age| age > REFRESH_AFTER)
}

fn binary_on_path() -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join("soloist"))
        .find(|candidate| candidate.is_file())
}

/// Decides which daemon binary to run: an explicit `RIDDIM_SOLOIST_BIN`
/// override wins, then riddim's managed copy (refreshed when stale), then
/// whatever is on `PATH`; downloads when nothing usable is present.
async fn resolve_binary() -> Result<PathBuf> {
    if let Some(override_path) = std::env::var_os("RIDDIM_SOLOIST_BIN") {
        return Ok(PathBuf::from(override_path));
    }
    let managed = managed_binary_path()?;
    if managed.is_file() {
        let modified = std::fs::metadata(&managed)
            .and_then(|metadata| metadata.modified())
            .ok();
        if binary_is_stale(modified, SystemTime::now()) {
            match tokio::time::timeout(DOWNLOAD_TIMEOUT, refresh_managed(&managed)).await {
                Ok(Ok(())) => return Ok(managed),
                Ok(Err(error)) => {
                    // Offline or the download server is unreachable: the
                    // existing build may still have lifetime left; the
                    // expiry exit code is the backstop.
                    log::warn!("soloist: could not refresh the managed daemon: {error:#}");
                }
                Err(_) => log::warn!("soloist: daemon refresh timed out"),
            }
        }
        return Ok(managed);
    }
    match tokio::time::timeout(DOWNLOAD_TIMEOUT, refresh_managed(&managed)).await {
        Ok(Ok(())) => Ok(managed),
        Ok(Err(error)) => binary_fallback(error).await,
        Err(_) => binary_fallback(anyhow!("the download timed out")).await,
    }
}

/// A fresh download was not possible: run a daemon the user installed
/// themselves, or fail with instructions.
async fn binary_fallback(error: anyhow::Error) -> Result<PathBuf> {
    if let Some(on_path) = binary_on_path() {
        log::warn!("soloist: managed download failed ({error:#}); using the daemon on PATH");
        return Ok(on_path);
    }
    // Inline the cause chain: the surfaced message is all the user sees.
    Err(anyhow!(
        "could not install the Spotify Soloist daemon ({error:#}); see \
         https://developer.spotify.com/documentation/soloist or set RIDDIM_SOLOIST_BIN"
    ))
}

/// The download client: same TLS-only transport as before, but with bounded
/// connect and total timeouts of its own (the callers keep their whole
/// [`DOWNLOAD_TIMEOUT`] budget around the refresh, which includes extraction
/// and the smoke check).
fn download_client() -> reqwest::Client {
    reqwest::ClientBuilder::new()
        .connect_timeout(Duration::from_secs(15))
        .timeout(DOWNLOAD_TIMEOUT)
        .build()
        .expect("static download client configuration")
}

/// Downloads the current Soloist release and installs it at `managed`,
/// atomically: the archive streams to a sibling temporary file, the binary is
/// extracted to a sibling, smoke-checked, and only then renamed into place.
async fn refresh_managed(managed: &Path) -> Result<()> {
    let archive_name = archive_name(std::env::consts::OS, std::env::consts::ARCH)
        .context("Spotify publishes no Soloist build for this platform")?;
    let url = format!("{DOWNLOAD_BASE}/{archive_name}");
    log::info!("soloist: downloading the daemon from {url}");
    let response = download_client()
        .get(url)
        .send()
        .await
        .context("could not reach Spotify's Soloist download server")?;
    let response = response
        .error_for_status()
        .context("Spotify's Soloist download server reported an error")?;

    let bin_dir = managed
        .parent()
        .context("the managed binary has no parent directory")?;
    std::fs::create_dir_all(bin_dir)?;
    let archive_path = bin_dir.join("soloist.download");
    {
        // Async file I/O: this runs on the backend's runtime, and the archive
        // is tens of MiB.
        let mut archive_file = tokio::fs::File::create(&archive_path)
            .await
            .context("could not write the Soloist download")?;
        let mut received = 0u64;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = &chunk.context("the Soloist download failed mid-transfer")?;
            received += chunk.len() as u64;
            if received > MAX_ARCHIVE_BYTES {
                drop(archive_file);
                let _ = tokio::fs::remove_file(&archive_path).await;
                return Err(anyhow!(
                    "the Soloist download exceeded the {MAX_ARCHIVE_BYTES}-byte limit"
                ));
            }
            archive_file.write_all(chunk).await?;
        }
        archive_file.flush().await?;
    }

    // Decompressing and unpacking is CPU-bound and blocking: keep it off the
    // async workers.
    let extraction = {
        let archive_path = archive_path.clone();
        let managed = managed.to_owned();
        tokio::task::spawn_blocking(move || extract_binary(&archive_path, &managed))
            .await
            .context("the Soloist extraction task failed")
            .and_then(|result| result)
    };
    let _ = tokio::fs::remove_file(&archive_path).await;
    let staged = extraction?;
    if let Err(error) = smoke_check(&staged).await {
        let _ = std::fs::remove_file(&staged);
        return Err(error);
    }
    std::fs::rename(&staged, managed).context("could not install the downloaded daemon")?;
    stamp_install_time(managed);
    Ok(())
}

/// Release archives carry a 1999 tar timestamp, which the freshness check
/// would read as long expired and answer with a re-download on every launch;
/// stamp the install time so the refresh window starts at installation.
fn stamp_install_time(managed: &Path) {
    let stamped = std::fs::OpenOptions::new()
        .write(true)
        .open(managed)
        .and_then(|file| file.set_times(std::fs::FileTimes::new().set_modified(SystemTime::now())));
    if let Err(error) = stamped {
        log::warn!("soloist: could not stamp the daemon install time: {error}");
    }
}

/// Extracts the `soloist` entry from the release archive to a staging path
/// next to `dest`, runnable. Entries are top-level; anything else in the
/// archive (notices, licenses) is ignored.
fn extract_binary(archive_path: &Path, dest: &Path) -> Result<PathBuf> {
    let staging = dest.with_file_name("soloist.staging");
    let _ = std::fs::remove_file(&staging);
    let archive_file = std::fs::File::open(archive_path)
        .context("could not read the downloaded Soloist archive")?;
    let mut archive = Archive::new(GzDecoder::new(archive_file));
    let mut extracted = false;
    for entry in archive
        .entries()
        .context("the Soloist archive could not be unpacked")?
    {
        let mut entry = entry.context("the Soloist archive could not be unpacked")?;
        // Only a regular file. A symlink or hard link named `soloist` would
        // point the chmod and the install at some other path.
        if entry.header().entry_type().is_file()
            && entry
                .path()
                .context("the Soloist archive has unreadable entry names")?
                .file_name()
                .is_some_and(|name| name == "soloist")
        {
            entry
                .unpack(&staging)
                .context("could not extract the Soloist daemon")?;
            make_executable(&staging)?;
            extracted = true;
            break;
        }
    }
    if !extracted {
        return Err(anyhow!(
            "the Soloist archive did not contain a daemon binary"
        ));
    }
    Ok(staging)
}

/// Runs the staged binary's version probe: proves it executes on this system
/// (a missing runtime such as libatomic fails here with a clear message)
/// before it replaces the current build.
async fn smoke_check(staged: &Path) -> Result<()> {
    let probe = tokio::time::timeout(
        Duration::from_secs(10),
        ProcessCommand::new(staged).arg("--version").output(),
    )
    .await
    .context("the downloaded Soloist daemon did not answer --version")?;
    let output = probe.map_err(|error| {
        anyhow!(
            "the downloaded Soloist daemon failed to run ({error}); a system \
             runtime such as libatomic may be missing"
        )
    })?;
    if !output.status.success() {
        // A missing shared library fails inside the loader, which prints the
        // culprit to stderr and exits: surface both verbatim.
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        let hint = if stderr.contains("libatomic") {
            "; installing libatomic fixes this (Fedora: sudo dnf install libatomic)"
        } else {
            ""
        };
        return Err(anyhow!(
            "the downloaded Soloist daemon did not run: {stderr}{hint}"
        ));
    }
    Ok(())
}

fn make_executable(path: &Path) -> Result<()> {
    let mut permissions = std::fs::metadata(path)?.permissions();
    permissions.set_mode(permissions.mode() | 0o755);
    std::fs::set_permissions(path, permissions)?;
    Ok(())
}

/// Describes which daemon binary riddim would run, for diagnostics.
pub fn binary_hint() -> String {
    if let Some(override_path) = std::env::var_os("RIDDIM_SOLOIST_BIN") {
        return format!("override at {}", override_path.to_string_lossy());
    }
    match managed_binary_path() {
        Ok(managed) if managed.is_file() => format!("managed at {}", managed.display()),
        Ok(_) => "not managed yet; a PATH copy would be used".to_owned(),
        Err(_) => "data directory unavailable".to_owned(),
    }
}

/// Removes the daemon's data directory, ending its stored Spotify Connect
/// session. Call while the daemon is stopped (sign-out drops it first).
pub fn clear_daemon_data() -> Result<()> {
    let dir = crate::storage::data_dir()?.join("soloist");
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        // Nothing stored yet is as good as cleared.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(anyhow::Error::new(error).context("could not clear the Soloist data directory"))
        }
    }
}

/// Overwrites the argument equal to `secret` in a child process's argument
/// memory, which is what `/proc/<pid>/cmdline` shows. The parent may write
/// its child's memory through `/proc/<pid>/mem` under the default Yama
/// ptrace scope; the arguments keep their length, so nothing shifts.
fn scrub_argument(pid: u32, secret: &str) -> Result<()> {
    use std::os::unix::fs::FileExt as _;

    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .context("could not read the daemon's process status")?;
    let (start, end) = argument_span(&stat).context("unexpected /proc stat format")?;
    let mem = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(format!("/proc/{pid}/mem"))
        .context("could not open the daemon's memory")?;
    let mut arguments = vec![0; usize::try_from(end - start)?];
    mem.read_exact_at(&mut arguments, start)
        .context("could not read the daemon's arguments")?;
    let offset = find_argument(&arguments, secret.as_bytes())
        .context("the API key is not among the daemon's arguments")?;
    mem.write_all_at(&vec![b'*'; secret.len()], start + offset as u64)
        .context("could not overwrite the daemon's arguments")?;
    Ok(())
}

/// `arg_start` and `arg_end` from a `/proc/<pid>/stat` line: fields 48 and
/// 49. The command name (field 2) is parenthesised and may contain spaces, so
/// counting starts after its closing parenthesis, at field 3.
fn argument_span(stat: &str) -> Option<(u64, u64)> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let mut fields = rest.split_whitespace().skip(48 - 3);
    let start = fields.next()?.parse().ok()?;
    let end = fields.next()?.parse().ok()?;
    (start != 0 && end > start).then_some((start, end))
}

/// The offset of the NUL-separated argument exactly equal to `secret`.
fn find_argument(arguments: &[u8], secret: &[u8]) -> Option<usize> {
    let mut offset = 0;
    for argument in arguments.split(|&byte| byte == 0) {
        if !secret.is_empty() && argument == secret {
            return Some(offset);
        }
        offset += argument.len() + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn find_argument_matches_whole_arguments_only() {
        let arguments = b"soloist\0--api-key\0spak_abc\0--ws\x00127.0.0.1:0\0";
        assert_eq!(find_argument(arguments, b"spak_abc"), Some(18));
        assert_eq!(find_argument(arguments, b"spak"), None);
        assert_eq!(find_argument(arguments, b""), None);
    }

    #[test]
    fn argument_span_reads_fields_48_and_49_past_a_spaced_name() {
        let mut fields: Vec<String> = (3..=52).map(|n| n.to_string()).collect();
        fields[48 - 3] = "1000".into();
        fields[49 - 3] = "1040".into();
        let stat = format!("42 (so list) {}", fields.join(" "));
        assert_eq!(argument_span(&stat), Some((1000, 1040)));
    }

    #[test]
    fn scrubbing_a_real_child_hides_its_argument() {
        // GNU sleep would sum its arguments (the secret reads as a time
        // interval and the child dies at once), so the stand-in is grep:
        // it takes the secret as a plain operand and blocks on a pipe we
        // hold open, which stands in for the daemon's lifetime.
        let mut child = std::process::Command::new("grep")
            .args(["--invert-match", "-e", "secret-token-for-test"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn grep");
        let pid = child.id();
        // Until the child execs, its arguments are still the test runner's.
        let exec_deadline = Instant::now() + Duration::from_secs(5);
        while !std::fs::read(format!("/proc/{pid}/cmdline"))
            .is_ok_and(|cmdline| cmdline.starts_with(b"grep\0"))
        {
            assert!(Instant::now() < exec_deadline, "grep never started");
            std::thread::yield_now();
        }
        scrub_argument(pid, "secret-token-for-test").expect("scrub");
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
        let _ = child.kill();
        let _ = child.wait();
        drop(child); // closes the stdin pipe once grep is gone
        let expected = format!(
            "grep\0--invert-match\0-e\0{}\0",
            "*".repeat("secret-token-for-test".len())
        );
        assert_eq!(cmdline, expected.as_bytes());
    }

    use super::*;

    #[test]
    fn commands_serialize_to_the_documented_envelope() {
        assert_eq!(
            Command::Pause.to_message(),
            r#"{"type":"command","command":"pause"}"#
        );
        assert_eq!(
            Command::Seek {
                position_ms: 30_000
            }
            .to_message(),
            r#"{"type":"command","command":"seek","position_ms":30000}"#
        );
        assert_eq!(
            Command::Play {
                uri: Some("spotify:track:6rqhFgbbKwnb9MLmUQDhG6".into())
            }
            .to_message(),
            r#"{"type":"command","command":"play","uri":"spotify:track:6rqhFgbbKwnb9MLmUQDhG6"}"#
        );
        assert_eq!(
            Command::SetVolume { volume: 42 }.to_message(),
            r#"{"type":"command","command":"set_volume","volume":42}"#
        );
        assert_eq!(
            Command::SetShuffle { enabled: true }.to_message(),
            r#"{"type":"command","command":"set_shuffle","enabled":true}"#
        );
        assert_eq!(
            Command::SetRepeatContext { enabled: true }.to_message(),
            r#"{"type":"command","command":"set_repeat_context","enabled":true}"#
        );
        assert_eq!(
            Command::SetRepeatTrack { enabled: false }.to_message(),
            r#"{"type":"command","command":"set_repeat_track","enabled":false}"#
        );
        assert_eq!(
            Command::GetQueue { limit: Some(10) }.to_message(),
            r#"{"type":"command","command":"get_queue","limit":10}"#
        );
    }

    #[test]
    fn documented_event_samples_parse() {
        let auth = parse_event(
            r#"{"type":"auth_state","logged_in":true,"is_active":true,"device_name":"Kitchen speaker"}"#,
        )
        .unwrap();
        assert!(matches!(
            auth,
            Event::AuthState {
                logged_in: true,
                is_active: true,
                device_name: Some(_)
            }
        ));

        let state = parse_event(
            r#"{"type":"playback_state","status":"playing",
                "item":{"uri":"spotify:track:2JRo0gjbX4GrCqBYdRohoo","entity_type":"track",
                        "decorations":{"identity":{"name":"My Song"},"playback":{"duration_ms":210000}}},
                "position":{"position_ms":45000,"timestamp_ms":1747654321000,"speed":1.0},
                "volume":65,"is_active":true,
                "options":{"shuffle":false,"repeat":"off"}}"#,
        )
        .unwrap();
        let Event::PlaybackState(state) = state else {
            panic!("expected playback state");
        };
        assert_eq!(state.status, Some(PlaybackStatus::Playing));
        assert_eq!(
            state
                .item
                .unwrap()
                .decorations
                .playback
                .unwrap()
                .duration_ms,
            Some(210000)
        );
        assert_eq!(state.volume, Some(65));
        assert_eq!(
            state.options,
            Some(PlaybackOptions {
                shuffle: Some(false),
                repeat: Some(RepeatMode::Off),
                available_actions: Vec::new(),
            })
        );

        let options = parse_event(
            r#"{"type":"options_changed","options":{"shuffle":true,"repeat":"track",
                "available_actions":["pause","resume","shuffle","repeat","skip_next"]}}"#,
        )
        .unwrap();
        let Event::OptionsChanged { options } = options else {
            panic!("expected options changed");
        };
        assert_eq!(options.shuffle, Some(true));
        assert_eq!(options.repeat, Some(RepeatMode::Track));
        assert!(options.allows("shuffle"));
        assert!(options.allows("repeat"));
        // An action list the daemon did send restricts: anything missing is
        // not permitted.
        assert!(!options.allows("skip_prev"));

        // Lenient by design: fields the daemon leaves out stay out, unknown
        // repeat strings read as absent, and a missing options object reads
        // as no report at all.
        let partial =
            parse_event(r#"{"type":"options_changed","options":{"repeat":"wandering"}}"#).unwrap();
        let Event::OptionsChanged { options } = partial else {
            panic!("expected options changed");
        };
        assert_eq!(options, PlaybackOptions::default());
        let bare = parse_event(r#"{"type":"options_changed"}"#).unwrap();
        let Event::OptionsChanged { options } = bare else {
            panic!("expected options changed");
        };
        assert_eq!(options, PlaybackOptions::default());

        let position = parse_event(
            r#"{"type":"position_sync","position":{"position_ms":45000,"timestamp_ms":1747654321000,"speed":1.0}}"#,
        )
        .unwrap();
        assert!(matches!(position, Event::PositionSync { .. }));

        let queue = parse_event(
            r#"{"type":"queue_changed","previous":[],"upcoming":[{"uid":"spotify:track:upcoming","source":"queue","item":{"uri":"spotify:track:upcoming","entity_type":"track","decorations":{}}}]}"#,
        )
        .unwrap();
        assert!(matches!(
            queue,
            Event::QueueChanged {
                previous: _,
                upcoming: _
            }
        ));

        let error =
            parse_event(r#"{"type":"error","message":"command requires authentication"}"#).unwrap();
        assert!(matches!(error, Event::Error { message } if message.contains("authentication")));
    }

    #[test]
    fn unknown_event_types_are_dropped_not_fatal() {
        assert!(parse_event(r#"{"type":"brand_new_event","x":1}"#).is_none());
        assert!(parse_event("not json at all").is_none());
    }

    /// The daemon's real get_queue reply, captured live in the fresh
    /// post-resume state: wrapped entries (`uid`/`source`/`item`) with full
    /// decorations. Guards the parse against unwrapping or decoration drift.
    #[test]
    fn captured_daemon_queue_parses() {
        let text = r#"{"type":"queue_changed","previous":[],"upcoming":[{"uid":"a10a02c596396c92","source":"context","item":{"uri":"spotify:track:4vxVFPd2rCyRcobot4utR9","entity_type":"track","decorations":{"identity":{"name":"Coffee Shop Soundtrack"},"visual_identity":{"cover":[{"url":"https://i.scdn.co/image/ab67616d00004851466829e3112c361f1b00f4a0","size":"small"},{"url":"https://i.scdn.co/image/ab67616d00001e02466829e3112c361f1b00f4a0","size":"default"},{"url":"https://i.scdn.co/image/ab67616d0000b273466829e3112c361f1b00f4a0","size":"large"},{"url":"https://i.scdn.co/image/ab67616d0000b273466829e3112c361f1b00f4a0","size":"xlarge"}]},"parent":{"entity":{"uri":"spotify:album:27ojxapXfPZ6YmVfwuMTc0","entity_type":"album","decorations":{"identity":{"name":"Put Up Or Shut Up"}}}},"creators":[{"entity":{"uri":"spotify:artist:46gyXjRIvN1NL1eCB8GBxo","entity_type":"artist","decorations":{"identity":{"name":"All Time Low"}}}}],"playback":{"duration_ms":181000,"content_ratings":[]}}}},{"uid":"059b7c9be76ff0be","source":"context","item":{"uri":"spotify:track:2TfSHkHiFO4gRztVIkggkE","entity_type":"track","decorations":{"identity":{"name":"Sugar, We're Goin Down"},"visual_identity":{"cover":[{"url":"https://i.scdn.co/image/ab67616d0000485171565eda831124be86c603d5","size":"small"},{"url":"https://i.scdn.co/image/ab67616d00001e0271565eda831124be86c603d5","size":"default"},{"url":"https://i.scdn.co/image/ab67616d0000b27371565eda831124be86c603d5","size":"large"},{"url":"https://i.scdn.co/image/ab67616d0000b27371565eda831124be86c603d5","size":"xlarge"}]},"parent":{"entity":{"uri":"spotify:album:5nkUSlIhtoJZMOUlB0sNCp","entity_type":"album","decorations":{"identity":{"name":"From Under The Cork Tree"}}}},"creators":[{"entity":{"uri":"spotify:artist:4UXqAaa6dQYAk18Lv7PEgX","entity_type":"artist","decorations":{"identity":{"name":"Fall Out Boy"}}}}],"playback":{"duration_ms":229000,"content_ratings":[]}}}},{"uid":"232501b0f5831387","source":"context","item":{"uri":"spotify:track:6SpLc7EXZIPpy0sVko0aoU","entity_type":"track","decorations":{"identity":{"name":"Misery Business"},"visual_identity":{"cover":[{"url":"https://i.scdn.co/image/ab67616d00004851bee754528c08d5ff6799a1eb","size":"small"},{"url":"https://i.scdn.co/image/ab67616d00001e02bee754528c08d5ff6799a1eb","size":"default"},{"url":"https://i.scdn.co/image/ab67616d0000b273bee754528c08d5ff6799a1eb","size":"large"},{"url":"https://i.scdn.co/image/ab67616d0000b273bee754528c08d5ff6799a1eb","size":"xlarge"}]},"parent":{"entity":{"uri":"spotify:album:71rziY9eLo1tA2dBMxrwhc","entity_type":"album","decorations":{"identity":{"name":"Riot!"}}}},"creators":[{"entity":{"uri":"spotify:artist:74XFHRwlV6OrjEM0A2NCMF","entity_type":"artist","decorations":{"identity":{"name":"Paramore"}}}}],"playback":{"duration_ms":212000,"content_ratings":[]}}}}]}"#;
        match parse_event(text) {
            Some(Event::QueueChanged { previous, upcoming }) => {
                assert_eq!(previous.len(), 0, "previous: {previous:?}");
                assert_eq!(upcoming.len(), 3, "upcoming count");
                let first = &upcoming[0].item;
                assert_eq!(first.uri, "spotify:track:4vxVFPd2rCyRcobot4utR9");
                assert_eq!(first.entity_type, "track");
                assert_eq!(
                    first
                        .decorations
                        .identity
                        .as_ref()
                        .and_then(|i| i.name.as_deref()),
                    Some("Coffee Shop Soundtrack")
                );
            }
            other => panic!("unexpected parse result: {other:?}"),
        }
    }

    #[test]
    fn entity_decorations_cover_creators_parents_and_covers() {
        let entity: Entity = serde_json::from_value(json!({
            "uri": "spotify:track:2JRo0gjbX4GrCqBYdRohoo",
            "entity_type": "track",
            "decorations": {
                "identity": { "name": "My Song" },
                "visual_identity": { "cover": [
                    { "url": "https://i.scdn.co/image/ab67616d00001e02...", "size": "large" }
                ]},
                "parent": { "entity": {
                    "uri": "spotify:album:4aawyAB9vmqN3uQ7FjRGTy",
                    "entity_type": "album",
                    "decorations": { "identity": { "name": "Album Name" } }
                }},
                "creators": [ { "entity": {
                    "uri": "spotify:artist:artist",
                    "entity_type": "artist",
                    "decorations": { "identity": { "name": "Artist Name" } }
                }}],
                "playback": { "duration_ms": 210000, "content_ratings": ["explicit"] }
            }
        }))
        .unwrap();
        let decorations = entity.decorations;
        assert_eq!(
            decorations.identity.as_ref().unwrap().name.as_deref(),
            Some("My Song")
        );
        assert_eq!(
            decorations.playback.as_ref().unwrap().duration_ms,
            Some(210000)
        );
        assert_eq!(
            decorations.visual_identity.as_ref().unwrap().cover[0].url,
            "https://i.scdn.co/image/ab67616d00001e02..."
        );
        let parent = decorations
            .parent
            .as_ref()
            .unwrap()
            .entity
            .as_deref()
            .unwrap();
        assert_eq!(parent.entity_type, "album");
        let creator = decorations.creators[0].entity.as_deref().unwrap();
        assert_eq!(creator.entity_type, "artist");
    }

    #[test]
    fn entity_uri_defaults_when_missing() {
        let entity: Entity = serde_json::from_value(json!({
            "entity_type": "ad",
            "decorations": {}
        }))
        .unwrap();
        assert_eq!(entity.uri, "");
        assert_eq!(entity.decorations.identity, None);
    }

    #[test]
    fn release_archives_map_to_supported_platforms() {
        assert_eq!(
            archive_name("linux", "x86_64"),
            Some("soloist_release_x86_64.tar.gz")
        );
        assert_eq!(
            archive_name("linux", "aarch64"),
            Some("soloist_release_arm64.tar.gz")
        );
        assert_eq!(
            archive_name("macos", "aarch64"),
            Some("soloist_release_osx_arm64.tar.gz")
        );
        assert_eq!(archive_name("linux", "wasm32"), None);
        assert_eq!(archive_name("windows", "x86_64"), None);
    }

    #[test]
    fn managed_binaries_go_stale_after_the_refresh_window() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        assert!(binary_is_stale(None, now));
        assert!(!binary_is_stale(Some(now - Duration::from_secs(10)), now));
        // The window sits well inside the 90-day build expiry.
        assert!(!binary_is_stale(
            Some(now - REFRESH_AFTER + Duration::from_secs(1)),
            now
        ));
        assert!(binary_is_stale(
            Some(now - REFRESH_AFTER - Duration::from_secs(1)),
            now
        ));
    }

    #[test]
    fn the_daemon_is_extracted_runnable_from_the_release_archive() {
        // A stand-in release archive: the `soloist` binary plus a notice file
        // that must be ignored.
        let mut archive_buffer = Vec::new();
        {
            let encoder =
                flate2::write::GzEncoder::new(&mut archive_buffer, flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let payload = b"#!/bin/sh\necho soloist 0.0.0\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "soloist", payload.as_slice())
                .unwrap();
            let mut header = tar::Header::new_gnu();
            header.set_size(4);
            header.set_cksum();
            builder
                .append_data(&mut header, "NOTICE", &b"SPOT"[..])
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let dir = std::env::temp_dir().join(format!("riddim-soloist-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let archive_path = dir.join("release.tar.gz");
        std::fs::write(&archive_path, &archive_buffer).unwrap();
        let dest = dir.join("bin").join("soloist");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();

        let staged = extract_binary(&archive_path, &dest).unwrap();
        assert_eq!(staged, dest.with_file_name("soloist.staging"));
        assert!(!staged.exists() || std::fs::metadata(&staged).is_ok());
        let contents = std::fs::read(&staged).unwrap();
        assert_eq!(contents, b"#!/bin/sh\necho soloist 0.0.0\n");
        // The archive shipped a non-executable mode; the staged copy must be
        // made runnable before it is installed.
        use std::os::unix::fs::PermissionsExt as _;
        assert_ne!(
            std::fs::metadata(&staged).unwrap().permissions().mode() & 0o111,
            0
        );
        // The notice file did not leak into the install directory.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2); // release.tar.gz, bin/
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Live check against Spotify's download server; run explicitly with
    /// `cargo test -- --ignored soloist_downloads_and_installs`.
    #[tokio::test]
    #[ignore = "downloads Spotify's release archive"]
    async fn soloist_downloads_and_installs() {
        let dir = std::env::temp_dir().join(format!("riddim-soloist-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let managed = dir.join("soloist");
        refresh_managed(&managed).await.unwrap();
        assert!(managed.is_file());
        let version = tokio::process::Command::new(&managed)
            .arg("--version")
            .output()
            .await
            .unwrap();
        assert!(version.status.success());
        println!("installed: {}", String::from_utf8_lossy(&version.stdout));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
