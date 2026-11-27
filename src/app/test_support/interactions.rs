use super::{
    BackendProbe, MAX_TAB_STOPS, initialize, owned_playlist, playlist, press_key, primary_modifier,
    settle, tab_to, track, workspace,
};
use crate::app::{
    COLLAPSED_SIDEBAR_WIDTH, EXPANDED_SIDEBAR_WIDTH, Route, Workspace, appearance, assets,
    components, onboarding, services, windows,
};
use crate::backend::{BackendCommand, BackendEvent};
use crate::model;
use crate::soloist;
use crate::storage::ThemePreference;
use gpui_kit::component::Root;
use gpui_kit::test::{ElementSnapshot, TestWindowExt};
use gpui_kit::{
    AnyView, App, AppContext, ElementId, HeadlessAppContext, InputEvent as _, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, NoopTextSystem, Pixels, Point, Size, WeakEntity,
    Window, WindowHandle, point, px, size,
};
use std::sync::Arc;

struct Fixture {
    cx: HeadlessAppContext,
    window: WindowHandle<Root>,
    workspace: Option<WeakEntity<Workspace>>,
    backend: BackendProbe,
}

impl Fixture {
    fn at_width(width: f32) -> Self {
        let mut fixture = Self::new(false);
        fixture
            .cx
            .update_window(fixture.window.into(), |_, window, cx| {
                window.resize(size(px(width), px(820.)));
                let _ = cx;
            })
            .expect("fixture window");
        settle(&mut fixture.cx, fixture.window.into());
        fixture
    }

    fn new(settings: bool) -> Self {
        let mut cx = HeadlessAppContext::with_asset_source(
            Arc::new(NoopTextSystem),
            Arc::new(assets::RiddimAssets),
        );
        let backend = cx.update(|cx| initialize(cx, ThemePreference::Dark));
        let (window, workspace) = workspace(&mut cx, 1280., 820.);
        if settings {
            cx.update(|cx| workspace.update(cx, |workspace, cx| workspace.open_settings(cx)));
        }
        settle(&mut cx, window.into());
        Self {
            cx,
            window,
            workspace: Some(workspace.downgrade()),
            backend,
        }
    }

    fn setup() -> Self {
        Self::setup_required(
            ThemePreference::Light,
            size(px(1280.), px(820.)),
            |window, cx| {
                appearance::Appearance::attach(window, cx);
                cx.new(|cx| onboarding::Onboarding::new(window, cx)).into()
            },
        )
    }

    /// The sign-in window as the app opens it, over a setup that still needs
    /// a Client ID.
    fn sign_in_window() -> Self {
        Self::setup_required(
            ThemePreference::Light,
            size(px(1140.), px(720.)),
            |window, cx| {
                cx.new(|cx| windows::OnboardingWindow::new(window, cx))
                    .into()
            },
        )
    }

    /// A window whose root is `root_view`, over a setup that still needs a
    /// Client ID.
    fn setup_required(
        theme: ThemePreference,
        window_size: Size<Pixels>,
        root_view: impl FnOnce(&mut Window, &mut App) -> AnyView,
    ) -> Self {
        let mut cx = HeadlessAppContext::with_asset_source(
            Arc::new(NoopTextSystem),
            Arc::new(assets::RiddimAssets),
        );
        let backend = cx.update(|cx| {
            let backend = initialize(cx, theme);
            services::AppServices::session(cx).update(cx, |session, cx| {
                session.handle_backend_event(BackendEvent::SetupRequired, cx);
            });
            backend
        });
        let window = cx
            .open_window(window_size, |window, cx| {
                let view = root_view(window, cx);
                cx.new(|cx| Root::new(view, window, cx))
            })
            .expect("setup window");
        settle(&mut cx, window.into());
        Self {
            cx,
            window,
            workspace: None,
            backend,
        }
    }

    fn app_change_confirmation_open(&mut self) -> bool {
        self.update(|_, cx| {
            services::AppServices::session(cx)
                .read(cx)
                .app_change_confirmation_open()
        })
    }

    fn route(&mut self) -> Route {
        let workspace = self.workspace.clone().expect("workspace fixture");
        self.update(|_, cx| {
            workspace
                .upgrade()
                .expect("live workspace")
                .read(cx)
                .router
                .route()
        })
    }

    fn play(&mut self, current: model::Track) {
        self.player_event(BackendEvent::PlaybackSnapshotLoaded {
            current,
            next: vec![track(1)],
            position_ms: 0,
        });
    }

    fn player_event(&mut self, event: BackendEvent) {
        self.update(|_, cx| {
            services::AppServices::player(cx).update(cx, |player, cx| {
                player.handle_backend_event(event, cx);
            });
        });
    }

    /// Signs the session in as the test user, so pages can tell which
    /// playlists it owns.
    fn sign_in_profile(&mut self) {
        self.update(|_, cx| super::sign_in_profile(cx));
    }

    /// Opens `playlist`'s page with `tracks` as its contents, the way a
    /// sidebar click then a fetch reply would. The page's fetch command is
    /// consumed so tests assert only what they cause.
    fn open_playlist_page(&mut self, playlist: model::Playlist, tracks: &[model::Track]) {
        let source_id = playlist.source_id.clone();
        let workspace = self.workspace.clone().expect("workspace fixture");
        self.update(|_, cx| {
            let workspace = workspace.upgrade().expect("workspace entity");
            workspace.update(cx, |workspace, cx| {
                workspace.load_playlist(playlist, cx);
                workspace.open_playlist(Route::Playlists, cx);
            });
            // Planting cancels the page's pending fetch, so the reply's
            // sender below can drop without reaching the page as an error.
            workspace.update(cx, |workspace, cx| {
                workspace.playlist.update(cx, |page, cx| {
                    page.plant_tracks_for_test(tracks.to_vec(), cx);
                });
            });
        });
        match self.backend.commands.try_recv().expect("playlist fetch") {
            BackendCommand::LoadPlaylist {
                playlist: fetched, ..
            } => assert_eq!(fetched.source_id, source_id),
            command => panic!("unexpected command: {command:?}"),
        }
        self.no_commands();
    }

    /// Re-serves the catalog with the standard liked tracks plus `playlists`,
    /// the way a fresh `LibraryLoaded` does once the backend has them.
    fn seed_playlists(&mut self, playlists: &[model::Playlist]) {
        self.update(|_, cx| {
            services::AppServices::library(cx).update(cx, |library, cx| {
                library.handle_backend_event(
                    BackendEvent::LibraryLoaded {
                        generation: 0,
                        liked_tracks: vec![track(0), track(1), track(1), track(2)],
                        playlists: playlists.to_vec(),
                    },
                    0,
                    cx,
                );
            });
        });
    }

    fn queued_source_ids(&mut self) -> Vec<String> {
        self.update(|_, cx| {
            services::AppServices::player(cx)
                .read(cx)
                .queue()
                .iter()
                .map(|track| track.source_id.clone())
                .collect()
        })
    }

    fn marked_played(&mut self) -> String {
        match self.backend.commands.try_recv().expect("history request") {
            BackendCommand::MarkPlayed(track) => track.source_id,
            other => panic!("expected a history request, got {other:?}"),
        }
    }

    fn requested_artist(&mut self) -> String {
        match self.backend.commands.try_recv().expect("artist request") {
            BackendCommand::LoadArtist { source_id, .. } => source_id,
            other => panic!("expected an artist request, got {other:?}"),
        }
    }

    fn requested_album(&mut self) -> String {
        match self.backend.commands.try_recv().expect("album request") {
            BackendCommand::LoadAlbum { source_id, .. } => source_id,
            other => panic!("expected an album request, got {other:?}"),
        }
    }

    fn update<R>(&mut self, f: impl FnOnce(&mut Window, &mut App) -> R) -> R {
        let result = self
            .cx
            .update_window(self.window.into(), |_, window, cx| f(window, cx))
            .expect("fixture window");
        settle(&mut self.cx, self.window.into());
        result
    }

