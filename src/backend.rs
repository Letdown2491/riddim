use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Sender as StdSender},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, anyhow};
use tokio::sync::mpsc::{Receiver, Sender, UnboundedReceiver, UnboundedSender};

use crate::{
    model::{
        Album, AlbumRef, Artist, ArtistRef, CachedLibrary, LibraryFingerprint, MediaKind, Playlist,
        Provider, Show, Track, UserProfile,
    },
    playback::{Playback, PlaybackEvent, delete_soloist_api_key, save_soloist_api_key},
    soloist,
    spotify::{
        ClientIdSource, Spotify, SpotifyConfiguration, resolve_configuration, valid_client_id,
    },
    storage::{PlaybackSnapshot, Store, ThemePreference},
};

const CATALOG_TIMEOUT_SECONDS: u64 = 30;
const LIBRARY_TIMEOUT_SECONDS: u64 = 60;
const COMMAND_CAPACITY: usize = 256;
const CONTROL_CAPACITY: usize = 8;

/// How many recently played tracks a local-state broadcast carries.
const RECENT_TRACKS_LIMIT: usize = 100;
/// How long the daemon link may stay down before the backend replaces the
/// session. This is longer than the Soloist client's 30s maximum backoff,
/// so the client always gets a full-length retry first.
const DISCONNECT_GRACE: Duration = Duration::from_secs(45);

struct AuthorizationSuccess {
    playback: Option<PlaybackConnectionRequest>,
}

/// Playback needs no sign-in parameters anymore: the Soloist daemon reads its
/// API key from the keychain and its pairing from the data directory.
struct PlaybackConnectionRequest;

#[derive(Clone)]
struct BlockingStore {
    jobs: std::sync::mpsc::Sender<StoreJob>,
}

type StoreJob = Box<dyn FnOnce(&mut Store) + Send>;
type RadioTask = tokio::task::JoinHandle<(u64, Result<Vec<Track>>)>;

impl BlockingStore {
    async fn open_default() -> Result<Self> {
        let (jobs, receiver) = std::sync::mpsc::channel::<StoreJob>();
        let (initialized, initialization) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("riddim-storage".to_owned())
            .spawn(move || {
                let mut store = match Store::open_default() {
                    Ok(store) => store,
                    Err(error) => {
                        let _ = initialized.send(Err(error.to_string()));
                        return;
                    }
                };
                let _ = initialized.send(Ok(()));
                while let Ok(job) = receiver.recv() {
                    job(&mut store);
                }
            })
            .context("could not start storage worker")?;
        initialization
            .await
            .context("storage worker stopped during initialization")?
            .map_err(anyhow::Error::msg)?;
        Ok(Self { jobs })
    }

    #[cfg(test)]
    fn from_store(mut store: Store) -> Self {
        let (jobs, receiver) = std::sync::mpsc::channel::<StoreJob>();
        std::thread::spawn(move || {
            while let Ok(job) = receiver.recv() {
                job(&mut store);
            }
        });
        Self { jobs }
    }

    async fn call<T>(
        &self,
        operation: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
    ) -> Result<T>
    where
        T: Send + 'static,
    {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.jobs
            .send(Box::new(move |store| {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| operation(store)))
                        .map_err(|_| anyhow!("storage operation panicked"))
                        .and_then(|result| result);
                let _ = sender.send(result);
            }))
            .map_err(|_| anyhow!("storage worker is unavailable"))?;
        receiver
            .await
            .context("storage operation did not complete")?
    }

    async fn playback_state(&self) -> Result<Option<PlaybackSnapshot>> {
        self.call(|store| store.playback_state()).await
    }

    async fn local_state(&self) -> Result<(Vec<Playlist>, Vec<Track>)> {
        self.call(|store| {
            Ok((
                store.pinned_playlists()?,
                store.recent_tracks(RECENT_TRACKS_LIMIT)?,
            ))
        })
        .await
    }

    async fn recent_tracks(&self, limit: usize) -> Result<Vec<Track>> {
        self.call(move |store| store.recent_tracks(limit)).await
    }

    async fn set_theme_preference(&self, preference: ThemePreference) -> Result<()> {
        self.call(move |store| store.set_theme_preference(preference))
            .await
    }

    async fn set_sidebar_collapsed(&self, collapsed: bool) -> Result<()> {
        self.call(move |store| store.set_sidebar_collapsed(collapsed))
            .await
    }

    async fn set_autoplay(&self, autoplay: bool) -> Result<()> {
        self.call(move |store| store.set_autoplay(autoplay)).await
    }

    async fn set_update_checks(&self, enabled: bool) -> Result<()> {
        self.call(move |store| store.set_update_checks(enabled))
            .await
    }

    async fn set_volume_preference(&self, volume: f32) -> Result<()> {
        self.call(move |store| store.set_volume_preference(volume))
            .await
    }

    async fn cached_library(&self) -> Result<CachedLibrary> {
        self.call(|store| store.cached_library()).await
    }

    async fn remove_spotify_client_id(&self) -> Result<()> {
        self.call(|store| store.remove_spotify_client_id()).await
    }

    async fn configure_spotify(&self, client_id: String) -> Result<()> {
        self.call(move |store| store.configure_spotify(&client_id))
            .await
    }

    async fn reset_spotify_configuration(&self) -> Result<()> {
        self.call(|store| store.reset_spotify_configuration()).await
    }

    async fn set_oauth_credentials_invalidated(&self, invalidated: bool) -> Result<()> {
        self.call(move |store| store.set_spotify_oauth_credentials_invalidated(invalidated))
            .await
    }

    async fn set_playback_credentials_invalidated(&self, invalidated: bool) -> Result<()> {
        self.call(move |store| store.set_spotify_playback_credentials_invalidated(invalidated))
            .await
    }

    async fn clear_library_cache(&self) -> Result<()> {
        self.call(|store| store.clear_library_cache()).await
    }

    async fn replace_library_cache(
        &self,
        liked_tracks: Vec<Track>,
        playlists: Vec<Playlist>,
        fingerprint: Option<LibraryFingerprint>,
    ) -> Result<()> {
        self.call(move |store| {
            store.replace_library_cache(&liked_tracks, &playlists, fingerprint.as_ref())
        })
        .await
    }

    async fn replace_library_cache_if_current(
        &self,
        liked_tracks: Vec<Track>,
        playlists: Vec<Playlist>,
        fingerprint: LibraryFingerprint,
        current_generation: Arc<AtomicU64>,
        generation: u64,
    ) -> Result<Option<(Vec<Track>, Vec<Playlist>)>> {
        self.call(move |store| {
            if current_generation.load(Ordering::Acquire) != generation {
                return Ok(None);
            }
            store.replace_library_cache(&liked_tracks, &playlists, Some(&fingerprint))?;
            Ok(Some((liked_tracks, playlists)))
        })
        .await
    }

    async fn clear_playback_state(&self) -> Result<()> {
        self.call(|store| store.clear_playback_state()).await
    }

    /// Persists the queue snapshot. The queue is serialized here, so only
    /// the JSON string crosses to the storage thread, not a copy of every
    /// track.
    async fn set_playback_state(
        &self,
        tracks: &[Track],
        index: usize,
        position_ms: u32,
    ) -> Result<()> {
        anyhow::ensure!(index < tracks.len(), "playback index is out of bounds");
        let tracks_json = serde_json::to_string(tracks)?;
        self.call(move |store| store.set_playback_state_json(&tracks_json, index, position_ms))
            .await
    }

    async fn update_playback_position(&self, position_ms: u32) -> Result<()> {
        self.call(move |store| store.update_playback_position(position_ms))
            .await
    }

    async fn set_playlist_pinned(&self, playlist: Playlist, pinned: bool) -> Result<()> {
        self.call(move |store| store.set_playlist_pinned(&playlist, pinned))
            .await
    }

    async fn add_history(&self, track: Track) -> Result<()> {
        self.call(move |store| store.add_history(&track)).await
    }
}

/// Where a catalog request sends its answer. Dropping the receiving half
/// cancels the request: the reply simply goes nowhere.
pub type Reply<T> = tokio::sync::oneshot::Sender<Result<T>>;

/// Tracks and playlists, as returned by both search and a library load.
pub type TrackAndPlaylistResults = (Vec<Track>, Vec<Playlist>);

/// A library reload's answer: fresh contents, or proof nothing changed for
/// the price of the two head requests.
#[derive(Debug)]
pub enum LibraryReload {
    Unchanged,
    Fresh(TrackAndPlaylistResults),
}

impl LibraryFingerprint {
    fn new(liked: &(Vec<Track>, u32), playlists: &(Vec<(Playlist, String)>, u32)) -> Self {
        Self {
            liked_head: liked
                .0
                .iter()
                .map(|track| track.source_id.clone())
                .collect(),
            liked_total: liked.1,
            playlist_head: playlists
                .0
                .iter()
                .map(|(playlist, snapshot)| {
                    (
                        playlist.source_id.clone(),
                        playlist.name.to_string(),
                        snapshot.clone(),
                    )
                })
                .collect(),
            playlist_total: playlists.1,
        }
    }
}

type SharedFingerprint = Arc<std::sync::Mutex<Option<LibraryFingerprint>>>;

fn commit_fingerprint(fingerprint: &SharedFingerprint, value: LibraryFingerprint) {
    set_fingerprint(fingerprint, Some(value));
}

fn set_fingerprint(fingerprint: &SharedFingerprint, value: Option<LibraryFingerprint>) {
    *fingerprint.lock().expect("library fingerprint lock") = value;
}
pub type ArtistDetails = (Artist, Vec<Track>, Vec<Album>);
pub type AlbumDetails = (Album, Vec<Track>);
pub type ShowDetails = (Show, Vec<Track>);

/// Which search results a catalog search fetches. The search page shows one
/// tab at a time, so it fetches the kind it is showing and the other one
/// lazily when first visited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchKind {
    Tracks,
    Playlists,
    Artists,
    Albums,
    Podcasts,
}

/// One kind of search result, matching the [`SearchKind`] asked for.
#[derive(Debug)]
pub enum SearchResults {
    Tracks(Vec<Track>),
    Playlists(Vec<Playlist>),
    Artists(Vec<Artist>),
    Albums(Vec<Album>),
    Podcasts(Vec<Show>),
}

#[derive(Debug)]
pub enum BackendCommand {
    Authenticate {
        generation: u64,
    },
    Logout {
        generation: u64,
    },
    ConfigureSpotify {
        generation: u64,
        client_id: String,
        /// The Soloist API key for playback, stored in the keychain by the
        /// backend before any browser authorization starts.
        soloist_api_key: String,
    },
    ResetSpotifyConfiguration {
        generation: u64,
    },
    ReloadLibrary {
        respond: Reply<LibraryReload>,
    },
    SearchCatalog {
        query: String,
        /// The tab the search page is showing; the other kind is not fetched.
        kind: SearchKind,
        respond: Reply<SearchResults>,
    },
    LoadPlaylist {
        playlist: Playlist,
        respond: Reply<Vec<Track>>,
    },
    LoadPlaylistDetails {
        source_id: String,
        respond: Reply<Playlist>,
    },
    LoadArtist {
        source_id: String,
        respond: Reply<ArtistDetails>,
    },
    LoadAlbum {
        source_id: String,
        respond: Reply<AlbumDetails>,
    },
    LoadSavedShows {
        respond: Reply<Vec<Show>>,
    },
    LoadShow {
        source_id: String,
        respond: Reply<ShowDetails>,
    },
    StartRadio {
        request_id: u64,
        seed: Track,
    },
    PlayContext {
        tracks: Vec<Track>,
        index: usize,
    },
    /// Starts a whole Spotify context (playlist or album URI) on the daemon,
    /// which resolves its contents through its own Connect session. Used when
    /// the Web API refuses to hand out the contents (Spotify's Development
    /// Mode restriction on followed playlists).
    PlaySpotifyContext {
        spotify_uri: String,
    },
    PlayNext(Track),
    AppendToQueue(Track),
    /// Drops the upcoming track at drawer position `index` (0 = next up).
    RemoveFromQueue {
        index: usize,
    },
    /// Moves the upcoming track at drawer position `index` one slot up or
    /// down. `up` moves it toward the currently playing track.
    ReorderQueueTrack {
        index: usize,
        up: bool,
    },
    /// Moves the upcoming track at drawer position `from` to drawer position
    /// `to`, for a drag in the drawer.
    MoveQueueTrack {
        from: usize,
        to: usize,
    },
    /// Puts a removed track back at drawer position `index`, undoing a
    /// removal.
    RestoreQueueTrack {
        index: usize,
        track: Track,
    },
    /// Drops every upcoming track, keeping the one playing.
    ClearQueue,
    /// Puts back the upcoming tracks a clear dropped.
    RestoreQueue(Vec<Track>),
    /// The track started playing, so it belongs in the listening history.
    MarkPlayed(Track),
    /// Preference writes ride the storage worker: the caller updates its
    /// in-memory copy and queues the durable write here, where the backend's
    /// own re-reads of the preferences (autoplay, for one) see it in order.
    SetThemePreference(ThemePreference),
    SetSidebarCollapsed(bool),
    SetAutoplay(bool),
    SetUpdateChecks(bool),
    /// Persists the mixer volume the listener set, so a restart comes back
    /// at the same level.
    SetVolumePreference(f32),
    /// Saves or unsaves a track in the account's Liked Songs. The track
    /// rides along so the worker can add it to the cached library on a
    /// like (an unlike only needs the id).
    SetTrackLiked {
        track: Track,
        liked: bool,
    },
    RestorePlayback {
        position_ms: u32,
        playing: bool,
    },
    SetPlaylistPinned {
        playlist: Playlist,
        pinned: bool,
    },
    /// Playlist writes (see `Worker::write`): the reply carries the Web
    /// API's answer, and a failure also goes out as `BackendEvent::Error`
    /// for the status line.
    CreatePlaylist {
        name: String,
        description: Option<String>,
        respond: Reply<Playlist>,
    },
    AddToPlaylist {
        source_id: String,
        /// Full `spotify:track:` URIs — the write endpoints want URIs, and
        /// the model already carries them.
        uris: Vec<String>,
        respond: Reply<()>,
    },
    RemoveFromPlaylist {
        source_id: String,
        uri: String,
        respond: Reply<()>,
    },
    ReorderPlaylistTrack {
        source_id: String,
        range_start: usize,
        insert_before: usize,
        respond: Reply<()>,
    },
    UpdatePlaylistDetails {
        source_id: String,
        name: String,
        description: Option<String>,
        respond: Reply<()>,
    },
    SetPlaylistFollowed {
        source_id: String,
        followed: bool,
        respond: Reply<()>,
    },
    Resume,
    Pause,
    Next,
    Previous,
    Seek(u32),
    SavePlaybackPosition {
        spotify_uri: String,
        position_ms: u32,
    },
    SetVolume(f32),
    /// Shuffles the playing context. The daemon keeps the flag and reports
    /// the settled state through [`BackendEvent::PlaybackOptionsChanged`].
    SetShuffle(bool),
    /// Sets Spotify's repeat mode; the daemon hears the flag pair.
    SetRepeat(soloist::RepeatMode),
    Shutdown {
        acknowledged: StdSender<()>,
    },
}

