use super::*;
use crate::backend::SearchKind as ResultKind;
use gpui_kit::TestSupportExt as _;

use page::PageEvent;
use track_list::{PlaylistList, ResultItem, ResultList, TrackList};

/// Sends `command` and hands back the reply channel to await.
///
/// Dropping the returned future is what cancels the request: the page holds it
/// in a `Task`, so starting a new request drops the previous one and its answer
/// is discarded rather than overwriting fresher state.
pub(super) fn request<T, C>(
    backend: &BackendHandle,
    command: C,
) -> impl Future<Output = Result<T, SharedString>> + use<T, C>
where
    T: Send + 'static,
    C: FnOnce(Reply<T>) -> BackendCommand,
{
    let (respond, reply) = tokio::sync::oneshot::channel();
    let sent = backend.send(command(respond));
    async move {
        if !sent {
            return Err(SharedString::new_static(BACKEND_UNAVAILABLE));
        }
        match reply.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(format!("{error:#}").into()),
            Err(_) => Err(SharedString::new_static(
                "Riddim backend stopped before answering",
            )),
        }
    }
}

/// The fetch lifecycle the artist, album and show pages share: the request
/// in flight, whether anything has been shown yet, the last error, and when
/// the shown copy was fetched, so reopening it within the stale window skips
/// the refetch.
#[derive(Default)]
struct DetailFetch {
    request: Option<gpui_kit::Task<()>>,
    loaded: bool,
    error: Option<SharedString>,
    loaded_at: Option<SystemTime>,
}

impl DetailFetch {
    /// Prepares to show an item. `same` says whether it is the one already
    /// on screen. Returns whether a fetch should start: always for a new item,
    /// and for the same one only when its copy has gone stale and no fetch is
    /// already running. Reopening after a failure shows the loading state
    /// again rather than the old error.
    fn begin(&mut self, same: bool) -> bool {
        let retrying_failure = same && self.error.is_some();
        let should_fetch =
            !same || (self.request.is_none() && !catalog_data_is_fresh(self.loaded_at));
        self.error = None;
        if !same {
            self.loaded = false;
            self.loaded_at = None;
        } else if retrying_failure {
            self.loaded = false;
        }
        should_fetch
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Awaits a detail fetch and applies it to the page: `apply` stores the data
/// on success. A failure becomes the page's error only when nothing was shown
/// yet, so a failed background refresh keeps the copy on screen. The caller
/// keeps the returned task in [`DetailFetch::request`], and dropping it
/// cancels the fetch.
fn spawn_detail_fetch<P, T>(
    reply: impl Future<Output = Result<T, SharedString>> + 'static,
    fetch: fn(&mut P) -> &mut DetailFetch,
    apply: impl FnOnce(&mut P, T) + 'static,
    cx: &mut Context<P>,
) -> gpui_kit::Task<()>
where
    P: EventEmitter<PageEvent> + 'static,
    T: 'static,
{
    cx.spawn(async move |this, cx| {
        let result = reply.await;
        let _ = this.update(cx, |page, cx| {
            let state = fetch(page);
            state.request = None;
            match result {
                Ok(value) => {
                    state.loaded = true;
                    state.error = None;
                    state.loaded_at = Some(SystemTime::now());
                    apply(page, value);
                    cx.emit(PageEvent::Loaded);
                }
                Err(error) => {
                    if !state.loaded {
                        state.loaded = true;
                        state.error = Some(error.clone());
                    }
                    cx.emit(PageEvent::Failed(error));
                }
            }
            cx.notify();
        });
    })
}

/// Starts `tracks` from the top, if there is anything to play.
fn play_from_top<P>(
    player: &Entity<player::Player>,
    tracks: &Arc<[model::Track]>,
    cx: &mut Context<P>,
) {
    if tracks.is_empty() {
        return;
    }
    let tracks = tracks.to_vec();
    player.update(cx, |player, cx| player.play_context(tracks, 0, cx));
}

/// The tab index of `kind`, keying the per-kind search state.
fn search_slot(kind: SearchKind) -> usize {
    match kind {
        SearchKind::Tracks => 0,
        SearchKind::Playlists => 1,
        SearchKind::Artists => 2,
        SearchKind::Albums => 3,
        SearchKind::Podcasts => 4,
    }
}

impl SearchKind {
    const ALL: [Self; 5] = [
        Self::Tracks,
        Self::Artists,
        Self::Albums,
        Self::Playlists,
        Self::Podcasts,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Tracks => "Songs",
            Self::Playlists => "Playlists",
            Self::Artists => "Artists",
            Self::Albums => "Albums",
            Self::Podcasts => "Podcasts",
        }
    }

    fn tab_id(self) -> &'static str {
        match self {
            Self::Tracks => "tab-tracks",
            Self::Playlists => "tab-playlists",
            Self::Artists => "tab-artists",
            Self::Albums => "tab-albums",
            Self::Podcasts => "tab-podcasts",
        }
    }

    fn nothing_found(self) -> &'static str {
        match self {
            Self::Tracks => "No songs found",
            Self::Playlists => "No playlists found",
            Self::Artists => "No artists found",
            Self::Albums => "No albums found",
            Self::Podcasts => "No podcasts found",
        }
    }

    fn backend(self) -> ResultKind {
        match self {
            Self::Tracks => ResultKind::Tracks,
            Self::Playlists => ResultKind::Playlists,
            Self::Artists => ResultKind::Artists,
            Self::Albums => ResultKind::Albums,
            Self::Podcasts => ResultKind::Podcasts,
        }
    }
}

