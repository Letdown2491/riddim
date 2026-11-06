use super::*;
use crate::soloist;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent};
use std::borrow::Cow;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
enum Scene {
    Settings,
    SettingsAutoplayOff,
    Setup,
    SetupFilled,
    SearchEntered,
    Queue {
        open: bool,
        hover: bool,
        pressed: bool,
    },
    QueueFocus {
        open: bool,
    },
    Picker,
    /// An owned playlist's page, with the "Edit details" pill in its header.
    OwnedPlaylist,
    /// The details editor over that page.
    PlaylistDetails,
    /// A playlist the user does not own, unfollowed.
    UnfollowedPlaylist,
    /// The same, followed — the pill reads "Following" and fills.
    FollowedPlaylist,
    /// Shuffle on and track repeat running in the transport.
    TransportModes,
    /// The daemon restricting actions: the mode toggles muted, not hidden.
    LimitedTransport,
}

fn scenes() -> Vec<(&'static str, Scene)> {
    vec![
        ("settings", Scene::Settings),
        ("settings-autoplay-off", Scene::SettingsAutoplayOff),
        ("setup", Scene::Setup),
        ("setup-filled", Scene::SetupFilled),
        ("search-entered", Scene::SearchEntered),
        (
            "queue-closed",
            Scene::Queue {
                open: false,
                hover: false,
                pressed: false,
            },
        ),
        (
            "queue-hover",
            Scene::Queue {
                open: false,
                hover: true,
                pressed: false,
            },
        ),
        (
            "queue-pressed",
            Scene::Queue {
                open: false,
                hover: true,
                pressed: true,
            },
        ),
        (
            "queue-open",
            Scene::Queue {
                open: true,
                hover: false,
                pressed: false,
            },
        ),
        (
            "queue-open-hover",
            Scene::Queue {
                open: true,
                hover: true,
                pressed: false,
            },
        ),
        (
            "queue-open-pressed",
            Scene::Queue {
                open: true,
                hover: true,
                pressed: true,
            },
        ),
        ("queue-focus", Scene::QueueFocus { open: false }),
        ("queue-open-focus", Scene::QueueFocus { open: true }),
        ("playlist-picker", Scene::Picker),
        ("owned-playlist", Scene::OwnedPlaylist),
        ("playlist-details", Scene::PlaylistDetails),
        ("unfollowed-playlist", Scene::UnfollowedPlaylist),
        ("followed-playlist", Scene::FollowedPlaylist),
        ("transport-modes", Scene::TransportModes),
        ("limited-transport", Scene::LimitedTransport),
    ]
}

