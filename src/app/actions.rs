use super::*;

/// How long typing must pause before the search runs on its own.
const LIVE_SEARCH_DELAY: Duration = Duration::from_millis(400);
/// The shortest query worth searching as the listener types.
const LIVE_SEARCH_MIN_CHARS: usize = 2;

impl Workspace {
    /// A pointer press returns keyboard focus to the workspace before the
    /// pressed element can claim it. Controls decline it, so the playback
    /// shortcut keeps working after a click. A text field takes it back.
    pub(super) fn focus_on_pointer_press(
        &mut self,
        _: &gpui_kit::MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
    }

    pub(super) fn open_search(
        &mut self,
        _: &OpenSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toolbar
            .update(cx, |toolbar, cx| toolbar.focus_search(window, cx));
        self.navigate(Route::Search, cx);
    }

    pub(super) fn close_window(
        &mut self,
        _: &CloseWindow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // While the sign-in window is locked on top, the pair stays together.
        if services::AppServices::onboarding_window(cx).is_some() {
            return;
        }
        window.remove_window();
    }

    pub(super) fn dismiss_overlay(
        &mut self,
        _: &DismissOverlay,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The picker is the topmost overlay, so Escape answers it first.
        if self.picker.read(cx).is_open() {
            self.close_picker(window, cx);
            return;
        }
        // An in-flight scrub is the most immediate thing Escape can undo, so it
        // takes precedence over closing whatever is open behind it.
        if self.player_bar.update(cx, |bar, cx| bar.cancel_scrub(cx)) {
            return;
        }
        // A row menu rides above the drawer it belongs to, so Escape takes it
        // down first and a second press closes the drawer itself.
        if self
            .queue_drawer
            .update(cx, |drawer, cx| drawer.close_menu(cx))
        {
            return;
        }
        if self.player_bar.read(cx).queue_open() {
            self.close_queue(cx);
            return;
        }
        if self.logout_confirmation_open {
            self.cancel_logout(cx);
            return;
        }
        if self.session.read(cx).app_change_confirmation_open() {
            self.cancel_spotify_app_change(cx);
        }
    }

    pub(super) fn cancel_logout(&mut self, cx: &mut Context<Self>) {
        self.logout_confirmation_open = false;
        cx.notify();
    }

    pub(super) fn toggle_playback(
        &mut self,
        _: &TogglePlayback,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_focused_input(cx) {
            return;
        }
        self.player.update(cx, |player, cx| player.toggle(cx));
    }

    pub(super) fn like_current_track(
        &mut self,
        _: &LikeCurrentTrack,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(track) = self.player.read(cx).now_playing().cloned() else {
            return;
        };
        if track.provider != model::Provider::Spotify {
            return;
        }
        let library = services::AppServices::library(cx);
        let liked = library.read(cx).is_track_liked(&track);
        library.update(cx, |library, cx| library.set_track_liked(track, !liked, cx));
    }

    pub(super) fn toggle_queue(&mut self, _: &ToggleQueue, _: &mut Window, cx: &mut Context<Self>) {
        if self.player_bar.read(cx).queue_open() {
            self.close_queue(cx);
        } else {
            self.close_account_menu(cx);
            self.player_bar
                .update(cx, |bar, cx| bar.set_queue_open(true, cx));
            cx.notify();
        }
    }

    pub(super) fn navigate_back(
        &mut self,
        _: &NavigateBack,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(origin) = self.router.back_target() {
            self.navigate(origin, cx);
        }
    }

    pub(super) fn authenticate(&mut self, cx: &mut Context<Self>) {
        self.session
            .update(cx, |session, cx| session.authenticate(cx));
    }

    pub(super) fn request_spotify_app_change(&mut self, cx: &mut Context<Self>) {
        self.session
            .update(cx, |session, cx| session.request_app_change(cx));
    }

    pub(super) fn cancel_spotify_app_change(&mut self, cx: &mut Context<Self>) {
        self.session
            .update(cx, |session, cx| session.cancel_app_change(cx));
    }

    pub(super) fn confirm_spotify_app_change(&mut self, cx: &mut Context<Self>) {
        self.session
            .update(cx, |session, cx| session.confirm_app_change(cx));
    }

    pub(super) fn logout(&mut self, cx: &mut Context<Self>) {
        self.session.update(cx, |session, cx| session.logout(cx));
    }