/// Search results for the current query.
pub(super) struct SearchPage {
    backend: BackendHandle,
    query: String,
    /// The query the current results answer, keying the result lists so a
    /// new search starts back at the top.
    results_query: String,
    kind: SearchKind,
    tracks: Arc<[model::Track]>,
    playlists: Arc<[model::Playlist]>,
    /// Artists, albums, and podcasts, by [`search_slot`]. The track and
    /// playlist slots stay empty.
    entities: [Arc<[ResultItem]>; 5],
    /// Whether each kind has results for `results_query`. A tab loads
    /// lazily the first time the listener switches to it.
    loaded: [bool; 5],
    /// The kind with a search in flight, if any.
    searching: Option<SearchKind>,
    error: Option<SharedString>,
    request: Option<gpui_kit::Task<()>>,
    track_list: Entity<TrackList>,
    playlist_list: Entity<PlaylistList>,
    result_list: Entity<ResultList>,
    _list_subscriptions: [Subscription; 3],
}

impl EventEmitter<PageEvent> for SearchPage {}

impl SearchPage {
    pub(super) fn new(backend: BackendHandle, cx: &mut Context<Self>) -> Self {
        let track_list = cx.new(TrackList::new);
        let playlist_list = cx.new(PlaylistList::new);
        let result_list = cx.new(|cx| ResultList::new(cx));
        Self {
            backend,
            query: String::new(),
            results_query: String::new(),
            kind: SearchKind::Tracks,
            tracks: Arc::default(),
            playlists: Arc::default(),
            entities: Default::default(),
            loaded: [false; 5],
            searching: None,
            error: None,
            request: None,
            _list_subscriptions: [
                page::forward(&track_list, cx),
                page::forward(&playlist_list, cx),
                page::forward(&result_list, cx),
            ],
            track_list,
            playlist_list,
            result_list,
        }
    }

    pub(super) fn set_query(&mut self, query: String, cx: &mut Context<Self>) {
        self.query = query;
        cx.notify();
    }

    /// The typed query, trimmed, for deciding whether a search is worth
    /// running as the listener types.
    pub(super) fn pending_query(&self) -> &str {
        self.query.trim()
    }

    pub(super) fn set_kind(&mut self, kind: SearchKind, cx: &mut Context<Self>) {
        self.kind = kind;
        // A tab loads lazily: the first visit after a search fetches it.
        // Re-clicking a tab whose fetch failed tries again, since a failed
        // kind never counts as loaded.
        if !self.loaded[search_slot(kind)]
            && self.searching != Some(kind)
            && !self.results_query.is_empty()
        {
            let query = self.results_query.clone();
            self.search_kind(kind, query, cx);
        }
        cx.notify();
    }

    /// Runs the trimmed query, reporting whether there was one to run. The
    /// query already showing, or already on its way, is not fetched again.
    pub(super) fn submit(&mut self, cx: &mut Context<Self>) -> bool {
        let query = self.query.trim().to_owned();
        if query.is_empty() {
            return false;
        }
        let slot = search_slot(self.kind);
        if query == self.results_query
            && self.error.is_none()
            && (self.loaded[slot] || self.searching == Some(self.kind))
        {
            return true;
        }
        self.loaded = [false; 5];
        self.error = None;
        // The old results answer a query that is no longer showing, and the
        // other kinds load lazily, so drop them all.
        self.tracks = Arc::default();
        self.playlists = Arc::default();
        self.entities = Default::default();
        self.results_query = query.clone();
        self.search_kind(self.kind, query, cx);
        cx.notify();
        true
    }

    /// Searches the current query again, after a failure.
    fn retry(&mut self, cx: &mut Context<Self>) {
        if self.results_query.is_empty() {
            return;
        }
        self.error = None;
        let query = self.results_query.clone();
        self.search_kind(self.kind, query, cx);
        cx.notify();
    }

    /// Fetches `kind` for `query`, replacing any search still in flight. The
    /// reply only updates the kind it fetched.
    fn search_kind(&mut self, kind: SearchKind, query: String, cx: &mut Context<Self>) {
        self.searching = Some(kind);
        let reply = request(&self.backend, move |respond| {
            BackendCommand::SearchCatalog {
                query,
                kind: kind.backend(),
                respond,
            }
        });
        self.request = Some(cx.spawn(async move |this, cx| {
            let result = reply.await;
            let _ = this.update(cx, |page, cx| {
                page.request = None;
                page.searching = None;
                match result {
                    Ok(results) => {
                        page.loaded[search_slot(kind)] = true;
                        page.store(results);
                        page.error = None;
                        cx.emit(PageEvent::Loaded);
                    }
                    Err(error) => {
                        page.error = Some(error.clone());
                        cx.emit(PageEvent::Failed(error));
                    }
                }
                cx.notify();
            });
        }));
    }

    fn store(&mut self, results: crate::backend::SearchResults) {
        use crate::backend::SearchResults;
        match results {
            SearchResults::Tracks(tracks) => self.tracks = tracks.into(),
            SearchResults::Playlists(playlists) => self.playlists = playlists.into(),
            SearchResults::Artists(artists) => {
                self.entities[search_slot(SearchKind::Artists)] =
                    artists.into_iter().map(ResultItem::artist).collect();
            }
            SearchResults::Albums(albums) => {
                self.entities[search_slot(SearchKind::Albums)] =
                    albums.into_iter().map(ResultItem::album).collect();
            }
            SearchResults::Podcasts(shows) => {
                self.entities[search_slot(SearchKind::Podcasts)] =
                    shows.into_iter().map(ResultItem::podcast).collect();
            }
        }
    }

    /// Takes down any open row menu, for a route change no click drove.
    pub(super) fn close_menus(&mut self, cx: &mut Context<Self>) {
        self.track_list.update(cx, |list, cx| list.close_menu(cx));
    }

    pub(super) fn clear(&mut self, cx: &mut Context<Self>) {
        self.request = None;
        self.results_query.clear();
        self.tracks = Arc::default();
        self.playlists = Arc::default();
        self.entities = Default::default();
        self.loaded = [false; 5];
        self.searching = None;
        self.error = None;
        cx.notify();
    }
}

