use super::*;

use catalog::request;
use page::PageEvent;

/// One of the track collections the library keeps for the signed-in account.
///
/// The two read different slices of `Library` and word themselves
/// differently, but the page around them is the same, so they share one entity.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LibrarySection {
    LikedSongs,
    Recent,
}

impl LibrarySection {
    fn page_id(self) -> &'static str {
        match self {
            Self::LikedSongs => "liked-songs-page",
            Self::Recent => "recent-page",
        }
    }

    fn list_id(self) -> &'static str {
        match self {
            Self::LikedSongs => "liked-tracks",
            Self::Recent => "recent-tracks",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::LikedSongs => "Liked Songs",
            Self::Recent => "Recently played",
        }
    }

    fn empty_message(self) -> &'static str {
        match self {
            Self::LikedSongs => "No liked songs",
            Self::Recent => "No listening history yet",
        }
    }

    fn loading_message(self) -> &'static str {
        match self {
            Self::LikedSongs => "Loading liked songs…",
            Self::Recent => "Loading listening history…",
        }
    }

    fn tracks(self, library: &library::Library) -> Arc<[model::Track]> {
        match self {
            Self::LikedSongs => library.liked_tracks().clone(),
            Self::Recent => library.recently_played().clone(),
        }
    }

    /// Whether an empty collection means "nothing here" rather than "not yet".
    /// Liked songs come from Spotify; recently played is local state.
    fn loaded(self, library: &library::Library) -> bool {
        match self {
            Self::LikedSongs => library.loaded(),
            Self::Recent => library.local_loaded(),
        }
    }

    fn detail(self, library: &library::Library, track_count: usize) -> String {
        match self {
            Self::LikedSongs => components::revalidating_detail(
                if library.loaded() {
                    format!(
                        "{} loaded from Spotify",
                        count_label(track_count, "song", "songs")
                    )
                } else {
                    "Liked on Spotify".to_owned()
                },
                library.reloading(),
            ),
            Self::Recent => "Listening history".to_owned(),
        }
    }
}

/// A saved collection of tracks, listed straight from the library.
pub(super) struct LibraryTracksPage {
    section: LibrarySection,
    library: Entity<library::Library>,
    tracks: Entity<track_list::TrackList>,
    _tracks_subscription: Subscription,
}

impl EventEmitter<PageEvent> for LibraryTracksPage {}

impl LibraryTracksPage {
    pub(super) fn new(section: LibrarySection, cx: &mut Context<Self>) -> Self {
        let tracks = cx.new(track_list::TrackList::new);
        Self {
            section,
            library: services::AppServices::library(cx),
            _tracks_subscription: page::forward(&tracks, cx),
            tracks,
        }
    }

    /// Takes down any open row menu, for a route change no click drove.
    pub(super) fn close_menus(&mut self, cx: &mut Context<Self>) {
        self.tracks.update(cx, |list, cx| list.close_menu(cx));
    }
}

impl Render for LibraryTracksPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::Appearance::palette(cx);
        let section = self.section;
        let (tracks, loaded, detail) = {
            let library = self.library.read(cx);
            let tracks = section.tracks(library);
            (
                tracks.clone(),
                section.loaded(library),
                section.detail(library, tracks.len()),
            )
        };
        let content = if tracks.is_empty() {
            let message = if loaded {
                section.empty_message()
            } else {
                section.loading_message()
            };
            components::empty_state(palette, message).into_any_element()
        } else {
            self.tracks
                .update(cx, |list, cx| list.show(section.list_id(), tracks, cx));
            self.tracks.clone().into_any_element()
        };

        components::page(section.page_id())
            .pt_3()
            .child(components::page_heading(palette, section.title(), detail))
            .child(content)
    }
}

/// Every playlist the account follows on Spotify.
pub(super) struct PlaylistsPage {
    library: Entity<library::Library>,
    playlists: Entity<track_list::PlaylistList>,
    _playlists_subscription: Subscription,
}

impl EventEmitter<PageEvent> for PlaylistsPage {}

