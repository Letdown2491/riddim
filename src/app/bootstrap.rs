use super::*;

/// The desktop identity: the desktop entry and icon are installed under this
/// name, so Wayland's app_id and X11's WM_CLASS must match it for the
/// taskbar/dock to show riddim's icon.
pub(super) const APP_IDENTITY: &str = "io.github.Letdown2491.riddim";

pub(super) fn run() {
    let _ = env_logger::Builder::from_env(env_logger::Env::default().filter_or("RUST_LOG", "info"))
        .format_timestamp_millis()
        .try_init();
    log::info!("startup: process started");
    let lifecycle = match InstanceLifecycle::acquire() {
        Ok(Instance::Primary(lifecycle)) => lifecycle,
        Ok(Instance::Secondary) => return,
        // Without the activation socket a second launch opens a second
        // window instead of raising this one. That is worse, but far better
        // than not starting at all.
        Err(error) => {
            log::error!("startup: no single-instance guard: {error:#}");
            InstanceLifecycle::unguarded()
        }
    };
    let preferences_store = Store::open_default().ok();
    let preferences = preferences_store
        .as_ref()
        .and_then(|store| store.preferences().ok())
        .unwrap_or_default();
    let credentials_expected = preferences_store
        .as_ref()
        .is_some_and(stored_credentials_expected);
    let app = gpui_kit::application().with_assets(assets::RiddimAssets);
    // Clicking the Dock icon with no window open puts one back over the
    // services that kept playing in the meantime.
    app.on_reopen(|cx| {
        // AppKit can deliver this during launch, before the services exist.
        if cx.has_global::<services::AppServices>() {
            windows::show_app_window(cx);
        }
    });
    app.run(move |cx: &mut App| {
        log::info!("startup: gpui application running");
        gpui_kit::init(cx);
        cx.set_http_client(Arc::new(
            http::ImageHttpClient::new().expect("could not configure image HTTP client"),
        ));
        // The Wayland app_id and X11 WM_CLASS: compositors match it against
        // the desktop entry to pick the taskbar icon.
        cx.set_app_identity(APP_IDENTITY, "Riddim");
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.on_action(|_: &CheckForUpdates, cx| updater::check_for_updates(cx));
        services::AppServices::init(cx, lifecycle, preferences_store, preferences);
        bind_keys(cx);
        let updates_available = updater::start(cx);
        // Without a menu bar, Cmd+Q is only deliverable through a window, so
        // closing the last one would leave no way to quit.
        cx.set_menus(menus(updates_available));
        watch_for_activations(cx);
        windows::open_initial_window(credentials_expected, cx);
        log::info!("startup: first window opened");
        cx.activate(true);
    });
}

fn menus(updates_available: bool) -> Vec<gpui_kit::Menu> {
    vec![
        gpui_kit::Menu {
            name: "Riddim".into(),
            items: app_menu_items(updates_available),
            disabled: false,
        },
        gpui_kit::Menu {
            name: "Edit".into(),
            items: edit_menu_items(),
            disabled: false,
        },
        gpui_kit::Menu {
            name: "Window".into(),
            items: vec![gpui_kit::MenuItem::action("Close Window", CloseWindow)],
            disabled: false,
        },
    ]
}

/// The update check only appears in bundles that can update themselves.
fn app_menu_items(updates_available: bool) -> Vec<gpui_kit::MenuItem> {
    let mut items = Vec::new();
    if updates_available {
        items.push(gpui_kit::MenuItem::action(
            "Check for Updates…",
            CheckForUpdates,
        ));
        items.push(gpui_kit::MenuItem::separator());
    }
    items.push(gpui_kit::MenuItem::action("Quit Riddim", Quit));
    items
}

/// The focused text field's own commands, so the menu shows the field's
/// shortcuts and is enabled only while a field can take them.
fn edit_menu_items() -> Vec<gpui_kit::MenuItem> {
    use gpui_kit::OsAction;
    use gpui_kit::component::input;
    vec![
        gpui_kit::MenuItem::os_action("Cut", input::Cut, OsAction::Cut),
        gpui_kit::MenuItem::os_action("Copy", input::Copy, OsAction::Copy),
        gpui_kit::MenuItem::os_action("Paste", input::Paste, OsAction::Paste),
        gpui_kit::MenuItem::os_action("Select All", input::SelectAll, OsAction::SelectAll),
    ]
}

/// Whether the store says a signed-in session should come straight up: a
/// client id is configured and the OAuth credentials were not invalidated.
/// The backend has the final word; a wrong guess swaps the windows.
fn stored_credentials_expected(store: &Store) -> bool {
    let configured = std::env::var("SPOTIFY_CLIENT_ID").is_ok()
        || matches!(store.spotify_client_id(), Ok(Some(_)));
    configured
        && !store
            .spotify_oauth_credentials_invalidated()
            .unwrap_or(true)
}