/// The tracks of one Spotify playlist.
pub(super) struct PlaylistPage {
    backend: BackendHandle,
    selected: Option<model::Playlist>,
    tracks: Arc<[model::Track]>,
    loaded: bool,
    error: Option<SharedString>,
    request: Option<gpui_kit::Task<()>>,
    session: Entity<session::Session>,
    library: Entity<library::Library>,
    player: Entity<player::Player>,
    image_cache: Entity<image_cache::BoundedImageCache>,
    track_list: Entity<TrackList>,
    _list_subscription: Subscription,
}

impl EventEmitter<PageEvent> for PlaylistPage {}

impl PlaylistPage {
    pub(super) fn new(backend: BackendHandle, cx: &mut Context<Self>) -> Self {
        let track_list = cx.new(TrackList::new);
        Self {
            backend,
            selected: None,
            tracks: Arc::default(),
            loaded: false,
            error: None,
            request: None,
            session: services::AppServices::session(cx),
            library: services::AppServices::library(cx),
            player: services::AppServices::player(cx),
            image_cache: services::AppServices::image_cache(cx),
            // The page answers its own playlist edits — they need its
            // backend, selection and track copy — and bubbles the rest up.
            _list_subscription: cx.subscribe(&track_list, |this, _, event: &PageEvent, cx| {
                match event {
                    PageEvent::RemoveFromPlaylist(index) => this.remove_from_playlist(*index, cx),
                    PageEvent::MovePlaylistTrack { index, up } => {
                        this.move_playlist_track(*index, *up, cx);
                    }
                    event => cx.emit(event.clone()),
                }
            }),
            track_list,
        }
    }

    /// Whether the signed-in user may edit the playlist on show: theirs on
    /// Spotify, identified by id because display names lie.
    fn editable(&self, cx: &App) -> bool {
        let user_id = self
            .session
            .read(cx)
            .profile()
            .and_then(|profile| profile.user_id.clone());
        self.selected.as_ref().is_some_and(|playlist| {
            playlist.provider == model::Provider::Spotify
                && playlist
                    .owner_id
                    .as_ref()
                    .is_some_and(|owner| Some(owner) == user_id.as_ref())
        })
    }

    /// Whether the header should offer following the playlist on show:
    /// Spotify's, and not one the user owns — their own are always in the
    /// library, so the toggle would have nothing to say.
    fn followable(&self, cx: &App) -> bool {
        self.selected.as_ref().is_some_and(|playlist| {
            playlist.provider == model::Provider::Spotify && !self.editable(cx)
        })
    }

    /// Whether the library's last walk carried the playlist on show — the
    /// followed state, owned or not.
    fn followed(&self, cx: &App) -> bool {
        self.selected
            .as_ref()
            .is_some_and(|playlist| self.library.read(cx).contains_playlist(&playlist.source_id))
    }

    /// Follows or unfollows the playlist on show — Spotify's save-to-library
    /// folded into the Library API. The revalidation walk then settles the
    /// new state into the sidebar and this header; nothing flips before the
    /// write is confirmed.
    fn set_playlist_followed(&mut self, followed: bool, cx: &mut Context<Self>) {
        let Some(playlist) = self.selected.clone() else {
            return;
        };
        let source_id = playlist.source_id.clone();
        let reply = request(&self.backend, move |respond| {
            BackendCommand::SetPlaylistFollowed {
                source_id,
                followed,
                respond,
            }
        });
        cx.spawn(async move |this, cx| {
            let outcome = reply.await;
            let _ = this.update(cx, |page, cx| match outcome {
                Ok(()) => page.refresh_library(cx),
                Err(error) => cx.emit(PageEvent::Failed(error)),
            });
        })
        .detach();
    }

    /// Takes `index` out of the shown playlist, everywhere its uri occurs
    /// (Spotify's removal is by uri, so duplicates leave together).
    fn remove_from_playlist(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(playlist) = self.selected.clone() else {
            return;
        };
        let Some(track) = self.tracks.get(index) else {
            return;
        };
        let Some(uri) = track.spotify_uri.clone() else {
            return;
        };
        let edit_uri = uri.clone();
        let source_id = playlist.source_id.clone();
        let reply = request(&self.backend, |respond| {
            BackendCommand::RemoveFromPlaylist {
                source_id,
                uri,
                respond,
            }
        });
        cx.spawn(async move |this, cx| {
            let outcome = reply.await;
            let _ = this.update(cx, |page, cx| match outcome {
                Ok(()) => {
                    page.apply_track_edit(cx, |tracks| {
                        tracks.retain(|track| track.spotify_uri.as_ref() != Some(&edit_uri));
                    });
                    page.refresh_library(cx);
                }
                Err(error) => cx.emit(PageEvent::Failed(error)),
            });
        })
        .detach();
    }

    /// Moves the row at `index` one place. Spotify's reorder is index
    /// arithmetic: up swaps with the row before it, down with the row
    /// after the next — insert-before `index - 1` and `index + 2`.
    fn move_playlist_track(&mut self, index: usize, up: bool, cx: &mut Context<Self>) {
        let Some(playlist) = self.selected.clone() else {
            return;
        };
        if up && index == 0 {
            return;
        }
        if !up && index + 1 >= self.tracks.len() {
            return;
        }
        let insert_before = if up { index - 1 } else { index + 2 };
        let source_id = playlist.source_id.clone();
        let reply = request(&self.backend, move |respond| {
            BackendCommand::ReorderPlaylistTrack {
                source_id,
                range_start: index,
                insert_before,
                respond,
            }
        });
        cx.spawn(async move |this, cx| {
            let outcome = reply.await;
            let _ = this.update(cx, |page, cx| match outcome {
                Ok(()) => {
                    page.apply_track_edit(cx, |tracks| {
                        let item = tracks.remove(index);
                        tracks.insert(if up { index - 1 } else { index + 1 }, item);
                    });
                    page.refresh_library(cx);
                }
                Err(error) => cx.emit(PageEvent::Failed(error)),
            });
        })
        .detach();
    }