#[derive(Debug)]
pub enum BackendEvent {
    SetupRequired,
    /// A Liked Songs write settled: `liked` is the state the library should
    /// now hold for the track — the requested one on success, the previous
    /// one on failure, so an optimistic heart reverts.
    TrackLiked {
        track: Track,
        liked: bool,
    },
    SpotifyConfigured {
        generation: u64,
        client_id: String,
        source: ClientIdSource,
    },
    SpotifyConfigurationFailed {
        generation: u64,
        error: String,
    },
    SpotifyConfigurationResetFailed(String),
    AuthorizationRequired,
    LoggedOut,
    CatalogReady {
        generation: u64,
    },
    PlaybackReady,
    PlaybackReconnecting,
    PlaybackReconnected,
    PlaybackRestored {
        position_ms: u32,
        playing: bool,
    },
    PlaybackSettled,
    /// The daemon reported settled playback modifiers — shuffle state,
    /// repeat mode, and the actions it permits. The options are merged
    /// running state; replace what is shown.
    PlaybackOptionsChanged {
        options: soloist::PlaybackOptions,
    },
    QueueEnded,
    LibraryLoaded {
        generation: u64,
        liked_tracks: Vec<Track>,
        playlists: Vec<Playlist>,
    },
    ProfileLoaded {
        generation: u64,
        profile: UserProfile,
    },
    /// The library as the last launch left it, served before Spotify answers.
    CachedLibrary {
        generation: u64,
        liked_tracks: Vec<Track>,
        playlists: Vec<Playlist>,
    },
    /// The boot revalidation matched the cached library; nothing to replace.
    LibraryUnchanged {
        generation: u64,
    },
    LocalStateLoaded {
        pinned_playlists: Vec<Playlist>,
        recently_played: Vec<Track>,
    },
    Playing {
        spotify_uri: String,
    },
    Loading {
        spotify_uri: String,
    },
    Paused {
        spotify_uri: String,
    },
    EndOfTrack {
        spotify_uri: String,
    },
    PositionChanged {
        spotify_uri: String,
        position_ms: u32,
    },
    PlaybackContext {
        current: Track,
        next: Vec<Track>,
        /// True when the daemon owns the queue (a whole context plays and it
        /// drives the progression): the drawer mirrors the daemon's queue and
        /// riddim's own remove/reorder cannot touch it.
        daemon_owned: bool,
    },
    PlaybackSnapshotLoaded {
        current: Track,
        next: Vec<Track>,
        position_ms: u32,
    },
    AuthorizationFailed(String),
    CatalogFailed {
        generation: u64,
        error: String,
    },
    PlaybackFailed(String),
    TrackFailed {
        spotify_uri: String,
        error: String,
    },
    RadioFailed {
        request_id: u64,
        error: String,
    },
    RadioStarted {
        request_id: u64,
    },
    RadioCancelled {
        request_id: u64,
    },
    FatalError(String),
    Error(String),
}

struct Senders {
    commands: Sender<BackendCommand>,
    controls: Sender<BackendCommand>,
    volume: tokio::sync::watch::Sender<f32>,
}

/// The sending half of the backend. Holders keep it for the life of the process:
/// restarting the worker redirects the senders in place, so a handle taken
/// before a restart still reaches the worker running after it.
#[derive(Clone)]
pub struct BackendHandle {
    senders: Arc<std::sync::Mutex<Senders>>,
}

impl BackendHandle {
    pub fn send(&self, command: BackendCommand) -> bool {
        let senders = self
            .senders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        send_command(
            &senders.commands,
            &senders.controls,
            &senders.volume,
            command,
        )
    }

    fn redirect(&self, senders: Senders) {
        *self
            .senders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = senders;
    }
}

