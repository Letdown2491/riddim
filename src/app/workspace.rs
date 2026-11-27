use super::*;

use chrome::ToolbarEvent;
use router::Router;

/// The window's root: it owns where the listener is, composes the views around
/// the current page, and carries the failures and notices that outlive any one
/// of them. Everything it shows is a view entity of its own.
pub(super) struct Workspace {
    pub(super) router: Router,
    pub(super) last_error: Option<SharedString>,
    pub(super) action_notice: Option<SharedString>,
    /// What the notice's Undo button takes back, keyed by the notice it was
    /// raised with: a newer notice replaces the message, and the stale undo
    /// stops showing.
    pub(super) undo: Option<(SharedString, Undo)>,
    /// The search that runs once typing pauses. A keystroke replaces it.
    pub(super) live_search: Option<gpui_kit::Task<()>>,
    /// The log-out question is on screen.
    pub(super) logout_confirmation_open: bool,
    pub(super) radio_request_id: u64,
    pub(super) pending_radio_request: Option<u64>,
    pub(super) player: Entity<player::Player>,
    pub(super) session: Entity<session::Session>,
    pub(super) library: Entity<library::Library>,
    pub(super) liked_songs: Entity<library_pages::LibraryTracksPage>,
    pub(super) recent: Entity<library_pages::LibraryTracksPage>,
    pub(super) playlists: Entity<library_pages::PlaylistsPage>,
    pub(super) shows: Entity<library_pages::ShowsPage>,
    pub(super) search: Entity<catalog::SearchPage>,
    pub(super) playlist: Entity<catalog::PlaylistPage>,
    pub(super) artist: Entity<catalog::ArtistPage>,
    pub(super) album: Entity<catalog::AlbumPage>,
    pub(super) show: Entity<catalog::ShowPage>,
    pub(super) settings: Entity<settings::Settings>,
    pub(super) sidebar: Entity<sidebar::Sidebar>,
    pub(super) picker: Entity<picker::PlaylistPicker>,
    pub(super) toolbar: Entity<chrome::Toolbar>,
    pub(super) player_bar: Entity<player_bar::PlayerBar>,
    pub(super) queue_drawer: Entity<player_bar::QueueDrawer>,
    pub(super) focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let preferences = services::AppServices::preferences(cx);
        let focus_handle = cx.focus_handle();
        appearance::Appearance::attach(window, cx);
        let appearance_subscription = cx.observe_window_appearance(window, |this, window, cx| {
            this.update_system_appearance(window, cx);
        });
        // Coming back to the app is when staleness gets noticed. The check
        // costs two head requests behind the staleness window and the
        // rate-limit gate, so it is safe to run on every activation.
        let activation_subscription = cx.observe_window_activation(window, |_, window, cx| {
            if window.is_window_active() {
                services::AppServices::library(cx).update(cx, |library, cx| library.revalidate(cx));
            }
        });
        let mut subscriptions = vec![appearance_subscription, activation_subscription];
        window.focus(&focus_handle, cx);
        let player = services::AppServices::player(cx);
        subscriptions.push(cx.subscribe(
            &player,
            |this, _, _: &player::PlaybackUnavailable, cx| {
                this.last_error = Some(SharedString::new_static(BACKEND_UNAVAILABLE));
                cx.notify();
            },
        ));
        subscriptions.push(
            cx.subscribe(&player, |this, _, edit: &player::QueueEdit, cx| {
                let (notice, undo) = match edit {
                    player::QueueEdit::Removed { index, track } => (
                        SharedString::new_static("Removed from queue"),
                        Undo::RestoreQueueTrack {
                            index: *index,
                            track: (**track).clone(),
                        },
                    ),
                    player::QueueEdit::Cleared(tracks) => (
                        SharedString::new_static("Queue cleared"),
                        Undo::RestoreQueue(tracks.clone()),
                    ),
                };
                this.show_undoable_notice(notice, undo, cx);
            }),
        );
        let session = services::AppServices::session(cx);
        subscriptions.push(cx.subscribe_in(
            &session,
            window,
            |this, _, event: &session::SessionEvent, window, cx| {
                this.handle_session_event(event, window, cx)
            },
        ));
        let library = services::AppServices::library(cx);
        subscriptions.push(
            cx.subscribe(&library, |this, _, _: &library::LibraryLoaded, cx| {
                this.last_error = None;
                cx.notify();
            }),
        );
        subscriptions.push(
            cx.subscribe(&library, |this, _, library::TrackUnliked(track), cx| {
                this.show_undoable_notice(
                    SharedString::new_static("Removed from Liked Songs"),
                    Undo::Relike(track.clone()),
                    cx,
                );
            }),
        );
        let backend = services::AppServices::backend(cx);
        let library_page = |section, cx: &mut Context<Self>| {
            cx.new(|cx| library_pages::LibraryTracksPage::new(section, cx))
        };
        let liked_songs = library_page(LibrarySection::LikedSongs, cx);
        let recent = library_page(LibrarySection::Recent, cx);
        let playlists = cx.new(library_pages::PlaylistsPage::new);
        let shows = cx.new(|cx| library_pages::ShowsPage::new(backend.clone(), cx));
        let search = cx.new(|cx| catalog::SearchPage::new(backend.clone(), cx));
        let playlist = cx.new(|cx| catalog::PlaylistPage::new(backend.clone(), cx));
        let artist = cx.new(|cx| catalog::ArtistPage::new(backend.clone(), cx));
        let album = cx.new(|cx| catalog::AlbumPage::new(backend.clone(), cx));
        let show = cx.new(|cx| catalog::ShowPage::new(backend.clone(), cx));
        subscriptions.extend([
            cx.subscribe_in(&liked_songs, window, Workspace::handle_page_event),
            cx.subscribe_in(&recent, window, Workspace::handle_page_event),
            cx.subscribe_in(&playlists, window, Workspace::handle_page_event),
            cx.subscribe_in(&shows, window, Workspace::handle_page_event),
            cx.subscribe_in(&search, window, Workspace::handle_page_event),
            cx.subscribe_in(&playlist, window, Workspace::handle_page_event),
            cx.subscribe_in(&artist, window, Workspace::handle_page_event),
            cx.subscribe_in(&album, window, Workspace::handle_page_event),
            cx.subscribe_in(&show, window, Workspace::handle_page_event),
        ]);
        let settings = cx.new(|cx| settings::Settings::new(window, cx));
        subscriptions.push(cx.subscribe_in(
            &settings,
            window,
            |this, _, event: &settings::SettingsEvent, window, cx| match event {
                settings::SettingsEvent::RequestAppChange => this.request_spotify_app_change(cx),
                settings::SettingsEvent::SetTheme(preference) => {
                    this.set_theme_preference(*preference, window, cx)
                }
                settings::SettingsEvent::SetAutoplay(autoplay) => {
                    // The backend reads this preference from disk, so a
                    // failed save means the toggle would lie about what
                    // playback will actually do.
                    let result = services::AppServices::set_autoplay(*autoplay, cx);
                    let result = services::require_settings_storage(result);
                    if let Some(error) = services::preference_save_error("autoplay", result) {
                        this.last_error = Some(error);
                    }
                    cx.notify();
                }
            },
        ));
        let sidebar = cx.new(|cx| sidebar::Sidebar::new(preferences.sidebar_collapsed, cx));
        subscriptions.push(cx.subscribe_in(
            &sidebar,
            window,
            |this, _, event: &sidebar::SidebarEvent, window, cx| match event {
                sidebar::SidebarEvent::Navigate(route) => this.navigate(*route, cx),
                sidebar::SidebarEvent::OpenPlaylist { playlist, origin } => {
                    this.load_playlist(playlist.clone(), cx);
                    this.open_playlist(*origin, cx);
                }
                sidebar::SidebarEvent::NewPlaylist => {
                    this.open_picker_create(window, cx);
                }
                sidebar::SidebarEvent::Failed(error) => {
                    this.last_error = Some(error.clone());
                    cx.notify();
                }
            },
        ));
        let picker = cx.new(|cx| picker::PlaylistPicker::new(window, cx));
        subscriptions.push(cx.subscribe_in(
            &picker,
            window,
            |this, _, event: &picker::PickerEvent, window, cx| match event {
                picker::PickerEvent::Notice(notice) => {
                    this.action_notice = Some(notice.clone());
                    // The modal is gone; hand the keyboard back to playback.
                    window.focus(&this.focus_handle, cx);
                    cx.notify();
                }
                picker::PickerEvent::Failed(error) => {
                    this.last_error = Some(error.clone());
                    window.focus(&this.focus_handle, cx);
                    cx.notify();
                }
                picker::PickerEvent::Closed => {
                    window.focus(&this.focus_handle, cx);
                }
            },
        ));
        let toolbar = cx.new(|cx| chrome::Toolbar::new(window, cx));
        subscriptions.push(cx.subscribe(
            &toolbar,
            |this, _, event: &ToolbarEvent, cx| match event {
                ToolbarEvent::QueryChanged(query) => {
                    let query = query.clone();
                    this.search
                        .update(cx, |search, cx| search.set_query(query, cx));
                    this.schedule_live_search(cx);
                }
                ToolbarEvent::SubmitSearch => this.submit_search(cx),
                ToolbarEvent::Navigate(route) => this.navigate(*route, cx),
                ToolbarEvent::OpenSettings => this.open_settings(cx),
                ToolbarEvent::Connect => {
                    this.session
                        .update(cx, |session, cx| session.set_connecting(cx));
                    this.authenticate(cx);
                }
                ToolbarEvent::Logout => {
                    this.logout_confirmation_open = true;
                    cx.notify();
                }
                ToolbarEvent::MenuOpened => this.close_queue(cx),
            },
        ));
        let player_bar = cx.new(|cx| player_bar::PlayerBar::new(cx));
        subscriptions.push(cx.subscribe_in(&player_bar, window, Workspace::handle_page_event));
        subscriptions.push(cx.subscribe(
            &player_bar,
            |this, bar, _: &player_bar::ToggleQueue, cx| {
                if bar.read(cx).queue_open() {
                    this.close_account_menu(cx);
                } else {
                    // A menu open in the drawer is stale once it slides away.
                    this.queue_drawer
                        .update(cx, |drawer, cx| drawer.close_menu(cx));
                }
                cx.notify();
            },
        ));
        let queue_drawer = cx.new(player_bar::QueueDrawer::new);
        subscriptions.push(cx.subscribe(
            &queue_drawer,
            |this, _, _: &player_bar::CloseQueue, cx| {
                this.close_queue(cx);
            },
        ));
        // The shared models the cached pages and drawer read. Position ticks
        // are not among them: they notify `Player::progress`, which only the
        // uncached player bar follows.
        subscriptions.extend([
            cx.observe(&player, |this, _, cx| this.invalidate_cached_views(cx)),
            cx.observe(&library, |this, _, cx| this.invalidate_cached_views(cx)),
            cx.observe(&session, |this, _, cx| this.invalidate_cached_views(cx)),
        ]);
        Self {
            router: Router::new(),
            last_error: None,
            action_notice: None,
            logout_confirmation_open: false,
            undo: None,
            live_search: None,
            radio_request_id: 0,
            pending_radio_request: None,
            player,
            session,
            library,
            liked_songs,
            recent,
            playlists,
            shows,
            search,
            playlist,
            artist,
            album,
            show,
            settings,
            sidebar,
            picker,
            toolbar,
            player_bar,
            queue_drawer,
            focus_handle,
            _subscriptions: subscriptions,
        }
    }

    fn update_system_appearance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if appearance::Appearance::follow_system(window, cx) {
            cx.notify();
        }
    }

    fn set_theme_preference(
        &mut self,
        preference: ThemePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        appearance::Appearance::set_preference(preference, window, cx);
        if let Some(result) = services::AppServices::set_theme_preference(preference, cx)
            && let Some(error) = services::preference_save_error("appearance", result)
        {
            self.last_error = Some(error);
        }
        self.close_account_menu(cx);
        cx.notify();
    }

    /// The page for the route the listener is on.
    /// The routed page. Library and catalog pages are cached views: a frame
    /// that only moves the player bar (a position tick) reuses them instead
    /// of rebuilding their lists. They redraw when they notify themselves, or
    /// when [`Self::invalidate_cached_views`] reports a change in the shared
    /// models they read. Settings reads app preferences that change without
    /// such a signal, so it stays uncached. It is cheap and rarely open.
    fn page(&self) -> AnyElement {
        let cached = |view: AnyView| view.cached(StyleRefinement::default().size_full());
        match self.router.route() {
            Route::LikedSongs => cached(self.liked_songs.clone().into()).into_any_element(),
            Route::Recent => cached(self.recent.clone().into()).into_any_element(),
            Route::Search => cached(self.search.clone().into()).into_any_element(),
            Route::Playlists => cached(self.playlists.clone().into()).into_any_element(),
            Route::Playlist => cached(self.playlist.clone().into()).into_any_element(),
            Route::Artist => cached(self.artist.clone().into()).into_any_element(),
            Route::Album => cached(self.album.clone().into()).into_any_element(),
            Route::Shows => cached(self.shows.clone().into()).into_any_element(),
            Route::Show => cached(self.show.clone().into()).into_any_element(),
            Route::Settings => self.settings.clone().into_any_element(),
        }
    }

    /// Marks the cached views dirty after a change in a shared model. A
    /// model's notify dirties only the window, not the cached views that read
    /// the model. Without this they would keep showing the old state.
    fn invalidate_cached_views(&mut self, cx: &mut Context<Self>) {
        fn dirty<T: 'static>(view: &Entity<T>, cx: &mut Context<Workspace>) {
            view.update(cx, |_, cx| cx.notify());
        }
        dirty(&self.liked_songs, cx);
        dirty(&self.recent, cx);
        dirty(&self.search, cx);
        dirty(&self.playlists, cx);
        dirty(&self.playlist, cx);
        dirty(&self.artist, cx);
        dirty(&self.album, cx);
        dirty(&self.shows, cx);
        dirty(&self.show, cx);
        dirty(&self.queue_drawer, cx);
    }

    fn action_notice_banner(
        &self,
        palette: RiddimPalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let message = self.action_notice.clone()?;
        let undoable = self
            .undo
            .as_ref()
            .is_some_and(|(notice, _)| *notice == message);
        Some(components::action_notice_banner(
            palette,
            message,
            undoable.then(|| {
                Box::new(cx.listener(|this, _, _, cx| this.undo(cx))) as components::ClickHandler
            }),
            cx.listener(|this, _, _, cx| {
                this.action_notice = None;
                this.undo = None;
                cx.notify();
            }),
        ))
    }

    /// Covers the workspace while there is no signed-in session. The sign-in
    /// window carries the actual flow; this only points at it.
    fn signed_out_scrim(&self, palette: RiddimPalette, cx: &mut Context<Self>) -> Option<Div> {
        let state = *self.session.read(cx).state();
        let card = div()
            .p_7()
            .rounded_2xl()
            .border_1()
            .border_color(rgb(palette.border))
            .bg(rgb(palette.surface_raised))
            .shadow_lg()
            .flex()
            .flex_col()
            .items_center()
            .gap_3();
        let card = match state {
            ConnectionState::Ready => return None,
            ConnectionState::Starting | ConnectionState::Connecting => {
                card.child(Spinner::new().large()).child(
                    div()
                        .text_size(tokens::BODY_TEXT)
                        .text_color(rgb(palette.text_muted))
                        .child("Connecting to Spotify…"),
                )
            }
            ConnectionState::SetupRequired
            | ConnectionState::AuthorizationRequired
            | ConnectionState::Failed => card
                .child(
                    div()
                        .text_base()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(rgb(palette.text_primary))
                        .child("Signed out of Spotify"),
                )
                .child(
                    div()
                        .text_size(tokens::BODY_TEXT)
                        .text_color(rgb(palette.text_muted))
                        .child("Finish signing in to keep listening."),
                )
                .child(
                    components::pill(palette, "open-sign-in-window", "Open sign-in", true)
                        .h_10()
                        .mt_2()
                        .on_click(cx.listener(|_, _, _, cx| {
                            windows::ensure_onboarding_window(cx);
                        })),
                ),
        };
        Some(
            div()
                .occlude()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(BLOCKING_SCRIM)
                .child(card),
        )
    }

    fn logout_confirmation(&self, palette: RiddimPalette, cx: &mut Context<Self>) -> Div {
        chrome::logout_confirmation(
            palette,
            cx.listener(|this, _, _, cx| this.cancel_logout(cx)),
            cx.listener(|this, _, _, cx| {
                this.logout_confirmation_open = false;
                this.logout(cx);
                cx.notify();
            }),
        )
    }

    fn app_change_confirmation(&self, palette: RiddimPalette, cx: &mut Context<Self>) -> Div {
        chrome::spotify_app_change_confirmation(
            palette,
            self.session.read(cx).profile().is_some(),
            cx.listener(|this, _, _, cx| this.cancel_spotify_app_change(cx)),
            cx.listener(|this, _, _, cx| this.confirm_spotify_app_change(cx)),
        )
    }
}