    /// Applies an edit to the page's own copy of the playlist and redraws
    /// with it; the next revalidation reconciles any deeper disagreement.
    fn apply_track_edit(
        &mut self,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut Vec<model::Track>),
    ) {
        let mut tracks = self.tracks.to_vec();
        edit(&mut tracks);
        self.tracks = tracks.into();
        cx.notify();
    }

    /// Sends the library into a revalidation walk, so the sidebar and this
    /// page's header catch up with a finished write — counts, names, and
    /// the followed set alike.
    fn refresh_library(&mut self, cx: &mut Context<Self>) {
        self.library.update(cx, |library, cx| {
            library.invalidate();
            library.revalidate(cx);
        });
        cx.notify();
    }

    /// Test support: plants the track list a backend reply would have
    /// delivered, since the isolated test backend never answers the page's
    /// fetch. Cancels the pending fetch, so the dropped reply cannot reach
    /// the page as an error, and renders as if loaded.
    #[cfg(test)]
    pub(super) fn plant_tracks_for_test(
        &mut self,
        tracks: Vec<model::Track>,
        cx: &mut Context<Self>,
    ) {
        self.request = None;
        self.tracks = tracks.into();
        self.loaded = true;
        self.error = None;
        cx.notify();
    }

    /// Takes down any open row menu, for a route change no click drove.
    pub(super) fn close_menus(&mut self, cx: &mut Context<Self>) {
        self.track_list.update(cx, |list, cx| list.close_menu(cx));
    }

    /// Starts the page's contents from the top, if there is anything to play.
    /// When the contents could not be loaded — Spotify's Development Mode
    /// restriction keeps followed playlists unreadable through the Web API —
    /// the whole playlist is handed to the playback daemon instead, which
    /// resolves it through its own Connect session.
    pub(super) fn play(&mut self, tracks: &Arc<[model::Track]>, cx: &mut Context<Self>) {
        if !tracks.is_empty() {
            let tracks = tracks.to_vec();
            self.player
                .update(cx, |player, cx| player.play_context(tracks, 0, cx));
            return;
        }
        let restricted = self
            .selected
            .as_ref()
            .filter(|_| self.error.is_some())
            .filter(|playlist| playlist.provider == model::Provider::Spotify)
            .map(|playlist| format!("spotify:playlist:{}", playlist.source_id));
        if let Some(spotify_uri) = restricted {
            self.player.update(cx, |player, cx| {
                player.play_spotify_context(spotify_uri, cx)
            });
        }
    }

    pub(super) fn open(&mut self, playlist: model::Playlist, cx: &mut Context<Self>) {
        self.selected = Some(playlist.clone());
        self.tracks = Arc::default();
        self.loaded = false;
        self.error = None;
        let reply = request(&self.backend, |respond| BackendCommand::LoadPlaylist {
            playlist,
            respond,
        });
        self.request = Some(cx.spawn(async move |this, cx| {
            let result = reply.await;
            let _ = this.update(cx, |page, cx| {
                page.request = None;
                page.loaded = true;
                match result {
                    Ok(tracks) => {
                        page.tracks = tracks.into();
                        page.error = None;
                        cx.emit(PageEvent::Loaded);
                    }
                    Err(error) => {
                        page.error = Some(error.clone());
                        cx.emit(PageEvent::Failed(error));
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn clear(&mut self, cx: &mut Context<Self>) {
        self.request = None;
        self.selected = None;
        self.tracks = Arc::default();
        self.loaded = false;
        self.error = None;
        cx.notify();
    }
}

/// One artist, their popular tracks and their discography.
pub(super) struct ArtistPage {
    backend: BackendHandle,
    reference: Option<model::ArtistRef>,
    artist: Option<model::Artist>,
    tracks: Arc<[model::Track]>,
    albums: Arc<[model::Album]>,
    section: ArtistSection,
    fetch: DetailFetch,
    image_cache: Entity<image_cache::BoundedImageCache>,
    track_list: Entity<TrackList>,
    _list_subscription: Subscription,
}

impl EventEmitter<PageEvent> for ArtistPage {}

impl ArtistPage {
    pub(super) fn new(backend: BackendHandle, cx: &mut Context<Self>) -> Self {
        let track_list = cx.new(TrackList::new);
        Self {
            backend,
            reference: None,
            artist: None,
            tracks: Arc::default(),
            albums: Arc::default(),
            section: ArtistSection::Popular,
            fetch: DetailFetch::default(),
            image_cache: services::AppServices::image_cache(cx),
            _list_subscription: page::forward(&track_list, cx),
            track_list,
        }
    }

    pub(super) fn set_section(&mut self, section: ArtistSection, cx: &mut Context<Self>) {
        self.section = section;
        cx.notify();
    }

    /// Takes down any open row menu, for a route change no click drove.
    pub(super) fn close_menus(&mut self, cx: &mut Context<Self>) {
        self.track_list.update(cx, |list, cx| list.close_menu(cx));
    }

    /// Shows `artist`, refetching unless the cached copy is still fresh.
    /// Reports whether this is a different artist than the one already shown.
    pub(super) fn open(&mut self, artist: model::ArtistRef, cx: &mut Context<Self>) -> bool {
        let Some(source_id) = artist.source_id.clone() else {
            return false;
        };
        let same_artist = self
            .reference
            .as_ref()
            .and_then(|artist| artist.source_id.as_deref())
            == Some(source_id.as_str());
        let should_fetch = self.fetch.begin(same_artist);
        self.reference = Some(artist);
        if !same_artist {
            self.artist = None;
            self.tracks = Arc::default();
            self.albums = Arc::default();
            self.section = ArtistSection::Popular;
        }
        if should_fetch {
            let reply = request(&self.backend, |respond| BackendCommand::LoadArtist {
                source_id,
                respond,
            });
            self.fetch.request = Some(spawn_detail_fetch(
                reply,
                |page: &mut Self| &mut page.fetch,
                |page, (artist, tracks, albums)| {
                    page.artist = Some(artist);
                    page.tracks = tracks.into();
                    page.albums = albums.into();
                },
                cx,
            ));
        }
        cx.notify();
        !same_artist
    }

    pub(super) fn clear(&mut self, cx: &mut Context<Self>) {
        self.fetch.clear();
        self.reference = None;
        self.artist = None;
        self.tracks = Arc::default();
        self.albums = Arc::default();
        cx.notify();
    }

    /// The release grid, laid out as rows of fixed-width cards so that the
    /// whole discography can be virtualized like a list.
    fn discography(
        &mut self,
        albums: Arc<[model::Album]>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let compact = is_compact_content_layout(window);
        let columns = if compact { 3 } else { 4 };
        let row_count = albums.len().div_ceil(columns);
        uniform_list(
            "artist-discography",
            row_count,
            cx.processor(move |this, range: Range<usize>, _, cx| {
                range
                    .map(|row| {
                        let start = row * columns;
                        let end = (start + columns).min(albums.len());
                        let mut cards = div().h_64().w_full().flex().items_start().gap_3();
                        for index in start..end {
                            cards = cards.child(this.album_card(&albums[index], index, cx));
                        }
                        for _ in end..start + columns {
                            cards = cards.child(div().flex_1().min_w_0());
                        }
                        cards
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .flex_1()
        .min_h_0()
    }

    fn album_card(&self, album: &model::Album, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let palette = appearance::Appearance::palette(cx);
        let year = album
            .release_date
            .as_deref()
            .and_then(|date| date.get(..4))
            .unwrap_or("Release")
            .to_owned();

        components::button(palette, ("artist-album", index))
            .flex_1()
            .min_w_0()
            .h(tokens::ALBUM_CARD_HEIGHT)
            .p_2p5()
            .flex_col()
            .items_center()
            .justify_start()
            .rounded_2xl()
            .hover(|style| style.bg(rgb(palette.surface_hover)))
            .child(
                div()
                    .w(tokens::ALBUM_CARD_ARTWORK.size)
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap_2p5()
                    .child(components::artwork(
                        palette,
                        &self.image_cache,
                        album.artwork_url.as_deref(),
                        tokens::ALBUM_CARD_ARTWORK,
                        RiddimIcon::MusicNote,
                    ))
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(rgb(palette.text_primary))
                            .child(album.name.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette.text_muted))
                            .child(year),
                    ),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(album) = this.albums.get(index) {
                    cx.emit(PageEvent::OpenAlbum(model::AlbumRef {
                        name: album.name.clone(),
                        source_id: Some(album.source_id.clone()),
                        spotify_uri: album.spotify_uri.clone(),
                        artwork_url: album.artwork_url.clone(),
                    }));
                }
            }))
            .into_any_element()
    }
}

/// One album and its tracks.
pub(super) struct AlbumPage {
    backend: BackendHandle,
    reference: Option<model::AlbumRef>,
    album: Option<model::Album>,
    tracks: Arc<[model::Track]>,
    fetch: DetailFetch,
    player: Entity<player::Player>,
    image_cache: Entity<image_cache::BoundedImageCache>,
    track_list: Entity<TrackList>,
    _list_subscription: Subscription,
}

impl EventEmitter<PageEvent> for AlbumPage {}

impl AlbumPage {
    pub(super) fn new(backend: BackendHandle, cx: &mut Context<Self>) -> Self {
        let track_list = cx.new(TrackList::new);
        Self {
            backend,
            reference: None,
            album: None,
            tracks: Arc::default(),
            fetch: DetailFetch::default(),
            player: services::AppServices::player(cx),
            image_cache: services::AppServices::image_cache(cx),
            _list_subscription: page::forward(&track_list, cx),
            track_list,
        }
    }

    /// Takes down any open row menu, for a route change no click drove.
    pub(super) fn close_menus(&mut self, cx: &mut Context<Self>) {
        self.track_list.update(cx, |list, cx| list.close_menu(cx));
    }

    /// Starts the page's contents from the top, if there is anything to play.
    pub(super) fn play(&mut self, tracks: &Arc<[model::Track]>, cx: &mut Context<Self>) {
        play_from_top(&self.player, tracks, cx);
    }

    /// Shows `album`, refetching unless the cached copy is still fresh.
    /// Reports whether this is a different album than the one already shown.
    pub(super) fn open(&mut self, album: model::AlbumRef, cx: &mut Context<Self>) -> bool {
        let Some(source_id) = album.source_id.clone() else {
            return false;
        };
        let same_album = self
            .reference
            .as_ref()
            .and_then(|album| album.source_id.as_deref())
            == Some(source_id.as_str());
        let should_fetch = self.fetch.begin(same_album);
        self.reference = Some(album);
        self.track_list.update(cx, |list, cx| {
            list.set_current_album_id(Some(source_id.clone()), cx)
        });
        if !same_album {
            self.album = None;
            self.tracks = Arc::default();
        }
        if should_fetch {
            let reply = request(&self.backend, |respond| BackendCommand::LoadAlbum {
                source_id,
                respond,
            });
            self.fetch.request = Some(spawn_detail_fetch(
                reply,
                |page: &mut Self| &mut page.fetch,
                |page, (album, tracks)| {
                    page.album = Some(album);
                    page.tracks = tracks.into();
                },
                cx,
            ));
        }
        cx.notify();
        !same_album
    }

    pub(super) fn clear(&mut self, cx: &mut Context<Self>) {
        self.fetch.clear();
        self.reference = None;
        self.album = None;
        self.tracks = Arc::default();
        self.track_list
            .update(cx, |list, cx| list.set_current_album_id(None, cx));
        cx.notify();
    }
}

impl Render for SearchPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::Appearance::palette(cx);
        let kind = self.kind;
        let query = self.query.clone();
        let searching = self.searching == Some(kind);
        let slot = search_slot(kind);
        let loaded = self.loaded[slot];
        let list_id = |name: &'static str| (ElementId::from(name), self.results_query.clone());
        let results = if let Some(error) = self.error.clone() {
            components::error_state(
                palette,
                "retry-search",
                "Unable to search Spotify",
                error,
                cx.listener(|this, _, _, cx| this.retry(cx)),
            )
            .into_any_element()
        } else if kind == SearchKind::Tracks && !self.tracks.is_empty() {
            let (id, tracks) = (list_id("search-tracks"), self.tracks.clone());
            self.track_list
                .update(cx, |list, cx| list.show(id, tracks, cx));
            self.track_list.clone().into_any_element()
        } else if kind == SearchKind::Playlists && !self.playlists.is_empty() {
            let (id, playlists) = (list_id("search-playlists"), self.playlists.clone());
            self.playlist_list
                .update(cx, |list, cx| list.show(id, playlists, cx));
            self.playlist_list.clone().into_any_element()
        } else if !self.entities[slot].is_empty() {
            let (id, items) = (list_id(kind.tab_id()), self.entities[slot].clone());
            self.result_list
                .update(cx, |list, cx| list.show(id, items, cx));
            self.result_list.clone().into_any_element()
        } else {
            let message = match (loaded, searching) {
                (true, _) => kind.nothing_found(),
                (_, true) => "Searching Spotify…",
                _ => "Type to search Spotify",
            };
            components::empty_state(palette, message).into_any_element()
        };

        let mut tabs = div().flex().flex_wrap().gap_2().mb_5();
        for tab in SearchKind::ALL {
            tabs = tabs.child(
                components::pill(palette, tab.tab_id(), tab.label(), kind == tab)
                    .on_click(cx.listener(move |this, _, _, cx| this.set_kind(tab, cx))),
            );
        }

        components::page("search-page")
            .pt_3()
            .child(components::page_heading(
                palette,
                "Search results",
                format!("Results for {query}"),
            ))
            .child(tabs)
            .child(results)
    }
}

impl Render for PlaylistPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::Appearance::palette(cx);
        let tracks = self.tracks.clone();
        let loaded = self.loaded;
        let pinned = self
            .selected
            .as_ref()
            .is_some_and(|playlist| self.library.read(cx).is_playlist_pinned(playlist));
        let editable = self.editable(cx);
        let followable = self.followable(cx);
        let followed = self.followed(cx);
        let edit_playlist = editable.then(|| {
            self.selected
                .as_ref()
                .expect("editable implies selected")
                .source_id
                .clone()
        });
        self.track_list
            .update(cx, |list, cx| list.set_edit_playlist(edit_playlist, cx));
        let (name, detail) = self.selected.as_ref().map_or_else(
            || {
                (
                    SharedString::new_static("Playlist"),
                    "Spotify playlist".to_owned(),
                )
            },
            |playlist| {
                (
                    playlist.name.clone(),
                    format!(
                        "Spotify playlist · {}",
                        count_label(playlist.track_count as usize, "song", "songs")
                    ),
                )
            },
        );
        let artwork_url = self
            .selected
            .as_ref()
            .and_then(|playlist| playlist.artwork_url.clone());
        let list = if let Some(error) = self.error.as_deref() {
            components::error_state(
                palette,
                "retry-playlist",
                "Unable to load playlist",
                error.to_owned(),
                cx.listener(|this, _, _, cx| {
                    if let Some(playlist) = this.selected.clone() {
                        this.open(playlist, cx);
                    }
                }),
            )
            .into_any_element()
        } else if let Some(playlist) = self.selected.as_ref().filter(|_| !tracks.is_empty()) {
            let list_id = (
                ElementId::from("playlist-tracks"),
                playlist.source_id.clone(),
            );
            self.track_list
                .update(cx, |list, cx| list.show(list_id, tracks.clone(), cx));
            self.track_list.clone().into_any_element()
        } else if self.selected.is_none() {
            components::empty_state(palette, "No playlist selected").into_any_element()
        } else if loaded {
            components::empty_state(palette, "This playlist is empty").into_any_element()
        } else {
            components::empty_state(palette, "Loading playlist…").into_any_element()
        };
        let playback_tracks = tracks;

        components::page("playlist-page")
            .pt_2()
            .child(
                page_header()
                    .child(components::artwork(
                        palette,
                        &self.image_cache,
                        artwork_url.as_deref(),
                        tokens::COLLECTION_ARTWORK,
                        RiddimIcon::Playlist,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_start()
                            .gap_2()
                            .child(components::page_title(palette, name))
                            .child(components::page_detail(palette, detail))
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .mt_2()
                                    .child(
                                        components::pill(palette, "playlist-play", "Play", true)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.play(&playback_tracks, cx);
                                            })),
                                    )
                                    .child(
                                        components::icon_button(
                                            palette,
                                            "playlist-pin",
                                            if pinned {
                                                RiddimIcon::PinFilled
                                            } else {
                                                RiddimIcon::Pin
                                            },
                                            if pinned {
                                                "Unpin from sidebar"
                                            } else {
                                                "Pin to sidebar"
                                            },
                                        )
                                        .aria_toggled(if pinned {
                                            gpui_kit::Toggled::True
                                        } else {
                                            gpui_kit::Toggled::False
                                        })
                                        .bg(rgb(if pinned {
                                            palette.selection
                                        } else {
                                            palette.control
                                        }))
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                if let Some(playlist) = this.selected.clone() {
                                                    this.library.update(cx, |library, cx| {
                                                        library.set_playlist_pinned(
                                                            playlist, !pinned, cx,
                                                        )
                                                    });
                                                }
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                    .when(editable, |row| {
                                        row.child(
                                            components::pill(
                                                palette,
                                                "playlist-edit-details",
                                                "Edit details",
                                                false,
                                            )
                                            .test_support()
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    if let Some(playlist) = this.selected.clone() {
                                                        cx.emit(PageEvent::EditPlaylistDetails(
                                                            playlist,
                                                        ));
                                                    }
                                                }),
                                            ),
                                        )
                                    })
                                    .when(followable, |row| {
                                        row.child(
                                            components::pill(
                                                palette,
                                                "playlist-follow",
                                                if followed { "Following" } else { "Follow" },
                                                followed,
                                            )
                                            .test_support()
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    this.set_playlist_followed(!followed, cx);
                                                }),
                                            ),
                                        )
                                    }),
                            ),
                    ),
            )
            .child(list)
    }
}