impl PlaylistsPage {
    pub(super) fn new(cx: &mut Context<Self>) -> Self {
        let playlists = cx.new(track_list::PlaylistList::new);
        Self {
            library: services::AppServices::library(cx),
            _playlists_subscription: page::forward(&playlists, cx),
            playlists,
        }
    }
}

impl Render for PlaylistsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::Appearance::palette(cx);
        let (playlists, loaded, detail) = {
            let library = self.library.read(cx);
            (
                library.playlists().clone(),
                library.loaded(),
                components::revalidating_detail("Your Spotify playlists", library.reloading()),
            )
        };
        let content = if playlists.is_empty() {
            let message = if loaded {
                "No Spotify playlists"
            } else {
                "Loading playlists…"
            };
            components::empty_state(palette, message).into_any_element()
        } else {
            self.playlists
                .update(cx, |list, cx| list.show("spotify-playlists", playlists, cx));
            self.playlists.clone().into_any_element()
        };

        components::page("playlists-page")
            .pt_3()
            .child(components::page_heading(palette, "Playlists", detail))
            .child(content)
    }
}

/// The listener's saved Spotify podcast shows, fetched on demand rather than
/// through the library, which stays a music concern.
pub(super) struct ShowsPage {
    backend: BackendHandle,
    shows: Arc<[model::Show]>,
    loaded: bool,
    error: Option<SharedString>,
    loaded_at: Option<SystemTime>,
    request: Option<gpui_kit::Task<()>>,
    shows_list: Entity<track_list::ShowList>,
    _shows_subscription: Subscription,
}

impl EventEmitter<PageEvent> for ShowsPage {}

impl ShowsPage {
    pub(super) fn new(backend: BackendHandle, cx: &mut Context<Self>) -> Self {
        let shows_list = cx.new(|cx| track_list::ShowList::new(cx));
        Self {
            backend,
            shows: Arc::default(),
            loaded: false,
            error: None,
            loaded_at: None,
            request: None,
            _shows_subscription: page::forward(&shows_list, cx),
            shows_list,
        }
    }

    /// Loads the saved shows the first time the listener lands here, and
    /// again when the cached copy has gone stale. A failure leaves the clock
    /// unset, so the next visit retries.
    pub(super) fn refresh(&mut self, cx: &mut Context<Self>) {
        let loading = self.request.is_some();
        if self.loaded && (loading || catalog_data_is_fresh(self.loaded_at)) {
            return;
        }
        // Retrying a failure shows the loading state rather than the old error.
        if self.error.take().is_some() {
            self.loaded = false;
        }
        let reply = request(&self.backend, |respond| BackendCommand::LoadSavedShows {
            respond,
        });
        self.request = Some(cx.spawn(async move |this, cx| {
            let result = reply.await;
            let _ = this.update(cx, |page, cx| {
                page.request = None;
                match result {
                    Ok(shows) => {
                        page.shows = shows.into();
                        page.loaded = true;
                        page.error = None;
                        page.loaded_at = Some(SystemTime::now());
                    }
                    Err(error) => {
                        if !page.loaded {
                            page.loaded = true;
                            page.error = Some(error.clone());
                        }
                        cx.emit(PageEvent::Failed(error));
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }
}

impl Render for ShowsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::Appearance::palette(cx);
        let content = if let Some(error) = self.error.as_deref().filter(|_| self.shows.is_empty()) {
            components::error_state(
                palette,
                "retry-podcasts",
                "Unable to load podcasts",
                error.to_owned(),
                cx.listener(|this, _, _, cx| this.refresh(cx)),
            )
            .into_any_element()
        } else if !self.shows.is_empty() {
            self.shows_list.update(cx, |list, cx| {
                list.show("saved-shows", self.shows.clone(), cx)
            });
            self.shows_list.clone().into_any_element()
        } else if self.request.is_some() {
            components::empty_state(palette, "Loading podcasts…").into_any_element()
        } else {
            components::empty_state(
                palette,
                "No saved podcasts. Follow podcasts in Spotify to see them here.",
            )
            .into_any_element()
        };

        components::page("shows-page")
            .pt_3()
            .child(components::page_heading(
                palette,
                "Podcasts",
                "Saved on Spotify",
            ))
            .child(content)
    }
}