/// An edit the action notice can take back.
pub(super) enum Undo {
    RestoreQueueTrack {
        index: usize,
        track: model::Track,
    },
    RestoreQueue(Vec<model::Track>),
    /// Saves the track again. Spotify dates the save anew, so it returns at
    /// the top of Liked Songs rather than where it was.
    Relike(model::Track),
}

impl Workspace {
    fn show_undoable_notice(&mut self, notice: SharedString, undo: Undo, cx: &mut Context<Self>) {
        self.action_notice = Some(notice.clone());
        self.undo = Some((notice, undo));
        cx.notify();
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        let Some((_, undo)) = self.undo.take() else {
            return;
        };
        self.action_notice = None;
        match undo {
            Undo::RestoreQueueTrack { index, track } => {
                self.player.update(cx, |player, cx| {
                    player.restore_queue_track(index, track, cx)
                });
            }
            Undo::RestoreQueue(tracks) => {
                self.player
                    .update(cx, |player, cx| player.restore_queue(tracks, cx));
            }
            Undo::Relike(track) => {
                services::AppServices::library(cx)
                    .update(cx, |library, cx| library.set_track_liked(track, true, cx));
            }
        }
        cx.notify();
    }
}

// Render derives the window from memory; all I/O stays behind the backend or
// the image cache.
impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::Appearance::palette(cx);
        let compact_layout = is_compact_content_layout(window);
        // While the session is not ready the sign-in window shows this
        // confirmation; rendering it here too would double the modal.
        let app_change_open = self.session.read(cx).app_change_confirmation_open()
            && self.session.read(cx).is_ready();
        let action_notice = self.action_notice_banner(palette, cx);

        let scrim = self.signed_out_scrim(palette, cx);
        self.sidebar.update(cx, |sidebar, cx| {
            sidebar.set_compact_layout(compact_layout, cx)
        });
        let route = self.router.route();
        let back_target = self.router.back_target();
        let error = self.last_error.clone();
        self.toolbar.update(cx, |toolbar, cx| {
            toolbar.show(route, back_target, error, cx)
        });

        div()
            .id("riddim-root")
            .key_context(WORKSPACE_KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .capture_any_mouse_down(cx.listener(Self::focus_on_pointer_press))
            .on_action(cx.listener(Self::open_search))
            .on_action(cx.listener(Self::close_window))
            .on_action(cx.listener(Self::dismiss_overlay))
            .on_action(cx.listener(Self::toggle_playback))
            .on_action(cx.listener(|this, _: &NextTrack, _, cx| {
                this.player.update(cx, |player, cx| player.next(cx));
            }))
            .on_action(cx.listener(|this, _: &PreviousTrack, _, cx| {
                this.player.update(cx, |player, cx| player.previous(cx));
            }))
            .on_action(cx.listener(|this, _: &VolumeUp, _, cx| {
                this.player
                    .update(cx, |player, cx| player.step_volume(VOLUME_STEP, cx));
            }))
            .on_action(cx.listener(|this, _: &VolumeDown, _, cx| {
                this.player
                    .update(cx, |player, cx| player.step_volume(-VOLUME_STEP, cx));
            }))
            .on_action(cx.listener(|this, _: &ToggleMute, _, cx| {
                this.player.update(cx, |player, cx| player.toggle_mute(cx));
            }))
            .on_action(cx.listener(Self::like_current_track))
            .on_action(cx.listener(Self::toggle_queue))
            .on_action(cx.listener(Self::navigate_back))
            .on_action(cx.listener(|this, _: &OpenSettings, _, cx| this.open_settings(cx)))
            .on_mouse_down(
                gpui_kit::MouseButton::Navigate(gpui_kit::NavigationDirection::Back),
                cx.listener(|this, _, window, cx| this.navigate_back(&NavigateBack, window, cx)),
            )
            .on_mouse_move(
                cx.listener(|this, event: &gpui_kit::MouseMoveEvent, window, cx| {
                    this.player.update(cx, |player, cx| {
                        if player.volume_dragging() {
                            player.drag_volume(event.position.x, window, cx);
                        }
                    });
                }),
            )
            .on_mouse_up(
                gpui_kit::MouseButton::Left,
                cx.listener(Self::end_volume_drag),
            )
            .on_mouse_up_out(
                gpui_kit::MouseButton::Left,
                cx.listener(Self::end_volume_drag),
            )
            .on_scroll(cx.listener(|this, _, _, cx| this.close_track_menus(cx)))
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(rgb(palette.canvas))
            .font_family("Inter")
            .text_color(rgb(palette.text))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(self.sidebar.clone())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .bg(rgb(palette.surface))
                            .child(self.toolbar.clone())
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_hidden()
                                    .child(self.page()),
                            ),
                    )
                    .when(self.player_bar.read(cx).queue_open(), |root| {
                        root.child(
                            self.queue_drawer.clone().cached(
                                StyleRefinement::default()
                                    .absolute()
                                    .top_0()
                                    .right_0()
                                    .bottom_0()
                                    .w(tokens::QUEUE_DRAWER_WIDTH),
                            ),
                        )
                    }),
            )
            .child(self.player_bar.clone())
            .when_some(scrim, |root, scrim| root.child(deferred(scrim)))
            .when_some(action_notice, |root, notice| root.child(notice))
            .when(app_change_open, |root| {
                root.child(deferred(self.app_change_confirmation(palette, cx)))
            })
            .when(
                self.logout_confirmation_open && self.session.read(cx).is_ready(),
                |root| root.child(deferred(self.logout_confirmation(palette, cx))),
            )
            .when(self.picker.read(cx).is_open(), |root| {
                root.child(deferred(self.picker.clone().into_any_element()))
            })
            .into_any_element()
    }
}