impl Render for ArtistPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::Appearance::palette(cx);
        let name = self
            .artist
            .as_ref()
            .map(|artist| artist.name.clone())
            .or_else(|| self.reference.as_ref().map(|artist| artist.name.clone()))
            .unwrap_or_else(|| SharedString::new_static("Artist"));
        let artwork_url = self
            .artist
            .as_ref()
            .and_then(|artist| artist.artwork_url.clone());
        let source_id = self
            .reference
            .as_ref()
            .and_then(|artist| artist.source_id.clone())
            .unwrap_or_default();
        let detail = if self.fetch.loaded && self.fetch.error.is_none() {
            format!(
                "Spotify artist · {}",
                count_label(self.albums.len(), "release", "releases")
            )
        } else {
            "Spotify artist".to_owned()
        };
        let section = self.section;
        let tracks = self.tracks.clone();
        let albums = self.albums.clone();
        let content = if let Some(error) = self.fetch.error.as_ref() {
            components::error_state(
                palette,
                "retry-artist",
                "Unable to load artist",
                error.clone(),
                cx.listener(|this, _, _, cx| {
                    if let Some(artist) = this.reference.clone() {
                        this.open(artist, cx);
                    }
                }),
            )
            .into_any_element()
        } else if !self.fetch.loaded {
            components::empty_state(palette, "Loading artist…").into_any_element()
        } else if section == ArtistSection::Popular && !tracks.is_empty() {
            let list_id = (ElementId::from("artist-popular"), source_id);
            self.track_list
                .update(cx, |list, cx| list.show(list_id, tracks, cx));
            self.track_list.clone().into_any_element()
        } else if section == ArtistSection::Popular {
            components::empty_state(palette, "No popular songs available").into_any_element()
        } else if albums.is_empty() {
            components::empty_state(palette, "No releases available").into_any_element()
        } else {
            self.discography(albums, window, cx).into_any_element()
        };

        components::page("artist-page")
            .pt_2()
            .child(
                page_header()
                    .child(components::artwork(
                        palette,
                        &self.image_cache,
                        artwork_url.as_deref(),
                        tokens::ARTIST_ARTWORK,
                        RiddimIcon::Person,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(components::page_title(palette, name))
                            .child(components::page_detail(palette, detail)),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .gap_2()
                    .mb_4()
                    .child(
                        components::pill(
                            palette,
                            "artist-tab-popular",
                            "Popular",
                            section == ArtistSection::Popular,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_section(ArtistSection::Popular, cx)
                        })),
                    )
                    .child(
                        components::pill(
                            palette,
                            "artist-tab-discography",
                            "Discography",
                            section == ArtistSection::Discography,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_section(ArtistSection::Discography, cx)
                        })),
                    ),
            )
            .child(content)
    }
}