fn capture(scene: Scene, theme: ThemePreference, width: f32) -> image::RgbaImage {
    let mut cx = HeadlessAppContext::with_platform(
        gpui_kit::platform::current_platform(true).text_system(),
        Arc::new(assets::RiddimAssets),
        gpui_kit::platform::current_headless_renderer,
    );
    cx.update(|cx| {
        cx.set_reduce_motion(true);
        cx.text_system()
            .add_fonts(vec![
                Cow::Borrowed(include_bytes!(
                    "../../../tests/visual/fonts/Inter-Variable.ttf"
                )),
                Cow::Borrowed(include_bytes!(
                    "../../../tests/visual/fonts/Inter-Medium.ttf"
                )),
                Cow::Borrowed(include_bytes!(
                    "../../../tests/visual/fonts/Inter-SemiBold.ttf"
                )),
                Cow::Borrowed(include_bytes!("../../../tests/visual/fonts/Inter-Bold.ttf")),
            ])
            .expect("pinned Inter fonts");
    });
    let _backend = cx.update(|cx| initialize(cx, theme));
    let height = 820.;
    let handle = if matches!(scene, Scene::Setup | Scene::SetupFilled) {
        cx.update(|cx| {
            services::AppServices::session(cx).update(cx, |session, cx| {
                session.handle_backend_event(BackendEvent::SetupRequired, cx);
            });
        });
        cx.open_window(size(px(width), px(height)), |window, cx| {
            appearance::Appearance::attach(window, cx);
            let view = cx.new(|cx| onboarding::Onboarding::new(window, cx));
            if matches!(scene, Scene::SetupFilled) {
                view.update(cx, |view, cx| view.focus_setup_field(window, cx));
            }
            cx.new(|cx| Root::new(view, window, cx))
        })
        .expect("setup window")
    } else {
        let (handle, workspace) = workspace(&mut cx, width, height);
        cx.update(|cx| {
            workspace.update(cx, |workspace, cx| match scene {
                Scene::Settings | Scene::SettingsAutoplayOff => {
                    workspace.open_settings(cx);
                    if matches!(scene, Scene::SettingsAutoplayOff) {
                        services::AppServices::set_autoplay(false, cx)
                            .expect("settings store")
                            .expect("save autoplay");
                        workspace.settings.update(cx, |_, cx| cx.notify());
                    }
                }
                Scene::Queue { open, .. } => {
                    workspace
                        .player_bar
                        .update(cx, |bar, cx| bar.set_queue_open(open, cx));
                    cx.notify();
                }
                Scene::Picker => {
                    // A library with playlists, so the picker lists rows to
                    // pick from instead of its empty state.
                    services::AppServices::library(cx).update(cx, |library, cx| {
                        library.handle_backend_event(
                            BackendEvent::LibraryLoaded {
                                generation: 0,
                                liked_tracks: vec![track(0), track(1), track(1), track(2)],
                                playlists: vec![
                                    playlist(0, "Road trip"),
                                    playlist(1, "Deep focus"),
                                    playlist(2, "Evening drive"),
                                ],
                            },
                            0,
                            cx,
                        );
                    });
                }
                Scene::OwnedPlaylist | Scene::PlaylistDetails => {
                    // The signed-in user owns the playlist, so the page
                    // renders its edit affordances; the tracks are planted
                    // as the fetch's answer, which the isolated backend
                    // never sends.
                    sign_in_profile(cx);
                    let mut owned = owned_playlist(0, "Road trip");
                    owned.track_count = 4;
                    workspace.load_playlist(owned, cx);
                    workspace.open_playlist(Route::Playlists, cx);
                    workspace.playlist.update(cx, |page, cx| {
                        page.plant_tracks_for_test(
                            vec![track(0), track(1), track(2), track(3)],
                            cx,
                        );
                    });
                }
                Scene::UnfollowedPlaylist | Scene::FollowedPlaylist => {
                    // A playlist the user does not own, in both follow
                    // states. Following is the library walk carrying it.
                    let mut list = playlist(0, "Road trip");
                    list.track_count = 4;
                    if matches!(scene, Scene::FollowedPlaylist) {
                        services::AppServices::library(cx).update(cx, |library, cx| {
                            library.handle_backend_event(
                                BackendEvent::LibraryLoaded {
                                    generation: 0,
                                    liked_tracks: vec![track(0), track(1), track(1), track(2)],
                                    playlists: vec![list.clone()],
                                },
                                0,
                                cx,
                            );
                        });
                    }
                    workspace.load_playlist(list, cx);
                    workspace.open_playlist(Route::Playlists, cx);
                    workspace.playlist.update(cx, |page, cx| {
                        page.plant_tracks_for_test(
                            vec![track(0), track(1), track(2), track(3)],
                            cx,
                        );
                    });
                }
                Scene::TransportModes | Scene::LimitedTransport => {
                    // Playback modifiers as the daemon reports them: the
                    // first scene runs shuffled with track repeat; the
                    // second restricts the actions, muting both toggles.
                    let options = if matches!(scene, Scene::TransportModes) {
                        soloist::PlaybackOptions {
                            shuffle: Some(true),
                            repeat: Some(soloist::RepeatMode::Track),
                            available_actions: Vec::new(),
                        }
                    } else {
                        soloist::PlaybackOptions {
                            shuffle: Some(false),
                            repeat: Some(soloist::RepeatMode::Off),
                            available_actions: vec![
                                "pause".into(),
                                "resume".into(),
                                "skip_next".into(),
                                "skip_prev".into(),
                            ],
                        }
                    };
                    services::AppServices::player(cx).update(cx, |player, cx| {
                        player.handle_backend_event(
                            BackendEvent::PlaybackOptionsChanged { options },
                            cx,
                        );
                    });
                }
                _ => {}
            });
        });
        handle
    };
    cx.update_window(handle.into(), |_, window, _| window.activate_window())
        .expect("activate fixture window");
    settle(&mut cx, handle.into());
    match scene {
        Scene::SearchEntered => {
            press_key(&mut cx, handle.into(), &format!("{}-k", primary_modifier()));
            for character in "Blue Train".chars() {
                press_key(&mut cx, handle.into(), &character.to_string());
            }
        }
        Scene::QueueFocus { open } => {
            press_key(&mut cx, handle.into(), &format!("{}-k", primary_modifier()));
            tab_to(&mut cx, handle.into(), "queue-toggle");
            if open {
                press_key(&mut cx, handle.into(), "space");
            }
        }
        Scene::SetupFilled => {
            for character in "0123456789abcdef0123456789abcdef".chars() {
                press_key(&mut cx, handle.into(), &character.to_string());
            }
        }
        Scene::Picker => {
            use gpui_kit::test::TestWindowExt as _;
            cx.update_window(handle.into(), |_, window, cx| {
                window.hover(("spotify-track", 1usize), cx);
                window.click(("track-actions", 1usize), cx);
            })
            .expect("open the track menu");
            settle(&mut cx, handle.into());
            cx.update_window(handle.into(), |_, window, cx| {
                window.click(("track-menu-add-playlist", 1usize), cx);
            })
            .expect("open the playlist picker");
            settle(&mut cx, handle.into());
        }
        Scene::PlaylistDetails => {
            cx.update_window(handle.into(), |_, window, cx| {
                window.click("playlist-edit-details", cx);
            })
            .expect("open the details editor");
            settle(&mut cx, handle.into());
        }
        _ => {}
    }
    if let Scene::Queue {
        hover: true,
        pressed,
        ..
    } = scene
    {
        let compact = uses_compact_player_layout(px(width), px(16.));
        let controls_width = if compact { 88. } else { 216. };
        let position = point(px(width - 24. - controls_width + 20.), px(height - 48.));
        cx.update_window(handle.into(), |_, window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position,
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
            if pressed {
                window.dispatch_event(
                    MouseDownEvent {
                        button: MouseButton::Left,
                        position,
                        modifiers: Modifiers::default(),
                        click_count: 1,
                        first_mouse: false,
                    }
                    .to_platform_input(),
                    cx,
                );
            }
        })
        .expect("queue pointer state");
        settle(&mut cx, handle.into());
    }
    let screenshot = cx
        .capture_screenshot(handle.into())
        .expect("native Metal screenshot");
    if let Scene::QueueFocus { open } = scene {
        let bounds = cx
            .update_window(handle.into(), |_, window, _| {
                let button = window.find("queue-toggle");
                assert_eq!(button.focused(), Some(true), "queue keyboard focus");
                assert_eq!(button.expanded(), Some(open), "queue expansion");
                button
                    .bounds()
                    .dilate(px(4.))
                    .to_device_pixels(window.scale_factor())
            })
            .expect("queue focus bounds");
        image::imageops::crop_imm(
            &screenshot,
            bounds.origin.x.into(),
            bounds.origin.y.into(),
            bounds.size.width.into(),
            bounds.size.height.into(),
        )
        .to_image()
    } else {
        screenshot
    }
}