    /// Drops every in-flight catalog reply and returns to the top of the app,
    /// for when the account behind them is changing.
    pub(super) fn restart_navigation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate(Route::LikedSongs, cx);
        self.clear_pages(window, cx);
        self.pending_radio_request = None;
    }

    pub(super) fn handle_session_event(
        &mut self,
        event: &session::SessionEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            session::SessionEvent::Restarted => self.restart_navigation(window, cx),
            session::SessionEvent::Ready => {
                self.last_error = None;
                cx.notify();
            }
            session::SessionEvent::LoggedOut => {
                self.restart_navigation(window, cx);
                self.clear_account_data(window, cx);
            }
            session::SessionEvent::Failed(error) => {
                self.last_error = Some(error.clone());
                cx.notify();
            }
            session::SessionEvent::Notice(notice) => {
                self.action_notice = Some(notice.clone());
                cx.notify();
            }
        }
    }

    /// Drops every page's contents and any request still in flight.
    fn clear_pages(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.toolbar
            .update(cx, |toolbar, cx| toolbar.clear_search(window, cx));
        self.search.update(cx, |page, cx| page.clear(cx));
        self.playlist.update(cx, |page, cx| page.clear(cx));
        self.artist.update(cx, |page, cx| page.clear(cx));
        self.album.update(cx, |page, cx| page.clear(cx));
    }

    /// Forgets everything cached for the account that just went away.
    pub(super) fn clear_account_data(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.library.update(cx, |library, cx| library.clear(cx));
        self.clear_pages(window, cx);
        self.player.update(cx, |player, cx| player.clear(cx));
        self.picker.update(cx, |picker, cx| picker.close(cx));
        self.last_error = None;
        self.action_notice = None;
        cx.notify();
    }

    pub(super) fn load_playlist(&mut self, playlist: model::Playlist, cx: &mut Context<Self>) {
        self.playlist.update(cx, |page, cx| page.open(playlist, cx));
    }

    /// Searches once the listener stops typing for a moment, so results
    /// follow the query without a request per keystroke. Return still
    /// searches at once, and for one-letter queries too.
    pub(super) fn schedule_live_search(&mut self, cx: &mut Context<Self>) {
        if self.search.read(cx).pending_query().chars().count() < LIVE_SEARCH_MIN_CHARS {
            self.live_search = None;
            return;
        }
        self.live_search = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(LIVE_SEARCH_DELAY).await;
            let _ = this.update(cx, |this, cx| this.submit_search(cx));
        }));
    }

    pub(super) fn submit_search(&mut self, cx: &mut Context<Self>) {
        self.live_search = None;
        if !self.search.update(cx, |search, cx| search.submit(cx)) {
            return;
        }
        self.last_error = None;
        self.navigate(Route::Search, cx);
    }

    pub(super) fn end_volume_drag(
        &mut self,
        _: &gpui_kit::MouseUpEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.player
            .update(cx, |player, cx| player.end_volume_drag(cx));
    }

    /// Hides the queue panel, which the player bar's toggle also reflects.
    /// Any row menu open in it is stale once the drawer is gone.
    pub(super) fn close_queue(&mut self, cx: &mut Context<Self>) {
        self.queue_drawer
            .update(cx, |drawer, cx| drawer.close_menu(cx));
        self.player_bar
            .update(cx, |bar, cx| bar.set_queue_open(false, cx));
        cx.notify();
    }

    /// Row action menus are anchored to a page that a route change takes off
    /// screen, so they have to come down with it or they reappear on return.
    pub(super) fn close_track_menus(&mut self, cx: &mut Context<Self>) {
        self.liked_songs.update(cx, |page, cx| page.close_menus(cx));
        self.recent.update(cx, |page, cx| page.close_menus(cx));
        self.search.update(cx, |page, cx| page.close_menus(cx));
        self.playlist.update(cx, |page, cx| page.close_menus(cx));
        self.artist.update(cx, |page, cx| page.close_menus(cx));
        self.album.update(cx, |page, cx| page.close_menus(cx));
        self.show.update(cx, |page, cx| page.close_menus(cx));
    }

    pub(super) fn close_account_menu(&mut self, cx: &mut Context<Self>) {
        self.toolbar
            .update(cx, |toolbar, cx| toolbar.close_menu(cx));
    }

    pub(super) fn navigate(&mut self, route: Route, cx: &mut Context<Self>) {
        if route == Route::Shows {
            self.shows.update(cx, |page, cx| page.refresh(cx));
        }
        self.router.navigate(route);
        self.settle_navigation(cx);
    }

    pub(super) fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.router.open_settings();
        self.settle_navigation(cx);
    }

    pub(super) fn open_playlist(&mut self, origin: Route, cx: &mut Context<Self>) {
        self.router.open_playlist(origin);
        self.settle_navigation(cx);
    }

    pub(super) fn open_artist(
        &mut self,
        artist: model::ArtistRef,
        origin: Route,
        cx: &mut Context<Self>,
    ) {
        if artist.source_id.is_none() {
            return;
        }
        let changed = self.artist.update(cx, |page, cx| page.open(artist, cx));
        self.router.open_artist(origin, changed);
        self.settle_navigation(cx);
    }

    pub(super) fn open_album(
        &mut self,
        album: model::AlbumRef,
        origin: Route,
        cx: &mut Context<Self>,
    ) {
        if album.source_id.is_none() {
            return;
        }
        let changed = self.album.update(cx, |page, cx| page.open(album, cx));
        self.router.open_album(origin, changed);
        self.settle_navigation(cx);
    }

    pub(super) fn open_show(&mut self, show: model::Show, origin: Route, cx: &mut Context<Self>) {
        let changed = self.show.update(cx, |page, cx| page.open(show, cx));
        self.router.open_show(origin, changed);
        self.settle_navigation(cx);
    }

    /// Clears everything overlaying the page and tells the sidebar where the
    /// listener ended up, whichever way the route changed.
    fn settle_navigation(&mut self, cx: &mut Context<Self>) {
        let route = self.router.route();
        let pinned_origin = self.router.pinned_origin();
        self.sidebar.update(cx, |sidebar, cx| {
            sidebar.show_route(route, pinned_origin, cx)
        });
        self.close_queue(cx);
        self.close_account_menu(cx);
        self.close_track_menus(cx);
        self.session
            .update(cx, |session, cx| session.cancel_app_change(cx));
        self.picker.update(cx, |picker, cx| picker.close(cx));
        cx.notify();
    }

    pub(super) fn handle_page_event(
        &mut self,
        _: &Entity<impl EventEmitter<page::PageEvent> + 'static>,
        event: &page::PageEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let origin = self.router.route();
        match event {
            page::PageEvent::Loaded => self.last_error = None,
            page::PageEvent::Failed(error) => self.last_error = Some(error.clone()),
            page::PageEvent::OpenArtist(artist) => self.open_artist(artist.clone(), origin, cx),
            page::PageEvent::OpenAlbum(album) => self.open_album(album.clone(), origin, cx),
            page::PageEvent::OpenShow(show) => self.open_show(show.clone(), origin, cx),
            page::PageEvent::StartRadio(track) => self.start_track_radio(track.clone(), cx),
            page::PageEvent::Queued => self.action_notice = Some("Added to queue".into()),
            page::PageEvent::AddToPlaylist(track) => {
                self.close_account_menu(cx);
                self.close_queue(cx);
                self.picker.update(cx, |picker, cx| {
                    picker.open_for_track(track.clone(), window, cx)
                });
            }
            page::PageEvent::EditPlaylistDetails(playlist) => {
                self.close_account_menu(cx);
                self.close_queue(cx);
                self.picker.update(cx, |picker, cx| {
                    picker.open_for_details(playlist.clone(), window, cx)
                });
            }
            // The playlist page answers these itself — they need its
            // selection and track copy — and only bubbles failures up.
            page::PageEvent::RemoveFromPlaylist(_) | page::PageEvent::MovePlaylistTrack { .. } => {}
        }
        cx.notify();
    }

    /// Opens the picker straight to the create form, from the sidebar's
    /// "New playlist" row. Anything else overlaying the page goes first.
    pub(super) fn open_picker_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_account_menu(cx);
        self.close_queue(cx);
        self.picker
            .update(cx, |picker, cx| picker.open_for_create(window, cx));
        cx.notify();
    }

    /// Dismisses the picker and hands the keyboard back to the workspace.
    pub(super) fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picker.update(cx, |picker, cx| picker.close(cx));
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// Queues a radio seeded from `track`, tracking the request so a later
    /// failure or cancellation can clear the notice it puts up.
    fn start_track_radio(&mut self, track: model::Track, cx: &mut Context<Self>) {
        self.action_notice = Some(SharedString::new_static("Starting song radio…"));
        let request_id = next_request_id(&mut self.radio_request_id);
        self.pending_radio_request = Some(request_id);
        let started = self
            .player
            .update(cx, |player, cx| player.start_radio(request_id, track, cx));
        if !started {
            self.pending_radio_request = None;
            self.action_notice = Some(SharedString::new_static("Unable to start song radio"));
        }
    }
}
