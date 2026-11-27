use super::*;
use gpui_kit::TestSupportExt as _;

use page::PageEvent;

/// A virtualized table of tracks with a per-row action menu.
///
/// The list owns which row's menu is open, and a click landing anywhere else
/// dismisses it. Dismissal that no click drives -- a keyboard route change, a
/// scroll outside the table -- is the workspace's to trigger, via
/// `close_menu`, because the menu outlives the page going off screen.
pub(super) struct TrackList {
    /// Set by `show`, which always runs before the list is first painted.
    id: Option<ElementId>,
    tracks: Arc<[model::Track]>,
    /// The row whose action menu is open, keyed by source ID and row index so
    /// the same track appearing twice opens only the row that was clicked.
    menu_open: Option<(String, usize)>,
    /// Per-row strings formatted when `tracks` last changed, so rows never
    /// rebuild them per frame.
    row_assets: Vec<track_row::RowAssets>,
    /// Album already on screen, whose "Go to album" entry would go nowhere.
    current_album_id: Option<String>,
    /// The playlist the list is showing tracks of, when the signed-in user
    /// may edit it. Set by the playlist page, it adds the row's playlist
    /// entries — move and remove — to the action menu.
    edit_playlist: Option<String>,
    player: Entity<player::Player>,
    image_cache: Entity<image_cache::BoundedImageCache>,
    /// Watched so a Liked Songs toggle re-renders every heart on screen.
    library: Entity<library::Library>,
    _library_watcher: Subscription,
}

impl EventEmitter<PageEvent> for TrackList {}

impl TrackList {
    pub(super) fn new(cx: &mut Context<Self>) -> Self {
        let library = services::AppServices::library(cx);
        let _library_watcher = cx.observe(&library, |_, _, cx| cx.notify());
        Self {
            id: None,
            tracks: Arc::default(),
            menu_open: None,
            row_assets: Vec::new(),
            current_album_id: None,
            edit_playlist: None,
            player: services::AppServices::player(cx),
            image_cache: services::AppServices::image_cache(cx),
            library,
            _library_watcher,
        }
    }

    /// Shows `tracks` under `id`, which pages vary per playlist or album so
    /// that opening a different one starts back at the top of the list.
    ///
    /// Pages call this from `render`, so the early return below is what keeps
    /// the notify cycle finite: callers must pass a stored `Arc` clone, not a
    /// slice rebuilt every frame, or every render schedules another one.
    pub(super) fn show(
        &mut self,
        id: impl Into<ElementId>,
        tracks: Arc<[model::Track]>,
        cx: &mut Context<Self>,
    ) {
        let id = Some(id.into());
        if self.id == id && Arc::ptr_eq(&self.tracks, &tracks) {
            return;
        }
        self.id = id;
        self.tracks = tracks;
        self.row_assets = self
            .tracks
            .iter()
            .enumerate()
            .map(|(index, track)| track_row::RowAssets {
                row_group: format!("spotify-track-row:{}:{index}", track.source_id).into(),
                artwork: track.artwork_url.as_deref().map(Into::into),
            })
            .collect();
        self.menu_open = None;
        cx.notify();
    }

    /// Suppresses the "Go to album" entry for the album the page is showing.
    pub(super) fn set_current_album_id(
        &mut self,
        source_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.current_album_id != source_id {
            self.current_album_id = source_id;
            cx.notify();
        }
    }

    /// Lets the row menu edit `source_id`'s playlist while it is showing,
    /// or takes the entries away when the page's playlist is not editable.
    pub(super) fn set_edit_playlist(&mut self, source_id: Option<String>, cx: &mut Context<Self>) {
        if self.edit_playlist != source_id {
            self.edit_playlist = source_id;
            self.menu_open = None;
            cx.notify();
        }
    }

    pub(super) fn close_menu(&mut self, cx: &mut Context<Self>) {
        if self.menu_open.take().is_some() {
            cx.notify();
        }
    }