/// Owns the backend worker thread. Dropping this stops playback, so it is held
/// by a process-wide service rather than by a window.
pub struct Backend {
    handle: BackendHandle,
    /// This worker's own command channel, kept separate from `handle` because a
    /// restart redirects the handle at the replacement worker. Shutting down
    /// through the handle would stop the new worker instead of this one.
    commands: Sender<BackendCommand>,
    shutdown: tokio::sync::watch::Sender<bool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Backend {
    #[cfg(test)]
    pub(crate) fn isolated() -> (
        Self,
        tokio::sync::mpsc::Receiver<BackendCommand>,
        tokio::sync::watch::Receiver<f32>,
    ) {
        let (commands, receiver) = tokio::sync::mpsc::channel(COMMAND_CAPACITY);
        let (volume, volume_receiver) = tokio::sync::watch::channel(0.72);
        let (shutdown, _) = tokio::sync::watch::channel(false);
        let handle = BackendHandle {
            senders: Arc::new(std::sync::Mutex::new(Senders {
                commands: commands.clone(),
                controls: commands.clone(),
                volume,
            })),
        };
        (
            Self {
                handle,
                commands,
                shutdown,
                thread: None,
            },
            receiver,
            volume_receiver,
        )
    }

    pub fn start() -> (Self, UnboundedReceiver<BackendEvent>) {
        let (senders, shutdown, thread, events) = Self::spawn_worker();
        let commands = senders.commands.clone();
        (
            Self {
                handle: BackendHandle {
                    senders: Arc::new(std::sync::Mutex::new(senders)),
                },
                commands,
                shutdown,
                thread: Some(thread),
            },
            events,
        )
    }

    /// Starts a replacement worker and points `handle`, and every clone of it
    /// already handed out, at the new one.
    pub fn restart(handle: &BackendHandle) -> (Self, UnboundedReceiver<BackendEvent>) {
        let (senders, shutdown, thread, events) = Self::spawn_worker();
        let commands = senders.commands.clone();
        handle.redirect(senders);
        (
            Self {
                handle: handle.clone(),
                commands,
                shutdown,
                thread: Some(thread),
            },
            events,
        )
    }

    fn spawn_worker() -> (
        Senders,
        tokio::sync::watch::Sender<bool>,
        thread::JoinHandle<()>,
        UnboundedReceiver<BackendEvent>,
    ) {
        let (commands, command_receiver) = tokio::sync::mpsc::channel(COMMAND_CAPACITY);
        let (controls, control_receiver) = tokio::sync::mpsc::channel(CONTROL_CAPACITY);
        let (event_sender, events) = tokio::sync::mpsc::unbounded_channel();
        let (volume, volume_receiver) = tokio::sync::watch::channel(0.72);
        let (shutdown, shutdown_receiver) = tokio::sync::watch::channel(false);
        let thread = thread::Builder::new()
            .name("riddim-backend".to_owned())
            .spawn(move || {
                // Two workers are plenty for a remote control. The default is one
                // per CPU core, all idle while music plays.
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .thread_name("riddim-backend-worker")
                    .enable_all()
                    .build()
                    .expect("could not start Tokio");
                let acknowledged = runtime.block_on(run(
                    command_receiver,
                    control_receiver,
                    event_sender,
                    volume_receiver,
                    shutdown_receiver,
                ));
                runtime.shutdown_timeout(Duration::from_secs(1));
                if let Some(acknowledged) = acknowledged {
                    let _ = acknowledged.send(());
                }
            })
            .expect("could not start the Riddim backend");
        (
            Senders {
                commands,
                controls,
                volume,
            },
            shutdown,
            thread,
            events,
        )
    }

    pub fn handle(&self) -> BackendHandle {
        self.handle.clone()
    }
}

fn send_command(
    commands: &Sender<BackendCommand>,
    controls: &Sender<BackendCommand>,
    volume_sender: &tokio::sync::watch::Sender<f32>,
    command: BackendCommand,
) -> bool {
    if matches!(
        &command,
        BackendCommand::Authenticate { .. } | BackendCommand::Logout { .. }
    ) {
        return controls.try_send(command).is_ok();
    }
    match command {
        BackendCommand::SetVolume(volume) => volume_sender.send(volume).is_ok(),
        command => commands.try_send(command).is_ok(),
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        if self.thread.is_none() {
            return;
        }
        let (acknowledged, acknowledgment) = mpsc::channel();
        let _ = self.shutdown.send(true);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut command = BackendCommand::Shutdown { acknowledged };
        let sent = loop {
            match self.commands.try_send(command) {
                Ok(()) => break true,
                Err(tokio::sync::mpsc::error::TrySendError::Full(returned))
                    if Instant::now() < deadline =>
                {
                    command = returned;
                    thread::sleep(Duration::from_millis(1));
                }
                Err(_) => break false,
            }
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        let stopped = sent && acknowledgment.recv_timeout(remaining).is_ok();
        if stopped && let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Everything `run` needs once Spotify is usable.
struct Startup {
    store: BlockingStore,
    spotify: Spotify,
    configuration: Option<SpotifyConfiguration>,
    playback_snapshot: Option<PlaybackSnapshot>,
    /// The pinned playlists the boot local-state broadcast carried, so the
    /// worker can re-broadcast them without re-reading them.
    pinned_playlists: Option<Vec<Playlist>>,
}

/// The error carries the shutdown acknowledgment when the app quit before
/// setup finished, so the caller can hand it back to whoever asked to stop.
async fn start(
    commands: &mut Receiver<BackendCommand>,
    events: &UnboundedSender<BackendEvent>,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<Startup, Option<StdSender<()>>> {
    let store = match BlockingStore::open_default().await {
        Ok(store) => store,
        Err(error) => {
            send_fatal_error(events, error);
            return Err(None);
        }
    };
    log::info!("startup: store opened");
    let mut pinned_playlists = None;
    send_local_state(&store, events, &mut pinned_playlists).await;
    let playback_snapshot = match store.playback_state().await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            send_error(events, error);
            None
        }
    };
    if let Some(snapshot) = &playback_snapshot
        && let Some(current) = snapshot.tracks.get(snapshot.index)
    {
        let _ = events.send(BackendEvent::PlaybackSnapshotLoaded {
            current: current.clone(),
            next: snapshot
                .tracks
                .get(snapshot.index + 1..)
                .unwrap_or_default()
                .to_vec(),
            position_ms: snapshot.position_ms,
        });
    }
    let environment_client_id = std::env::var("SPOTIFY_CLIENT_ID").ok();
    let saved_client_id = match store.call(|store| store.spotify_client_id()).await {
        Ok(client_id) => client_id,
        Err(error) => {
            send_fatal_error(events, error);
            return Err(None);
        }
    };
    let oauth_credentials_invalidated = match store
        .call(|store| store.spotify_oauth_credentials_invalidated())
        .await
    {
        Ok(invalidated) => invalidated,
        Err(error) => {
            send_fatal_error(events, error);
            return Err(None);
        }
    };
    let mut configuration =
        resolve_configuration(environment_client_id.as_deref(), saved_client_id.as_deref());
    let mut configuration_generation = 0;
    if let Some(configured) = configuration.clone()
        && !valid_client_id(&configured.client_id)
    {
        if configured.source == ClientIdSource::Environment {
            let _ = events.send(BackendEvent::SpotifyConfigured {
                generation: 0,
                client_id: configured.client_id,
                source: ClientIdSource::Environment,
            });
            let _ = events.send(BackendEvent::SpotifyConfigurationFailed {
                generation: 0,
                error: "SPOTIFY_CLIENT_ID must contain 32 hexadecimal characters".to_owned(),
            });
            while let Some(command) = commands.recv().await {
                if let BackendCommand::Shutdown { acknowledged } = command {
                    return Err(Some(acknowledged));
                }
            }
            return Err(None);
        }
        if let Err(error) = store.call(|store| store.remove_spotify_client_id()).await {
            send_fatal_error(events, error);
            return Err(None);
        }
        configuration = None;
    }
    let spotify = loop {
        if let Some(configured) = &configuration {
            let spotify = tokio::select! {
                result = Spotify::from_client_id(
                    &configured.client_id,
                    !oauth_credentials_invalidated,
                ) => result,
                _ = wait_for_shutdown(shutdown) => return Err(receive_shutdown_acknowledgment(commands).await),
            };
            match spotify {
                Ok(spotify) => {
                    log::info!("startup: Spotify client configured");
                    break spotify;
                }
                Err(error) => {
                    let _ = events.send(BackendEvent::SpotifyConfigurationFailed {
                        generation: configuration_generation,
                        error: error.to_string(),
                    });
                    if configured.source == ClientIdSource::Saved {
                        let _ = store.remove_spotify_client_id().await;
                        configuration = None;
                        continue;
                    }
                    return Err(None);
                }
            }
        }

        let _ = events.send(BackendEvent::SetupRequired);
        let command = tokio::select! {
            command = commands.recv() => command.ok_or(None)?,
            _ = wait_for_shutdown(shutdown) => return Err(receive_shutdown_acknowledgment(commands).await),
        };
        match command {
            BackendCommand::ConfigureSpotify {
                generation,
                client_id,
                soloist_api_key,
            } if valid_client_id(&client_id) => {
                let client_id = client_id.trim().to_owned();
                let candidate = tokio::select! {
                    result = Spotify::from_client_id(&client_id, false) => result,
                    _ = wait_for_shutdown(shutdown) => return Err(receive_shutdown_acknowledgment(commands).await),
                };
                let candidate = match candidate {
                    Ok(candidate) => candidate,
                    Err(error) => {
                        let _ = events.send(BackendEvent::SpotifyConfigurationFailed {
                            generation,
                            error: error.to_string(),
                        });
                        continue;
                    }
                };
                if let Err(error) = store.configure_spotify(client_id.clone()).await {
                    let _ = events.send(BackendEvent::SpotifyConfigurationFailed {
                        generation,
                        error: error.to_string(),
                    });
                    continue;
                }
                if let Err(error) = save_soloist_api_key(soloist_api_key).await {
                    let _ = events.send(BackendEvent::SpotifyConfigurationFailed {
                        generation,
                        error: error.to_string(),
                    });
                    continue;
                }
                configuration = Some(SpotifyConfiguration {
                    client_id,
                    source: ClientIdSource::Saved,
                });
                configuration_generation = generation;
                break candidate;
            }
            BackendCommand::ConfigureSpotify { generation, .. } => {
                let _ = events.send(BackendEvent::SpotifyConfigurationFailed {
                    generation,
                    error: "Spotify Client ID must contain 32 hexadecimal characters".to_owned(),
                });
            }
            BackendCommand::Shutdown { acknowledged } => return Err(Some(acknowledged)),
            _ => {}
        }
    };
    let configured = configuration
        .as_ref()
        .expect("Spotify configuration must exist after setup");
    let _ = events.send(BackendEvent::SpotifyConfigured {
        generation: configuration_generation,
        client_id: configured.client_id.clone(),
        source: configured.source,
    });
    Ok(Startup {
        store,
        spotify,
        configuration,
        playback_snapshot,
        pinned_playlists,
    })
}

async fn run(
    mut commands: Receiver<BackendCommand>,
    mut controls: Receiver<BackendCommand>,
    events: UnboundedSender<BackendEvent>,
    mut volume: tokio::sync::watch::Receiver<f32>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Option<StdSender<()>> {
    let startup = match start(&mut commands, &events, &mut shutdown).await {
        Ok(startup) => startup,
        Err(acknowledged) => return acknowledged,
    };
    let (daemon_events, mut daemon_events_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut worker = Worker::new(startup, events, daemon_events);
    if let Err(acknowledged) = worker.boot(&mut commands, &mut shutdown).await {
        return acknowledged;
    }
    let mut playback_health = tokio::time::interval(std::time::Duration::from_secs(5));
    playback_health.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let command = tokio::select! {
            command = controls.recv() => command?,
            command = commands.recv() => command?,
            Some(event) = daemon_events_rx.recv() => {
                worker.observe_daemon_track(event);
                continue;
            }
            _ = wait_for_shutdown(&mut shutdown) => {
                worker.session.finish_pending_logout().await;
                return receive_shutdown_acknowledgment(&mut commands).await;
            }
            changed = volume.changed() => {
                if changed.is_ok() && let Some(player) = &worker.connection.player {
                    player.set_volume(*volume.borrow_and_update());
                }
                continue;
            }
            _ = playback_health.tick() => {
                worker.connection.reconnect_if_dead(&worker.events);
                // A daemon that just resumed a session reports its track a
                // beat before its queue is materialized; ask again until the
                // upcoming list shows up, or the drawer sits empty until the
                // next queue mutation.
                if worker.queue.context.is_some()
                    && worker.queue.tracks.len() <= 1
                    && let Ok(player) = worker.connected_player()
                {
                    player.refresh_queue();
                }
                continue;
            }
            reconnected = finished(&mut worker.connection.reconnect) => {
                worker.connection.finish_reconnect(reconnected, &worker.events, &worker.daemon_events);
                worker.apply_volume_to_daemon(*volume.borrow_and_update());
                if let Some((tracks, index)) = worker.connection.pending_play.take()
                    && let Err(error) = worker.play_context(tracks, index).await
                {
                    send_error(&worker.events, error);
                }
                continue;
            }
            connected = finished(&mut worker.connection.connect) => {
                worker.finish_connect(connected).await;
                // A freshly spawned daemon starts at its own default volume;
                // state riddim's before anything plays.
                worker.apply_volume_to_daemon(*volume.borrow_and_update());
                continue;
            }
            extended = finished(&mut worker.autoplay.task) => {
                worker.finish_autoplay(extended).await;
                continue;
            }
            radio = finished(&mut worker.radio.task) => {
                worker.finish_radio(radio).await;
                continue;
            }
            authorization = finished(&mut worker.session.authorization) => {
                worker.finish_authorization(authorization).await;
                continue;
            }
            logout = finished(&mut worker.session.logout) => {
                worker.finish_logout(logout);
                continue;
            }
        };
        if let Some(acknowledged) = worker.handle_command(command, &mut shutdown).await {
            return Some(acknowledged);
        }
    }
}

/// What a polled task slot produced: `None` when the slot was empty, otherwise
/// the task's output or its cancellation/panic error.
type Finished<T> = Option<Result<T, tokio::task::JoinError>>;

/// The running backend once Spotify is configured: the session state plus the
/// services that own the in-flight work.
struct Worker {
    events: UnboundedSender<BackendEvent>,
    /// Raw player events the adoption observer mirrors back here, so the
    /// queue can follow a session the daemon drives itself.
    daemon_events: UnboundedSender<PlaybackEvent>,
    store: BlockingStore,
    /// The pinned playlists as the last local-state broadcast carried them,
    /// so a history update can re-broadcast them without re-reading them.
    pinned_playlists: Option<Vec<Playlist>>,
    spotify: Spotify,
    configuration: Option<SpotifyConfiguration>,
    account_generation: u64,
    catalog_generation: Arc<AtomicU64>,
    queue: PlayQueue,
    connection: PlaybackConnection,
    catalog: CatalogFetches,
    radio: Radio,
    autoplay: Autoplay,
    session: SessionTasks,
    /// The upcoming entries as the daemon's queue last reported them,
    /// mapped to displayable tracks. The queue drawer mirrors this while a
    /// context plays; riddim's own list parks meanwhile.
    daemon_upcoming: Vec<Track>,
    /// The in-flight playlist write, if any. Writes run serialized (the
    /// next starts only after the previous settles) because the Web API
    /// rejects requests built on stale snapshots: two edits racing one
    /// playlist would fail each other.
    write_slot: Option<tokio::task::JoinHandle<()>>,
}

impl Worker {
    fn new(
        startup: Startup,
        events: UnboundedSender<BackendEvent>,
        daemon_events: UnboundedSender<PlaybackEvent>,
    ) -> Self {
        Self {
            events,
            daemon_events,
            store: startup.store,
            pinned_playlists: startup.pinned_playlists,
            spotify: startup.spotify,
            configuration: startup.configuration,
            account_generation: 0,
            catalog_generation: Arc::new(AtomicU64::new(0)),
            queue: PlayQueue::from_snapshot(startup.playback_snapshot),
            connection: PlaybackConnection::default(),
            catalog: CatalogFetches::default(),
            radio: Radio::default(),
            autoplay: Autoplay::default(),
            session: SessionTasks::default(),
            daemon_upcoming: Vec::new(),
            write_slot: None,
        }
    }

    /// Keeps the queue bookkeeping aligned with a session the daemon drives
    /// itself. Without this the queue still holds whatever riddim played
    /// last, and the next skip, resume, or restore would load that stale
    /// queue straight over the daemon's live content.
    fn observe_daemon_track(&mut self, event: PlaybackEvent) {
        match event {
            PlaybackEvent::ContextTrack { item } => {
                let Some(track) = track_from_soloist_entity(&item) else {
                    log::info!("playback: daemon track could not be adopted: {}", item.uri);
                    return;
                };
                log::info!("playback: adopting daemon-driven context: {}", item.uri);
                // The daemon owns the progression now: park riddim's own
                // queue so skips and restores go to the daemon, never back
                // into riddim's list.
                self.queue.context = Some(
                    track
                        .spotify_uri
                        .clone()
                        .unwrap_or_else(|| format!("spotify:track:{}", track.source_id)),
                );
                self.queue.tracks = self.context_queue(track);
                self.queue.index = Some(0);
                self.queue.position_ms = 0;
                self.queue.ended = false;
                self.emit_daemon_context();
                // The context queue was just (re)materialized on the daemon:
                // entering a context clears the mirror, and broadcasts alone
                // only fire on queue mutations, so ask for the queue now —
                // the answer fills the drawer with what is still coming.
                if let Ok(player) = self.connected_player() {
                    player.refresh_queue();
                }
            }
            PlaybackEvent::QueueChanged { upcoming } => {
                // The daemon's own account of what is queued behind the
                // current track. Authoritative, not incremental: it replaces
                // whatever was mirrored before.
                self.daemon_upcoming = upcoming
                    .iter()
                    .filter_map(track_from_soloist_entity)
                    .collect();
                if self.queue.context.is_some() {
                    // Rebuild the mirrored queue around the playing track
                    // before reporting: the drawer reads the report, not the
                    // mirror, and a stale tracks list would send it an empty
                    // upcoming until the next adoption.
                    if let Some(current) = self.queue.tracks.first().cloned() {
                        self.queue.tracks = self.context_queue(current);
                        self.queue.index = Some(0);
                    }
                    self.emit_daemon_context();
                }
            }
            PlaybackEvent::ContextEnded { .. } => {
                self.queue.ended = true;
                self.queue.position_ms = 0;
            }
            _ => {}
        }
    }

    /// The context-mode queue as riddim mirrors it: the playing track plus
    /// the daemon's upcoming entries. A queued entry the daemon just started
    /// can still head the last reported upcoming list, so a duplicate of the
    /// playing track is dropped rather than shown twice.
    fn context_queue(&self, current: Track) -> Vec<Track> {
        let duplicated = self
            .daemon_upcoming
            .first()
            .is_some_and(|next| next.source_id == current.source_id);
        let mut tracks = vec![current];
        tracks.extend(
            self.daemon_upcoming
                .iter()
                .skip(if duplicated { 1 } else { 0 })
                .cloned(),
        );
        tracks
    }

    /// Reports the mirrored context-mode queue to the app: the playing track
    /// and the daemon's upcoming behind it, marked daemon-owned so the
    /// drawer knows remove and reorder belong to the daemon.
    fn emit_daemon_context(&mut self) {
        let Some(current) = self.queue.tracks.first() else {
            return;
        };
        let _ = self.events.send(BackendEvent::PlaybackContext {
            current: current.clone(),
            next: self.queue.tracks.get(1..).unwrap_or_default().to_vec(),
            daemon_owned: true,
        });
    }

    /// Kicks off the signed-in account's loads and the playback connection.
    /// The error carries the shutdown acknowledgment when the app quit first.
    async fn boot(
        &mut self,
        commands: &mut Receiver<BackendCommand>,
        shutdown: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<(), Option<StdSender<()>>> {
        let is_authorized = tokio::select! {
            authorized = self.spotify.is_authorized() => match authorized {
                Ok(authorized) => authorized,
                Err(error) => {
                    send_fatal_error(&self.events, error);
                    return Err(None);
                }
            },
            _ = wait_for_shutdown(shutdown) => {
                return Err(receive_shutdown_acknowledgment(commands).await);
            }
        };
        if !is_authorized {
            let _ = self.events.send(BackendEvent::AuthorizationRequired);
            return Ok(());
        }
        log::info!("startup: account authorized");
        // A token from an older consent screen keeps its original scopes
        // across refreshes, so features this build gained later — likes,
        // playlist edits — fail their writes with 403s until one browser
        // re-approval. Say so once, up front, instead of on each failed
        // write.
        if let Ok(missing) = self.spotify.missing_scopes().await
            && !missing.is_empty()
        {
            send_error(
                &self.events,
                format!(
                    "Spotify needs a one-time re-approval to grant riddim new \
                     permissions ({}): sign out and back in from Settings",
                    missing.join(", "),
                ),
            );
        }
        self.serve_cached_library().await;
        self.start_account_loads().await;
        self.connection.begin_connect(PlaybackConnectionRequest);
        Ok(())
    }

    /// Makes the session usable from the last launch's library before any
    /// request goes out. The fingerprint persisted beside it lets the boot
    /// revalidation answer Unchanged from the head probes alone; without a
    /// cache the load must deliver contents, so the fingerprint is forgotten.
    async fn serve_cached_library(&mut self) {
        let cached = match self.store.cached_library().await {
            Ok(cached) => cached,
            Err(error) => {
                send_error(&self.events, error);
                CachedLibrary::default()
            }
        };
        if cached.is_empty() {
            self.catalog.seed_fingerprint(None);
            return;
        }
        log::info!(
            "startup: serving {} liked tracks and {} playlists from the cache",
            cached.liked_tracks.len(),
            cached.playlists.len()
        );
        self.catalog.seed_fingerprint(cached.fingerprint);
        let generation = self.account_generation;
        let _ = self.events.send(BackendEvent::CachedLibrary {
            generation,
            liked_tracks: cached.liked_tracks,
            playlists: cached.playlists,
        });
        let _ = self.events.send(BackendEvent::CatalogReady { generation });
    }

    /// Returns the shutdown acknowledgment once a `Shutdown` command arrives;
    /// every other command is handled in place.
    async fn handle_command(
        &mut self,
        command: BackendCommand,
        shutdown: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Option<StdSender<()>> {
        if self.session.logout.is_some()
            && !matches!(
                &command,
                BackendCommand::Logout { .. } | BackendCommand::Shutdown { .. }
            )
        {
            send_error(&self.events, "Spotify logout is still finishing");
            return None;
        }
        let result = match command {
            BackendCommand::ResetSpotifyConfiguration { generation } => {
                self.reset_spotify_configuration(generation).await
            }
            BackendCommand::ConfigureSpotify {
                generation,
                client_id,
                soloist_api_key,
            } => {
                self.configure_spotify(generation, client_id, soloist_api_key, shutdown)
                    .await
            }
            BackendCommand::Authenticate { generation } => {
                self.authenticate(generation);
                Ok(())
            }
            BackendCommand::Logout { generation } => {
                self.logout(generation);
                Ok(())
            }
            BackendCommand::ReloadLibrary { respond } => {
                self.reload_library(respond);
                Ok(())
            }
            BackendCommand::SearchCatalog {
                query,
                kind,
                respond,
            } => {
                self.catalog
                    .search(self.spotify.clone(), query, kind, respond);
                Ok(())
            }
            BackendCommand::LoadPlaylist { playlist, respond } => {
                self.catalog
                    .playlist(self.spotify.clone(), playlist, respond);
                Ok(())
            }
            BackendCommand::LoadPlaylistDetails { source_id, respond } => {
                self.catalog
                    .playlist_details(self.spotify.clone(), source_id, respond);
                Ok(())
            }
            BackendCommand::LoadArtist { source_id, respond } => {
                self.catalog
                    .artist(self.spotify.clone(), source_id, respond);
                Ok(())
            }
            BackendCommand::LoadAlbum { source_id, respond } => {
                self.catalog.album(self.spotify.clone(), source_id, respond);
                Ok(())
            }
            BackendCommand::LoadSavedShows { respond } => {
                self.catalog.saved_shows(self.spotify.clone(), respond);
                Ok(())
            }
            BackendCommand::LoadShow { source_id, respond } => {
                self.catalog.show(self.spotify.clone(), source_id, respond);
                Ok(())
            }
            BackendCommand::StartRadio { request_id, seed } => {
                self.radio
                    .start(request_id, seed, self.spotify.clone(), &self.events);
                Ok(())
            }
            BackendCommand::PlayContext { tracks, index } => self.play_context(tracks, index).await,
            BackendCommand::PlaySpotifyContext { spotify_uri } => {
                self.play_spotify_context(spotify_uri).await
            }
            BackendCommand::PlayNext(track) => self.play_next(track).await,
            BackendCommand::AppendToQueue(track) => self.append_to_queue(track).await,
            BackendCommand::RemoveFromQueue { index } => self.remove_from_queue(index).await,
            BackendCommand::MoveQueueTrack { from, to } => self.move_queue_track(from, to).await,
            BackendCommand::RestoreQueueTrack { index, track } => {
                self.restore_queue_track(index, track).await
            }
            BackendCommand::ClearQueue => self.clear_queue().await,
            BackendCommand::RestoreQueue(tracks) => self.restore_queue(tracks).await,
            BackendCommand::ReorderQueueTrack { index, up } => {
                self.reorder_queue_track(index, up).await
            }
            BackendCommand::RestorePlayback {
                position_ms,
                playing,
            } => self.restore_playback(position_ms, playing).await,
            BackendCommand::SetPlaylistPinned { playlist, pinned } => {
                self.set_playlist_pinned(playlist, pinned).await
            }
            BackendCommand::CreatePlaylist {
                name,
                description,
                respond,
            } => {
                self.write(respond, move |spotify| {
                    Box::pin(
                        async move { spotify.create_playlist(&name, description.as_deref()).await },
                    )
                })
                .await;
                Ok(())
            }
            BackendCommand::AddToPlaylist {
                source_id,
                uris,
                respond,
            } => {
                self.write(respond, move |spotify| {
                    Box::pin(async move { spotify.playlist_add_tracks(&source_id, &uris).await })
                })
                .await;
                Ok(())
            }
            BackendCommand::RemoveFromPlaylist {
                source_id,
                uri,
                respond,
            } => {
                self.write(respond, move |spotify| {
                    Box::pin(async move { spotify.playlist_remove_track(&source_id, &uri).await })
                })
                .await;
                Ok(())
            }
            BackendCommand::ReorderPlaylistTrack {
                source_id,
                range_start,
                insert_before,
                respond,
            } => {
                self.write(respond, move |spotify| {
                    Box::pin(async move {
                        spotify
                            .playlist_reorder_track(&source_id, range_start, insert_before)
                            .await
                    })
                })
                .await;
                Ok(())
            }
            BackendCommand::UpdatePlaylistDetails {
                source_id,
                name,
                description,
                respond,
            } => {
                self.write(respond, move |spotify| {
                    Box::pin(async move {
                        spotify
                            .rename_playlist(&source_id, &name, description.as_deref())
                            .await
                    })
                })
                .await;
                Ok(())
            }
            BackendCommand::SetPlaylistFollowed {
                source_id,
                followed,
                respond,
            } => {
                self.write(respond, move |spotify| {
                    Box::pin(
                        async move { spotify.set_playlist_followed(&source_id, followed).await },
                    )
                })
                .await;
                Ok(())
            }
            BackendCommand::Resume => self.resume(),
            BackendCommand::Pause => self.pause(),
            BackendCommand::MarkPlayed(track) => self.mark_played(track).await,
            BackendCommand::SetThemePreference(preference) => {
                self.store.set_theme_preference(preference).await
            }
            BackendCommand::SetSidebarCollapsed(collapsed) => {
                self.store.set_sidebar_collapsed(collapsed).await
            }
            BackendCommand::SetAutoplay(autoplay) => self.store.set_autoplay(autoplay).await,
            BackendCommand::SetUpdateChecks(enabled) => self.store.set_update_checks(enabled).await,
            BackendCommand::SetVolumePreference(volume) => {
                self.store.set_volume_preference(volume).await
            }
            BackendCommand::SetTrackLiked { track, liked } => {
                self.set_track_liked(track, liked).await;
                Ok(())
            }
            BackendCommand::Next => self.next_track().await,
            BackendCommand::Previous => self.previous_track().await,
            BackendCommand::Seek(position_ms) => self.seek(position_ms).await,
            BackendCommand::SetShuffle(enabled) => self.set_shuffle(enabled),
            BackendCommand::SetRepeat(repeat) => self.set_repeat(repeat),
            BackendCommand::SavePlaybackPosition {
                spotify_uri,
                position_ms,
            } => self.save_playback_position(spotify_uri, position_ms).await,
            // Unreachable in practice: send_command diverts SetVolume into the
            // volume watch, which the select loop applies directly.
            BackendCommand::SetVolume(volume) => self
                .connected_player()
                .map(|player| player.set_volume(volume)),
            BackendCommand::Shutdown { acknowledged } => {
                self.shutdown().await;
                return Some(acknowledged);
            }
        };
        if let Err(error) = result {
            send_error(&self.events, error);
        }
        None
    }

    async fn reset_spotify_configuration(&mut self, generation: u64) -> Result<()> {
        abort_task(&mut self.session.authorization);
        abort_task(&mut self.connection.connect);
        self.catalog_generation.store(generation, Ordering::Release);
        if self.configuration_is_from_environment() {
            let _ = self.events.send(BackendEvent::SpotifyConfigurationResetFailed(
                "SPOTIFY_CLIENT_ID is configured by the environment and cannot be changed in Riddim".to_owned(),
            ));
            return Ok(());
        }
        if let Err(error) = self.store.reset_spotify_configuration().await {
            let _ = self
                .events
                .send(BackendEvent::SpotifyConfigurationResetFailed(
                    error.to_string(),
                ));
            return Ok(());
        }
        self.abort_account_work();
        self.stop_playback_session();
        self.configuration = None;
        if let Err(error) = self.spotify.logout().await {
            send_error(&self.events, error);
        }
        if let Err(error) = delete_soloist_api_key().await {
            send_error(&self.events, error);
        }
        if let Err(error) = self.store.clear_library_cache().await {
            send_error(&self.events, error);
        }
        if let Err(error) = self.store.clear_playback_state().await {
            send_error(&self.events, error);
        }
        let _ = self.events.send(BackendEvent::LoggedOut);
        let _ = self.events.send(BackendEvent::SetupRequired);
        Ok(())
    }

    async fn configure_spotify(
        &mut self,
        generation: u64,
        client_id: String,
        soloist_api_key: String,
        shutdown: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<()> {
        abort_task(&mut self.session.authorization);
        abort_task(&mut self.connection.connect);
        if self.configuration_is_from_environment() {
            self.send_configuration_failed(
                generation,
                "SPOTIFY_CLIENT_ID is configured by the environment and cannot be changed in Riddim",
            );
            return Ok(());
        }
        if self.configuration.is_some() {
            self.send_configuration_failed(
                generation,
                "Remove the current Spotify configuration before replacing it.",
            );
            return Ok(());
        }
        if !valid_client_id(&client_id) {
            self.send_configuration_failed(
                generation,
                "Spotify Client ID must contain 32 hexadecimal characters",
            );
            return Ok(());
        }
        let client_id = client_id.trim().to_owned();
        let candidate = tokio::select! {
            result = Spotify::from_client_id(&client_id, false) => result,
            _ = wait_for_shutdown(shutdown) => return Ok(()),
        };
        let candidate = match candidate {
            Ok(candidate) => candidate,
            Err(error) => {
                self.send_configuration_failed(generation, error);
                return Ok(());
            }
        };
        if let Err(error) = self.store.configure_spotify(client_id.clone()).await {
            self.send_configuration_failed(generation, error);
            return Ok(());
        }
        // Store the playback key before the browser dance: playback connects
        // the moment authorization settles, and the daemon reads it at spawn.
        if let Err(error) = save_soloist_api_key(soloist_api_key).await {
            self.send_configuration_failed(generation, error);
            return Ok(());
        }
        self.spotify = candidate;
        self.configuration = Some(SpotifyConfiguration {
            client_id: client_id.clone(),
            source: ClientIdSource::Saved,
        });
        let _ = self.events.send(BackendEvent::SpotifyConfigured {
            generation,
            client_id,
            source: ClientIdSource::Saved,
        });
        let _ = self.events.send(BackendEvent::AuthorizationRequired);
        Ok(())
    }

    fn authenticate(&mut self, generation: u64) {
        abort_task(&mut self.connection.connect);
        let needs_playback = self
            .connection
            .player
            .as_ref()
            .is_none_or(|player| !player.is_connected());
        self.session
            .begin_authorization(generation, self.spotify.clone(), needs_playback);
    }

    fn logout(&mut self, generation: u64) {
        abort_task(&mut self.session.authorization);
        abort_task(&mut self.connection.connect);
        self.catalog_generation.store(generation, Ordering::Release);
        self.abort_account_work();
        self.stop_playback_session();
        self.session
            .begin_logout(self.store.clone(), self.spotify.clone());
    }

    fn reload_library(&mut self, respond: Reply<LibraryReload>) {
        // The boot load owns the first fetch; racing it would walk the whole
        // library twice. Answering Unchanged leaves the boot result standing.
        if self
            .catalog
            .library
            .as_ref()
            .is_some_and(|boot| !boot.is_finished())
        {
            let _ = respond.send(Ok(LibraryReload::Unchanged));
            return;
        }
        let spotify = self.spotify.clone();
        let store = self.store.clone();
        let generation = self.account_generation;
        let current_generation = self.catalog_generation.clone();
        let fingerprint = self.catalog.library_fingerprint.clone();
        abort_task(&mut self.catalog.reload);
        self.catalog.reload = Some(tokio::spawn(async move {
            let loaded =
                run_with_timeout(LIBRARY_TIMEOUT_SECONDS, "Spotify library request", async {
                    probe_and_load_library(&spotify, &fingerprint).await
                })
                .await;
            // Keep the on-disk copy in step so the next launch paints
            // the refreshed list before the network answers.
            let loaded = match loaded {
                Ok(ProbedLibrary::Unchanged) => Ok(LibraryReload::Unchanged),
                Ok(ProbedLibrary::Changed {
                    contents: (liked_tracks, playlists),
                    fingerprint: probed,
                }) => match persist_library_cache(
                    &store,
                    liked_tracks,
                    playlists,
                    probed.clone(),
                    current_generation,
                    generation,
                )
                .await
                {
                    Ok(Some(contents)) => {
                        commit_fingerprint(&fingerprint, probed);
                        Ok(LibraryReload::Fresh(contents))
                    }
                    Ok(None) => Err(anyhow!("Spotify account changed while loading")),
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            };
            let _ = respond.send(loaded);
        }));
    }

    async fn play_context(&mut self, tracks: Vec<Track>, index: usize) -> Result<()> {
        self.radio.cancel(&self.events);
        if self.connection.is_connecting() {
            self.connection.hold_play(tracks, index);
            return Ok(());
        }
        let spotify_uri = tracks
            .get(index)
            .and_then(|track| track.spotify_uri.clone())
            .unwrap_or_default();
        match load_context_track(&self.connection.player, &tracks, index, &self.events).await {
            Ok(()) => {
                self.queue.context = None;
                self.queue.tracks = tracks;
                self.commit_loaded_queue(index).await;
            }
            Err(error) => {
                let _ = self.events.send(BackendEvent::TrackFailed {
                    spotify_uri,
                    error: error.to_string(),
                });
                let _ = self.events.send(BackendEvent::PlaybackSettled);
            }
        }
        Ok(())
    }

    /// Starts a whole Spotify context (playlist, album) by URI. The daemon
    /// resolves the contents through its own Connect session, so this works
    /// even when the Web API would not hand riddim the track list; the
    /// daemon then drives the progression and reports tracks as events.
    async fn play_spotify_context(&mut self, spotify_uri: String) -> Result<()> {
        self.radio.cancel(&self.events);
        if self.connection.is_connecting() {
            self.connection.hold_context(spotify_uri);
            return Ok(());
        }
        match self.connected_player().cloned() {
            Ok(player) => {
                // The daemon owns the queue now: forget riddim's own so the
                // two never disagree about what comes next. The old
                // context's upcoming mirror goes with it; the daemon
                // reports the new context's queue as it builds it.
                self.queue.context = Some(spotify_uri.clone());
                self.queue.tracks = Vec::new();
                self.queue.index = None;
                self.queue.position_ms = 0;
                self.queue.ended = false;
                self.daemon_upcoming = Vec::new();
                player.load_context(spotify_uri);
                if let Err(error) = self.store.clear_playback_state().await {
                    send_error(&self.events, error);
                }
            }
            Err(error) => {
                let _ = self.events.send(BackendEvent::TrackFailed {
                    spotify_uri: spotify_uri.clone(),
                    error: error.to_string(),
                });
                let _ = self.events.send(BackendEvent::PlaybackSettled);
            }
        }
        Ok(())
    }

    async fn play_next(&mut self, track: Track) -> Result<()> {
        let index = self.queue.index.context("Nothing is currently playing")?;
        // Context mode: the daemon owns the queue and its API only appends
        // to it, so "play next" lands at the end of the daemon's queue —
        // still ahead of the context's remaining tracks.
        if self.queue.context.is_some() {
            self.add_to_daemon_queue(track).await;
            return Ok(());
        }
        self.queue.tracks.insert(index + 1, track);
        if let Err(error) = self.persist_queue(index).await {
            self.queue.tracks.remove(index + 1);
            return Err(error);
        }
        Ok(())
    }

    async fn append_to_queue(&mut self, track: Track) -> Result<()> {
        let index = self.queue.index.context("Nothing is currently playing")?;
        if self.queue.context.is_some() {
            self.add_to_daemon_queue(track).await;
            return Ok(());
        }
        self.queue.tracks.push(track);
        if let Err(error) = self.persist_queue(index).await {
            self.queue.tracks.pop();
            return Err(error);
        }
        Ok(())
    }

    /// Hands a track to the daemon's queue and mirrors it optimistically so
    /// the drawer shows it before the daemon's own queue_changed arrives.
    async fn add_to_daemon_queue(&mut self, track: Track) {
        let uri = track.spotify_uri.clone().unwrap_or_else(|| {
            format!(
                "spotify:{}:{}",
                match track.kind {
                    MediaKind::Music => "track",
                    MediaKind::Episode => "episode",
                },
                track.source_id
            )
        });
        match self.connected_player() {
            Ok(player) => player.add_to_queue(uri),
            Err(error) => {
                send_error(&self.events, error);
                return;
            }
        }
        self.daemon_upcoming.push(track.clone());
        self.queue.tracks.push(track);
        self.emit_daemon_context();
    }

    /// Queue-edit indexes from the drawer are relative to what's coming up
    /// (0 = next up), so they shift by the current track and one.
    fn drawer_index_to_absolute(&self, index: usize) -> Result<usize> {
        let current = self.queue.index.context("Nothing is currently playing")?;
        let absolute = current + 1 + index;
        if absolute >= self.queue.tracks.len() {
            return Err(anyhow!("Track at position {} is no longer queued", index));
        }
        Ok(absolute)
    }

    async fn remove_from_queue(&mut self, index: usize) -> Result<()> {
        if self.queue.context.is_some() {
            // The daemon's WebSocket API takes additions only; the drawer
            // disables these actions while a context plays anyway.
            return Err(anyhow!("the queue belongs to the playing playlist"));
        }
        let current = self.queue.index.context("Nothing is currently playing")?;
        let absolute = self.drawer_index_to_absolute(index)?;
        let removed = self.queue.tracks.remove(absolute);
        if let Err(error) = self.persist_queue(current).await {
            self.queue.tracks.insert(absolute, removed);
            return Err(error);
        }
        Ok(())
    }

    async fn move_queue_track(&mut self, from: usize, to: usize) -> Result<()> {
        if self.queue.context.is_some() {
            return Err(anyhow!("the queue belongs to the playing playlist"));
        }
        let current = self.queue.index.context("Nothing is currently playing")?;
        let from = self.drawer_index_to_absolute(from)?;
        let to = (current + 1 + to).min(self.queue.tracks.len() - 1);
        if from == to {
            return Ok(());
        }
        let track = self.queue.tracks.remove(from);
        self.queue.tracks.insert(to, track);
        if let Err(error) = self.persist_queue(current).await {
            let track = self.queue.tracks.remove(to);
            self.queue.tracks.insert(from, track);
            return Err(error);
        }
        Ok(())
    }

    async fn restore_queue_track(&mut self, index: usize, track: Track) -> Result<()> {
        if self.queue.context.is_some() {
            return Err(anyhow!("the queue belongs to the playing playlist"));
        }
        let current = self.queue.index.context("Nothing is currently playing")?;
        let at = (current + 1 + index).min(self.queue.tracks.len());
        self.queue.tracks.insert(at, track);
        if let Err(error) = self.persist_queue(current).await {
            self.queue.tracks.remove(at);
            return Err(error);
        }
        Ok(())
    }

    async fn clear_queue(&mut self) -> Result<()> {
        if self.queue.context.is_some() {
            return Err(anyhow!("the queue belongs to the playing playlist"));
        }
        let current = self.queue.index.context("Nothing is currently playing")?;
        let dropped = self.queue.tracks.split_off(current + 1);
        if let Err(error) = self.persist_queue(current).await {
            self.queue.tracks.extend(dropped);
            return Err(error);
        }
        Ok(())
    }

    async fn restore_queue(&mut self, tracks: Vec<Track>) -> Result<()> {
        if self.queue.context.is_some() {
            return Err(anyhow!("the queue belongs to the playing playlist"));
        }
        let current = self.queue.index.context("Nothing is currently playing")?;
        let restored = tracks.len();
        self.queue.tracks.extend(tracks);
        if let Err(error) = self.persist_queue(current).await {
            let keep = self.queue.tracks.len() - restored;
            self.queue.tracks.truncate(keep);
            return Err(error);
        }
        Ok(())
    }

    async fn reorder_queue_track(&mut self, index: usize, up: bool) -> Result<()> {
        if self.queue.context.is_some() {
            return Err(anyhow!("the queue belongs to the playing playlist"));
        }
        let current = self.queue.index.context("Nothing is currently playing")?;
        let absolute = self.drawer_index_to_absolute(index)?;
        if up && absolute == current + 1 {
            return Err(anyhow!("Track at position {} is already first", index));
        }
        if !up && absolute + 1 == self.queue.tracks.len() {
            return Err(anyhow!("Track at position {} is already last", index));
        }
        let target = if up { absolute - 1 } else { absolute + 1 };
        self.queue.tracks.swap(absolute, target);
        if let Err(error) = self.persist_queue(current).await {
            self.queue.tracks.swap(absolute, target);
            return Err(error);
        }
        Ok(())
    }

    /// Persists the queue as it now stands and tells the interface. Queue
    /// edits change `queue.tracks` in place and undo the change when this
    /// fails, so a failed save leaves the queue as it was, without copying
    /// every track for each edit.
    async fn persist_queue(&mut self, index: usize) -> Result<()> {
        self.store
            .set_playback_state(&self.queue.tracks, index, self.queue.position_ms)
            .await?;
        send_playback_context(
            &self.queue.tracks,
            index,
            &self.events,
            self.queue.context.is_some(),
        );
        Ok(())
    }

    async fn restore_playback(&mut self, position_ms: u32, playing: bool) -> Result<()> {
        log::info!(
            "playback: restore requested at {position_ms}ms (playing {playing}, context {:?})",
            self.queue.context
        );
        // In context mode the daemon holds a session riddim does not own;
        // confirm the restore without reloading anything over it.
        if self.queue.context.is_some() {
            let _ = self.events.send(BackendEvent::PlaybackRestored {
                position_ms,
                playing,
            });
            return Ok(());
        }
        let result = restore_context_track(
            &self.connection.player,
            &self.queue.tracks,
            self.queue.index,
            position_ms,
            playing,
            &self.events,
        );
        if result.is_err() {
            let _ = self.events.send(BackendEvent::PlaybackSettled);
            return result;
        }
        let _ = self.events.send(BackendEvent::PlaybackRestored {
            position_ms,
            playing,
        });
        // The restore performed a fresh load; the ended special-casing must
        // not survive it, or seeks would be swallowed against a live player.
        self.queue.ended = false;
        self.queue.position_ms = position_ms;
        if let Err(error) = self.store.update_playback_position(position_ms).await {
            send_error(&self.events, error);
        }
        if playing {
            self.maybe_prefetch_autoplay();
        }
        result
    }

    async fn mark_played(&mut self, track: Track) -> Result<()> {
        self.store.add_history(track).await?;
        // History only moves the recent list, and this runs once per track
        // start: a full local-state reload would re-read every pinned
        // playlist each time. Re-broadcast the pinned playlists this worker
        // already loaded with a fresh recent list instead.
        let pinned_playlists = match self.pinned_playlists.clone() {
            Some(pinned_playlists) => pinned_playlists,
            None => {
                // The boot broadcast never succeeded; do the full read.
                send_local_state(&self.store, &self.events, &mut self.pinned_playlists).await;
                return Ok(());
            }
        };
        match self.store.recent_tracks(RECENT_TRACKS_LIMIT).await {
            Ok(recently_played) => {
                let _ = self.events.send(BackendEvent::LocalStateLoaded {
                    pinned_playlists,
                    recently_played,
                });
            }
            Err(error) => send_error(&self.events, error),
        }
        Ok(())
    }

    async fn set_playlist_pinned(&mut self, playlist: Playlist, pinned: bool) -> Result<()> {
        self.store.set_playlist_pinned(playlist, pinned).await?;
        send_local_state(&self.store, &self.events, &mut self.pinned_playlists).await;
        Ok(())
    }

    /// Runs one playlist write, serialized behind the previous one. Unlike
    /// catalog fetches a queued write is never aborted — aborting could
    /// leave Spotify edited without riddim knowing — and a failure
    /// reaches both the reply (for the page's own handling) and the
    /// workspace status line (via `BackendEvent::Error`), so a dropped
    /// write is never silent.
    async fn write<T, F>(&mut self, respond: Reply<T>, make: F)
    where
        T: Send + 'static,
        F: FnOnce(
                Spotify,
            )
                -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<T>> + Send>>
            + Send
            + 'static,
    {
        if let Some(previous) = self.write_slot.take() {
            let _ = previous.await;
        }
        let events = self.events.clone();
        let spotify = self.spotify.clone();
        self.write_slot = Some(tokio::spawn(async move {
            let result = make(spotify).await;
            if let Err(ref error) = result {
                let _ = events.send(BackendEvent::Error(format!("{error:#}")));
            }
            let _ = respond.send(result);
        }));
    }

    /// Writes a Liked Songs toggle: the Web API call first, then the cached
    /// library so the next launch serves the new state without a refetch
    /// (Spotify's own next head probe refetches a like: it prepends to
    /// me/tracks and moves the fingerprint). Reports the settled state —
    /// the pre-toggle one on failure, so the optimistic heart reverts —
    /// through [`BackendEvent::TrackLiked`]. Serialized through the same
    /// write slot as every other catalog write.
    async fn set_track_liked(&mut self, track: Track, liked: bool) {
        if track.provider != crate::model::Provider::Spotify {
            return;
        }
        if let Some(previous) = self.write_slot.take() {
            let _ = previous.await;
        }
        let events = self.events.clone();
        let spotify = self.spotify.clone();
        let store = self.store.clone();
        self.write_slot = Some(tokio::spawn(async move {
            let result: Result<()> = async {
                let uri = format!("spotify:track:{}", track.source_id);
                spotify.set_track_liked(&uri, liked).await?;
                let mut cached = store.cached_library().await?;
                if liked {
                    cached.liked_tracks.insert(0, track.clone());
                } else {
                    let source_id = track.source_id.clone();
                    cached
                        .liked_tracks
                        .retain(|cached| cached.source_id != source_id);
                }
                store
                    .replace_library_cache(
                        cached.liked_tracks,
                        cached.playlists,
                        cached.fingerprint,
                    )
                    .await?;
                Ok(())
            }
            .await;
            match result {
                Ok(()) => {
                    let _ = events.send(BackendEvent::TrackLiked {
                        track: track.clone(),
                        liked,
                    });
                }
                Err(error) => {
                    send_error(&events, error);
                    let _ = events.send(BackendEvent::TrackLiked {
                        track,
                        liked: !liked,
                    });
                }
            }
        }));
    }

    fn resume(&mut self) -> Result<()> {
        // In context mode the daemon holds the session; a plain play just
        // resumes it. The ended-restore below would reload riddim's own
        // queue straight over the daemon's content.
        if self.queue.context.is_some() {
            let result = self.connected_player().map(|player| player.play());
            if result.is_err() {
                let _ = self.events.send(BackendEvent::PlaybackSettled);
            }
            return result;
        }
        if self.queue.ended {
            // play() is a no-op in librespot's EndOfTrack state: reload the
            // current track at the seeker's position instead.
            let result = restore_context_track(
                &self.connection.player,
                &self.queue.tracks,
                self.queue.index,
                self.queue.position_ms,
                true,
                &self.events,
            );
            match &result {
                Ok(()) => {
                    self.queue.ended = false;
                    // Replaying the still-last track re-arms the prefetch a
                    // failed earlier fetch may have left unarmed.
                    self.maybe_prefetch_autoplay();
                }
                Err(_) => {
                    let _ = self.events.send(BackendEvent::PlaybackSettled);
                }
            }
            return result;
        }
        let result = self.connected_player().map(|player| player.play());
        if result.is_err() {
            let _ = self.events.send(BackendEvent::PlaybackSettled);
        } else {
            self.maybe_prefetch_autoplay();
        }
        result
    }

    fn pause(&self) -> Result<()> {
        let result = self.connected_player().map(|player| player.pause());
        if result.is_err() {
            let _ = self.events.send(BackendEvent::PlaybackSettled);
        }
        result
    }

    /// The playback modifiers are daemon state: whatever riddim believes
    /// until its next options report is a guess, so these only forward.
    fn set_shuffle(&self, enabled: bool) -> Result<()> {
        self.connected_player()
            .map(|player| player.set_shuffle(enabled))
    }

    fn set_repeat(&self, repeat: soloist::RepeatMode) -> Result<()> {
        self.connected_player()
            .map(|player| player.set_repeat(repeat))
    }

    async fn next_track(&mut self) -> Result<()> {
        log::info!(
            "playback: skip next (context {:?}, index {:?} of {})",
            self.queue.context,
            self.queue.index,
            self.queue.tracks.len()
        );
        self.radio.cancel(&self.events);
        // The daemon owns the progression in context mode; a skip is a
        // daemon command, not a queue move.
        if self.queue.context.is_some() {
            return match self.connected_player() {
                Ok(player) => {
                    player.skip_next();
                    Ok(())
                }
                Err(error) => {
                    let _ = self.events.send(BackendEvent::PlaybackSettled);
                    Err(error)
                }
            };
        }
        let Some(current) = self.queue.index else {
            let _ = self.events.send(BackendEvent::QueueEnded);
            return Ok(());
        };
        let next = current
            .checked_add(1)
            .filter(|index| *index < self.queue.tracks.len());
        let Some(index) = next else {
            // Nothing left to play: keep the last track current, but rewind
            // the seeker so Play visibly means "from the start". Skipping
            // forward mid-song lands here too, so silence the player rather
            // than showing a stopped UI over audio that keeps going.
            if let Ok(player) = self.connected_player() {
                player.stop();
            }
            self.queue.ended = true;
            self.queue.position_ms = 0;
            if let Err(error) = self.store.update_playback_position(0).await {
                send_error(&self.events, error);
            }
            let _ = self.events.send(BackendEvent::QueueEnded);
            // Late fallback: if the song outran the autoplay prefetch (or
            // none ran), this fetch resumes playback on arrival.
            self.maybe_prefetch_autoplay();
            return Ok(());
        };
        self.load_queue_track(index).await
    }

    async fn previous_track(&mut self) -> Result<()> {
        self.radio.cancel(&self.events);
        if self.queue.context.is_some() {
            return match self.connected_player() {
                Ok(player) => {
                    player.skip_previous();
                    Ok(())
                }
                Err(error) => {
                    let _ = self.events.send(BackendEvent::PlaybackSettled);
                    Err(error)
                }
            };
        }
        if let Some(index) = self.queue.index.and_then(|index| index.checked_sub(1)) {
            return self.load_queue_track(index).await;
        }
        let result = self.connected_player().map(|player| player.seek(0));
        let _ = self.events.send(BackendEvent::PlaybackSettled);
        if result.is_ok() {
            self.queue.position_ms = 0;
            if let Err(error) = self.store.update_playback_position(0).await {
                send_error(&self.events, error);
            }
        }
        result
    }

    /// Loads the queue entry at `index` and persists it as the playing track.
    async fn load_queue_track(&mut self, index: usize) -> Result<()> {
        log::info!(
            "playback: loading queue track {index} of {}: {:?}",
            self.queue.tracks.len(),
            self.queue.tracks.get(index).map(|track| &track.source_id)
        );
        let result = load_context_track(
            &self.connection.player,
            &self.queue.tracks,
            index,
            &self.events,
        )
        .await;
        if result.is_err() {
            let _ = self.events.send(BackendEvent::PlaybackSettled);
            return result;
        }
        self.commit_loaded_queue(index).await;
        result
    }

    /// The invariant after any successful queue-track load: current index,
    /// rewound position, a live (not ended) queue, a persisted snapshot,
    /// and an armed autoplay prefetch when the track is the queue's last.
    async fn commit_loaded_queue(&mut self, index: usize) {
        self.queue.index = Some(index);
        self.queue.position_ms = 0;
        self.queue.ended = false;
        if let Err(error) = self
            .store
            .set_playback_state(&self.queue.tracks, index, 0)
            .await
        {
            send_error(&self.events, error);
        }
        self.maybe_prefetch_autoplay();
    }

    async fn seek(&mut self, position_ms: u32) -> Result<()> {
        // While ended, seek() would be a no-op too; remember the position for
        // the reload that Resume performs.
        if !self.queue.ended {
            self.connected_player()
                .map(|player| player.seek(position_ms))?;
        }
        self.queue.position_ms = position_ms;
        if let Err(error) = self.store.update_playback_position(position_ms).await {
            send_error(&self.events, error);
        }
        Ok(())
    }

    async fn save_playback_position(
        &mut self,
        spotify_uri: String,
        position_ms: u32,
    ) -> Result<()> {
        let current_uri = self
            .queue
            .index
            .and_then(|index| self.queue.tracks.get(index))
            .and_then(|track| track.spotify_uri.as_deref());
        if current_uri != Some(spotify_uri.as_str()) {
            return Ok(());
        }
        self.queue.position_ms = position_ms;
        self.store.update_playback_position(position_ms).await
    }

    async fn shutdown(&mut self) {
        self.abort_account_work();
        abort_task(&mut self.session.authorization);
        abort_task(&mut self.connection.connect);
        if let Some(task) = self.session.logout.take()
            && let Err(error) = task.await
        {
            send_error(&self.events, error);
        }
        self.connection.abort_attempts();
        self.connection.disconnect();
    }

    async fn finish_connect(&mut self, connected: Finished<Result<Playback>>) {
        self.connection.connect = None;
        match connected {
            Some(Ok(Ok(player))) => {
                log::info!("playback: connected");
                self.connection
                    .adopt(player, &self.events, &self.daemon_events);
                if let Err(error) = self.store.set_playback_credentials_invalidated(false).await {
                    send_error(&self.events, error);
                }
                let _ = self.events.send(BackendEvent::PlaybackReady);
                if let Some((tracks, index)) = self.connection.pending_play.take() {
                    if let Err(error) = self.play_context(tracks, index).await {
                        send_error(&self.events, error);
                    }
                } else if let Some(spotify_uri) = self.connection.pending_context.take() {
                    if let Err(error) = self.play_spotify_context(spotify_uri).await {
                        send_error(&self.events, error);
                    }
                } else if self.connection.connect_restoring {
                    let _ = self.events.send(BackendEvent::PlaybackReconnected);
                } else {
                    // Restore the saved queue only when the daemon came up
                    // empty. A daemon that already holds a session — a Connect
                    // transfer, or another client using this device —
                    // outranks riddim's saved state; steamrolling it with a
                    // restore would yank playback away mid-track. Give the
                    // controller a moment to report the engine's current
                    // content (the connection sends GetState on connect).
                    let player = self.connection.player.clone();
                    let engine_holding = player.as_ref().map(|player| player.engine_holding_flag());
                    let tracks = self.queue.tracks.clone();
                    let index = self.queue.index;
                    let position_ms = self.queue.position_ms;
                    let events = self.events.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        if engine_holding.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                            return;
                        }
                        if let Err(error) =
                            restore_saved_playback(&player, &tracks, index, position_ms, &events)
                        {
                            send_error(&events, error);
                        }
                    });
                }
            }
            Some(Ok(Err(error))) => {
                self.connection.fail_pending_play(&error, &self.events);
                let _ = self
                    .events
                    .send(BackendEvent::PlaybackFailed(format!("{error:#}")));
            }
            Some(Err(error)) => {
                self.connection.fail_pending_play(&error, &self.events);
                send_error(&self.events, error);
            }
            None => {}
        }
        self.connection.connect_restoring = false;
    }

    async fn finish_radio(&mut self, radio: Finished<(u64, Result<Vec<Track>>)>) {
        self.radio.task = None;
        self.radio.request_id = None;
        match radio {
            Some(Ok((request_id, Ok(tracks)))) => {
                match load_context_track(&self.connection.player, &tracks, 0, &self.events).await {
                    Ok(()) => {
                        self.queue.tracks = tracks;
                        self.commit_loaded_queue(0).await;
                        let _ = self.events.send(BackendEvent::RadioStarted { request_id });
                    }
                    Err(error) => {
                        let _ = self.events.send(BackendEvent::RadioFailed {
                            request_id,
                            error: error.to_string(),
                        });
                        let _ = self.events.send(BackendEvent::PlaybackSettled);
                    }
                }
            }
            Some(Ok((request_id, Err(error)))) => {
                let _ = self.events.send(BackendEvent::RadioFailed {
                    request_id,
                    error: error.to_string(),
                });
                let _ = self.events.send(BackendEvent::PlaybackSettled);
            }
            Some(Err(error)) => send_error(&self.events, error),
            None => {}
        }
    }

    async fn finish_authorization(
        &mut self,
        authorization: Finished<(u64, Result<AuthorizationSuccess>)>,
    ) {
        self.session.authorization = None;
        match authorization {
            Some(Ok((generation, Ok(success)))) => {
                if let Err(error) = self.store.set_oauth_credentials_invalidated(false).await {
                    send_error(&self.events, error);
                }
                self.account_generation = generation;
                self.catalog_generation.store(generation, Ordering::Release);
                self.abort_account_work();
                self.catalog.seed_fingerprint(None);
                self.start_account_loads().await;
                if let Some(request) = success.playback {
                    self.connection.begin_connect(request);
                }
            }
            Some(Ok((_, Err(error)))) => {
                let _ = self
                    .events
                    .send(BackendEvent::AuthorizationFailed(error.to_string()));
            }
            Some(Err(error)) => send_error(&self.events, error),
            None => {}
        }
    }

    fn finish_logout(&mut self, logout: Finished<Result<()>>) {
        self.session.logout = None;
        match logout {
            Some(Ok(Ok(()))) => {
                let _ = self.events.send(BackendEvent::LoggedOut);
            }
            Some(Ok(Err(error))) => {
                let _ = self.events.send(BackendEvent::LoggedOut);
                send_error(&self.events, error);
            }
            Some(Err(error)) => send_error(&self.events, error),
            None => {}
        }
    }

    /// Starts the library load for the signed-in account.
    async fn start_account_loads(&mut self) {
        self.catalog.load_library(
            self.spotify.clone(),
            self.store.clone(),
            self.account_generation,
            self.catalog_generation.clone(),
            self.events.clone(),
        );
    }

    /// Stops every task tied to the signed-in account: catalog loads and
    /// radio.
    fn abort_account_work(&mut self) {
        self.catalog.abort_all();
        self.radio.cancel(&self.events);
        abort_task(&mut self.autoplay.task);
    }

    /// Drops the live playback session and forgets the queue.
    fn stop_playback_session(&mut self) {
        self.connection.pending_play = None;
        self.connection.disconnect();
        abort_task(&mut self.connection.reconnect);
        self.connection.reconnect_pending = false;
        self.queue.tracks.clear();
        self.queue.index = None;
        // A fresh session must not inherit the ended special-casing.
        self.queue.ended = false;
    }

    /// Starts a radio prefetch when the playing track is the queue's last,
    /// so autoplay can extend the queue before it runs out. The preference
    /// is read inside the task and re-checked when the result lands, so a
    /// toggle takes effect without replumbing.
    fn maybe_prefetch_autoplay(&mut self) {
        // In context mode the daemon owns the progression; a prefetch would
        // only exist to steamroll it.
        if self.queue.context.is_some() {
            return;
        }
        let Some(index) = self.queue.index else {
            return;
        };
        if index + 1 < self.queue.tracks.len() {
            return;
        }
        let Some(seed) = self.queue.tracks.get(index).cloned() else {
            return;
        };
        if self.autoplay.fruitless_seed.as_deref() == Some(seed.source_id.as_str()) {
            return;
        }
        if self.autoplay.task.is_some()
            && self.autoplay.seed_id.as_deref() == Some(seed.source_id.as_str())
        {
            return;
        }
        // Any pending fetch at this point is seeded on music the listener
        // has moved away from; its result must never touch this queue.
        abort_task(&mut self.autoplay.task);
        self.autoplay.seed_id = Some(seed.source_id.clone());
        let spotify = self.spotify.clone();
        let store = self.store.clone();
        self.autoplay.task = Some(tokio::spawn(async move {
            if !store.call(|store| store.preferences()).await?.autoplay {
                return Ok(None);
            }
            run_with_timeout(60, "Spotify autoplay radio", async {
                let seed_uri = seed
                    .spotify_uri
                    .as_deref()
                    .context("autoplay seed has no Spotify track URI")?;
                let uris = spotify.radio_track_uris(seed_uri).await?;
                spotify.resolve_playable_track_uris(&uris).await.map(Some)
            })
            .await
        }));
    }

    /// Extends the queue with a finished autoplay prefetch, and picks the
    /// music back up when the song outran the fetch.
    async fn finish_autoplay(&mut self, extended: Finished<Result<Option<Vec<Track>>>>) {
        self.autoplay.task = None;
        let seed_id = self.autoplay.seed_id.take();
        let tracks = match extended {
            Some(Ok(Ok(Some(tracks)))) => tracks,
            // The preference was off when the task looked: not a dry seed.
            Some(Ok(Ok(None))) => return,
            Some(Ok(Err(error))) => {
                log::warn!("autoplay: radio prefetch failed: {error:#}");
                self.autoplay.fruitless_seed = seed_id;
                return;
            }
            Some(Err(error)) => {
                send_error(&self.events, error);
                return;
            }
            None => return,
        };
        // The queue may have moved on while the prefetch ran; a result for
        // any other seed than the still-playing last track is stale.
        let Some(index) = self.queue.index else {
            return;
        };
        if index + 1 < self.queue.tracks.len() {
            return;
        }
        let current_seed = self
            .queue
            .tracks
            .get(index)
            .map(|track| track.source_id.as_str());
        if seed_id.as_deref() != current_seed {
            log::info!(
                "playback: autoplay prefetch stale (seed {:?}, queue on {:?})",
                seed_id,
                current_seed
            );
            return;
        }
        // The listener may have switched autoplay off while this ran.
        match self.store.call(|store| store.preferences()).await {
            Ok(preferences) if !preferences.autoplay => return,
            Ok(_) => {}
            Err(error) => {
                send_error(&self.events, error);
                return;
            }
        }
        let additions: Vec<Track> = {
            let known: HashSet<&str> = self
                .queue
                .tracks
                .iter()
                .map(|track| track.source_id.as_str())
                .collect();
            tracks
                .into_iter()
                .filter(|track| !known.contains(track.source_id.as_str()))
                .collect()
        };
        log::info!(
            "playback: autoplay extension for seed {:?}: {} new tracks",
            seed_id,
            additions.len()
        );
        if additions.is_empty() {
            // Radio had nothing new for this seed; autoplay rests here the
            // way Spotify's does when its well runs dry.
            self.autoplay.fruitless_seed = seed_id;
            return;
        }
        let original_len = self.queue.tracks.len();
        self.queue.tracks.extend(additions);
        let ended = self.queue.ended;
        if let Err(error) = self.persist_queue(index).await {
            self.queue.tracks.truncate(original_len);
            send_error(&self.events, error);
            return;
        }
        if ended {
            // The song outran the fetch: continue into the extension rather
            // than leaving playback parked on the ended state.
            if let Err(error) = self.load_queue_track(index + 1).await {
                send_error(&self.events, error);
            }
        }
    }

    fn connected_player(&self) -> Result<&Playback> {
        self.connection
            .player
            .as_ref()
            .context("Spotify playback is not connected")
    }

    /// States riddim's mixer volume on the daemon. Every fresh daemon spawns
    /// at its own default and is told nothing until a slider move, so this
    /// rides every connect and reconnect.
    fn apply_volume_to_daemon(&self, volume: f32) {
        if let Some(player) = &self.connection.player {
            player.set_volume(volume);
        }
    }

    fn configuration_is_from_environment(&self) -> bool {
        self.configuration
            .as_ref()
            .is_some_and(|configuration| configuration.source == ClientIdSource::Environment)
    }

    fn send_configuration_failed(&self, generation: u64, error: impl std::fmt::Display) {
        let _ = self.events.send(BackendEvent::SpotifyConfigurationFailed {
            generation,
            error: error.to_string(),
        });
    }
}

/// The queue as last handed to the player and saved to disk.
#[derive(Default)]
struct PlayQueue {
    tracks: Vec<Track>,
    index: Option<usize>,
    position_ms: u32,
    /// The last track finished with nothing after it. librespot sits in
    /// EndOfTrack, where play() and seek() are no-ops; only a fresh load
    /// leaves it, so Resume and Seek take different paths while this is set.
    ended: bool,
    /// The Spotify context URI the daemon is progressing through on its own,
    /// set when riddim handed over a whole playlist/album it cannot read
    /// through the Web API. Skips go to the daemon instead of the queue.
    context: Option<String>,
}

impl PlayQueue {
    fn from_snapshot(snapshot: Option<PlaybackSnapshot>) -> Self {
        match snapshot {
            Some(snapshot) => Self {
                tracks: snapshot.tracks,
                index: Some(snapshot.index),
                position_ms: snapshot.position_ms,
                ended: false,
                context: None,
            },
            None => Self::default(),
        }
    }
}

/// The sign-in and sign-out flows, at most one of each in flight.
#[derive(Default)]
struct SessionTasks {
    authorization: Option<tokio::task::JoinHandle<(u64, Result<AuthorizationSuccess>)>>,
    logout: Option<tokio::task::JoinHandle<Result<()>>>,
}

impl SessionTasks {
    fn begin_authorization(&mut self, generation: u64, spotify: Spotify, needs_playback: bool) {
        abort_task(&mut self.authorization);
        self.authorization = Some(tokio::spawn(async move {
            let result = authorize_account(spotify, needs_playback).await;
            (generation, result)
        }));
    }

    fn begin_logout(&mut self, store: BlockingStore, spotify: Spotify) {
        abort_task(&mut self.logout);
        self.logout = Some(tokio::spawn(logout_account(store, spotify)));
    }

    async fn finish_pending_logout(&mut self) {
        if let Some(task) = self.logout.take() {
            let _ = task.await;
        }
    }
}

/// The in-flight track-radio request. Starting another cancels the previous.
#[derive(Default)]
struct Radio {
    task: Option<RadioTask>,
    request_id: Option<u64>,
}

/// Prefetches a radio continuation while the queue's last track plays, so
/// autoplay can extend the queue before it runs out.
#[derive(Default)]
struct Autoplay {
    /// Resolves to None when the preference is off, so an opt-out fetch is
    /// never mistaken for a dry radio.
    task: Option<tokio::task::JoinHandle<Result<Option<Vec<Track>>>>>,
    /// The source id the in-flight (or last) fetch was seeded with.
    seed_id: Option<String>,
    /// A seed whose fetch came back dry or failed; skipped until the queue
    /// moves to a different last track, so pause/play cannot spam radio.
    fruitless_seed: Option<String>,
}

impl Radio {
    fn start(
        &mut self,
        request_id: u64,
        seed: Track,
        spotify: Spotify,
        events: &UnboundedSender<BackendEvent>,
    ) {
        self.cancel(events);
        self.request_id = Some(request_id);
        self.task = Some(tokio::spawn(async move {
            let result = tokio::time::timeout(Duration::from_secs(20), async {
                let seed_uri = seed
                    .spotify_uri
                    .as_deref()
                    .context("radio seed has no Spotify track URI")?;
                let uris = spotify.radio_track_uris(seed_uri).await?;
                let recommendations = spotify.resolve_playable_track_uris(&uris).await?;
                build_radio_context(seed, recommendations)
            })
            .await
            .unwrap_or_else(|_| Err(anyhow!("Spotify track radio timed out")));
            (request_id, result)
        }));
    }

    fn cancel(&mut self, events: &UnboundedSender<BackendEvent>) {
        abort_task(&mut self.task);
        if let Some(request_id) = self.request_id.take() {
            let _ = events.send(BackendEvent::RadioCancelled { request_id });
        }
    }
}
async fn wait_for_shutdown(shutdown: &mut tokio::sync::watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    let _ = shutdown.wait_for(|shutdown| *shutdown).await;
}

/// The in-flight catalog work. Each kind keeps only its newest request:
/// starting another aborts the previous.
#[derive(Default)]
struct CatalogFetches {
    library: Option<tokio::task::JoinHandle<()>>,
    reload: Option<tokio::task::JoinHandle<()>>,
    search: Option<tokio::task::JoinHandle<()>>,
    playlist: Option<tokio::task::JoinHandle<()>>,
    playlist_details: Option<tokio::task::JoinHandle<()>>,
    artist: Option<tokio::task::JoinHandle<()>>,
    album: Option<tokio::task::JoinHandle<()>>,
    shows: Option<tokio::task::JoinHandle<()>>,
    show: Option<tokio::task::JoinHandle<()>>,
    /// Seeded by the first full reload; lets later reloads answer Unchanged
    /// from the head probes alone.
    library_fingerprint: SharedFingerprint,
}

impl CatalogFetches {
    /// Sets what the next probe compares against: the persisted fingerprint
    /// when the cache is being served, `None` when a load must deliver contents.
    fn seed_fingerprint(&mut self, fingerprint: Option<LibraryFingerprint>) {
        set_fingerprint(&self.library_fingerprint, fingerprint);
    }

    fn load_library(
        &mut self,
        spotify: Spotify,
        store: BlockingStore,
        generation: u64,
        current_generation: Arc<AtomicU64>,
        events: UnboundedSender<BackendEvent>,
    ) {
        abort_task(&mut self.library);
        self.library = Some(spawn_library_load(
            spotify,
            store,
            generation,
            current_generation,
            events,
            self.library_fingerprint.clone(),
        ));
    }

    fn search(
        &mut self,
        spotify: Spotify,
        query: String,
        kind: SearchKind,
        respond: Reply<SearchResults>,
    ) {
        // The search page shows one tab at a time, so only the kind it is
        // showing is fetched; it asks for the other when first visited.
        Self::start(&mut self.search, respond, "Spotify search", async move {
            Ok(match kind {
                SearchKind::Tracks => SearchResults::Tracks(spotify.search_tracks(&query).await?),
                SearchKind::Playlists => {
                    SearchResults::Playlists(spotify.search_playlists(&query).await?)
                }
                SearchKind::Artists => {
                    SearchResults::Artists(spotify.search_artists(&query).await?)
                }
                SearchKind::Albums => SearchResults::Albums(spotify.search_albums(&query).await?),
                SearchKind::Podcasts => {
                    SearchResults::Podcasts(spotify.search_shows(&query).await?)
                }
            })
        });
    }

    fn playlist(&mut self, spotify: Spotify, playlist: Playlist, respond: Reply<Vec<Track>>) {
        Self::start(
            &mut self.playlist,
            respond,
            "Spotify playlist request",
            async move { spotify.playlist_tracks(&playlist.source_id).await },
        );
    }

    fn playlist_details(&mut self, spotify: Spotify, source_id: String, respond: Reply<Playlist>) {
        Self::start(
            &mut self.playlist_details,
            respond,
            "Spotify playlist details request",
            async move { spotify.playlist_details(&source_id).await },
        );
    }

    fn artist(&mut self, spotify: Spotify, source_id: String, respond: Reply<ArtistDetails>) {
        Self::start(
            &mut self.artist,
            respond,
            "Spotify artist request",
            async move { spotify.artist(&source_id).await },
        );
    }

    fn album(&mut self, spotify: Spotify, source_id: String, respond: Reply<AlbumDetails>) {
        Self::start(
            &mut self.album,
            respond,
            "Spotify album request",
            async move { spotify.album(&source_id).await },
        );
    }

    fn saved_shows(&mut self, spotify: Spotify, respond: Reply<Vec<Show>>) {
        Self::start(
            &mut self.shows,
            respond,
            "Spotify saved-shows request",
            async move { spotify.saved_shows().await },
        );
    }

    fn show(&mut self, spotify: Spotify, source_id: String, respond: Reply<ShowDetails>) {
        Self::start(
            &mut self.show,
            respond,
            "Spotify show request",
            async move { spotify.show(&source_id).await },
        );
    }

    fn start<T: Send + 'static>(
        slot: &mut Option<tokio::task::JoinHandle<()>>,
        respond: Reply<T>,
        operation: &'static str,
        request: impl Future<Output = Result<T>> + Send + 'static,
    ) {
        abort_task(slot);
        *slot = Some(tokio::spawn(async move {
            let _ =
                respond.send(run_with_timeout(CATALOG_TIMEOUT_SECONDS, operation, request).await);
        }));
    }

    fn abort_all(&mut self) {
        abort_task(&mut self.library);
        abort_task(&mut self.reload);
        abort_task(&mut self.search);
        abort_task(&mut self.playlist);
        abort_task(&mut self.playlist_details);
        abort_task(&mut self.artist);
        abort_task(&mut self.album);
        // The next account's library must not compare equal to this one's.
        self.seed_fingerprint(None);
    }
}

/// The live Spotify playback session and the tasks that keep it alive.
#[derive(Default)]
struct PlaybackConnection {
    player: Option<Playback>,
    observer: Option<tokio::task::JoinHandle<()>>,
    reconnect: Option<tokio::task::JoinHandle<Result<Playback>>>,
    connect: Option<tokio::task::JoinHandle<Result<Playback>>>,
    reconnect_pending: bool,
    /// When the daemon link was first seen down. The Soloist client reconnects
    /// on its own with backoff. The backend tears the session down only once
    /// an outage outlasts [`DISCONNECT_GRACE`], so a brief hiccup does not
    /// kill the daemon (and the audio) under it.
    disconnected_since: Option<Instant>,
    /// The connect in flight is replacing a dropped session rather than starting
    /// a fresh one, so playback must not be restored on top of it.
    connect_restoring: bool,
    /// A play requested while the session was still connecting, started as
    /// soon as it is up so the first click after launch is not lost.
    pending_play: Option<(Vec<Track>, usize)>,
    /// The same hold for a context handover (`PlaySpotifyContext`).
    pending_context: Option<String>,
}

impl PlaybackConnection {
    fn disconnect(&mut self) {
        self.disconnected_since = None;
        if let Some(player) = self.player.take() {
            player.stop();
        }
        abort_task(&mut self.observer);
    }

    fn is_connecting(&self) -> bool {
        self.player.is_none() && (self.connect.is_some() || self.reconnect.is_some())
    }

    /// Holds a play until the in-flight connection finishes, replacing any
    /// play held before it.
    fn hold_play(&mut self, tracks: Vec<Track>, index: usize) {
        log::info!("playback: holding play until the session connects");
        self.pending_context = None;
        self.pending_play = Some((tracks, index));
    }

    /// The context twin of [`Self::hold_play`].
    fn hold_context(&mut self, spotify_uri: String) {
        log::info!("playback: holding context play until the session connects");
        self.pending_play = None;
        self.pending_context = Some(spotify_uri);
    }

    /// Reports a held play as failed once the connection it waited on did.
    fn fail_pending_play(
        &mut self,
        error: &dyn std::fmt::Display,
        events: &UnboundedSender<BackendEvent>,
    ) {
        if let Some((tracks, index)) = self.pending_play.take() {
            let spotify_uri = tracks
                .get(index)
                .and_then(|track| track.spotify_uri.clone())
                .unwrap_or_default();
            let _ = events.send(BackendEvent::TrackFailed {
                spotify_uri,
                error: format!("Spotify playback is not connected: {error}"),
            });
            let _ = events.send(BackendEvent::PlaybackSettled);
        }
        if let Some(spotify_uri) = self.pending_context.take() {
            let _ = events.send(BackendEvent::TrackFailed {
                spotify_uri: spotify_uri.clone(),
                error: format!("Spotify playback is not connected: {error}"),
            });
            let _ = events.send(BackendEvent::PlaybackSettled);
        }
    }

    fn adopt(
        &mut self,
        player: Playback,
        events: &UnboundedSender<BackendEvent>,
        daemon_events: &UnboundedSender<PlaybackEvent>,
    ) {
        self.observer = Some(observe_playback(&player, events, daemon_events));
        self.player = Some(player);
        self.disconnected_since = None;
    }

    fn abort_attempts(&mut self) {
        abort_task(&mut self.reconnect);
        abort_task(&mut self.connect);
    }

    /// Replaces the current session with a fresh connection attempt.
    fn begin_connect(&mut self, _request: PlaybackConnectionRequest) {
        self.connect_restoring = self.reconnect_pending;
        self.abort_attempts();
        self.reconnect_pending = false;
        self.disconnect();
        self.connect = Some(tokio::spawn(Playback::connect()));
    }

    /// Whether the live session should be replaced: the Soloist client gave
    /// up for good, or its own reconnects have not restored the link within
    /// [`DISCONNECT_GRACE`].
    fn session_is_dead(&mut self, now: Instant) -> bool {
        let Some(player) = &self.player else {
            return false;
        };
        if !player.is_running() {
            return true;
        }
        if player.is_connected() {
            self.disconnected_since = None;
            return false;
        }
        let since = *self.disconnected_since.get_or_insert(now);
        now.saturating_duration_since(since) >= DISCONNECT_GRACE
    }

    /// Starts a reconnect attempt when the session dropped, unless one is
    /// already in flight.
    fn reconnect_if_dead(&mut self, events: &UnboundedSender<BackendEvent>) {
        let session_dropped = self.reconnect_pending || self.session_is_dead(Instant::now());
        if !session_dropped {
            return;
        }
        self.reconnect_pending = true;
        if self.reconnect.is_none() {
            log::info!("playback: connection lost, reconnecting");
            self.disconnect();
            let _ = events.send(BackendEvent::PlaybackReconnecting);
            self.reconnect = Some(tokio::spawn(async {
                tokio::time::timeout(Duration::from_secs(15), Playback::reconnect())
                    .await
                    .context("Spotify playback reconnection timed out")?
            }));
        }
    }

    fn finish_reconnect(
        &mut self,
        reconnected: Finished<Result<Playback>>,
        events: &UnboundedSender<BackendEvent>,
        daemon_events: &UnboundedSender<PlaybackEvent>,
    ) {
        self.reconnect = None;
        match reconnected {
            Some(Ok(Ok(player))) => {
                log::info!("playback: reconnected");
                self.adopt(player, events, daemon_events);
                self.reconnect_pending = false;
                let _ = events.send(BackendEvent::PlaybackReconnected);
            }
            Some(Ok(Err(error))) => {
                log::warn!("playback: reconnect attempt failed: {error}");
                self.fail_pending_play(&error, events);
                let _ = events.send(BackendEvent::PlaybackFailed(format!(
                    "Spotify playback disconnected; reconnecting: {error}"
                )));
            }
            Some(Err(error)) => send_error(events, error),
            None => {}
        }
    }
}

/// Never resolves when the slot is empty, so a `select!` arm can wait on a
/// task that may not exist.
async fn finished<T>(
    task: &mut Option<tokio::task::JoinHandle<T>>,
) -> Option<Result<T, tokio::task::JoinError>> {
    match task.as_mut() {
        Some(task) => Some(task.await),
        None => std::future::pending().await,
    }
}

/// Runs `request`, turning a timeout into an error the caller can show.
async fn run_with_timeout<T>(
    seconds: u64,
    operation: &str,
    request: impl Future<Output = Result<T>>,
) -> Result<T> {
    match tokio::time::timeout(Duration::from_secs(seconds), request).await {
        Ok(result) => result,
        // Keep `Elapsed` in the chain so the error classifies as transient.
        Err(elapsed) => Err(anyhow::Error::new(elapsed).context(format!("{operation} timed out"))),
    }
}

fn abort_task<T>(task: &mut Option<tokio::task::JoinHandle<T>>) {
    if let Some(task) = task.take() {
        task.abort();
    }
}

async fn receive_shutdown_acknowledgment(
    commands: &mut Receiver<BackendCommand>,
) -> Option<StdSender<()>> {
    while let Some(command) = commands.recv().await {
        if let BackendCommand::Shutdown { acknowledged } = command {
            return Some(acknowledged);
        }
    }
    None
}

async fn load_library(spotify: &Spotify) -> Result<(Vec<Track>, Vec<Playlist>)> {
    tokio::try_join!(spotify.liked_tracks(), spotify.playlists())
}

/// What a probed load found. `Changed` hands the caller the fingerprint to
/// commit, which must only happen once the contents are safely persisted: a
/// committed fingerprint over unpersisted contents would answer Unchanged
/// over stale data forever after.
enum ProbedLibrary {
    Unchanged,
    Changed {
        contents: (Vec<Track>, Vec<Playlist>),
        fingerprint: LibraryFingerprint,
    },
}

/// Probes the first pages first: when they and the totals match the last
/// reload, the answer is two requests instead of a full paginated walk.
async fn probe_and_load_library(
    spotify: &Spotify,
    fingerprint: &SharedFingerprint,
) -> Result<ProbedLibrary> {
    let (liked, playlists) =
        tokio::try_join!(spotify.liked_tracks_head(), spotify.playlists_head())?;
    let current = LibraryFingerprint::new(&liked, &playlists);
    let unchanged = fingerprint
        .lock()
        .expect("library fingerprint lock")
        .as_ref()
        == Some(&current);
    if unchanged {
        return Ok(ProbedLibrary::Unchanged);
    }
    let contents = load_library(spotify).await?;
    Ok(ProbedLibrary::Changed {
        contents,
        fingerprint: current,
    })
}

fn spawn_library_load(
    spotify: Spotify,
    store: BlockingStore,
    generation: u64,
    current_generation: Arc<AtomicU64>,
    events: UnboundedSender<BackendEvent>,
    fingerprint: SharedFingerprint,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let profile_load = async {
            let Ok(Ok(profile)) =
                tokio::time::timeout(Duration::from_secs(30), spotify.profile()).await
            else {
                return;
            };
            if current_generation.load(Ordering::Acquire) == generation {
                let _ = events.send(BackendEvent::ProfileLoaded {
                    generation,
                    profile,
                });
            }
        };
        let library_load = async {
            let library = tokio::time::timeout(
                Duration::from_secs(60),
                probe_and_load_library(&spotify, &fingerprint),
            )
            .await;
            if current_generation.load(Ordering::Acquire) != generation {
                return;
            }
            match library {
                // Only reachable with a persisted fingerprint seeded from the
                // cache that is already on screen.
                Ok(Ok(ProbedLibrary::Unchanged)) => {
                    log::info!("library: cache matches Spotify");
                    let _ = events.send(BackendEvent::LibraryUnchanged { generation });
                }
                Ok(Ok(ProbedLibrary::Changed {
                    contents: (liked_tracks, playlists),
                    fingerprint: probed,
                })) => {
                    match persist_library_cache(
                        &store,
                        liked_tracks,
                        playlists,
                        probed.clone(),
                        current_generation.clone(),
                        generation,
                    )
                    .await
                    {
                        Ok(Some((liked_tracks, playlists))) => {
                            log::info!(
                                "library: loaded {} liked tracks and {} playlists from Spotify",
                                liked_tracks.len(),
                                playlists.len()
                            );
                            commit_fingerprint(&fingerprint, probed);
                            let _ = events.send(BackendEvent::LibraryLoaded {
                                generation,
                                liked_tracks,
                                playlists,
                            });
                            let _ = events.send(BackendEvent::CatalogReady { generation });
                        }
                        Ok(None) => {}
                        Err(error) => {
                            let _ = events.send(BackendEvent::CatalogFailed {
                                generation,
                                error: error.to_string(),
                            });
                        }
                    }
                }
                Ok(Err(error)) => {
                    let _ = events.send(BackendEvent::CatalogFailed {
                        generation,
                        error: error.to_string(),
                    });
                }
                Err(_) => {
                    let _ = events.send(BackendEvent::CatalogFailed {
                        generation,
                        error: "Spotify library request timed out".to_owned(),
                    });
                }
            }
        };
        tokio::join!(profile_load, library_load);
    })
}

async fn persist_library_cache(
    store: &BlockingStore,
    liked_tracks: Vec<Track>,
    playlists: Vec<Playlist>,
    fingerprint: LibraryFingerprint,
    current_generation: Arc<AtomicU64>,
    generation: u64,
) -> Result<Option<(Vec<Track>, Vec<Playlist>)>> {
    store
        .replace_library_cache_if_current(
            liked_tracks,
            playlists,
            fingerprint,
            current_generation,
            generation,
        )
        .await
}

async fn authorize_account(
    mut spotify: Spotify,
    needs_playback: bool,
) -> Result<AuthorizationSuccess> {
    spotify.authorize().await?;
    let playback = needs_playback.then_some(PlaybackConnectionRequest);
    Ok(AuthorizationSuccess { playback })
}

async fn logout_account(store: BlockingStore, spotify: Spotify) -> Result<()> {
    let mut errors = Vec::new();
    for result in [
        store.set_oauth_credentials_invalidated(true).await,
        store.set_playback_credentials_invalidated(true).await,
        spotify.logout().await,
        delete_soloist_api_key().await,
        crate::soloist::clear_daemon_data(),
        store.clear_library_cache().await,
        store.clear_playback_state().await,
    ] {
        if let Err(error) = result {
            errors.push(error.to_string());
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(anyhow!("logout cleanup failed: {}", errors.join("; ")))
    }
}

fn observe_playback(
    player: &Playback,
    events: &UnboundedSender<BackendEvent>,
    daemon_events: &UnboundedSender<PlaybackEvent>,
) -> tokio::task::JoinHandle<()> {
    let Some(mut player_events) = player.events() else {
        log::error!("playback: the event stream was already taken");
        return tokio::spawn(async {});
    };
    let event_sender = events.clone();
    let daemon_sender = daemon_events.clone();
    tokio::spawn(async move {
        while let Some(event) = player_events.recv().await {
            // Mirror the raw event to the worker: it keeps its own queue
            // bookkeeping aligned with daemon-driven sessions.
            let _ = daemon_sender.send(event.clone());
            let event = match event {
                PlaybackEvent::Loading { spotify_uri } => {
                    Some(BackendEvent::Loading { spotify_uri })
                }
                PlaybackEvent::Playing {
                    spotify_uri,
                    position_ms,
                } => {
                    let _ = event_sender.send(BackendEvent::PositionChanged {
                        spotify_uri: spotify_uri.clone(),
                        position_ms,
                    });
                    Some(BackendEvent::Playing { spotify_uri })
                }
                PlaybackEvent::Paused {
                    spotify_uri,
                    position_ms,
                } => {
                    let _ = event_sender.send(BackendEvent::PositionChanged {
                        spotify_uri: spotify_uri.clone(),
                        position_ms,
                    });
                    Some(BackendEvent::Paused { spotify_uri })
                }
                PlaybackEvent::EndOfTrack { spotify_uri } => {
                    Some(BackendEvent::EndOfTrack { spotify_uri })
                }
                PlaybackEvent::OptionsChanged { options } => {
                    Some(BackendEvent::PlaybackOptionsChanged { options })
                }
                PlaybackEvent::ContextTrack { .. } => {
                    // The worker adopts the track and reports the mirrored
                    // context (playing track plus the daemon's upcoming) to
                    // the app itself; nothing to map here.
                    None
                }
                PlaybackEvent::ContextEnded { .. } => Some(BackendEvent::QueueEnded),
                // The worker mirrors the daemon's queue from this event and
                // reports it to the app itself.
                PlaybackEvent::QueueChanged { .. } => None,
                PlaybackEvent::PositionChanged {
                    spotify_uri,
                    position_ms,
                } => Some(BackendEvent::PositionChanged {
                    spotify_uri,
                    position_ms,
                }),
            };
            if let Some(event) = event {
                let _ = event_sender.send(event);
            }
        }
    })
}

async fn load_context_track(
    playback: &Option<Playback>,
    tracks: &[Track],
    index: usize,
    events: &UnboundedSender<BackendEvent>,
) -> Result<()> {
    let track = tracks
        .get(index)
        .context("playback track index is out of bounds")?;
    let spotify_uri = track
        .spotify_uri
        .as_deref()
        .context("track has no Spotify playback URI")?;
    let player = playback
        .as_ref()
        .context("Spotify playback is not connected")?;
    send_playback_context(tracks, index, events, false);
    player.load(spotify_uri, true, 0);
    Ok(())
}

fn restore_context_track(
    playback: &Option<Playback>,
    tracks: &[Track],
    index: Option<usize>,
    position_ms: u32,
    playing: bool,
    events: &UnboundedSender<BackendEvent>,
) -> Result<()> {
    let index = index.context("playback context is not available")?;
    let track = tracks
        .get(index)
        .context("playback track index is out of bounds")?;
    let spotify_uri = track
        .spotify_uri
        .as_deref()
        .context("track has no Spotify playback URI")?;
    let player = playback
        .as_ref()
        .context("Spotify playback is not connected")?;
    send_playback_context(tracks, index, events, false);
    player.load(spotify_uri, playing, position_ms);
    Ok(())
}

fn restore_saved_playback(
    playback: &Option<Playback>,
    tracks: &[Track],
    index: Option<usize>,
    position_ms: u32,
    events: &UnboundedSender<BackendEvent>,
) -> Result<()> {
    if index.is_none() {
        return Ok(());
    }
    restore_context_track(playback, tracks, index, position_ms, false, events)
}

fn send_playback_context(
    tracks: &[Track],
    index: usize,
    events: &UnboundedSender<BackendEvent>,
    daemon_owned: bool,
) {
    if let Some(current) = tracks.get(index) {
        let _ = events.send(BackendEvent::PlaybackContext {
            current: current.clone(),
            next: tracks.get(index + 1..).unwrap_or_default().to_vec(),
            daemon_owned,
        });
    }
}

/// Builds a displayable track from a daemon-reported entity. The decorations
/// are all riddim has in context mode — the Web API was never asked for the
/// context's contents — so missing fields fall back to placeholders rather
/// than dropping the track the listener is hearing.
fn track_from_soloist_entity(entity: &soloist::Entity) -> Option<Track> {
    let (kind, base) = match entity.entity_type.as_str() {
        "track" => (MediaKind::Music, "spotify:track:"),
        "episode" => (MediaKind::Episode, "spotify:episode:"),
        _ => return None,
    };
    let source_id = entity.uri.strip_prefix(base)?.to_owned();
    let decorations = &entity.decorations;
    let title = decorations
        .identity
        .as_ref()
        .and_then(|identity| identity.name.clone())
        .unwrap_or_else(|| source_id.clone());
    let artists: Vec<ArtistRef> = decorations
        .creators
        .iter()
        .filter_map(|creator| creator.entity.as_deref())
        .filter(|creator| creator.entity_type == "artist")
        .map(|creator| ArtistRef {
            name: creator
                .decorations
                .identity
                .as_ref()
                .and_then(|identity| identity.name.clone())
                .unwrap_or_else(|| "Unknown artist".into())
                .into(),
            source_id: creator
                .uri
                .strip_prefix("spotify:artist:")
                .map(str::to_owned),
            spotify_uri: (!creator.uri.is_empty()).then(|| creator.uri.clone()),
        })
        .collect();
    let album = decorations.parent.as_ref().and_then(|parent| {
        let album = parent.entity.as_deref()?;
        Some(AlbumRef {
            name: album
                .decorations
                .identity
                .as_ref()
                .and_then(|identity| identity.name.clone())
                .unwrap_or_default()
                .into(),
            source_id: album.uri.strip_prefix("spotify:album:").map(str::to_owned),
            spotify_uri: (!album.uri.is_empty()).then(|| album.uri.clone()),
            artwork_url: cover_url(&album.decorations),
        })
    });
    let album_artwork = album.as_ref().and_then(|album| album.artwork_url.clone());
    let duration_ms = decorations
        .playback
        .as_ref()
        .and_then(|playback| playback.duration_ms)
        .and_then(|duration| u32::try_from(duration).ok())
        .unwrap_or_default();
    let artist = if artists.is_empty() {
        "Unknown artist".into()
    } else {
        artists
            .iter()
            .map(|artist| artist.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
            .into()
    };
    Some(Track {
        provider: Provider::Spotify,
        source_id,
        spotify_uri: Some(entity.uri.clone()),
        isrc: None,
        title: title.into(),
        artist,
        artists,
        album: album
            .as_ref()
            .map(|album| album.name.to_string())
            .unwrap_or_default()
            .into(),
        album_ref: album.clone(),
        duration_ms,
        artwork_url: cover_url(decorations).or(album_artwork),
        kind,
        release_date: None,
    })
}

/// The best cover image in an entity's decorations, preferring sizes close to
/// what the player bar shows.
fn cover_url(decorations: &soloist::Decorations) -> Option<String> {
    let covers = &decorations.visual_identity.as_ref()?.cover;
    covers
        .iter()
        .find(|cover| cover.size == "large" || cover.size == "default")
        .or_else(|| covers.first())
        .filter(|cover| !cover.url.is_empty())
        .map(|cover| cover.url.clone())
}

fn send_error(events: &UnboundedSender<BackendEvent>, error: impl std::fmt::Display) {
    let _ = events.send(BackendEvent::Error(error.to_string()));
}

fn send_fatal_error(events: &UnboundedSender<BackendEvent>, error: impl std::fmt::Display) {
    let _ = events.send(BackendEvent::FatalError(error.to_string()));
}

fn build_radio_context(seed: Track, recommendations: Vec<Track>) -> Result<Vec<Track>> {
    let mut seen = HashSet::from([seed.source_id.clone()]);
    let recommendations = recommendations
        .into_iter()
        .filter(|track| {
            track.spotify_uri.as_deref() != seed.spotify_uri.as_deref()
                && track.is_displayable()
                && seen.insert(track.source_id.clone())
        })
        .collect::<Vec<_>>();
    if recommendations.is_empty() {
        return Err(anyhow!("Spotify track radio returned no playable tracks"));
    }
    let mut tracks = Vec::with_capacity(recommendations.len() + 1);
    tracks.push(seed);
    tracks.extend(recommendations);
    Ok(tracks)
}

/// Loads the whole local state from the store and broadcasts it, leaving the
/// pinned playlists it read in `pinned_playlists` so a history update can
/// re-broadcast them without re-reading them.
async fn send_local_state(
    store: &BlockingStore,
    events: &UnboundedSender<BackendEvent>,
    pinned_playlists: &mut Option<Vec<Playlist>>,
) {
    match store.local_state().await {
        Ok((pinned, recently_played)) => {
            *pinned_playlists = Some(pinned.clone());
            let _ = events.send(BackendEvent::LocalStateLoaded {
                pinned_playlists: pinned,
                recently_played,
            });
        }
        Err(error) => send_error(events, error),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BackendCommand, BackendEvent, BlockingStore, PlaybackConnection, build_radio_context,
        send_command, track_from_soloist_entity,
    };
    use crate::model::{MediaKind, Provider, Track};
    use crate::soloist;
    use crate::storage::Store;
    use serde_json::json;

    /// A decorated entity shaped like Soloist's documented samples, covering
    /// the fields the context-mode now-playing conversion relies on.
    fn context_entity() -> soloist::Entity {
        serde_json::from_value(json!({
            "uri": "spotify:track:2JRo0gjbX4GrCqBYdRohoo",
            "entity_type": "track",
            "decorations": {
                "identity": { "name": "My Song" },
                "visual_identity": { "cover": [
                    { "url": "https://i.scdn.co/small", "size": "small" },
                    { "url": "https://i.scdn.co/large", "size": "large" }
                ]},
                "parent": { "entity": {
                    "uri": "spotify:album:4aawyAB9vmqN3uQ7FjRGTy",
                    "entity_type": "album",
                    "decorations": { "identity": { "name": "Album Name" } }
                }},
                "creators": [ { "entity": {
                    "uri": "spotify:artist:artist-id",
                    "entity_type": "artist",
                    "decorations": { "identity": { "name": "Artist Name" } }
                }}],
                "playback": { "duration_ms": 210000 }
            }
        }))
        .unwrap()
    }

    #[test]
    fn daemon_entities_become_displayable_tracks() {
        let track = track_from_soloist_entity(&context_entity()).unwrap();
        assert_eq!(track.source_id, "2JRo0gjbX4GrCqBYdRohoo");
        assert_eq!(
            track.spotify_uri.as_deref(),
            Some("spotify:track:2JRo0gjbX4GrCqBYdRohoo")
        );
        assert_eq!(track.title.as_str(), "My Song");
        assert_eq!(track.artist.as_str(), "Artist Name");
        assert_eq!(track.album.as_str(), "Album Name");
        assert_eq!(track.duration_ms, 210_000);
        assert_eq!(track.kind, MediaKind::Music);
        assert_eq!(
            track.artwork_url.as_deref(),
            Some("https://i.scdn.co/large")
        );
        let album = track.album_ref.unwrap();
        assert_eq!(album.source_id.as_deref(), Some("4aawyAB9vmqN3uQ7FjRGTy"));
        assert_eq!(track.artists[0].source_id.as_deref(), Some("artist-id"));
    }

    #[test]
    fn daemon_episodes_become_episodes_and_unknown_entities_are_dropped() {
        let mut episode = context_entity();
        episode.uri = "spotify:episode:episode-id".to_owned();
        episode.entity_type = "episode".to_owned();
        let track = track_from_soloist_entity(&episode).unwrap();
        assert_eq!(track.kind, MediaKind::Episode);

        let mut artist = context_entity();
        artist.uri = "spotify:artist:artist-id".to_owned();
        artist.entity_type = "artist".to_owned();
        assert!(track_from_soloist_entity(&artist).is_none());

        let mut anonymous = context_entity();
        anonymous.uri = String::new();
        assert!(track_from_soloist_entity(&anonymous).is_none());
    }

    fn favorite() -> Track {
        Track {
            provider: Provider::Spotify,
            source_id: "track-id".to_owned(),
            spotify_uri: Some("spotify:track:track-id".to_owned()),
            isrc: None,
            title: "Track".into(),
            artist: "Artist".into(),
            artists: Vec::new(),
            album: "Album".into(),
            album_ref: None,
            duration_ms: 180_000,
            artwork_url: None,
            kind: MediaKind::Music,
            release_date: None,
        }
    }

    #[test]
    fn command_ingress_is_bounded_and_volume_is_coalesced() {
        let (commands, mut command_receiver) = tokio::sync::mpsc::channel(1);
        let (controls, mut control_receiver) = tokio::sync::mpsc::channel(1);
        let (volume, mut volume_receiver) = tokio::sync::watch::channel(0.5);

        assert!(send_command(
            &commands,
            &controls,
            &volume,
            BackendCommand::SetVolume(0.2)
        ));
        assert!(send_command(
            &commands,
            &controls,
            &volume,
            BackendCommand::SetVolume(0.8)
        ));
        assert_eq!(*volume_receiver.borrow_and_update(), 0.8);
        assert!(command_receiver.try_recv().is_err());

        assert!(send_command(
            &commands,
            &controls,
            &volume,
            BackendCommand::Pause
        ));
        assert!(!send_command(
            &commands,
            &controls,
            &volume,
            BackendCommand::Resume
        ));
        assert!(matches!(
            command_receiver.try_recv(),
            Ok(BackendCommand::Pause)
        ));

        assert!(send_command(
            &commands,
            &controls,
            &volume,
            BackendCommand::Logout { generation: 1 }
        ));
        assert!(matches!(
            control_receiver.try_recv(),
            Ok(BackendCommand::Logout { generation: 1 })
        ));
    }

    #[tokio::test]
    async fn blocking_store_runs_operations_off_the_async_thread() {
        let caller = std::thread::current().id();
        let store = BlockingStore::from_store(Store::in_memory().unwrap());

        let worker = store
            .call(|_| Ok(std::thread::current().id()))
            .await
            .unwrap();

        assert_ne!(worker, caller);
    }

    #[tokio::test]
    async fn cancelling_a_store_call_does_not_lose_or_reorder_the_store() {
        let store = BlockingStore::from_store(Store::in_memory().unwrap());
        let first_store = store.clone();
        let first = tokio::spawn(async move {
            first_store
                .call(|store| {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    store.set_spotify_client_id("first")
                })
                .await
        });
        tokio::task::yield_now().await;
        first.abort();

        store
            .call(|store| store.set_spotify_client_id("second"))
            .await
            .unwrap();
        let client_id = store.call(|store| store.spotify_client_id()).await.unwrap();

        assert_eq!(client_id.as_deref(), Some("second"));
    }

    #[test]
    fn radio_context_starts_with_seed_and_deduplicates_recommendations() {
        let seed = favorite();
        let mut recommendation = favorite();
        recommendation.source_id = "recommendation".to_owned();
        recommendation.spotify_uri = Some("spotify:track:recommendation".to_owned());
        recommendation.title = "Recommendation".into();

        let tracks = build_radio_context(
            seed.clone(),
            vec![seed.clone(), recommendation.clone(), recommendation.clone()],
        )
        .unwrap();

        assert_eq!(tracks, vec![seed, recommendation]);
    }

    #[test]
    fn radio_context_rejects_an_empty_recommendation_set() {
        let seed = favorite();

        assert!(build_radio_context(seed.clone(), vec![seed]).is_err());
    }

    #[tokio::test]
    async fn play_is_held_only_while_the_session_is_connecting() {
        let mut connection = PlaybackConnection::default();
        assert!(!connection.is_connecting());

        connection.connect = Some(tokio::spawn(std::future::pending()));
        assert!(connection.is_connecting());
        connection.hold_play(vec![favorite()], 0);
        assert!(connection.pending_play.is_some());

        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
        connection.fail_pending_play(&"no network", &events);
        assert!(connection.pending_play.is_none());
        assert!(matches!(
            received.try_recv(),
            Ok(BackendEvent::TrackFailed { spotify_uri, .. }) if spotify_uri == "spotify:track:track-id"
        ));
        assert!(matches!(
            received.try_recv(),
            Ok(BackendEvent::PlaybackSettled)
        ));
        connection.abort_attempts();
    }
}