fn save_artifact(image: &image::RgbaImage, path: &Path) {
    use image::ImageEncoder;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};

    let file = std::fs::File::create(path).expect("create visual artifact");
    PngEncoder::new_with_quality(file, CompressionType::Best, FilterType::Adaptive)
        .write_image(
            image.as_raw(),
            image.width(),
            image.height(),
            image::ExtendedColorType::Rgba8,
        )
        .expect("write visual artifact");
}

fn compare(
    name: &str,
    actual: &image::RgbaImage,
    expected: &image::RgbaImage,
    artifacts: &Path,
) -> bool {
    if expected == actual {
        return true;
    }
    std::fs::create_dir_all(artifacts).expect("create visual artifacts directory");
    save_artifact(actual, &artifacts.join(format!("{name}-actual.png")));
    save_artifact(expected, &artifacts.join(format!("{name}-expected.png")));
    let difference = image::RgbaImage::from_fn(
        actual.width().max(expected.width()),
        actual.height().max(expected.height()),
        |x, y| {
            if actual.get_pixel_checked(x, y) == expected.get_pixel_checked(x, y) {
                image::Rgba([0, 0, 0, 255])
            } else {
                image::Rgba([255, 0, 128, 255])
            }
        },
    );
    save_artifact(&difference, &artifacts.join(format!("{name}-diff.png")));
    eprintln!("pixel mismatch: {name}");
    false
}

pub(crate) fn run() {
    let baseline = std::env::var_os("RIDDIM_UI_BASELINE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/visual/baseline"));
    let artifacts = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/ui-artifacts");
    if artifacts.exists() {
        std::fs::remove_dir_all(&artifacts).expect("clear previous visual artifacts");
    }
    let record = std::env::args().any(|argument| argument == "--record");
    if record {
        assert!(
            std::env::var_os("RIDDIM_UI_BASELINE").is_some(),
            "Recording requires an explicit RIDDIM_UI_BASELINE directory"
        );
        std::fs::create_dir_all(&baseline).expect("create baseline directory");
    }
    let mut mismatches = 0;
    let mut count = 0;
    for (theme_name, theme) in [
        ("light", ThemePreference::Light),
        ("dark", ThemePreference::Dark),
    ] {
        for (layout, width) in [("regular", 1280.), ("compact", 900.)] {
            for (name, scene) in scenes() {
                let name = format!("{theme_name}-{layout}-{name}");
                let actual = capture(scene, theme, width);
                let repeated = capture(scene, theme, width);
                assert!(
                    compare(&format!("{name}-repeat"), &repeated, &actual, &artifacts),
                    "nonrepeatable rendering: {name}"
                );
                if record {
                    actual
                        .save(baseline.join(format!("{name}.png")))
                        .expect("record baseline");
                } else {
                    let expected_path = baseline.join(format!("{name}.png"));
                    match image::open(&expected_path) {
                        Ok(expected) => {
                            if !compare(&name, &actual, &expected.to_rgba8(), &artifacts) {
                                mismatches += 1;
                            }
                        }
                        Err(error) => {
                            std::fs::create_dir_all(&artifacts)
                                .expect("create artifacts directory");
                            save_artifact(&actual, &artifacts.join(format!("{name}-actual.png")));
                            eprintln!("read {}: {error}", expected_path.display());
                            mismatches += 1;
                        }
                    }
                }
                count += 1;
            }
        }
    }
    assert_eq!(
        mismatches,
        0,
        "native visual regressions, see {}",
        artifacts.display()
    );
    println!("Native visual checks: {count} repeatable cases, {mismatches} mismatches");
}