    fn row(&mut self, index: usize, compact: bool, cx: &mut Context<Self>) -> AnyElement {
        let Some(track) = self.tracks.get(index) else {
            return div().into_any_element();
        };
        let palette = appearance::Appearance::palette(cx);
        let is_current_track = self.player.read(cx).is_current_track(track);
        let playing = self.player.read(cx).playing();
        let menu_open = self
            .menu_open
            .as_ref()
            .is_some_and(|(source_id, menu_index)| {
                menu_index == &index && source_id == &track.source_id
            });
        let menu = menu_open
            .then(|| self.action_menu(track, index, is_current_track, cx))
            .map(IntoElement::into_any_element);
        let assets = self.row_assets.get(index).cloned().unwrap_or_default();
        let liked = (track.provider == model::Provider::Spotify)
            .then(|| self.library.read(cx).is_track_liked(track));
        let liked_now = liked;
        let track_for_like = track.clone();
        track_row::TrackRow::new(
            index,
            self.tracks.clone(),
            assets,
            palette,
            self.image_cache.clone(),
        )
        .compact(compact)
        .current(is_current_track, playing)
        .menu(menu_open, menu)
        .liked(liked)
        .on_play(cx.listener(move |this, _, _, cx| this.play_from(index, cx)))
        .on_toggle_like(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            let Some(liked) = liked_now else {
                return;
            };
            this.library.update(cx, |library, cx| {
                library.set_track_liked(track_for_like.clone(), !liked, cx)
            });
        }))
        .on_toggle_menu(cx.listener(move |this, _, _, cx| {
            this.menu_open = if menu_open {
                None
            } else {
                this.tracks
                    .get(index)
                    .map(|track| (track.source_id.clone(), index))
            };
            cx.notify();
        }))
        .into_any_element()
    }

    /// Plays the list from `index`, or pauses and resumes it when that row
    /// is already the current track.
    fn play_from(&mut self, index: usize, cx: &mut Context<Self>) {
        let current = self
            .tracks
            .get(index)
            .is_some_and(|track| self.player.read(cx).is_current_track(track));
        if current {
            self.player.update(cx, |player, cx| player.toggle(cx));
            return;
        }
        let tracks = self.tracks.to_vec();
        self.player
            .update(cx, |player, cx| player.play_context(tracks, index, cx));
    }

    fn action_menu(
        &self,
        track: &model::Track,
        index: usize,
        is_current_track: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let palette = appearance::Appearance::palette(cx);
        let has_playback_context = self.player.read(cx).now_playing().is_some();
        let next_track = track.clone();
        let queue_track = track.clone();
        let add_playlist_track = track.clone();
        let radio_track = track.clone();
        let artist = track
            .artists
            .iter()
            .find(|artist| artist.source_id.is_some())
            .cloned();
        let album = track
            .album_ref
            .clone()
            .filter(|album| album.source_id.is_some())
            .filter(|album| album.source_id != self.current_album_id);
        let track_url = format!("https://open.spotify.com/track/{}", track.source_id);
        let like_track = track.clone();
        let like_id = ("track-menu-like", index);
        let liked = self.library.read(cx).is_track_liked(track);
        let play_id = ("track-menu-play", index);
        let next_id = ("track-menu-next", index);
        let queue_id = ("track-menu-queue", index);
        let separator = || {
            div()
                .mx_1()
                .my_1()
                .border_t_1()
                .border_color(rgb(palette.border))
        };

        components::menu_surface(palette)
            .on_mouse_up_out(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, _, _, cx| this.close_menu(cx)),
            )
            .child(
                if is_current_track {
                    components::disabled_text_menu_item(palette, play_id, "Play now")
                } else {
                    components::text_menu_item(palette, play_id, "Play now").on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.menu_open = None;
                            this.play_from(index, cx);
                        },
                    ))
                }
                .test_support(),
            )
            .child(
                if has_playback_context {
                    components::text_menu_item(palette, next_id, "Play next").on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.menu_open = None;
                            let delivered = this
                                .player
                                .update(cx, |player, cx| player.play_next(next_track.clone(), cx));
                            // Only confirm what the backend took; a dead
                            // worker reports its own failure instead.
                            if delivered {
                                cx.emit(PageEvent::Queued);
                            }
                            cx.notify();
                        },
                    ))
                } else {
                    components::disabled_text_menu_item(palette, next_id, "Play next")
                }
                .test_support(),
            )
            .child(
                if has_playback_context {
                    components::text_menu_item(palette, queue_id, "Add to queue").on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.menu_open = None;
                            let delivered = this.player.update(cx, |player, cx| {
                                player.append_to_queue(queue_track.clone(), cx)
                            });
                            if delivered {
                                cx.emit(PageEvent::Queued);
                            }
                            cx.notify();
                        }),
                    )
                } else {
                    components::disabled_text_menu_item(palette, queue_id, "Add to queue")
                }
                .test_support(),
            )
            .child(
                if track.spotify_uri.is_some() {
                    components::text_menu_item(
                        palette,
                        ("track-menu-add-playlist", index),
                        "Add to playlist…",
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.menu_open = None;
                        cx.emit(PageEvent::AddToPlaylist(add_playlist_track.clone()));
                    }))
                } else {
                    components::disabled_text_menu_item(
                        palette,
                        ("track-menu-add-playlist", index),
                        "Add to playlist…",
                    )
                }
                .test_support(),
            )
            .child(
                if track.provider == model::Provider::Spotify {
                    components::text_menu_item(
                        palette,
                        like_id,
                        if liked {
                            "Remove from Liked Songs"
                        } else {
                            "Add to Liked Songs"
                        },
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.menu_open = None;
                        this.library.update(cx, |library, cx| {
                            library.set_track_liked(like_track.clone(), !liked, cx)
                        });
                        cx.notify();
                    }))
                } else {
                    components::disabled_text_menu_item(palette, like_id, "Add to Liked Songs")
                }
                .test_support(),
            )
            .child(
                components::text_menu_item(
                    palette,
                    ("track-menu-radio", index),
                    "Start song radio",
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.menu_open = None;
                    cx.emit(PageEvent::StartRadio(radio_track.clone()));
                    cx.notify();
                })),
            )
            .child(separator())
            .when_some(artist, |menu, artist| {
                menu.child(
                    components::text_menu_item(
                        palette,
                        ("track-menu-artist", index),
                        "Go to artist",
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.menu_open = None;
                        cx.emit(PageEvent::OpenArtist(artist.clone()));
                    })),
                )
            })
            .when_some(album, |menu, album| {
                menu.child(
                    components::text_menu_item(palette, ("track-menu-album", index), "Go to album")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.menu_open = None;
                            cx.emit(PageEvent::OpenAlbum(album.clone()));
                        })),
                )
            })
            .child(
                components::text_menu_item(
                    palette,
                    ("track-menu-spotify", index),
                    "Open song in Spotify",
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.menu_open = None;
                    cx.open_url(&track_url);
                    cx.notify();
                })),
            )
            .when(self.edit_playlist.is_some(), |menu| {
                // The row's place in its playlist, so the entries can move
                // and remove it: edged rows lose their move entry, and
                // local files (no Spotify uri) cannot leave by themselves.
                let removable = track.spotify_uri.is_some();
                let last_index = self.tracks.len().saturating_sub(1);
                menu.child(separator())
                    .child(
                        if index > 0 {
                            components::text_menu_item(
                                palette,
                                ("track-menu-move-up", index),
                                "Move up",
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.menu_open = None;
                                    cx.emit(PageEvent::MovePlaylistTrack { index, up: true });
                                },
                            ))
                        } else {
                            components::disabled_text_menu_item(
                                palette,
                                ("track-menu-move-up", index),
                                "Move up",
                            )
                        }
                        .test_support(),
                    )
                    .child(
                        if index < last_index {
                            components::text_menu_item(
                                palette,
                                ("track-menu-move-down", index),
                                "Move down",
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.menu_open = None;
                                    cx.emit(PageEvent::MovePlaylistTrack { index, up: false });
                                },
                            ))
                        } else {
                            components::disabled_text_menu_item(
                                palette,
                                ("track-menu-move-down", index),
                                "Move down",
                            )
                        }
                        .test_support(),
                    )
                    .child(
                        if removable {
                            components::text_menu_item(
                                palette,
                                ("track-menu-remove", index),
                                "Remove from this playlist",
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.menu_open = None;
                                    cx.emit(PageEvent::RemoveFromPlaylist(index));
                                },
                            ))
                        } else {
                            components::disabled_text_menu_item(
                                palette,
                                ("track-menu-remove", index),
                                "Remove from this playlist",
                            )
                        }
                        .test_support(),
                    )
            })
    }
}