    fn no_commands(&mut self) {
        assert!(matches!(
            self.backend.commands.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    /// Preference writes ride backend commands (so the storage worker can
    /// commit them off the UI thread); everything else reaching the backend
    /// from an interaction is a bug.
    fn no_commands_beyond_preferences(&mut self) {
        while let Ok(command) = self.backend.commands.try_recv() {
            assert!(
                matches!(
                    command,
                    BackendCommand::SetThemePreference(_)
                        | BackendCommand::SetSidebarCollapsed(_)
                        | BackendCommand::SetAutoplay(_)
                        | BackendCommand::SetVolumePreference(_)
                ),
                "expected at most a preference write, got {command:?}"
            );
        }
    }

    /// The pointer half of a scrub, split so a test can act between the press
    /// and the release. `TestWindowExt::drag` only does the whole gesture.
    fn mouse_down(&mut self, position: Point<gpui_kit::Pixels>) {
        self.update(|window, cx| {
            window.dispatch_event(
                MouseDownEvent {
                    button: MouseButton::Left,
                    position,
                    modifiers: Default::default(),
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
        });
    }

    fn mouse_move_to(&mut self, position: Point<gpui_kit::Pixels>) {
        self.update(|window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Default::default(),
                }
                .to_platform_input(),
                cx,
            );
        });
    }

    fn mouse_up(&mut self, position: Point<gpui_kit::Pixels>) {
        self.update(|window, cx| {
            window.dispatch_event(
                MouseUpEvent {
                    button: MouseButton::Left,
                    position,
                    modifiers: Default::default(),
                    click_count: 1,
                }
                .to_platform_input(),
                cx,
            );
        });
    }

    fn press(&mut self, key: &str) {
        press_key(&mut self.cx, self.window.into(), key);
    }

    fn focused(&mut self, id: &'static str) -> bool {
        self.update(|window, _| window.find(id).focused() == Some(true))
    }

    fn tab_to(&mut self, id: impl Into<ElementId>) {
        tab_to(&mut self.cx, self.window.into(), id);
    }
}

#[test]
fn search_shortcut_focuses_input_and_enter_submits_text_without_toggling_playback() {
    let mut fixture = Fixture::new(false);
    fixture.no_commands();
    fixture.update(|window, cx| window.press(&format!("{}-k", primary_modifier()), cx));
    fixture.update(|window, cx| {
        assert_eq!(window.find("search-input").focused(), Some(true));
        window.input("Blue", cx);
        window.press("space", cx);
        window.input("Train", cx);
        assert_eq!(window.find("search-input").value(), Some("Blue Train"));
    });
    fixture.no_commands();
    fixture.update(|window, cx| window.press("enter", cx));
    match fixture.backend.commands.try_recv().expect("search command") {
        BackendCommand::SearchCatalog { query, .. } => assert_eq!(query, "Blue Train"),
        command => panic!("unexpected command: {command:?}"),
    }
    fixture.no_commands();
    fixture.update(|_, cx| assert!(!services::AppServices::player(cx).read(cx).playing()));
}

#[test]
fn client_id_validation_keeps_focus_and_only_submits_valid_input() {
    let mut fixture = Fixture::setup();
    fixture.update(|window, cx| {
        window.click("client-id-input", cx);
        window.input("not-a-client-id", cx);
    });
    fixture.update(|window, cx| window.press("enter", cx));
    fixture.no_commands();
    fixture.update(|window, cx| window.click("save-spotify-client-id", cx));
    fixture.update(|window, cx| {
        assert_eq!(window.find("client-id-input").focused(), Some(true));
        assert_eq!(
            window.find("client-id-input").value(),
            Some("not-a-client-id")
        );
        assert!(
            services::AppServices::session(cx)
                .read(cx)
                .setup_error()
                .is_some()
        );
    });
    fixture.no_commands();
    fixture.update(|window, cx| {
        window.click("client-id-input", cx);
        window.press(&format!("{}-a", primary_modifier()), cx);
        window.input("0123456789abcdef0123456789abcdef", cx);
    });
    fixture.update(|window, cx| {
        assert!(
            services::AppServices::session(cx)
                .read(cx)
                .setup_error()
                .is_none()
        );
        window.press("enter", cx);
    });
    // A valid Client ID alone is not enough: the Soloist API key is required
    // too, and the error moves focus to the empty key field.
    fixture.update(|window, cx| {
        assert_eq!(window.find("soloist-api-key-input").focused(), Some(true));
        assert!(
            services::AppServices::session(cx)
                .read(cx)
                .setup_error()
                .is_some()
        );
    });
    fixture.no_commands();
    fixture.update(|window, cx| {
        window.click("soloist-api-key-input", cx);
        window.input("spak_test-key", cx);
        window.press("enter", cx);
    });
    match fixture
        .backend
        .commands
        .try_recv()
        .expect("configuration command")
    {
        BackendCommand::ConfigureSpotify {
            client_id,
            soloist_api_key,
            ..
        } => {
            assert_eq!(client_id, "0123456789abcdef0123456789abcdef");
            assert_eq!(soloist_api_key, "spak_test-key");
        }
        command => panic!("unexpected command: {command:?}"),
    }
    fixture.no_commands();
}

#[test]
fn autoplay_switch_updates_preferences_and_rendered_state() {
    let mut fixture = Fixture::new(true);
    fixture.update(|window, cx| {
        assert_eq!(window.find("settings-autoplay").checked(), Some(true));
        window.click("settings-autoplay", cx);
    });
    fixture.update(|window, cx| {
        assert!(!services::AppServices::preferences(cx).autoplay);
        assert_eq!(window.find("settings-autoplay").checked(), Some(false));
        window.click("settings-autoplay", cx);
    });
    fixture.update(|window, cx| {
        assert!(services::AppServices::preferences(cx).autoplay);
        assert_eq!(window.find("settings-autoplay").checked(), Some(true));
    });
    fixture.no_commands_beyond_preferences();
}

#[test]
fn tab_rings_the_autoplay_switch_and_space_toggles_it() {
    let mut fixture = Fixture::new(true);
    let workspace = fixture.workspace.clone().expect("workspace fixture");
    let autoplay_ring_visible = move |window: &Window, cx: &mut App| {
        let workspace = workspace.upgrade().expect("live workspace");
        let settings = workspace.read(cx).settings.read(cx);
        components::is_focus_visible_within(settings.autoplay_focus(), window, cx)
    };
    fixture.update(|window, cx| assert!(!autoplay_ring_visible(window, cx)));

    fixture.tab_to("settings-autoplay");
    fixture.update(|window, cx| {
        assert!(autoplay_ring_visible(window, cx));
        assert_eq!(window.find("settings-autoplay").checked(), Some(true));
    });

    fixture.press("space");
    fixture.update(|window, cx| {
        assert!(!services::AppServices::preferences(cx).autoplay);
        assert_eq!(window.find("settings-autoplay").checked(), Some(false));
        assert!(autoplay_ring_visible(window, cx));
    });
    fixture.no_commands_beyond_preferences();
}

#[test]
fn queue_toggle_and_close_button_control_the_panel_without_backend_commands() {
    let mut fixture = Fixture::new(false);
    fixture.update(|window, cx| {
        assert!(window.try_find("close-queue").is_none());
        window.click("queue-toggle", cx);
    });
    fixture.update(|window, cx| {
        assert!(window.find("close-queue").visible());
        window.click("queue-toggle", cx);
    });
    fixture.update(|window, cx| {
        assert!(window.try_find("close-queue").is_none());
        window.click("queue-toggle", cx);
    });
    fixture.update(|window, cx| window.click("close-queue", cx));
    fixture.update(|window, _| assert!(window.try_find("close-queue").is_none()));
    fixture.no_commands();
}

#[test]
fn queue_keyboard_activation_preserves_playback_and_reports_expansion() {
    let mut fixture = Fixture::new(false);
    fixture.press("space");
    assert!(matches!(
        fixture
            .backend
            .commands
            .try_recv()
            .expect("playback shortcut"),
        BackendCommand::Resume
    ));
    let bounds = fixture.update(|window, _| window.find("queue-toggle").bounds());
    fixture.tab_to("queue-toggle");
    fixture.update(|window, _| {
        let button = window.find("queue-toggle");
        assert_eq!(button.role(), Some(gpui_kit::Role::Button));
        assert_eq!(button.label(), Some("Queue"));
        assert_eq!(button.expanded(), Some(false));
        assert_eq!(button.bounds(), bounds);
    });

    for (key, expanded) in [("space", true), ("enter", false), ("space", true)] {
        fixture.press(key);
        fixture.update(|window, cx| {
            assert_eq!(window.find("queue-toggle").expanded(), Some(expanded));
            assert_eq!(window.find("queue-toggle").focused(), Some(true));
            assert_eq!(window.find("queue-toggle").bounds(), bounds);
            assert_eq!(window.try_find("close-queue").is_some(), expanded);
            assert!(services::AppServices::player(cx).read(cx).playing());
        });
        fixture.no_commands();
    }
}

/// Plants a playing track with three queued behind it and opens the drawer,
/// the starting point for the queue-editing tests.
fn open_queue_with_three_upcoming(fixture: &mut Fixture) {
    fixture.player_event(BackendEvent::PlaybackSnapshotLoaded {
        current: track(0),
        next: vec![track(1), track(2), track(3)],
        position_ms: 0,
    });
    fixture.update(|window, cx| window.click("queue-toggle", cx));
    fixture.update(|window, _| assert!(window.find("close-queue").visible()));
    fixture.no_commands();
}

#[test]
fn queue_edit_menu_opens_without_playing_and_dismisses_outside() {
    let mut fixture = Fixture::new(false);
    open_queue_with_three_upcoming(&mut fixture);

    fixture.update(|window, cx| window.hover(("queue-track", 0usize), cx));
    fixture.update(|window, cx| window.click(("queue-actions", 0usize), cx));
    fixture.update(|window, _| {
        assert!(window.try_find(("queue-menu-up", 0usize)).is_some());
        assert!(window.try_find(("queue-menu-down", 0usize)).is_some());
        assert!(window.try_find(("queue-menu-remove", 0usize)).is_some());
    });
    fixture.no_commands();

    let elsewhere = fixture.update(|window, _| window.find("queue-current").bounds().center());
    fixture.mouse_down(elsewhere);
    fixture.mouse_up(elsewhere);
    fixture.update(|window, _| {
        assert!(window.try_find(("queue-menu-remove", 0usize)).is_none());
    });
    fixture.no_commands();
}

#[test]
fn removing_from_the_queue_targets_the_drawer_position() {
    let mut fixture = Fixture::new(false);
    open_queue_with_three_upcoming(&mut fixture);

    fixture.update(|window, cx| window.hover(("queue-track", 0usize), cx));
    fixture.update(|window, cx| window.click(("queue-actions", 0usize), cx));
    fixture.update(|window, cx| window.click(("queue-menu-remove", 0usize), cx));
    match fixture.backend.commands.try_recv().expect("queue remove") {
        BackendCommand::RemoveFromQueue { index } => assert_eq!(index, 0),
        command => panic!("unexpected command: {command:?}"),
    }
    fixture.update(|window, _| {
        assert!(window.try_find(("queue-menu-remove", 0usize)).is_none());
    });
    fixture.no_commands();
}

#[test]
fn moving_a_queued_track_sends_its_direction() {
    let mut fixture = Fixture::new(false);
    open_queue_with_three_upcoming(&mut fixture);

    fixture.update(|window, cx| window.hover(("queue-track", 0usize), cx));
    fixture.update(|window, cx| window.click(("queue-actions", 0usize), cx));
    fixture.update(|window, cx| window.click(("queue-menu-down", 0usize), cx));
    match fixture
        .backend
        .commands
        .try_recv()
        .expect("queue move down")
    {
        BackendCommand::ReorderQueueTrack { index, up } => {
            assert_eq!((index, up), (0, false));
        }
        command => panic!("unexpected command: {command:?}"),
    }
    fixture.no_commands();

    fixture.update(|window, cx| window.hover(("queue-track", 1usize), cx));
    fixture.update(|window, cx| window.click(("queue-actions", 1usize), cx));
    fixture.update(|window, cx| window.click(("queue-menu-up", 1usize), cx));
    match fixture.backend.commands.try_recv().expect("queue move up") {
        BackendCommand::ReorderQueueTrack { index, up } => {
            assert_eq!((index, up), (1, true));
        }
        command => panic!("unexpected command: {command:?}"),
    }
    fixture.no_commands();
}

#[test]
fn queue_move_entries_gray_out_at_the_edges_of_the_upcoming_list() {
    let mut fixture = Fixture::new(false);
    open_queue_with_three_upcoming(&mut fixture);

    // First upcoming: Move up is disabled and clicking it does nothing.
    fixture.update(|window, cx| window.hover(("queue-track", 0usize), cx));
    fixture.update(|window, cx| window.click(("queue-actions", 0usize), cx));
    fixture.update(|window, cx| window.click(("queue-menu-up", 0usize), cx));
    fixture.no_commands();

    // Toggling the More button puts the first menu away before the last
    // row's menu opens, so only one menu is ever showing.
    fixture.update(|window, cx| window.click(("queue-actions", 0usize), cx));
    fixture.update(|window, _| {
        assert!(window.try_find(("queue-menu-up", 0usize)).is_none());
    });

    // Last upcoming: Move down is disabled and clicking it does nothing.
    fixture.update(|window, cx| window.hover(("queue-track", 2usize), cx));
    fixture.update(|window, cx| window.click(("queue-actions", 2usize), cx));
    fixture.update(|window, cx| window.click(("queue-menu-down", 2usize), cx));
    fixture.no_commands();
}

/// Plants a playing track with the queue mirroring the daemon's own (a
/// whole context plays, so the daemon owns the list) and opens the drawer.
fn open_daemon_owned_queue(fixture: &mut Fixture) {
    fixture.player_event(BackendEvent::PlaybackContext {
        current: track(0),
        next: vec![track(1), track(2)],
        daemon_owned: true,
    });
    fixture.update(|window, cx| window.click("queue-toggle", cx));
    fixture.update(|window, _| assert!(window.find("close-queue").visible()));
    fixture.no_commands();
}

#[test]
fn the_daemon_owned_queue_disables_move_and_remove() {
    let mut fixture = Fixture::new(false);
    open_daemon_owned_queue(&mut fixture);

    // The daemon's WebSocket API takes additions only, so the menu grays
    // the actions out and clicking them does nothing.
    fixture.update(|window, cx| window.hover(("queue-track", 0usize), cx));
    fixture.update(|window, cx| window.click(("queue-actions", 0usize), cx));
    fixture.update(|window, cx| window.click(("queue-menu-down", 0usize), cx));
    fixture.no_commands();

    // Toggling the More button puts the first menu away before the next
    // row's menu opens, so only one menu is ever showing.
    fixture.update(|window, cx| window.click(("queue-actions", 0usize), cx));
    fixture.update(|window, cx| window.hover(("queue-track", 1usize), cx));
    fixture.update(|window, cx| window.click(("queue-actions", 1usize), cx));
    fixture.update(|window, cx| window.click(("queue-menu-remove", 1usize), cx));
    fixture.no_commands();
}

#[test]
fn play_next_in_a_daemon_owned_queue_degrades_to_an_append() {
    let mut fixture = Fixture::new(false);
    open_daemon_owned_queue(&mut fixture);

    // The command still rides out; the backend translates it into the
    // daemon's append. The drawer stays open here to close again behind it.
    fixture.update(|window, cx| window.click("queue-toggle", cx));
    fixture.update(|window, cx| window.hover(("spotify-track", 3usize), cx));
    fixture.update(|window, cx| window.click(("track-actions", 3usize), cx));
    fixture.update(|window, cx| window.click(("track-menu-next", 3usize), cx));
    match fixture.backend.commands.try_recv().expect("play next") {
        BackendCommand::PlayNext(_) => {}
        command => panic!("unexpected command: {command:?}"),
    }
    // And the drawer scrolls to the end, where the daemon will play it,
    // not to the top the way it does when riddim owns the queue.
    fixture.player_event(BackendEvent::PlaybackContext {
        current: track(0),
        next: vec![track(1), track(2), track(3)],
        daemon_owned: true,
    });
    fixture.update(|_, cx| {
        assert_eq!(
            services::AppServices::player(cx).read(cx).landing(),
            Some((1, 2))
        );
    });
}

#[test]
fn escape_takes_down_the_queue_menu_before_the_drawer() {
    let mut fixture = Fixture::new(false);
    open_queue_with_three_upcoming(&mut fixture);

    fixture.update(|window, cx| window.hover(("queue-track", 0usize), cx));
    fixture.update(|window, cx| window.click(("queue-actions", 0usize), cx));
    fixture.update(|window, _| assert!(window.try_find(("queue-menu-remove", 0usize)).is_some()));

    // The first press spends itself on the row menu.
    fixture.press("escape");
    fixture.update(|window, _| {
        assert!(window.try_find(("queue-menu-remove", 0usize)).is_none());
        assert!(window.try_find("close-queue").is_some());
    });

    // The second one closes the drawer.
    fixture.press("escape");
    fixture.update(|window, _| assert!(window.try_find("close-queue").is_none()));
    fixture.no_commands();
}

#[test]
fn keyboard_focus_reveals_the_queue_row_more_button() {
    let mut fixture = Fixture::new(false);
    open_queue_with_three_upcoming(&mut fixture);

    fixture.update(|window, _| {
        assert!(!window.find(("queue-actions", 0usize)).visible());
    });
    // Tabbing through the drawer has to light the More button up: keyboard
    // focus has no hover to reveal it. The button's focus handle is its own,
    // so the reveal itself is what the walk asserts.
    for _ in 0..MAX_TAB_STOPS {
        let revealed = fixture.update(|window, _| window.find(("queue-actions", 0usize)).visible());
        if revealed {
            return;
        }
        fixture.press("tab");
    }
    panic!("Tab never revealed the queue row More button");
}

#[test]
fn queuing_a_track_confirms_with_a_notice() {
    let mut fixture = Fixture::new(false);
    fixture.player_event(BackendEvent::PlaybackSnapshotLoaded {
        current: track(0),
        next: vec![track(1)],
        position_ms: 0,
    });

    fixture.update(|window, cx| window.hover(("spotify-track", 2usize), cx));
    fixture.update(|window, cx| window.click(("track-actions", 2usize), cx));
    fixture.update(|window, cx| window.click(("track-menu-next", 2usize), cx));
    match fixture.backend.commands.try_recv().expect("queue add") {
        BackendCommand::PlayNext(_) => {}
        command => panic!("unexpected command: {command:?}"),
    }
    fixture.update(|window, _| {
        assert!(window.try_find("dismiss-action-notice").is_some());
    });
    fixture.no_commands();
}

#[test]
fn a_delivered_queue_add_records_a_landing_for_the_drawer() {
    let mut fixture = Fixture::new(false);
    fixture.player_event(BackendEvent::PlaybackSnapshotLoaded {
        current: track(0),
        next: vec![track(1)],
        position_ms: 0,
    });

    // The landing only counts once the backend reports the context the
    // addition produced; before that there is nothing to scroll to.
    fixture.update(|window, cx| window.hover(("spotify-track", 2usize), cx));
    fixture.update(|window, cx| window.click(("track-actions", 2usize), cx));
    fixture.update(|window, cx| window.click(("track-menu-next", 2usize), cx));
    match fixture.backend.commands.try_recv().expect("play next") {
        BackendCommand::PlayNext(_) => {}
        command => panic!("unexpected command: {command:?}"),
    }
    fixture.update(|_, cx| {
        assert_eq!(services::AppServices::player(cx).read(cx).landing(), None);
    });

    // "Play next" lands the track first among the upcoming rows.
    fixture.player_event(BackendEvent::PlaybackContext {
        current: track(0),
        next: vec![track(2), track(1)],
        daemon_owned: false,
    });
    fixture.update(|_, cx| {
        assert_eq!(
            services::AppServices::player(cx).read(cx).landing(),
            Some((1, 0))
        );
    });

    // "Add to queue" lands it at the end, tagged as a new landing even
    // though a longer queue puts later adds on the same row.
    fixture.update(|window, cx| window.hover(("spotify-track", 3usize), cx));
    fixture.update(|window, cx| window.click(("track-actions", 3usize), cx));
    fixture.update(|window, cx| window.click(("track-menu-queue", 3usize), cx));
    match fixture.backend.commands.try_recv().expect("add to queue") {
        BackendCommand::AppendToQueue(_) => {}
        command => panic!("unexpected command: {command:?}"),
    }
    fixture.player_event(BackendEvent::PlaybackContext {
        current: track(0),
        next: vec![track(2), track(1), track(3)],
        daemon_owned: false,
    });
    fixture.update(|_, cx| {
        assert_eq!(
            services::AppServices::player(cx).read(cx).landing(),
            Some((2, 2))
        );
    });
    fixture.no_commands();
}

#[test]
fn duplicate_track_actions_preserve_row_index() {
    let mut fixture = Fixture::new(false);
    fixture.update(|window, cx| window.hover(("spotify-track", 2usize), cx));
    fixture.update(|window, cx| window.click(("track-actions", 2usize), cx));
    fixture.update(|window, cx| {
        assert!(window.try_find(("track-menu-play", 1usize)).is_none());
        window.click(("track-menu-play", 2usize), cx);
    });
    match fixture.backend.commands.try_recv().expect("play command") {
        BackendCommand::PlayContext { tracks, index } => {
            assert_eq!(index, 2);
            assert_eq!(tracks.len(), 4);
            assert_eq!(tracks[1].source_id, tracks[2].source_id);
            assert_eq!(tracks[index].source_id, track(1).source_id);
        }
        command => panic!("unexpected command: {command:?}"),
    }
    fixture.no_commands();
}

/// A point on the menu surface just above `item`, in the menu's own padding,
/// so a press there lands on the menu rather than on any item in it.
fn menu_padding_above(item: &ElementSnapshot) -> Point<gpui_kit::Pixels> {
    let bounds = item.bounds();
    point(bounds.center().x, bounds.origin.y - px(2.))
}

#[test]
fn pressing_inside_the_track_menu_keeps_it_open_without_playing_the_row_beneath() {
    let mut fixture = Fixture::new(false);
    fixture.update(|window, cx| window.hover(("spotify-track", 1usize), cx));
    fixture.update(|window, cx| window.click(("track-actions", 1usize), cx));
    let menu_padding =
        fixture.update(|window, _| menu_padding_above(&window.find(("track-menu-play", 1usize))));
    let row_beneath = fixture.update(|window, _| window.find(("spotify-track", 1usize)).bounds());
    assert!(row_beneath.contains(&menu_padding));

    fixture.mouse_down(menu_padding);
    fixture.mouse_up(menu_padding);

    fixture.update(|window, _| assert!(window.try_find(("track-menu-play", 1usize)).is_some()));
    fixture.no_commands();
}

#[test]
fn pressing_inside_the_account_menu_keeps_it_open_and_its_items_still_act() {
    let mut fixture = Fixture::new(false);
    fixture.update(|window, cx| window.click("account", cx));
    let menu_padding =
        fixture.update(|window, _| menu_padding_above(&window.find("account-settings")));

    fixture.mouse_down(menu_padding);
    fixture.mouse_up(menu_padding);
    fixture.update(|window, _| assert!(window.try_find("account-settings").is_some()));

    fixture.update(|window, cx| window.click("account-settings", cx));
    assert_eq!(fixture.route(), Route::Settings);
    fixture.no_commands();
}

#[test]
fn mute_sends_volume_and_restores_the_previous_level() {
    let mut fixture = Fixture::new(false);
    let initial = fixture.update(|_, cx| services::AppServices::player(cx).read(cx).volume());
    fixture.update(|window, cx| window.click("volume", cx));
    assert_eq!(*fixture.backend.volume.borrow_and_update(), 0.);
    fixture.update(|window, cx| window.click("volume", cx));
    assert_eq!(*fixture.backend.volume.borrow_and_update(), initial);
    // The mute level rides along as a preference write now.
    fixture.no_commands_beyond_preferences();
}

#[test]
fn clicking_a_track_heart_toggles_its_liked_state() {
    let mut fixture = Fixture::new(false);
    fixture.seed_playlists(&[]);

    // Liked Songs is the opening route, so the seeded rows are on screen and
    // their hearts show filled. Clicking track(0)'s heart unlikes it — the
    // write rides to the backend and the row leaves the list optimistically.
    fixture.update(|window, cx| window.click(("track-like", 0usize), cx));
    match fixture.backend.commands.try_recv() {
        Ok(BackendCommand::SetTrackLiked { liked, .. }) => assert!(!liked),
        other => panic!("expected a like write, got {other:?}"),
    }
    fixture.update(|_, cx| {
        let library = services::AppServices::library(cx).read(cx);
        assert!(!library.is_track_liked(&track(0)));
        assert!(library.is_track_liked(&track(1)));
    });
    fixture.no_commands();
}

#[test]
fn the_track_menu_toggles_liked_songs() {
    let mut fixture = Fixture::new(false);
    fixture.seed_playlists(&[]);

    // Liked Songs is the opening route, so the seeded rows are liked and
    // the menu offers the remove. Opening the menu must not play the row.
    fixture.update(|window, cx| window.hover(("spotify-track", 0usize), cx));
    fixture.update(|window, cx| window.click(("track-actions", 0usize), cx));
    fixture.update(|window, cx| window.click(("track-menu-like", 0usize), cx));
    match fixture.backend.commands.try_recv() {
        Ok(BackendCommand::SetTrackLiked { track, liked }) => {
            assert_eq!(track.source_id, "track-0");
            assert!(!liked);
        }
        other => panic!("expected a like write, got {other:?}"),
    }
    fixture.update(|_, cx| {
        assert!(
            !services::AppServices::library(cx)
                .read(cx)
                .is_track_liked(&track(0))
        );
    });
    fixture.no_commands();
}

#[test]
fn liking_survives_a_daemon_owned_queue() {
    let mut fixture = Fixture::new(false);
    open_daemon_owned_queue(&mut fixture);

    // Move and remove belong to the daemon in this mode, but liking is a
    // library write on the track itself, so the entry still acts. The
    // drawer's rows are the upcoming tracks; the now-playing one sits
    // above them, and the fixture library starts with every track liked.
    fixture.update(|window, cx| window.hover(("queue-track", 0usize), cx));
    fixture.update(|window, cx| window.click(("queue-actions", 0usize), cx));
    fixture.update(|window, cx| window.click(("queue-menu-like", 0usize), cx));
    match fixture.backend.commands.try_recv() {
        Ok(BackendCommand::SetTrackLiked { track, liked }) => {
            assert_eq!(track.source_id, "track-1");
            assert!(!liked);
        }
        other => panic!("expected a like write, got {other:?}"),
    }
    fixture.update(|_, cx| {
        assert!(
            !services::AppServices::library(cx)
                .read(cx)
                .is_track_liked(&track(1))
        );
    });
    fixture.no_commands();
}

fn artist_ref(name: &str, source_id: &str) -> model::ArtistRef {
    model::ArtistRef {
        name: name.into(),
        source_id: Some(source_id.into()),
        spotify_uri: Some(format!("spotify:artist:{source_id}")),
    }
}

/// A track Spotify fully described, with two credited artists and an album.
fn credited_track() -> model::Track {
    let mut track = track(0);
    track.artist = "Frankie Valli, The Four Seasons".into();
    track.artists = vec![
        artist_ref("Frankie Valli", "artist-valli"),
        artist_ref("The Four Seasons", "artist-seasons"),
    ];
    track.album_ref = Some(model::AlbumRef {
        name: "Grease".into(),
        source_id: Some("album-grease".into()),
        spotify_uri: Some("spotify:album:album-grease".into()),
        artwork_url: None,
    });
    track
}

#[test]
fn player_bar_opens_each_credited_artist_and_the_album_separately() {
    let mut fixture = Fixture::new(false);
    fixture.play(credited_track());
    fixture.no_commands();

    fixture.update(|window, cx| window.click(("player-artist", 1usize), cx));
    assert_eq!(fixture.requested_artist(), "artist-seasons");
    assert_eq!(fixture.route(), Route::Artist);

    fixture.update(|window, cx| window.click(("player-artist", 0usize), cx));
    assert_eq!(fixture.requested_artist(), "artist-valli");
    assert_eq!(fixture.route(), Route::Artist);

    fixture.update(|window, cx| window.click("player-artwork", cx));
    assert_eq!(fixture.requested_album(), "album-grease");
    assert_eq!(fixture.route(), Route::Album);

    // Dropping the album reply above failed that load, so the title retries it.
    fixture.update(|window, cx| window.click("player-title", cx));
    assert_eq!(fixture.requested_album(), "album-grease");
    assert_eq!(fixture.route(), Route::Album);
    fixture.no_commands();
}

#[test]
fn player_bar_title_opens_the_album_from_the_keyboard() {
    let mut fixture = Fixture::new(false);
    fixture.play(credited_track());
    fixture.press(&format!("{}-k", primary_modifier()));
    assert_eq!(fixture.route(), Route::Search);

    fixture.tab_to("player-title");
    fixture.update(|window, _| {
        assert_eq!(
            window.find("player-title").role(),
            Some(gpui_kit::Role::Link)
        );
    });
    fixture.press("enter");
    assert_eq!(fixture.requested_album(), "album-grease");
    assert_eq!(fixture.route(), Route::Album);
    fixture.no_commands();
}

#[test]
fn player_bar_credits_without_references_stay_plain() {
    let mut fixture = Fixture::new(false);
    fixture.update(|window, _| {
        assert!(window.try_find("player-artwork").is_none());
        assert!(window.try_find("player-title").is_none());
        assert!(window.try_find(("player-artist", 0usize)).is_none());
    });
    fixture.no_commands();
}

#[test]
fn the_shuffle_button_toggles_and_the_daemon_settles_it() {
    let mut fixture = Fixture::new(false);
    fixture.update(|window, cx| window.click("shuffle", cx));
    assert!(matches!(
        fixture.backend.commands.try_recv().expect("shuffle on"),
        BackendCommand::SetShuffle(true)
    ));
    fixture.update(|window, cx| window.click("shuffle", cx));
    assert!(matches!(
        fixture.backend.commands.try_recv().expect("shuffle off"),
        BackendCommand::SetShuffle(false)
    ));
    fixture.no_commands();
}

#[test]
fn the_repeat_button_cycles_off_context_then_track() {
    let mut fixture = Fixture::new(false);
    fixture.update(|window, cx| window.click("repeat", cx));
    assert!(matches!(
        fixture.backend.commands.try_recv().expect("repeat context"),
        BackendCommand::SetRepeat(soloist::RepeatMode::Context)
    ));
    fixture.update(|window, cx| window.click("repeat", cx));
    assert!(matches!(
        fixture.backend.commands.try_recv().expect("repeat track"),
        BackendCommand::SetRepeat(soloist::RepeatMode::Track)
    ));
    fixture.update(|window, cx| window.click("repeat", cx));
    assert!(matches!(
        fixture.backend.commands.try_recv().expect("repeat off"),
        BackendCommand::SetRepeat(soloist::RepeatMode::Off)
    ));
    fixture.no_commands();
}

#[test]
fn an_action_the_daemon_does_not_offer_is_inert() {
    let mut fixture = Fixture::new(false);
    fixture.player_event(BackendEvent::PlaybackOptionsChanged {
        options: soloist::PlaybackOptions {
            shuffle: Some(false),
            repeat: Some(soloist::RepeatMode::Off),
            available_actions: vec![
                "pause".into(),
                "resume".into(),
                "repeat".into(),
                "skip_next".into(),
                "skip_prev".into(),
            ],
        },
    });
    // The daemon restricts but does not censor: shuffle stays visible,
    // muted, and clicking it moves nothing.
    fixture.update(|window, cx| {
        assert!(window.try_find("shuffle").is_some());
        window.click("shuffle", cx);
    });
    fixture.no_commands();
    // Repeat is still offered.
    fixture.update(|window, cx| window.click("repeat", cx));
    assert!(matches!(
        fixture.backend.commands.try_recv().expect("repeat context"),
        BackendCommand::SetRepeat(soloist::RepeatMode::Context)
    ));
    fixture.no_commands();
}

#[test]
fn unavailable_live_track_keeps_the_queue_and_skips_ahead() {
    let mut fixture = Fixture::new(false);
    fixture.player_event(BackendEvent::Playing {
        spotify_uri: "spotify:track:track-0".into(),
    });
    assert_eq!(fixture.marked_played(), "track-0");
    fixture.player_event(BackendEvent::TrackFailed {
        spotify_uri: "spotify:track:track-0".into(),
        error: "Spotify cannot play this track".into(),
    });
    fixture.update(|_, cx| {
        let player = services::AppServices::player(cx).read(cx);
        assert_eq!(
            player.now_playing().map(|track| track.source_id.as_str()),
            Some("track-0")
        );
        assert!(!player.playing());
    });
    assert_eq!(fixture.queued_source_ids(), ["track-1", "track-2"]);
    assert!(matches!(
        fixture.backend.commands.try_recv(),
        Ok(BackendCommand::Next)
    ));
    fixture.no_commands();
}

#[test]
fn stale_track_failure_does_not_skip_ahead() {
    let mut fixture = Fixture::new(false);
    fixture.player_event(BackendEvent::TrackFailed {
        spotify_uri: "spotify:track:track-9".into(),
        error: "Spotify cannot play this track".into(),
    });
    assert_eq!(fixture.queued_source_ids(), ["track-1", "track-2"]);
    fixture.no_commands();
}

#[test]
fn track_failure_during_reconnect_does_not_skip_ahead() {
    let mut fixture = Fixture::new(false);
    fixture.player_event(BackendEvent::PlaybackReconnecting);
    fixture.player_event(BackendEvent::TrackFailed {
        spotify_uri: "spotify:track:track-0".into(),
        error: "Spotify cannot play this track".into(),
    });
    assert_eq!(fixture.queued_source_ids(), ["track-1", "track-2"]);
    fixture.no_commands();
}

#[test]
fn history_is_recorded_once_the_track_plays_and_only_once() {
    let mut fixture = Fixture::new(false);
    fixture.player_event(BackendEvent::PlaybackContext {
        current: track(3),
        next: vec![track(4)],
        daemon_owned: false,
    });
    fixture.no_commands();
    fixture.player_event(BackendEvent::Playing {
        spotify_uri: "spotify:track:track-3".into(),
    });
    assert_eq!(fixture.marked_played(), "track-3");
    fixture.player_event(BackendEvent::Playing {
        spotify_uri: "spotify:track:track-3".into(),
    });
    fixture.no_commands();
}

#[test]
fn a_track_that_fails_to_play_is_not_recorded() {
    let mut fixture = Fixture::new(false);
    fixture.player_event(BackendEvent::PlaybackContext {
        current: track(3),
        next: vec![track(4)],
        daemon_owned: false,
    });
    fixture.player_event(BackendEvent::TrackFailed {
        spotify_uri: "spotify:track:track-3".into(),
        error: "Spotify cannot play this track".into(),
    });
    assert!(matches!(
        fixture.backend.commands.try_recv(),
        Ok(BackendCommand::Next)
    ));
    fixture.no_commands();
}

#[test]
fn a_track_resumed_after_restart_is_recorded_when_it_plays() {
    let mut fixture = Fixture::new(false);
    fixture.player_event(BackendEvent::Playing {
        spotify_uri: "spotify:track:track-0".into(),
    });
    assert_eq!(fixture.marked_played(), "track-0");
    fixture.no_commands();
}

#[test]
fn a_reconnect_mid_track_records_history_once() {
    let mut fixture = Fixture::new(false);
    fixture.player_event(BackendEvent::PlaybackContext {
        current: track(3),
        next: vec![track(4)],
        daemon_owned: false,
    });
    fixture.player_event(BackendEvent::PlaybackReconnecting);
    fixture.player_event(BackendEvent::Playing {
        spotify_uri: "spotify:track:track-3".into(),
    });
    fixture.no_commands();
    fixture.player_event(BackendEvent::PlaybackReconnected);
    assert!(matches!(
        fixture.backend.commands.try_recv(),
        Ok(BackendCommand::RestorePlayback { .. })
    ));
    fixture.player_event(BackendEvent::PlaybackRestored {
        position_ms: 0,
        playing: true,
    });
    fixture.player_event(BackendEvent::Playing {
        spotify_uri: "spotify:track:track-3".into(),
    });
    assert_eq!(fixture.marked_played(), "track-3");
    fixture.player_event(BackendEvent::Playing {
        spotify_uri: "spotify:track:track-3".into(),
    });
    fixture.no_commands();
}

/// The whole point of the scrub gesture: the position follows the pointer, and
/// the backend hears about it once, when the gesture ends.
#[test]
fn scrubbing_seeks_once_on_release_at_the_position_under_the_pointer() {
    let mut fixture = Fixture::new(false);
    fixture.player_event(BackendEvent::PlaybackContext {
        current: track(3),
        next: Vec::new(),
        daemon_owned: false,
    });
    fixture.no_commands();

    let bounds = fixture.update(|window, _| window.find("progress-slider").bounds());
    let at = |fraction: f32| {
        point(
            bounds.origin.x + bounds.size.width * fraction,
            bounds.center().y,
        )
    };
    fixture.update(|window, cx| window.drag(at(0.25), at(0.75), cx));

    // track(3) runs 240s, so releasing three quarters along asks for 3:00.
    match fixture.backend.commands.try_recv().expect("a seek") {
        BackendCommand::Seek(position_ms) => assert!(
            position_ms.abs_diff(180_000) < 2_000,
            "expected roughly 180000ms, got {position_ms}"
        ),
        other => panic!("expected a seek, got {other:?}"),
    }
    fixture.no_commands();
}

/// The seek maps through the track's painted bounds, so it stays correct when
/// the window is a size the layout constants were never written for.
#[test]
fn scrubbing_maps_through_the_painted_track_at_any_window_width() {
    for width in [1280., 1000., 760.] {
        let mut fixture = Fixture::at_width(width);
        fixture.player_event(BackendEvent::PlaybackContext {
            current: track(3),
            next: Vec::new(),
            daemon_owned: false,
        });
        fixture.no_commands();

        let bounds = fixture.update(|window, _| window.find("progress-slider").bounds());
        let middle = point(bounds.origin.x + bounds.size.width * 0.5, bounds.center().y);
        fixture.update(|window, cx| window.drag(middle, middle, cx));

        match fixture.backend.commands.try_recv().expect("a seek") {
            BackendCommand::Seek(position_ms) => assert!(
                position_ms.abs_diff(120_000) < 2_000,
                "at width {width}: expected roughly 120000ms, got {position_ms}"
            ),
            other => panic!("expected a seek, got {other:?}"),
        }
    }
}

#[test]
fn arrow_keys_seek_once_the_scrubber_has_focus() {
    let mut fixture = Fixture::new(false);
    fixture.player_event(BackendEvent::PlaybackContext {
        current: track(3),
        next: Vec::new(),
        daemon_owned: false,
    });
    fixture.no_commands();

    fixture.update(|window, cx| window.click("progress-slider", cx));
    fixture.backend.commands.try_recv().expect("the click seek");
    fixture.update(|window, cx| window.press("right", cx));

    match fixture.backend.commands.try_recv().expect("a seek") {
        BackendCommand::Seek(position_ms) => assert!(
            position_ms.abs_diff(125_000) < 2_000,
            "expected roughly 125000ms, got {position_ms}"
        ),
        other => panic!("expected a seek, got {other:?}"),
    }
}

/// Escape during a scrub abandons it. No seek was ever sent, so there is
/// nothing to undo: commanding one would rewind playback by the drag's length.
#[test]
fn escape_during_a_scrub_abandons_it_without_seeking() {
    let mut fixture = Fixture::new(false);
    fixture.player_event(BackendEvent::PlaybackContext {
        current: track(3),
        next: Vec::new(),
        daemon_owned: false,
    });
    fixture.no_commands();

    let bounds = fixture.update(|window, _| window.find("progress-slider").bounds());
    let at = |fraction: f32| {
        point(
            bounds.origin.x + bounds.size.width * fraction,
            bounds.center().y,
        )
    };
    fixture.mouse_down(at(0.25));
    fixture.mouse_move_to(at(0.75));
    fixture.press("escape");
    fixture.no_commands();

    fixture.mouse_up(at(0.75));
    fixture.no_commands();
}

/// A gesture belongs to the track it began on. If that track goes away the
/// press must not commit against whatever is playing by the time it is released.
#[test]
fn a_scrub_whose_track_ends_mid_gesture_does_not_seek_the_next_one() {
    let mut fixture = Fixture::new(false);
    fixture.player_event(BackendEvent::PlaybackContext {
        current: track(3),
        next: Vec::new(),
        daemon_owned: false,
    });
    fixture.no_commands();

    let bounds = fixture.update(|window, _| window.find("progress-slider").bounds());
    let at = |fraction: f32| {
        point(
            bounds.origin.x + bounds.size.width * fraction,
            bounds.center().y,
        )
    };
    fixture.mouse_down(at(0.25));
    fixture.mouse_move_to(at(0.75));

    fixture.player_event(BackendEvent::PlaybackContext {
        current: track(7),
        next: Vec::new(),
        daemon_owned: false,
    });
    fixture.mouse_up(at(0.75));
    fixture.no_commands();
}

/// Guards the split press/move/release helpers the cancel tests rely on: the
/// preview has to actually follow the pointer, or those tests would pass for
/// the wrong reason. gpui's first qualifying move only opens the drag, so the
/// preview tracks from the second move onwards.
#[test]
fn a_scrub_preview_follows_the_pointer_before_it_commits() {
    let mut fixture = Fixture::new(false);
    fixture.player_event(BackendEvent::PlaybackContext {
        current: track(3),
        next: Vec::new(),
        daemon_owned: false,
    });
    fixture.no_commands();

    let bounds = fixture.update(|window, _| window.find("progress-slider").bounds());
    let at = |fraction: f32| {
        point(
            bounds.origin.x + bounds.size.width * fraction,
            bounds.center().y,
        )
    };
    fixture.mouse_down(at(0.25));
    fixture.mouse_move_to(at(0.5));
    fixture.mouse_move_to(at(0.75));
    fixture.no_commands();
    fixture.mouse_up(at(0.75));

    match fixture.backend.commands.try_recv().expect("a seek") {
        BackendCommand::Seek(position_ms) => assert!(
            position_ms.abs_diff(180_000) < 2_000,
            "expected roughly 180000ms, got {position_ms}"
        ),
        other => panic!("expected a seek, got {other:?}"),
    }
}

/// End means the end. Landing there finishes the track and moves on, which is
/// what every other player does.
#[test]
fn seeking_to_the_end_lands_on_the_end() {
    let mut fixture = Fixture::new(false);
    fixture.player_event(BackendEvent::PlaybackContext {
        current: track(3),
        next: Vec::new(),
        daemon_owned: false,
    });
    fixture.no_commands();

    fixture.update(|window, cx| window.click("progress-slider", cx));
    fixture.backend.commands.try_recv().expect("the click seek");
    fixture.press("end");

    match fixture.backend.commands.try_recv().expect("a seek") {
        BackendCommand::Seek(position_ms) => assert_eq!(position_ms, 240_000),
        other => panic!("expected a seek, got {other:?}"),
    }
}

#[test]
fn closing_the_main_window_releases_the_workspace_while_services_keep_emitting() {
    let mut fixture = Fixture::new(false);
    let workspace = fixture.workspace.clone().expect("workspace fixture");
    fixture
        .cx
        .update_window(fixture.window.into(), |_, window, _| window.remove_window())
        .expect("fixture window");
    fixture.cx.run_until_parked();
    fixture.cx.update(|cx| {
        assert!(workspace.upgrade().is_none());
        services::AppServices::session(cx).update(cx, |session, cx| {
            session.handle_backend_event(BackendEvent::SetupRequired, cx);
        });
        services::AppServices::library(cx).update(cx, |library, cx| {
            library.handle_backend_event(
                BackendEvent::LibraryLoaded {
                    generation: 0,
                    liked_tracks: vec![track(0)],
                    playlists: Vec::new(),
                },
                0,
                cx,
            );
        });
    });
    fixture.cx.run_until_parked();
}

#[test]
fn reduced_motion_toggles_the_sidebar_straight_to_its_final_width() {
    let mut fixture = Fixture::new(false);
    let workspace = fixture.workspace.clone().expect("workspace fixture");
    let sidebar_width = move |cx: &mut App| {
        let workspace = workspace.upgrade().expect("live workspace");
        workspace.read(cx).sidebar.read(cx).rendered_width()
    };
    // The collapsed rail clips the toggle, so press where its logo stays visible.
    let logo = point(px(20.), px(20.));
    fixture.update(|window, cx| {
        cx.set_reduce_motion(true);
        assert_eq!(sidebar_width(cx), EXPANDED_SIDEBAR_WIDTH);
        window.click_at("sidebar-toggle", logo, cx);
    });
    let collapsed_width = fixture.update(|_, cx| sidebar_width(cx));
    assert_eq!(collapsed_width, COLLAPSED_SIDEBAR_WIDTH);

    fixture.update(|window, cx| window.click_at("sidebar-toggle", logo, cx));
    let expanded_width = fixture.update(|_, cx| sidebar_width(cx));
    assert_eq!(expanded_width, EXPANDED_SIDEBAR_WIDTH);
}

#[test]
fn tab_reaches_the_sidebar_rows_and_enter_opens_the_focused_row() {
    let mut fixture = Fixture::new(false);
    fixture.tab_to("nav-playlist");

    fixture.press("enter");
    assert_eq!(fixture.route(), Route::Playlists);
    assert!(fixture.focused("nav-playlist"));
    fixture.no_commands();
}

#[test]
fn space_activates_a_focused_transport_control_instead_of_toggling_playback() {
    let mut fixture = Fixture::new(false);
    fixture.tab_to("progress-slider");
    fixture.press("shift-tab");

    fixture.press("space");
    assert!(matches!(
        fixture.backend.commands.try_recv().expect("next track"),
        BackendCommand::Next
    ));
    fixture.no_commands();
}

#[test]
fn a_pointer_press_leaves_keyboard_focus_with_the_workspace() {
    let mut fixture = Fixture::new(false);
    fixture.press(&format!("{}-k", primary_modifier()));
    assert!(fixture.focused("search-input"));

    fixture.update(|window, cx| window.click("nav-playlist", cx));
    assert_eq!(fixture.route(), Route::Playlists);
    assert!(!fixture.focused("nav-playlist"));
    assert!(!fixture.focused("search-input"));

    fixture.press("space");
    assert!(matches!(
        fixture
            .backend
            .commands
            .try_recv()
            .expect("playback shortcut"),
        BackendCommand::Resume
    ));
    fixture.no_commands();
}

#[test]
fn the_play_button_and_space_drive_the_same_playback_toggle() {
    let mut fixture = Fixture::new(false);
    fixture.update(|window, cx| window.click("play-toggle", cx));
    assert!(matches!(
        fixture.backend.commands.try_recv().expect("play button"),
        BackendCommand::Resume
    ));
    fixture.update(|_, cx| assert!(services::AppServices::player(cx).read(cx).playing()));

    fixture.press("space");
    assert!(matches!(
        fixture
            .backend
            .commands
            .try_recv()
            .expect("playback shortcut"),
        BackendCommand::Pause
    ));
    fixture.update(|_, cx| assert!(!services::AppServices::player(cx).read(cx).playing()));
    fixture.no_commands();
}

#[test]
fn escape_cancels_the_sign_in_app_change_wherever_keyboard_focus_is() {
    for tab_presses in 0..10 {
        let mut fixture = Fixture::sign_in_window();
        fixture.update(|_, cx| {
            services::AppServices::session(cx)
                .update(cx, |session, cx| session.request_app_change(cx));
        });
        for _ in 0..tab_presses {
            fixture.press("tab");
        }
        fixture.press("escape");
        let open = fixture.app_change_confirmation_open();
        assert!(
            !open,
            "Escape left the confirmation open after {tab_presses} Tab presses"
        );
        fixture.no_commands();
    }
}

#[test]
fn picking_a_playlist_from_the_picker_sends_the_track_to_it() {
    let mut fixture = Fixture::new(false);
    fixture.seed_playlists(&[playlist(0, "Road trip"), playlist(1, "Deep focus")]);
    fixture.update(|window, cx| {
        window.hover(("spotify-track", 0usize), cx);
        window.click(("track-actions", 0usize), cx);
    });
    fixture.update(|window, cx| window.click(("track-menu-add-playlist", 0usize), cx));
    fixture.update(|window, _| assert!(window.try_find("picker-search-field").is_some()));
    // The search field opens focused, so typing filters the rows at once.
    fixture.update(|window, cx| {
        window.input("deep", cx);
        assert!(window.try_find(("picker-playlist", 0usize)).is_some());
        assert!(window.try_find(("picker-playlist", 1usize)).is_none());
    });
    fixture.update(|window, cx| window.click(("picker-playlist", 0usize), cx));
    match fixture
        .backend
        .commands
        .try_recv()
        .expect("add-to-playlist command")
    {
        BackendCommand::AddToPlaylist {
            source_id, uris, ..
        } => {
            assert_eq!(source_id, "list-1");
            assert_eq!(uris, vec!["spotify:track:track-0"]);
        }
        command => panic!("unexpected command: {command:?}"),
    }
    fixture.no_commands();
    fixture.update(|window, _| assert!(window.try_find("picker-search-field").is_none()));
}

#[test]
fn creating_a_playlist_from_the_picker_sends_its_name_and_closes() {
    let mut fixture = Fixture::new(false);
    fixture.update(|window, cx| {
        window.hover(("spotify-track", 0usize), cx);
        window.click(("track-actions", 0usize), cx);
    });
    fixture.update(|window, cx| window.click(("track-menu-add-playlist", 0usize), cx));
    fixture.update(|window, cx| {
        window.click("picker-create-row", cx);
    });
    fixture.update(|window, cx| {
        assert_eq!(window.find("picker-name-input").focused(), Some(true));
        window.input("Evening", cx);
        window.press("space", cx);
        window.input("drive", cx);
    });
    fixture.update(|window, cx| window.press("enter", cx));
    match fixture
        .backend
        .commands
        .try_recv()
        .expect("create-playlist command")
    {
        BackendCommand::CreatePlaylist { name, .. } => assert_eq!(name, "Evening drive"),
        command => panic!("unexpected command: {command:?}"),
    }
    fixture.no_commands();
    fixture.update(|window, _| assert!(window.try_find("picker-name-field").is_none()));
}

#[test]
fn sidebar_new_playlist_opens_the_create_form_and_names_it() {
    let mut fixture = Fixture::new(false);
    fixture.update(|window, cx| {
        window.click("new-playlist", cx);
        assert!(window.try_find("picker-list").is_none());
    });
    fixture.update(|window, cx| {
        assert_eq!(window.find("picker-name-input").focused(), Some(true));
        window.input("Evening", cx);
        window.press("space", cx);
        window.input("drive", cx);
    });
    fixture.update(|window, cx| window.press("enter", cx));
    match fixture
        .backend
        .commands
        .try_recv()
        .expect("create-playlist command")
    {
        BackendCommand::CreatePlaylist { name, .. } => assert_eq!(name, "Evening drive"),
        command => panic!("unexpected command: {command:?}"),
    }
    fixture.no_commands();
}

#[test]
fn escape_dismisses_the_playlist_picker_without_sending_anything() {
    let mut fixture = Fixture::new(false);
    fixture.seed_playlists(&[playlist(0, "Road trip")]);
    fixture.update(|window, cx| {
        window.hover(("spotify-track", 0usize), cx);
        window.click(("track-actions", 0usize), cx);
    });
    fixture.update(|window, cx| window.click(("track-menu-add-playlist", 0usize), cx));
    fixture.update(|window, _| assert!(window.try_find("picker-search-field").is_some()));
    fixture.press("escape");
    fixture.update(|window, _| assert!(window.try_find("picker-search-field").is_none()));
    fixture.no_commands();
}

#[test]
fn an_owned_playlist_menu_removes_the_row_from_it() {
    let mut fixture = Fixture::new(false);
    fixture.sign_in_profile();
    fixture.open_playlist_page(owned_playlist(0, "Road trip"), &[track(0), track(1)]);
    fixture.update(|window, cx| {
        window.hover(("spotify-track", 0usize), cx);
        window.click(("track-actions", 0usize), cx);
    });
    fixture.update(|window, cx| window.click(("track-menu-remove", 0usize), cx));
    match fixture.backend.commands.try_recv().expect("remove command") {
        BackendCommand::RemoveFromPlaylist { source_id, uri, .. } => {
            assert_eq!(source_id, "list-0");
            assert_eq!(uri, "spotify:track:track-0");
        }
        command => panic!("unexpected command: {command:?}"),
    }
    fixture.no_commands();
}

#[test]
fn an_owned_playlist_menu_moves_rows_one_place_up_or_down() {
    let mut fixture = Fixture::new(false);
    fixture.sign_in_profile();
    fixture.open_playlist_page(
        owned_playlist(0, "Road trip"),
        &[track(0), track(1), track(2)],
    );
    // The first row's move-up entry is disabled: opening its menu and
    // pressing it moves nothing.
    fixture.update(|window, cx| {
        window.hover(("spotify-track", 0usize), cx);
        window.click(("track-actions", 0usize), cx);
    });
    fixture.update(|window, cx| window.click(("track-menu-move-up", 0usize), cx));
    fixture.no_commands();
    // The same menu is still open for the row's move-down, which inserts
    // the row before the one after its neighbour.
    fixture.update(|window, cx| window.click(("track-menu-move-down", 0usize), cx));
    match fixture
        .backend
        .commands
        .try_recv()
        .expect("move-down command")
    {
        BackendCommand::ReorderPlaylistTrack {
            range_start,
            insert_before,
            ..
        } => {
            assert_eq!(range_start, 0);
            assert_eq!(insert_before, 2);
        }
        command => panic!("unexpected command: {command:?}"),
    }
    // And a move-up from the second row swaps with the row before it.
    fixture.update(|window, cx| {
        window.hover(("spotify-track", 1usize), cx);
        window.click(("track-actions", 1usize), cx);
    });
    fixture.update(|window, cx| window.click(("track-menu-move-up", 1usize), cx));
    match fixture
        .backend
        .commands
        .try_recv()
        .expect("move-up command")
    {
        BackendCommand::ReorderPlaylistTrack {
            range_start,
            insert_before,
            ..
        } => {
            assert_eq!(range_start, 1);
            assert_eq!(insert_before, 0);
        }
        command => panic!("unexpected command: {command:?}"),
    }
    fixture.no_commands();
}

#[test]
fn a_playlist_the_user_does_not_own_offers_no_edit_entries() {
    let mut fixture = Fixture::new(false);
    fixture.sign_in_profile();
    fixture.open_playlist_page(playlist(0, "Someone else's"), &[track(0), track(1)]);
    fixture.update(|window, cx| {
        window.hover(("spotify-track", 0usize), cx);
        window.click(("track-actions", 0usize), cx);
    });
    fixture.update(|window, _| {
        assert!(window.try_find(("track-menu-remove", 0usize)).is_none());
        assert!(window.try_find(("track-menu-move-up", 0usize)).is_none());
        assert!(window.try_find(("track-menu-move-down", 0usize)).is_none());
    });
    fixture.no_commands();
}

#[test]
fn a_playlist_the_user_does_not_own_offers_a_follow_toggle() {
    let mut fixture = Fixture::new(false);
    fixture.sign_in_profile();
    fixture.open_playlist_page(playlist(0, "Someone else's"), &[track(0), track(1)]);
    fixture.update(|window, cx| window.click("playlist-follow", cx));
    match fixture.backend.commands.try_recv().expect("follow command") {
        BackendCommand::SetPlaylistFollowed {
            source_id,
            followed,
            ..
        } => {
            assert_eq!(source_id, "list-0");
            assert!(followed);
        }
        command => panic!("unexpected command: {command:?}"),
    }
    fixture.no_commands();
}

#[test]
fn a_followed_playlist_unfollows_from_its_page() {
    let mut fixture = Fixture::new(false);
    fixture.sign_in_profile();
    fixture.seed_playlists(&[playlist(0, "Road trip")]);
    fixture.open_playlist_page(playlist(0, "Road trip"), &[track(0), track(1)]);
    fixture.update(|window, cx| window.click("playlist-follow", cx));
    match fixture
        .backend
        .commands
        .try_recv()
        .expect("unfollow command")
    {
        BackendCommand::SetPlaylistFollowed {
            source_id,
            followed,
            ..
        } => {
            assert_eq!(source_id, "list-0");
            assert!(!followed);
        }
        command => panic!("unexpected command: {command:?}"),
    }
    fixture.no_commands();
}

#[test]
fn an_owned_playlist_offers_no_follow_toggle() {
    let mut fixture = Fixture::new(false);
    fixture.sign_in_profile();
    fixture.open_playlist_page(owned_playlist(0, "Road trip"), &[track(0)]);
    fixture.update(|window, _| assert!(window.try_find("playlist-follow").is_none()));
    fixture.no_commands();
}

#[test]
fn edit_details_prefills_the_name_and_saves_it_back() {
    let mut fixture = Fixture::new(false);
    fixture.sign_in_profile();
    fixture.open_playlist_page(owned_playlist(0, "Road trip"), &[track(0)]);
    fixture.update(|window, cx| window.click("playlist-edit-details", cx));
    // The picker opens over the details form with the name prefilled, and
    // the description fetch is on its way.
    fixture.update(|window, _| assert!(window.try_find("picker-name-field").is_some()));
    match fixture.backend.commands.try_recv().expect("details fetch") {
        BackendCommand::LoadPlaylistDetails { source_id, .. } => {
            assert_eq!(source_id, "list-0")
        }
        command => panic!("unexpected command: {command:?}"),
    }
    // Saving without typing keeps the prefilled name; the description stays
    // empty because the fetch never answered in the test backend.
    fixture.update(|window, cx| window.click("picker-create", cx));
    match fixture.backend.commands.try_recv().expect("details save") {
        BackendCommand::UpdatePlaylistDetails {
            source_id,
            name,
            description,
            ..
        } => {
            assert_eq!(source_id, "list-0");
            assert_eq!(name, "Road trip");
            assert_eq!(description, None);
        }
        command => panic!("unexpected command: {command:?}"),
    }
    fixture.update(|window, _| assert!(window.try_find("picker-name-field").is_none()));
    fixture.no_commands();
}

#[test]
fn position_ticks_wake_the_progress_entity_not_every_player_observer() {
    use std::{cell::Cell, rc::Rc};

    let mut fixture = Fixture::new(false);
    let player_notified = Rc::new(Cell::new(0));
    let progress_notified = Rc::new(Cell::new(0));
    let _subscriptions = fixture.update(|_, cx| {
        let player = services::AppServices::player(cx);
        let progress = player.read(cx).progress().clone();
        let player_count = player_notified.clone();
        let progress_count = progress_notified.clone();
        [
            cx.observe(&player, move |_, _| {
                player_count.set(player_count.get() + 1)
            }),
            cx.observe(&progress, move |_, _| {
                progress_count.set(progress_count.get() + 1)
            }),
        ]
    });

    fixture.player_event(BackendEvent::PositionChanged {
        spotify_uri: "spotify:track:track-0".into(),
        position_ms: 90_000,
    });

    // The bar follows the tick. The cached pages and the drawer, which
    // observe the player, do not redraw for it.
    assert_eq!(progress_notified.get(), 1);
    assert_eq!(player_notified.get(), 0);
}

#[test]
fn transport_shortcuts_skip_and_change_the_volume() {
    let mut fixture = Fixture::new(false);
    fixture.press(&format!("{}-right", primary_modifier()));
    assert!(matches!(
        fixture.backend.commands.try_recv().expect("next shortcut"),
        BackendCommand::Next
    ));
    fixture.press(&format!("{}-left", primary_modifier()));
    assert!(matches!(
        fixture
            .backend
            .commands
            .try_recv()
            .expect("previous shortcut"),
        BackendCommand::Previous
    ));
    let before = fixture.update(|_, cx| services::AppServices::player(cx).read(cx).volume());
    fixture.press(&format!("{}-up", primary_modifier()));
    let after = fixture.update(|_, cx| services::AppServices::player(cx).read(cx).volume());
    assert!(
        (after - (before + crate::app::VOLUME_STEP)).abs() < 1e-6,
        "{before} -> {after}"
    );
    // The level itself rides the backend's volume channel.
    assert!((*fixture.backend.volume.borrow() - after).abs() < 1e-6);
    fixture.no_commands_beyond_preferences();
}

#[test]
fn arrow_keys_change_the_volume_once_the_slider_has_focus() {
    let mut fixture = Fixture::new(false);
    fixture.tab_to("volume-slider");
    let before = fixture.update(|_, cx| services::AppServices::player(cx).read(cx).volume());
    fixture.press("left");
    let after = fixture.update(|_, cx| services::AppServices::player(cx).read(cx).volume());
    assert!(
        (after - (before - crate::app::VOLUME_STEP)).abs() < 1e-6,
        "{before} -> {after}"
    );
    // The slider's arrows are its own: they do not also skip tracks.
    fixture.no_commands_beyond_preferences();
}

#[test]
fn logout_asks_first_and_cancel_keeps_the_session() {
    let mut fixture = Fixture::new(false);
    fixture.update(|window, cx| window.click("account", cx));
    fixture.update(|window, cx| window.click("account-logout", cx));
    fixture.update(|window, _| assert!(window.try_find("confirm-logout").is_some()));
    fixture.no_commands();

    fixture.update(|window, cx| window.click("cancel-logout", cx));
    fixture.update(|window, _| assert!(window.try_find("confirm-logout").is_none()));
    fixture.no_commands();

    fixture.update(|window, cx| window.click("account", cx));
    fixture.update(|window, cx| window.click("account-logout", cx));
    fixture.update(|window, cx| window.click("confirm-logout", cx));
    assert!(matches!(
        fixture.backend.commands.try_recv().expect("logout"),
        BackendCommand::Logout { .. }
    ));
}

#[test]
fn a_removed_queue_track_comes_back_with_undo() {
    let mut fixture = Fixture::new(false);
    open_queue_with_three_upcoming(&mut fixture);

    fixture.update(|window, cx| window.hover(("queue-track", 1usize), cx));
    fixture.update(|window, cx| window.click(("queue-actions", 1usize), cx));
    fixture.update(|window, cx| window.click(("queue-menu-remove", 1usize), cx));
    assert!(matches!(
        fixture.backend.commands.try_recv().expect("queue remove"),
        BackendCommand::RemoveFromQueue { index: 1 }
    ));

    fixture.update(|window, cx| window.click("undo-action-notice", cx));
    match fixture.backend.commands.try_recv().expect("queue restore") {
        BackendCommand::RestoreQueueTrack { index, track } => {
            assert_eq!(index, 1);
            assert_eq!(track.source_id, "track-2");
        }
        command => panic!("unexpected command: {command:?}"),
    }
    fixture.update(|window, _| assert!(window.try_find("undo-action-notice").is_none()));
    fixture.no_commands();
}

#[test]
fn clearing_the_queue_can_be_undone() {
    let mut fixture = Fixture::new(false);
    open_queue_with_three_upcoming(&mut fixture);

    fixture.update(|window, cx| window.click("clear-queue", cx));
    assert!(matches!(
        fixture.backend.commands.try_recv().expect("queue clear"),
        BackendCommand::ClearQueue
    ));
    fixture.update(|window, cx| window.click("undo-action-notice", cx));
    match fixture.backend.commands.try_recv().expect("queue restore") {
        BackendCommand::RestoreQueue(tracks) => {
            let ids: Vec<_> = tracks
                .iter()
                .map(|track| track.source_id.as_str())
                .collect();
            assert_eq!(ids, ["track-1", "track-2", "track-3"]);
        }
        command => panic!("unexpected command: {command:?}"),
    }
}

#[test]
fn clicking_the_current_row_pauses_instead_of_restarting_it() {
    let mut fixture = Fixture::new(false);
    fixture.update(|window, cx| window.click(("spotify-track", 1usize), cx));
    assert!(matches!(
        fixture.backend.commands.try_recv().expect("play from row"),
        BackendCommand::PlayContext { .. }
    ));
    fixture.update(|_, cx| {
        services::AppServices::player(cx).update(cx, |player, cx| {
            player.handle_backend_event(
                BackendEvent::PlaybackSnapshotLoaded {
                    current: track(1),
                    next: vec![track(2)],
                    position_ms: 0,
                },
                cx,
            );
        });
    });
    fixture.no_commands_beyond_preferences();
    fixture.update(|window, cx| window.click(("spotify-track", 1usize), cx));
    assert!(matches!(
        fixture
            .backend
            .commands
            .try_recv()
            .expect("toggle from row"),
        BackendCommand::Resume | BackendCommand::Pause
    ));
}

#[test]
fn typing_a_query_searches_once_typing_pauses() {
    let mut fixture = Fixture::new(false);
    fixture.update(|window, cx| window.press(&format!("{}-k", primary_modifier()), cx));
    fixture.update(|window, cx| window.input("Blue", cx));
    fixture.no_commands();
    fixture
        .cx
        .advance_clock(std::time::Duration::from_millis(500));
    settle(&mut fixture.cx, fixture.window.into());
    // Held, so the search stays in flight: a dropped reply reads as a
    // failure, which Return would rightly retry.
    let _pending = match fixture.backend.commands.try_recv().expect("live search") {
        BackendCommand::SearchCatalog { query, respond, .. } => {
            assert_eq!(query, "Blue");
            respond
        }
        command => panic!("unexpected command: {command:?}"),
    };
    assert_eq!(fixture.route(), Route::Search);
    // Return on the query already showing does not fetch it again.
    fixture.update(|window, cx| window.press("enter", cx));
    fixture.no_commands();
}