impl Render for AlbumPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::Appearance::palette(cx);
        let name = self
            .album
            .as_ref()
            .map(|album| album.name.clone())
            .or_else(|| self.reference.as_ref().map(|album| album.name.clone()))
            .unwrap_or_else(|| SharedString::new_static("Album"));
        let artwork_url = self
            .album
            .as_ref()
            .and_then(|album| album.artwork_url.clone())
            .or_else(|| {
                self.reference
                    .as_ref()
                    .and_then(|album| album.artwork_url.clone())
            });
        let detail = self.album.as_ref().map_or_else(
            || "Spotify album".to_owned(),
            |album| {
                let artists = album
                    .artists
                    .iter()
                    .map(|artist| artist.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut details = vec![artists];
                if let Some(year) = album.release_date.as_deref().and_then(|date| date.get(..4)) {
                    details.push(year.to_owned());
                }
                if let Some(track_count) = album.track_count {
                    details.push(count_label(track_count as usize, "song", "songs"));
                }
                details.join(" · ")
            },
        );
        let tracks = self.tracks.clone();
        let loaded = self.fetch.loaded;
        let list = if let Some(error) = self.fetch.error.as_ref() {
            components::error_state(
                palette,
                "retry-album",
                "Unable to load album",
                error.clone(),
                cx.listener(|this, _, _, cx| {
                    if let Some(album) = this.reference.clone() {
                        this.open(album, cx);
                    }
                }),
            )
            .into_any_element()
        } else if !tracks.is_empty() {
            let source_id = self
                .reference
                .as_ref()
                .and_then(|album| album.source_id.clone())
                .expect("open only loads albums that have a source id");
            let list_id = (ElementId::from("album-tracks"), source_id);
            self.track_list
                .update(cx, |list, cx| list.show(list_id, tracks.clone(), cx));
            self.track_list.clone().into_any_element()
        } else if loaded {
            components::empty_state(palette, "This album has no playable songs").into_any_element()
        } else {
            components::empty_state(palette, "Loading album…").into_any_element()
        };
        let playback_tracks = tracks;

        components::page("album-page")
            .pt_2()
            .child(
                page_header()
                    .child(components::artwork(
                        palette,
                        &self.image_cache,
                        artwork_url.as_deref(),
                        tokens::COLLECTION_ARTWORK,
                        RiddimIcon::MusicNote,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_start()
                            .gap_2()
                            .child(components::page_title(palette, name))
                            .child(components::page_detail(palette, detail))
                            .child(
                                components::pill(palette, "album-play", "Play", true).on_click(
                                    cx.listener(move |this, _, _, cx| {
                                        this.play(&playback_tracks, cx);
                                    }),
                                ),
                            ),
                    ),
            )
            .child(list)
    }
}