impl Render for TrackList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::Appearance::palette(cx);
        let compact = is_compact_content_layout(window);
        div()
            .id("track-list")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .rounded(tokens::PANEL_RADIUS)
            .overflow_hidden()
            .border_1()
            .border_color(rgb(palette.border))
            .child(track_row::track_list_header(palette, compact))
            .child(
                uniform_list(
                    self.id
                        .clone()
                        .expect("show sets the id before first paint"),
                    self.tracks.len(),
                    cx.processor(move |this, range: Range<usize>, _, cx| {
                        range.map(|index| this.row(index, compact, cx)).collect()
                    }),
                )
                .flex_1()
                .min_h_0(),
            )
    }
}

/// A virtualized table of playlists. Activating a row plays the playlist
/// through the daemon; each row carries a play/pause button like the liked
/// songs header's.
pub(super) struct PlaylistList {
    /// Set by `show`, which always runs before the list is first painted.
    id: Option<ElementId>,
    playlists: Arc<[model::Playlist]>,
    player: Entity<player::Player>,
    image_cache: Entity<image_cache::BoundedImageCache>,
    _player_subscription: Subscription,
}

impl EventEmitter<PageEvent> for PlaylistList {}

impl PlaylistList {
    pub(super) fn new(cx: &mut Context<Self>) -> Self {
        let player = services::AppServices::player(cx);
        let player_subscription = cx.observe(&player, |_, _, cx| cx.notify());
        Self {
            id: None,
            playlists: Arc::default(),
            player,
            image_cache: services::AppServices::image_cache(cx),
            _player_subscription: player_subscription,
        }
    }

