use super::*;
use gpui_kit::component::Root;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, HeadlessAppContext, InputEvent as _, KeyUpEvent, Keystroke, WindowHandle,
};

/// The primary modifier on the running platform, for keystrokes the app binds
/// per platform: Cmd on macOS, Ctrl everywhere else.
pub(super) fn primary_modifier() -> &'static str {
    if cfg!(target_os = "macos") {
        "cmd"
    } else {
        "ctrl"
    }
}

mod interactions;

pub(super) struct BackendProbe {
    pub commands: tokio::sync::mpsc::Receiver<BackendCommand>,
    pub volume: tokio::sync::watch::Receiver<f32>,
}

pub(super) fn initialize(cx: &mut App, theme: ThemePreference) -> BackendProbe {
    gpui_kit::init(cx);
    let (backend, commands, volume) = Backend::isolated();
    services::AppServices::init_isolated(
        cx,
        backend,
        AppPreferences {
            theme,
            ..AppPreferences::default()
        },
    );
    bootstrap::bind_keys(cx);
    BackendProbe { commands, volume }
}

pub(super) fn track(index: usize) -> model::Track {
    model::Track {
        provider: model::Provider::Spotify,
        source_id: format!("track-{index}"),
        spotify_uri: Some(format!("spotify:track:track-{index}")),
        isrc: None,
        title: format!("Song {}", index + 1).into(),
        artist: "Riddim Ensemble".into(),
        artists: Vec::new(),
        album: "An afternoon in September".into(),
        album_ref: None,
        duration_ms: 240_000,
        artwork_url: None,
        kind: model::MediaKind::Music,
        release_date: None,
    }
}

pub(super) fn playlist(index: usize, name: &str) -> model::Playlist {
    model::Playlist {
        provider: model::Provider::Spotify,
        source_id: format!("list-{index}"),
        name: name.into(),
        description: None,
        owner: "martin".into(),
        owner_id: None,
        track_count: 0,
        artwork_url: None,
    }
}

/// The Spotify id the test session signs in with, matched against
/// `Playlist::owner_id` to decide editability.
pub(super) const TEST_USER_ID: &str = "user-me";

/// A playlist the signed-in test user owns, so its page may edit it.
pub(super) fn owned_playlist(index: usize, name: &str) -> model::Playlist {
    model::Playlist {
        owner_id: Some(TEST_USER_ID.to_owned()),
        ..playlist(index, name)
    }
}

/// Signs the session in as a profile whose Spotify id is [`TEST_USER_ID`],
/// the way the real backend reports it after connecting.
pub(super) fn sign_in_profile(cx: &mut App) {
    services::AppServices::session(cx).update(cx, |session, cx| {
        session.handle_backend_event(
            BackendEvent::ProfileLoaded {
                generation: 0,
                profile: model::UserProfile {
                    display_name: "martin".into(),
                    user_id: Some(TEST_USER_ID.to_owned()),
                    artwork_url: None,
                },
            },
            cx,
        );
    });
}

pub(super) fn ready(cx: &mut App) {
    services::AppServices::session(cx).update(cx, |session, cx| {
        session.handle_backend_event(
            BackendEvent::SpotifyConfigured {
                generation: 0,
                client_id: "0123456789abcdef0123456789abcdef".into(),
                source: ClientIdSource::Saved,
            },
            cx,
        );
        session.handle_backend_event(BackendEvent::CatalogReady { generation: 0 }, cx);
    });
    services::AppServices::library(cx).update(cx, |library, cx| {
        library.handle_backend_event(
            BackendEvent::LibraryLoaded {
                generation: 0,
                liked_tracks: vec![track(0), track(1), track(1), track(2)],
                playlists: Vec::new(),
            },
            0,
            cx,
        );
        library.handle_backend_event(
            BackendEvent::LocalStateLoaded {
                pinned_playlists: Vec::new(),
                recently_played: Vec::new(),
            },
            0,
            cx,
        );
    });
    services::AppServices::player(cx).update(cx, |player, cx| {
        player.handle_backend_event(
            BackendEvent::PlaybackSnapshotLoaded {
                current: track(0),
                next: vec![track(1), track(2)],
                position_ms: 60_000,
            },
            cx,
        );
    });
}

pub(super) fn workspace(
    cx: &mut HeadlessAppContext,
    width: f32,
    height: f32,
) -> (WindowHandle<Root>, Entity<Workspace>) {
    cx.update(ready);
    let mut workspace = None;
    let window = cx
        .open_window(size(px(width), px(height)), |window, cx| {
            let view = cx.new(|cx| Workspace::new(window, cx));
            workspace = Some(view.clone());
            cx.new(|cx| Root::new(view, window, cx))
        })
        .expect("workspace window");
    (window, workspace.expect("workspace entity"))
}

pub(super) fn settle(cx: &mut HeadlessAppContext, window: AnyWindowHandle) {
    for _ in 0..3 {
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .expect("draw fixture");
    }
}

/// Presses and releases `key`, then lets the window settle. A literal space is
/// sent as the space key, so text can be typed a character at a time.
pub(super) fn press_key(cx: &mut HeadlessAppContext, window: AnyWindowHandle, key: &str) {
    let key = if key == " " { "space" } else { key };
    cx.update_window(window, |_, window, cx| {
        // `parse` takes only static strings; fixture keys are often built
        // with `primary_modifier()`, so go through the dynamic parser.
        let os = if cfg!(target_os = "macos") {
            gpui_kit::OperatingSystem::Mac
        } else {
            gpui_kit::OperatingSystem::Linux
        };
        let keystroke = Keystroke::parse_with_os(key, os).expect("fixture key");
        window.dispatch_keystroke(keystroke.clone(), cx);
        window.dispatch_event(KeyUpEvent { keystroke }.to_platform_input(), cx);
    })
    .expect("native keyboard input");
    settle(cx, window);
}

/// How many Tab presses the tab helpers give a focus target to be reached,
/// an upper bound well past the longest tab order the window can build.
pub(super) const MAX_TAB_STOPS: usize = 64;

/// Presses Tab until `id` has keyboard focus, as a keyboard user would.
pub(super) fn tab_to(
    cx: &mut HeadlessAppContext,
    window: AnyWindowHandle,
    id: impl Into<ElementId>,
) {
    let id = id.into();
    for _ in 0..MAX_TAB_STOPS {
        let focused = cx
            .update_window(window, |_, window, _| {
                window.find(id.clone()).focused() == Some(true)
            })
            .expect("fixture focus");
        if focused {
            return;
        }
        press_key(cx, window, "tab");
    }
    panic!("Tab never reached {id}");
}