/// A saved podcast show with its episodes, the album page's podcast twin.
pub(super) struct ShowPage {
    backend: BackendHandle,
    reference: Option<model::Show>,
    show: Option<model::Show>,
    tracks: Arc<[model::Track]>,
    fetch: DetailFetch,
    player: Entity<player::Player>,
    image_cache: Entity<image_cache::BoundedImageCache>,
    track_list: Entity<TrackList>,
    _list_subscription: Subscription,
}

impl EventEmitter<PageEvent> for ShowPage {}

impl ShowPage {
    pub(super) fn new(backend: BackendHandle, cx: &mut Context<Self>) -> Self {
        let track_list = cx.new(TrackList::new);
        Self {
            backend,
            reference: None,
            show: None,
            tracks: Arc::default(),
            fetch: DetailFetch::default(),
            player: services::AppServices::player(cx),
            image_cache: services::AppServices::image_cache(cx),
            _list_subscription: page::forward(&track_list, cx),
            track_list,
        }
    }

    /// Takes down any open row menu, for a route change no click drove.
    pub(super) fn close_menus(&mut self, cx: &mut Context<Self>) {
        self.track_list.update(cx, |list, cx| list.close_menu(cx));
    }

    /// Starts the page's contents from the top, if there is anything to play.
    pub(super) fn play(&mut self, tracks: &Arc<[model::Track]>, cx: &mut Context<Self>) {
        play_from_top(&self.player, tracks, cx);
    }