    /// Shows `playlists` under `id`, which pages vary per content so that a
    /// new set starts back at the top. Same render-time contract as
    /// [`TrackList::show`]: pass a stored `Arc` clone, not a fresh slice.
    pub(super) fn show(
        &mut self,
        id: impl Into<ElementId>,
        playlists: Arc<[model::Playlist]>,
        cx: &mut Context<Self>,
    ) {
        let id = Some(id.into());
        if self.id == id && Arc::ptr_eq(&self.playlists, &playlists) {
            return;
        }
        self.id = id;
        self.playlists = playlists;
        cx.notify();
    }
}

impl Render for PlaylistList {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::Appearance::palette(cx);
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .rounded(tokens::PANEL_RADIUS)
            .overflow_hidden()
            .border_1()
            .border_color(rgb(palette.border))
            .child(
                uniform_list(
                    self.id
                        .clone()
                        .expect("show sets the id before first paint"),
                    self.playlists.len(),
                    cx.processor(move |this, range: Range<usize>, _, cx| {
                        let playlists = this.playlists.clone();
                        range
                            .filter_map(|index| {
                                playlists.get(index).cloned().map(|playlist| {
                                    let play_uri =
                                        format!("spotify:playlist:{}", playlist.source_id);
                                    let is_current = this.player.read(cx).is_context(&play_uri);
                                    let playing =
                                        this.player.read(cx).is_playing_context(&play_uri);
                                    let open_uri = play_uri.clone();
                                    track_row::PlaylistRow::new(
                                        index,
                                        playlist,
                                        palette,
                                        this.image_cache.clone(),
                                    )
                                    .current(is_current)
                                    .playing(playing)
                                    .on_open(cx.listener(move |this, _, _, cx| {
                                        // Activating the row plays the playlist; the
                                        // daemon resolves the context itself, so this
                                        // works even where the Web API cannot list
                                        // the tracks. The playing playlist's own row
                                        // ignores clicks, as track rows do.
                                        this.player.update(cx, |player, cx| {
                                            if !player.is_playing_context(&open_uri) {
                                                player.play_spotify_context(open_uri.clone(), cx);
                                            }
                                        });
                                    }))
                                    .on_play(cx.listener(move |this, _, _, cx| {
                                        this.player.update(cx, |player, cx| {
                                            if player.is_context(&play_uri) {
                                                player.toggle(cx);
                                            } else {
                                                player.play_spotify_context(play_uri.clone(), cx);
                                            }
                                        });
                                    }))
                                    .into_any_element()
                                })
                            })
                            .collect()
                    }),
                )
                .flex_1()
                .min_h_0(),
            )
    }
}

/// A virtualized rail of saved podcast shows.
pub(super) struct ShowList {
    /// Set by `show`, which always runs before the list is first painted.
    id: Option<ElementId>,
    shows: Arc<[model::Show]>,
    image_cache: Entity<image_cache::BoundedImageCache>,
}

impl EventEmitter<PageEvent> for ShowList {}

impl ShowList {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            id: None,
            shows: Arc::default(),
            image_cache: services::AppServices::image_cache(cx),
        }
    }

    /// Shows `shows` under `id`, which pages vary per content so that a new
    /// set starts back at the top. Same render-time contract as
    /// [`TrackList::show`]: pass a stored `Arc` clone, not a fresh slice.
    pub(super) fn show(
        &mut self,
        id: impl Into<ElementId>,
        shows: Arc<[model::Show]>,
        cx: &mut Context<Self>,
    ) {
        let id = Some(id.into());
        if self.id == id && Arc::ptr_eq(&self.shows, &shows) {
            return;
        }
        self.id = id;
        self.shows = shows;
        cx.notify();
    }
}