/// Brings Riddim forward when another launch asks this instance to show
/// itself, opening a window again if the last one was closed.
fn watch_for_activations(cx: &mut App) {
    let activations = services::AppServices::activations(cx);
    cx.spawn(async move |cx| {
        while activations.recv().await.is_ok() {
            cx.update(|cx| {
                cx.activate(true);
                windows::show_app_window(cx);
            });
        }
    })
    .detach();
}

pub(super) fn bind_keys(cx: &mut App) {
    // The workspace bindings follow platform convention: Cmd on macOS,
    // Ctrl everywhere else.
    #[cfg(target_os = "macos")]
    cx.bind_keys([
        KeyBinding::new("cmd-k", OpenSearch, Some(WORKSPACE_KEY_CONTEXT)),
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-,", OpenSettings, Some(WORKSPACE_KEY_CONTEXT)),
        KeyBinding::new("cmd-[", NavigateBack, Some(WORKSPACE_KEY_CONTEXT)),
    ]);
    #[cfg(not(target_os = "macos"))]
    cx.bind_keys([
        KeyBinding::new("ctrl-k", OpenSearch, Some(WORKSPACE_KEY_CONTEXT)),
        KeyBinding::new("ctrl-q", Quit, None),
        KeyBinding::new("ctrl-w", CloseWindow, None),
        KeyBinding::new("ctrl-,", OpenSettings, Some(WORKSPACE_KEY_CONTEXT)),
        KeyBinding::new("alt-left", NavigateBack, Some(WORKSPACE_KEY_CONTEXT)),
    ]);
    // Transport and library shortcuts. They step aside for a text field,
    // where the same chords move the caret by word or line.
    let outside_input = format!("{WORKSPACE_KEY_CONTEXT} && !{INPUT_KEY_CONTEXT}");
    let outside_input = Some(outside_input.as_str());
    // The primary modifier, chosen at compile time: bindings take static
    // keystroke strings.
    macro_rules! primary {
        ($key:literal) => {
            if cfg!(target_os = "macos") {
                concat!("cmd-", $key)
            } else {
                concat!("ctrl-", $key)
            }
        };
    }
    cx.bind_keys([
        KeyBinding::new(primary!("right"), NextTrack, outside_input),
        KeyBinding::new(primary!("left"), PreviousTrack, outside_input),
        KeyBinding::new(primary!("up"), VolumeUp, outside_input),
        KeyBinding::new(primary!("down"), VolumeDown, outside_input),
        KeyBinding::new(primary!("shift-down"), ToggleMute, outside_input),
        KeyBinding::new(primary!("s"), LikeCurrentTrack, outside_input),
        KeyBinding::new(primary!("u"), ToggleQueue, outside_input),
        KeyBinding::new("left", VolumeDown, Some(VOLUME_KEY_CONTEXT)),
        KeyBinding::new("down", VolumeDown, Some(VOLUME_KEY_CONTEXT)),
        KeyBinding::new("right", VolumeUp, Some(VOLUME_KEY_CONTEXT)),
        KeyBinding::new("up", VolumeUp, Some(VOLUME_KEY_CONTEXT)),
    ]);
    cx.bind_keys([
        KeyBinding::new("escape", DismissOverlay, Some(WORKSPACE_KEY_CONTEXT)),
        KeyBinding::new("escape", DismissOverlay, Some(ONBOARDING_KEY_CONTEXT)),
        KeyBinding::new("left", SeekBackward, Some(SCRUBBER_KEY_CONTEXT)),
        KeyBinding::new("right", SeekForward, Some(SCRUBBER_KEY_CONTEXT)),
        KeyBinding::new("pagedown", SeekBackwardLarge, Some(SCRUBBER_KEY_CONTEXT)),
        KeyBinding::new("pageup", SeekForwardLarge, Some(SCRUBBER_KEY_CONTEXT)),
        KeyBinding::new("home", SeekToStart, Some(SCRUBBER_KEY_CONTEXT)),
        KeyBinding::new("end", SeekToEnd, Some(SCRUBBER_KEY_CONTEXT)),
        playback_key_binding(),
    ]);
}

fn playback_key_binding() -> KeyBinding {
    let context =
        format!("{WORKSPACE_KEY_CONTEXT} && !{INPUT_KEY_CONTEXT} && !{CONTROL_KEY_CONTEXT}");
    KeyBinding::new("space", TogglePlayback, Some(&context))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_edit_menu_item_is_an_input_action_with_a_key_binding() {
        let mut cx = gpui_kit::HeadlessAppContext::new(Arc::new(gpui_kit::NoopTextSystem));
        cx.update(|cx| {
            gpui_kit::init(cx);
            let keymap = cx.key_bindings();
            let keymap = keymap.borrow();
            for item in edit_menu_items() {
                let gpui_kit::MenuItem::Action { action, .. } = item else {
                    panic!("the Edit menu holds only actions");
                };
                assert!(action.name().starts_with("input::"), "{}", action.name());
                let bound = keymap.bindings_for_action(action.as_ref()).next().is_some();
                assert!(bound, "{} has no shortcut", action.name());
            }
        });
    }
}