    /// Shows `show`, refetching unless the cached copy is still fresh.
    /// Reports whether this is a different show than the one already shown.
    pub(super) fn open(&mut self, show: model::Show, cx: &mut Context<Self>) -> bool {
        let source_id = show.source_id.clone();
        let same_show =
            self.reference.as_ref().map(|show| show.source_id.as_str()) == Some(source_id.as_str());
        let should_fetch = self.fetch.begin(same_show);
        if !same_show {
            self.reference = Some(show);
            self.show = None;
            self.tracks = Arc::default();
        }
        if should_fetch {
            let reply = request(&self.backend, |respond| BackendCommand::LoadShow {
                source_id,
                respond,
            });
            self.fetch.request = Some(spawn_detail_fetch(
                reply,
                |page: &mut Self| &mut page.fetch,
                |page, (show, tracks)| {
                    page.show = Some(show);
                    page.tracks = tracks.into();
                },
                cx,
            ));
        }
        cx.notify();
        !same_show
    }
}

impl Render for ShowPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::Appearance::palette(cx);
        let name = self
            .show
            .as_ref()
            .map(|show| show.name.clone())
            .or_else(|| self.reference.as_ref().map(|show| show.name.clone()))
            .unwrap_or_else(|| SharedString::new_static("Podcast"));
        let artwork_url = self
            .show
            .as_ref()
            .and_then(|show| show.artwork_url.clone())
            .or_else(|| {
                self.reference
                    .as_ref()
                    .and_then(|show| show.artwork_url.clone())
            });
        let detail = self.show.as_ref().map_or_else(
            || "Spotify podcast".to_owned(),
            |show| {
                let mut details = vec![show.publisher.as_str().to_owned()];
                details.push(count_label(self.tracks.len(), "episode", "episodes"));
                details.join(" · ")
            },
        );
        let tracks = self.tracks.clone();
        let loaded = self.fetch.loaded;
        let list = if let Some(error) = self.fetch.error.as_ref() {
            components::error_state(
                palette,
                "retry-podcast",
                "Unable to load podcast",
                error.clone(),
                cx.listener(|this, _, _, cx| {
                    if let Some(show) = this.reference.clone() {
                        this.open(show, cx);
                    }
                }),
            )
            .into_any_element()
        } else if !tracks.is_empty() {
            let source_id = self
                .reference
                .as_ref()
                .map(|show| show.source_id.clone())
                .expect("open only loads shows that have a source id");
            let list_id = (ElementId::from("show-episodes"), source_id);
            self.track_list
                .update(cx, |list, cx| list.show(list_id, tracks.clone(), cx));
            self.track_list.clone().into_any_element()
        } else if loaded {
            components::empty_state(palette, "This podcast has no playable episodes")
                .into_any_element()
        } else {
            components::empty_state(palette, "Loading episodes…").into_any_element()
        };
        let playback_tracks = tracks;

        components::page("show-page")
            .pt_2()
            .child(
                page_header()
                    .child(components::artwork(
                        palette,
                        &self.image_cache,
                        artwork_url.as_deref(),
                        tokens::COLLECTION_ARTWORK,
                        RiddimIcon::Mic,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_start()
                            .gap_2()
                            .child(components::page_title(palette, name))
                            .child(components::page_detail(palette, detail))
                            .child(
                                components::pill(palette, "show-play", "Play", true).on_click(
                                    cx.listener(move |this, _, _, cx| {
                                        this.play(&playback_tracks, cx);
                                    }),
                                ),
                            ),
                    ),
            )
            .child(list)
    }
}

/// The artwork-and-title band a detail page opens with.
fn page_header() -> Div {
    div().flex().flex_none().items_center().gap_7().mb_6()
}