impl Render for ShowList {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::Appearance::palette(cx);
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .rounded(tokens::PANEL_RADIUS)
            .overflow_hidden()
            .border_1()
            .border_color(rgb(palette.border))
            .child(
                uniform_list(
                    self.id
                        .clone()
                        .expect("show sets the id before first paint"),
                    self.shows.len(),
                    cx.processor(move |this, range: Range<usize>, _, cx| {
                        let shows = this.shows.clone();
                        range
                            .filter_map(|index| {
                                shows.get(index).cloned().map(|show| {
                                    let selected = show.clone();
                                    track_row::ShowRow::new(
                                        index,
                                        show,
                                        palette,
                                        this.image_cache.clone(),
                                    )
                                    .on_open(cx.listener(move |_, _, _, cx| {
                                        cx.emit(PageEvent::OpenShow(selected.clone()));
                                    }))
                                    .into_any_element()
                                })
                            })
                            .collect()
                    }),
                )
                .flex_1()
                .min_h_0(),
            )
    }
}

/// One artist, album, or podcast in search results: artwork, a name, a
/// detail line, and the page it opens.
#[derive(Clone)]
pub(super) struct ResultItem {
    pub(super) name: SharedString,
    pub(super) detail: SharedString,
    pub(super) artwork_url: Option<String>,
    pub(super) fallback_icon: RiddimIcon,
    pub(super) open: PageEvent,
}

impl ResultItem {
    pub(super) fn artist(artist: model::Artist) -> Self {
        Self {
            detail: "Artist".into(),
            artwork_url: artist.artwork_url,
            fallback_icon: RiddimIcon::Person,
            open: PageEvent::OpenArtist(model::ArtistRef {
                name: artist.name.clone(),
                source_id: Some(artist.source_id),
                spotify_uri: artist.spotify_uri,
            }),
            name: artist.name,
        }
    }

    pub(super) fn album(album: model::Album) -> Self {
        let artists = album
            .artists
            .iter()
            .map(|artist| artist.name.as_ref())
            .collect::<Vec<_>>()
            .join(", ");
        let year = album.release_date.as_deref().and_then(|date| date.get(..4));
        let detail = match year {
            Some(year) if !artists.is_empty() => format!("{artists} · {year}"),
            Some(year) => year.to_owned(),
            None => artists,
        };
        Self {
            detail: detail.into(),
            fallback_icon: RiddimIcon::MusicNote,
            open: PageEvent::OpenAlbum(model::AlbumRef {
                name: album.name.clone(),
                source_id: Some(album.source_id),
                spotify_uri: album.spotify_uri,
                artwork_url: album.artwork_url.clone(),
            }),
            artwork_url: album.artwork_url,
            name: album.name,
        }
    }

    pub(super) fn podcast(show: model::Show) -> Self {
        Self {
            name: show.name.clone(),
            detail: if show.publisher.is_empty() {
                "Podcast".into()
            } else {
                show.publisher.clone()
            },
            artwork_url: show.artwork_url.clone(),
            fallback_icon: RiddimIcon::Mic,
            open: PageEvent::OpenShow(show),
        }
    }
}

/// A virtualized list of [`ResultItem`]s.
pub(super) struct ResultList {
    /// Set by `show`, which always runs before the list is first painted.
    id: Option<ElementId>,
    items: Arc<[ResultItem]>,
    image_cache: Entity<image_cache::BoundedImageCache>,
}

impl EventEmitter<PageEvent> for ResultList {}

impl ResultList {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            id: None,
            items: Arc::default(),
            image_cache: services::AppServices::image_cache(cx),
        }
    }

    /// Same contract as [`ShowList::show`].
    pub(super) fn show(
        &mut self,
        id: impl Into<ElementId>,
        items: Arc<[ResultItem]>,
        cx: &mut Context<Self>,
    ) {
        let id = Some(id.into());
        if self.id == id && Arc::ptr_eq(&self.items, &items) {
            return;
        }
        self.id = id;
        self.items = items;
        cx.notify();
    }
}

impl Render for ResultList {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::Appearance::palette(cx);
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .rounded(tokens::PANEL_RADIUS)
            .overflow_hidden()
            .border_1()
            .border_color(rgb(palette.border))
            .child(
                uniform_list(
                    self.id
                        .clone()
                        .expect("show sets the id before first paint"),
                    self.items.len(),
                    cx.processor(move |this, range: Range<usize>, _, cx| {
                        let items = this.items.clone();
                        range
                            .filter_map(|index| {
                                let item = items.get(index)?.clone();
                                let open = item.open.clone();
                                Some(
                                    track_row::ResultRow::new(
                                        index,
                                        item,
                                        palette,
                                        this.image_cache.clone(),
                                    )
                                    .on_open(cx.listener(move |_, _, _, cx| {
                                        cx.emit(open.clone());
                                    }))
                                    .into_any_element(),
                                )
                            })
                            .collect()
                    }),
                )
                .flex_1()
                .min_h_0(),
            )
    }
}
