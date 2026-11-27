use super::*;

/// Debounce between revalidations, so rapid window switches coalesce. Short
/// on purpose: a revalidation is a two-request head probe unless something
/// changed, and Spotify's rate limit is a rolling 30-second window. Wall
/// clock rather than `Instant`, which stops while the machine sleeps.
const REVALIDATION_DEBOUNCE: Duration = Duration::from_secs(30);

/// Everything Riddim knows about the listener's music: what Spotify holds for
/// the account, and what Riddim keeps locally about it.
///
/// Owned by the services global so a window can be rebuilt without refetching.
pub(super) struct Library {
    backend: BackendHandle,
    liked_tracks: Arc<[model::Track]>,
    playlists: Arc<[model::Playlist]>,
    loaded: bool,
    pinned_playlists: Arc<[model::Playlist]>,
    recently_played: Arc<[model::Track]>,
    local_loaded: bool,
    reload: Option<gpui_kit::Task<()>>,
    /// The backend is revalidating the cached contents it served at boot.
    boot_refreshing: bool,
    /// When the contents last arrived, so returning to the window repeatedly
    /// does not refetch the whole library every time.
    refreshed_at: Option<SystemTime>,
}

/// Raised when fresh contents arrived, so stale failures can be cleared.
pub(super) struct LibraryLoaded;

impl EventEmitter<LibraryLoaded> for Library {}

/// The listener took a track out of Liked Songs, which they may want to undo.
pub(super) struct TrackUnliked(pub(super) model::Track);

impl EventEmitter<TrackUnliked> for Library {}

impl Library {
    pub(super) fn new(backend: BackendHandle) -> Self {
        Self {
            backend,
            liked_tracks: Arc::default(),
            playlists: Arc::default(),
            loaded: false,
            pinned_playlists: Arc::default(),
            recently_played: Arc::default(),
            local_loaded: false,
            reload: None,
            boot_refreshing: false,
            refreshed_at: None,
        }
    }

    pub(super) fn reloading(&self) -> bool {
        self.reload.is_some() || self.boot_refreshing
    }

    /// Refetches the library, leaving the current contents visible until the
    /// answer arrives. Does nothing when one is already running; the backend
    /// additionally answers Unchanged while the boot load owns the first
    /// fetch, so this cannot race it into a doubled walk.
    pub(super) fn revalidate(&mut self, cx: &mut Context<Self>) {
        let fresh = self.refreshed_at.is_some_and(|refreshed_at| {
            refreshed_at
                .elapsed()
                .is_ok_and(|elapsed| elapsed < REVALIDATION_DEBOUNCE)
        });
        if self.reload.is_some() || fresh {
            return;
        }
        let (respond, reply) = tokio::sync::oneshot::channel();
        if !self.backend.send(BackendCommand::ReloadLibrary { respond }) {
            return;
        }
        self.reload = Some(cx.spawn(async move |this, cx| {
            let contents = reply.await;
            let _ = this.update(cx, |library, cx| {
                library.reload = None;
                match contents {
                    Ok(Ok(LibraryReload::Fresh((liked_tracks, playlists)))) => {
                        library.liked_tracks = liked_tracks.into();
                        library.playlists = playlists.into();
                        library.loaded = true;
                        library.refreshed_at = Some(SystemTime::now());
                        cx.emit(LibraryLoaded);
                    }
                    // The head probes matched: the contents on screen are the
                    // contents on Spotify.
                    Ok(Ok(LibraryReload::Unchanged)) => {
                        library.refreshed_at = Some(SystemTime::now());
                    }
                    Ok(Err(error)) => match spotify::classify_error(&error) {
                        // The gate holds automatic refreshes back; the next
                        // timer or activation retries after the cooldown.
                        spotify::ErrorKind::RateLimited { .. } => {
                            log::info!("library: rate limited; refresh deferred")
                        }
                        _ => log::warn!("library: refresh failed: {error:#}"),
                    },
                    Err(_) => log::warn!("library: backend stopped before answering"),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn liked_tracks(&self) -> &Arc<[model::Track]> {
        &self.liked_tracks
    }

    pub(super) fn playlists(&self) -> &Arc<[model::Playlist]> {
        &self.playlists
    }

    pub(super) fn loaded(&self) -> bool {
        self.loaded
    }

    pub(super) fn pinned_playlists(&self) -> &Arc<[model::Playlist]> {
        &self.pinned_playlists
    }

    pub(super) fn recently_played(&self) -> &Arc<[model::Track]> {
        &self.recently_played
    }

    pub(super) fn local_loaded(&self) -> bool {
        self.local_loaded
    }

    pub(super) fn is_playlist_pinned(&self, playlist: &model::Playlist) -> bool {
        self.pinned_playlists.iter().any(|candidate| {
            candidate.provider == playlist.provider && candidate.source_id == playlist.source_id
        })
    }

    /// Whether the last walk carried `source_id` — for a playlist, that the
    /// signed-in user follows it. The walk carries followed and owned alike,
    /// so ownership is for the caller to discount.
    pub(super) fn contains_playlist(&self, source_id: &str) -> bool {
        self.playlists
            .iter()
            .any(|playlist| playlist.source_id == source_id)
    }

    /// Marks the catalog as settled without contents, for when the fetch failed.
    pub(super) fn mark_loaded(&mut self, cx: &mut Context<Self>) {
        self.loaded = true;
        self.boot_refreshing = false;
        cx.notify();
    }

    /// Forces the next `revalidate` past its debounce, for when something the
    /// listener just did (a new playlist, say) made the catalog stale on
    /// Spotify's side and no head probe could know it.
    pub(super) fn invalidate(&mut self) {
        self.refreshed_at = None;
    }

    pub(super) fn set_playlist_pinned(
        &mut self,
        playlist: model::Playlist,
        pinned: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        cx.notify();
        self.backend
            .send(BackendCommand::SetPlaylistPinned { playlist, pinned })
    }

    /// Whether the account has the track in its Liked Songs.
    pub(super) fn is_track_liked(&self, track: &model::Track) -> bool {
        self.liked_tracks
            .iter()
            .any(|liked| liked.provider == track.provider && liked.source_id == track.source_id)
    }

    /// Toggles a track's Liked Songs membership. The heart answers
    /// immediately; the write's settled event (`TrackLiked`) re-applies or
    /// reverts, so this stays the truth between clicks.
    pub(super) fn set_track_liked(
        &mut self,
        track: model::Track,
        liked: bool,
        cx: &mut Context<Self>,
    ) {
        if liked == self.is_track_liked(&track) {
            return;
        }
        self.apply_track_liked(track.clone(), liked);
        cx.notify();
        if !liked {
            cx.emit(TrackUnliked(track.clone()));
        }
        self.backend
            .send(BackendCommand::SetTrackLiked { track, liked });
    }

    fn apply_track_liked(&mut self, track: model::Track, liked: bool) {
        if liked == self.is_track_liked(&track) {
            return;
        }
        if liked {
            // Spotify orders me/tracks most-recent-first.
            let mut updated = vec![track];
            updated.extend(self.liked_tracks.iter().cloned());
            self.liked_tracks = updated.into();
        } else {
            let source_id = track.source_id;
            self.liked_tracks = self
                .liked_tracks
                .iter()
                .filter(|liked| liked.source_id != source_id)
                .cloned()
                .collect();
        }
    }

    /// Forgets the account's catalog. Locally-owned state stays: it is not tied
    /// to the Spotify account and the backend re-sends it regardless.
    pub(super) fn clear(&mut self, cx: &mut Context<Self>) {
        self.reload = None;
        self.boot_refreshing = false;
        self.refreshed_at = None;
        self.liked_tracks = Arc::default();
        self.playlists = Arc::default();
        self.loaded = false;
        cx.notify();
    }

    /// Applies the library half of a backend event, returning the event when the
    /// surrounding app still has its own work to do for it.
    pub(super) fn handle_backend_event(
        &mut self,
        event: BackendEvent,
        generation: u64,
        cx: &mut Context<Self>,
    ) -> Option<BackendEvent> {
        match event {
            BackendEvent::LibraryLoaded {
                generation: loaded_generation,
                liked_tracks,
                playlists,
            } => {
                if loaded_generation == generation {
                    self.liked_tracks = liked_tracks.into();
                    self.playlists = playlists.into();
                    self.loaded = true;
                    self.boot_refreshing = false;
                    self.refreshed_at = Some(SystemTime::now());
                    cx.emit(LibraryLoaded);
                }
            }
            // The cache is the library until Spotify says otherwise: usable,
            // shown as refreshing until the boot revalidation answers.
            BackendEvent::CachedLibrary {
                generation: cached_generation,
                liked_tracks,
                playlists,
            } => {
                if cached_generation == generation {
                    self.liked_tracks = liked_tracks.into();
                    self.playlists = playlists.into();
                    self.loaded = true;
                    self.boot_refreshing = true;
                    cx.emit(LibraryLoaded);
                }
            }
            BackendEvent::LibraryUnchanged {
                generation: unchanged_generation,
            } => {
                if unchanged_generation == generation {
                    self.boot_refreshing = false;
                    self.refreshed_at = Some(SystemTime::now());
                }
            }
            BackendEvent::LocalStateLoaded {
                pinned_playlists,
                recently_played,
                ..
            } => {
                self.pinned_playlists = pinned_playlists.into();
                self.recently_played = recently_played.into();
                self.local_loaded = true;
                cx.emit(LibraryLoaded);
            }
            BackendEvent::TrackLiked { track, liked } => {
                self.apply_track_liked(track, liked);
            }
            event => return Some(event),
        }
        cx.notify();
        None
    }
}
