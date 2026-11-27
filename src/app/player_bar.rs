use super::*;
use gpui_kit::TestSupportExt as _;
use gpui_kit::base::ElementExt as _;

const TRACK_HEIGHT: Rems = Rems(0.3125);
const TRACK_HEIGHT_ACTIVE: Rems = Rems(0.4375);
const THUMB_SIZE: Rems = Rems(0.8125);
const MIN_VISIBLE_THUMB_SIZE: Pixels = px(0.5);
/// The invisible target around the track. Larger than the 12px Spotify uses and
/// the 16px YouTube uses, so it clears the 24px WCAG 2.5.8 minimum.
const HIT_HEIGHT: Pixels = px(24.);
const VOLUME_TRACK_HEIGHT: Rems = Rems(0.25);
const VOLUME_THUMB_SIZE: Rems = Rems(0.75);
const GROW_DURATION: Duration = Duration::from_millis(160);

const ARROW_STEP_MS: u32 = 5_000;
const PAGE_STEP_MS: u32 = 30_000;

fn compact_progress_slider_width(viewport_width: Pixels, rem_size: Pixels) -> Rems {
    let available = Rems(viewport_width / rem_size) - COMPACT_PLAYER_RESERVED_WIDTH;
    Rems(available.0.max(COMPACT_PROGRESS_SLIDER_MIN_WIDTH.0))
}

/// The transport strip pinned to the bottom of the window.
///
/// It is deliberately left uncached. It redraws on every position tick
/// because it reads `Player::progress`. Every other big view is cached and
/// skips those frames. A model notify marks only the window dirty, not the
/// cached views that read the model, so caching this bar would also mean
/// observing the progress entity.
pub(super) struct PlayerBar {
    player: Entity<player::Player>,
    image_cache: Entity<image_cache::BoundedImageCache>,
    queue_open: bool,
    scrubber: scrubber::Scrubber,
    volume_focus: FocusHandle,
}

/// A queue row being dragged to a new place. It is also its own preview:
/// the title in a pill under the pointer.
#[derive(Clone)]
pub(super) struct QueueDrag {
    from: usize,
    title: SharedString,
    palette: RiddimPalette,
}

impl Render for QueueDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_3()
            .py_1p5()
            .rounded_lg()
            .bg(rgb(self.palette.surface_raised))
            .border_1()
            .border_color(rgb(self.palette.border))
            .shadow_lg()
            .text_size(tokens::BODY_TEXT)
            .text_color(rgb(self.palette.text_primary))
            .child(self.title.clone())
    }
}

/// Raised when the listener asks to see or hide the queue.
pub(super) struct ToggleQueue;

impl EventEmitter<ToggleQueue> for PlayerBar {}

impl EventEmitter<page::PageEvent> for PlayerBar {}

/// The album the playing track came from, when Spotify knows which it is.
fn playing_album(track: Option<&model::Track>) -> Option<model::AlbumRef> {
    track?
        .album_ref
        .clone()
        .filter(|album| album.source_id.is_some())
}

/// Who the bar credits, one entry per artist. A track stored with only its
/// joined artist names credits that whole line as a single plain entry.
fn artist_credits(track: Option<&model::Track>) -> Vec<model::ArtistRef> {
    let plain = |name: SharedString| model::ArtistRef {
        name,
        source_id: None,
        spotify_uri: None,
    };
    match track {
        Some(track) if !track.artists.is_empty() => track.artists.clone(),
        Some(track) => vec![plain(track.artist.clone())],
        None => vec![plain(SharedString::default())],
    }
}

impl PlayerBar {
    pub(super) fn new(cx: &mut App) -> Self {
        let player = services::AppServices::player(cx);
        Self {
            player,
            image_cache: services::AppServices::image_cache(cx),
            queue_open: false,
            scrubber: scrubber::Scrubber::new(cx),
            volume_focus: cx.focus_handle().tab_stop(true),
        }
    }

    pub(super) fn queue_open(&self) -> bool {
        self.queue_open
    }

    pub(super) fn set_queue_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.queue_open != open {
            self.queue_open = open;
            cx.notify();
        }
    }

    fn queue_button(
        &self,
        palette: RiddimPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::base::Button {
        gpui_kit::base::Button::new("queue-toggle")
            .key_context(CONTROL_KEY_CONTEXT)
            .accessibility_label("Queue")
            .aria_expanded(self.queue_open)
            .size_10()
            .flex_none()
            .rounded_full()
            .line_height(window.text_style().line_height)
            .text_color(rgb(palette.text_primary))
            .hover(|style| style.bg(rgb(palette.control)))
            .active(|style| style.bg(rgb(palette.control_hover)))
            .focus_visible(|style| style.border_2().border_color(rgb(palette.focus_ring)))
            .when(self.queue_open, |button| button.bg(rgb(palette.selection)))
            .child(components::icon(
                RiddimIcon::Queue,
                tokens::CONTROL_ICON,
                palette.text_primary,
            ))
            .on_click(cx.listener(|this, _, _, cx| {
                this.set_queue_open(!this.queue_open, cx);
                cx.emit(ToggleQueue);
            }))
    }

    /// A transport mode toggle (shuffle, repeat). It fills while its mode is
    /// on; when the daemon does not offer the action it is muted and inert —
    /// the app's disabled idiom — rather than hidden, so the bar's shape
    /// never depends on the daemon's restrictions.
    #[allow(clippy::too_many_arguments)]
    fn mode_button(
        &self,
        palette: RiddimPalette,
        id: &'static str,
        glyph: RiddimIcon,
        label: &'static str,
        available: bool,
        active: bool,
        cx: &mut Context<Self>,
        on_click: fn(&mut player::Player, &mut Context<player::Player>),
    ) -> AnyElement {
        let color = if available {
            palette.text_primary
        } else {
            palette.text_muted
        };
        let background = if active && available {
            palette.selection
        } else {
            palette.surface
        };
        let label = if available {
            SharedString::from(label)
        } else {
            SharedString::from(format!("{label} (not available right now)"))
        };
        components::labelled(div().id(id), label)
            .key_context(CONTROL_KEY_CONTEXT)
            .aria_toggled(if active {
                gpui_kit::Toggled::True
            } else {
                gpui_kit::Toggled::False
            })
            .size_10()
            .flex_none()
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgb(background))
            .text_color(rgb(color))
            .child(components::icon(glyph, tokens::CONTROL_ICON, color))
            // Disabled stays registered so a click on it is observable doing
            // nothing; the hover and click affordances are what it lacks.
            .when(available, |button| {
                button
                    .hover(|style| style.bg(rgb(palette.control)))
                    .active(|style| style.bg(rgb(palette.control_hover)))
                    .focus_visible(|style| style.border_2().border_color(rgb(palette.focus_ring)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.player.update(cx, on_click);
                    }))
            })
            .test_support()
            .into_any_element()
    }

    fn navigate_on_click(
        event: page::PageEvent,
        cx: &mut Context<Self>,
    ) -> impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static {
        cx.listener(move |_, _, _, cx| cx.emit(event.clone()))
    }

    /// The artwork opens the album for the pointer only. The title beside it
    /// reaches the same page from the keyboard, and a focus ring drawn under
    /// the art would never show.
    fn artwork_link(
        &self,
        palette: RiddimPalette,
        track: Option<&model::Track>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(track) = track else {
            return div()
                .size(tokens::PLAYER_ARTWORK.size)
                .rounded(tokens::PLAYER_ARTWORK.radius)
                .bg(rgb(palette.surface_raised))
                .border_1()
                .border_color(palette.media_border)
                .into_any_element();
        };
        let artwork = components::artwork(
            palette,
            &self.image_cache,
            track.artwork_url.as_deref(),
            tokens::PLAYER_ARTWORK,
            RiddimIcon::MusicNote,
        );
        match playing_album(Some(track)) {
            Some(album) => gpui_kit::base::Button::new("player-artwork")
                .role(gpui_kit::Role::Link)
                .tab_stop(false)
                .accessibility_label(album.name.clone())
                .flex_none()
                .cursor_pointer()
                .on_click(Self::navigate_on_click(
                    page::PageEvent::OpenAlbum(album),
                    cx,
                ))
                .child(artwork)
                .into_any_element(),
            None => artwork,
        }
    }

    fn title_line(
        palette: RiddimPalette,
        track: Option<&model::Track>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let title = track.map_or_else(
            || SharedString::new_static("Nothing playing"),
            |track| track.title.clone(),
        );
        let text = div()
            .min_w_0()
            .truncate()
            .text_sm()
            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
            .text_color(rgb(palette.text_primary))
            .child(title);
        div().flex().min_w_0().child(match playing_album(track) {
            Some(album) => components::link(palette, "player-title", window)
                .min_w_0()
                .on_click(Self::navigate_on_click(
                    page::PageEvent::OpenAlbum(album),
                    cx,
                ))
                .child(text)
                .into_any_element(),
            None => text.into_any_element(),
        })
    }

    fn credits_line(
        palette: RiddimPalette,
        track: Option<&model::Track>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut credits: Vec<AnyElement> = Vec::new();
        for (index, artist) in artist_credits(track).into_iter().enumerate() {
            if index > 0 {
                credits.push(div().flex_none().child(", ").into_any_element());
            }
            credits.push(Self::artist_link(palette, index, artist, window, cx));
        }
        div()
            .flex()
            .min_w_0()
            .text_xs()
            .text_color(rgb(palette.text_muted))
            .children(credits)
    }

    fn artist_link(
        palette: RiddimPalette,
        index: usize,
        artist: model::ArtistRef,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = div().min_w_0().truncate().child(artist.name.clone());
        if artist.source_id.is_none() {
            return name.into_any_element();
        }
        components::link(palette, ("player-artist", index), window)
            .min_w_0()
            .on_click(Self::navigate_on_click(
                page::PageEvent::OpenArtist(artist),
                cx,
            ))
            .child(name)
            .into_any_element()
    }

    fn bar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::Appearance::palette(cx);
        let viewport_width = window.viewport_size().width;
        let rem_size = window.rem_size();
        let compact = uses_compact_player_layout(viewport_width, rem_size);
        let progress_slider_width = if compact {
            compact_progress_slider_width(viewport_width, rem_size)
        } else {
            PROGRESS_SLIDER_WIDTH
        };
        // Reading the progress entity is what redraws the bar on position
        // ticks. The player itself notifies only on real state changes.
        let progress = self.player.read(cx).progress().clone();
        progress.read(cx);
        let player = self.player.read(cx);
        let now_playing = player.now_playing().cloned();
        let playing = player.playing();
        let loading = player.loading();
        let position_ms = player.position_ms(cx.background_executor().now());
        let volume = player.volume();
        let shuffle = player.shuffle();
        let repeat = player.repeat();
        let can_shuffle = player.allows("shuffle");
        let can_repeat = player.allows("repeat");
        let volume_thumb_left = (VOLUME_SLIDER_WIDTH - VOLUME_THUMB_SIZE) * volume;
        let volume_thumb_top = (VOLUME_TRACK_HEIGHT - VOLUME_THUMB_SIZE) / 2.;
        let duration = SharedString::from(now_playing.as_ref().map_or_else(
            || "0:00".to_owned(),
            |track| format_duration(track.duration_ms),
        ));
        let volume_icon = if volume == 0. {
            RiddimIcon::SpeakerMuted
        } else {
            RiddimIcon::Speaker
        };
        let duration_ms = now_playing.as_ref().map_or(0, |track| track.duration_ms);
        div()
            .relative()
            .h_24()
            .w_full()
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap_6()
            .px_6()
            .bg(rgb(palette.surface))
            .border_t_1()
            .border_color(rgb(palette.border))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .bg(rgb(palette.surface))
                    .border_t_1()
                    .border_color(rgb(palette.border)),
            )
            .child(
                div()
                    .w(if compact {
                        COMPACT_PLAYER_LEFT_WIDTH
                    } else {
                        PLAYER_LEFT_WIDTH
                    })
                    // When the viewport cannot fit the bar, the track info
                    // gives up its room first; the artwork keeps its slot.
                    .min_w(tokens::PLAYER_ARTWORK.size)
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(self.artwork_link(palette, now_playing.as_ref(), cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Self::title_line(palette, now_playing.as_ref(), window, cx))
                            .child(Self::credits_line(
                                palette,
                                now_playing.as_ref(),
                                window,
                                cx,
                            )),
                    ),
            )
            .child(
                div()
                    .w(if compact {
                        progress_slider_width
                            + PROGRESS_TIME_WIDTH * 2.
                            + PROGRESS_GAP * 2.
                            + COMPACT_MODE_TOGGLES_WIDTH
                    } else {
                        PLAYER_CENTER_WIDTH
                    })
                    .flex_none()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(self.mode_button(
                                palette,
                                "shuffle",
                                RiddimIcon::Shuffle,
                                "Shuffle",
                                can_shuffle,
                                shuffle,
                                cx,
                                |player, cx| player.set_shuffle(!player.shuffle(), cx),
                            ))
                            .child(
                                components::icon_button(
                                    palette,
                                    "previous",
                                    RiddimIcon::SkipBack,
                                    "Previous",
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.player.update(cx, |player, cx| player.previous(cx));
                                    },
                                )),
                            )
                            .child(
                                components::labelled(
                                    components::filled_button(palette, "play-toggle"),
                                    if playing { "Pause" } else { "Play" },
                                )
                                .aria_keyshortcuts("Space")
                                .size_10()
                                .rounded_full()
                                .bg(rgb(palette.text_primary))
                                .child(if loading {
                                    Spinner::new()
                                        .color(rgb(palette.on_accent).into())
                                        .into_any_element()
                                } else {
                                    components::icon(
                                        if playing {
                                            RiddimIcon::Pause
                                        } else {
                                            RiddimIcon::Play
                                        },
                                        tokens::PLAYBACK_ICON,
                                        palette.on_accent,
                                    )
                                    .into_any_element()
                                })
                                .test_support()
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.player.update(cx, |player, cx| player.toggle(cx));
                                    },
                                )),
                            )
                            .child(
                                components::icon_button(
                                    palette,
                                    "next",
                                    RiddimIcon::SkipForward,
                                    "Next",
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.player.update(cx, |player, cx| player.next(cx));
                                    },
                                )),
                            )
                            .child(self.mode_button(
                                palette,
                                "repeat",
                                if repeat == soloist::RepeatMode::Track {
                                    RiddimIcon::RepeatOne
                                } else {
                                    RiddimIcon::Repeat
                                },
                                match repeat {
                                    soloist::RepeatMode::Off => "Repeat",
                                    soloist::RepeatMode::Context => "Repeat: all",
                                    soloist::RepeatMode::Track => "Repeat: this track",
                                },
                                can_repeat,
                                repeat != soloist::RepeatMode::Off,
                                cx,
                                |player, cx| player.cycle_repeat(cx),
                            )),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap(PROGRESS_GAP)
                            .text_size(tokens::CAPTION_TEXT)
                            .text_color(rgb(palette.text_muted))
                            .child(div().w(PROGRESS_TIME_WIDTH).flex_none().text_right().child(
                                format_duration(
                                    self.scrubber.displayed_ms(position_ms, duration_ms),
                                ),
                            ))
                            .child(self.seek_bar(
                                palette,
                                position_ms,
                                duration_ms,
                                progress_slider_width,
                                window,
                                cx,
                            ))
                            .child(div().w(PROGRESS_TIME_WIDTH).flex_none().child(duration)),
                    ),
            )
            .child(
                div()
                    .w(if compact {
                        COMPACT_PLAYER_RIGHT_WIDTH
                    } else {
                        PLAYER_RIGHT_WIDTH
                    })
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(self.queue_button(palette, window, cx))
                    .child(
                        components::icon_button(
                            palette,
                            "volume",
                            volume_icon,
                            if volume == 0. { "Unmute" } else { "Mute" },
                        )
                        // In the compact bar the slider is gone, so the
                        // wheel over the speaker is how the pointer sets
                        // the level.
                        .on_scroll(cx.listener(Self::scroll_volume))
                        .test_support()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.player.update(cx, |player, cx| player.toggle_mute(cx));
                        })),
                    )
                    .when(!compact, |controls| {
                        controls.child(
                            div()
                                .id("volume-slider")
                                .test_support()
                                .track_focus(&self.volume_focus)
                                .key_context(VOLUME_KEY_CONTEXT)
                                .role(gpui_kit::Role::Slider)
                                .aria_label("Volume")
                                .aria_orientation(gpui_kit::Orientation::Horizontal)
                                .aria_min_numeric_value(0.)
                                .aria_max_numeric_value(100.)
                                .aria_numeric_value(f64::from((volume * 100.).round()))
                                .aria_value(format!("{}%", (volume * 100.).round()))
                                .w(VOLUME_SLIDER_WIDTH)
                                .h_6()
                                .rounded_full()
                                .flex()
                                .items_center()
                                .when(
                                    components::is_focus_visible(&self.volume_focus, window),
                                    |slider| slider.shadow(components::inset_focus_ring(palette)),
                                )
                                .on_scroll(cx.listener(Self::scroll_volume))
                                .on_mouse_down(
                                    gpui_kit::MouseButton::Left,
                                    cx.listener(
                                        |this, event: &gpui_kit::MouseDownEvent, window, cx| {
                                            this.player.update(cx, |player, cx| {
                                                player.begin_volume_drag(
                                                    event.position.x,
                                                    window,
                                                    cx,
                                                );
                                            });
                                        },
                                    ),
                                )
                                .child(
                                    div()
                                        .relative()
                                        .w_full()
                                        .h(VOLUME_TRACK_HEIGHT)
                                        .rounded_full()
                                        .bg(rgb(palette.surface_raised))
                                        .child(
                                            div()
                                                .h_full()
                                                .w(VOLUME_SLIDER_WIDTH * volume)
                                                .rounded_full()
                                                .bg(rgb(palette.text_primary)),
                                        )
                                        .child(
                                            div()
                                                .absolute()
                                                .left(volume_thumb_left)
                                                .top(volume_thumb_top)
                                                .size(VOLUME_THUMB_SIZE)
                                                .rounded_full()
                                                .bg(rgb(palette.text_primary))
                                                .border_2()
                                                .border_color(rgb(palette.surface)),
                                        ),
                                ),
                        )
                    }),
            )
    }
}

impl Render for PlayerBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.bar(window, cx)
    }
}

/// Raised when the listener dismisses the queue panel.
pub(super) struct CloseQueue;

impl EventEmitter<CloseQueue> for QueueDrawer {}

/// The square the hover-revealed More button occupies at the end of each
/// upcoming row.
const QUEUE_ACTIONS_SIZE: Rems = Rems(1.75);
const QUEUE_MENU_OFFSET: Rems = Rems(0.25);
const QUEUE_MENU_WINDOW_MARGIN: Rems = Rems(0.5);

/// The slide-over queue panel.
pub(super) struct QueueDrawer {
    player: Entity<player::Player>,
    image_cache: Entity<image_cache::BoundedImageCache>,
    /// Watched so a Liked Songs toggle re-renders every heart in the queue,
    /// here and in the lists that share the track.
    library: Entity<library::Library>,
    _library_watcher: Subscription,
    /// The upcoming row whose action menu is open, keyed by source ID and
    /// drawer index so the same track queued twice opens only the row that
    /// was clicked.
    menu_open: Option<(String, usize)>,
    /// Scrolls the upcoming list, so a track the user just queued can be
    /// brought into view even when the list had scrolled elsewhere.
    scroll_handle: gpui_kit::UniformListScrollHandle,
    /// The queue-add landing generation already scrolled to, so the same
    /// landing does not re-scroll on every redraw.
    scrolled_for: Option<u64>,
}

impl QueueDrawer {
    pub(super) fn new(cx: &mut Context<Self>) -> Self {
        let library = services::AppServices::library(cx);
        let _library_watcher = cx.observe(&library, |_, _, cx| cx.notify());
        Self {
            player: services::AppServices::player(cx),
            image_cache: services::AppServices::image_cache(cx),
            library,
            _library_watcher,
            menu_open: None,
            scroll_handle: gpui_kit::UniformListScrollHandle::new(),
            scrolled_for: None,
        }
    }

    /// Takes down the row action menu, reporting whether one was open so the
    /// workspace's Escape ladder can spend the keypress on the menu before
    /// spending the next on the drawer itself.
    pub(super) fn close_menu(&mut self, cx: &mut Context<Self>) -> bool {
        if self.menu_open.take().is_some() {
            cx.notify();
            return true;
        }
        false
    }

    fn drawer(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::Appearance::palette(cx);
        let player = self.player.read(cx);
        let queue = player.queue().clone();
        let queue_count = queue.len();
        let daemon_owned = player.queue_daemon_owned();
        let context_offset = usize::from(player.now_playing().is_some());
        let playback_context = player.context().clone();
        let now_playing = player.now_playing().cloned();
        let landing = player.landing();

        // A track the user just queued is the thing they want to see; the
        // generation tag keeps this to one scroll per add even when it lands
        // on a row the previous add already reached.
        if let Some((generation, index)) = landing
            && self.scrolled_for != Some(generation)
        {
            self.scrolled_for = Some(generation);
            self.scroll_handle
                .scroll_to_item(index, gpui_kit::ScrollStrategy::Nearest);
        }

        div()
            .occlude()
            .absolute()
            .top_0()
            .right_0()
            .bottom_0()
            .w(tokens::QUEUE_DRAWER_WIDTH)
            .p_6()
            .bg(rgb(palette.surface))
            .border_l_1()
            .border_color(rgb(palette.border))
            .shadow_xl()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .mb_6()
                    .child(
                        div()
                            .text_size(tokens::DRAWER_TITLE_TEXT)
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(rgb(palette.text_primary))
                            .child("Queue"),
                    )
                    .child(
                        components::icon_button(
                            palette,
                            "close-queue",
                            RiddimIcon::Close,
                            "Close queue",
                        )
                        .test_support()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.menu_open = None;
                            cx.emit(CloseQueue)
                        })),
                    ),
            )
            .child(components::section_label(palette, "Now playing"))
            .child(
                now_playing
                    .map(|track| {
                        self.row(
                            palette,
                            "queue-current",
                            "queue-like-current",
                            track,
                            true,
                            cx,
                        )
                        .test_support()
                        .into_any_element()
                    })
                    .unwrap_or_else(|| {
                        components::empty_state(palette, "Nothing playing").into_any_element()
                    }),
            )
            .child(div().h_6())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(components::section_label(palette, "Next"))
                    .when(queue_count > 0 && !daemon_owned, |header| {
                        header.child(
                            components::flush_button(palette, "clear-queue")
                                .test_support()
                                .h_7()
                                .px_2()
                                .rounded_lg()
                                .text_size(tokens::BODY_TEXT)
                                .text_color(rgb(palette.text))
                                .child("Clear")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.menu_open = None;
                                    this.player.update(cx, |player, cx| player.clear_queue(cx));
                                })),
                        )
                    }),
            )
            .child(
                div()
                    .id("queue-scroll")
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(
                        uniform_list(
                            "queue-tracks",
                            queue_count,
                            cx.processor(move |this, range: Range<usize>, window, cx| {
                                range
                                    .map(|index| {
                                        let track = queue[index].clone();
                                        let playback_context = playback_context.clone();
                                        let row =
                                            this.upcoming_row(palette, track, index, window, cx);
                                        components::control(palette, row)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.player.update(cx, |player, cx| {
                                                    player.play_context(
                                                        playback_context.to_vec(),
                                                        index + context_offset,
                                                        cx,
                                                    )
                                                });
                                            }))
                                            .test_support()
                                            .into_any_element()
                                    })
                                    .collect()
                            }),
                        )
                        .flex_1()
                        .min_h_0()
                        .track_scroll(&self.scroll_handle),
                    ),
            )
    }

    fn row(
        &self,
        palette: RiddimPalette,
        id: impl Into<ElementId>,
        like_id: impl Into<ElementId>,
        track: model::Track,
        current: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .w_full()
            .h(if current {
                tokens::QUEUE_CURRENT_ROW_HEIGHT
            } else {
                tokens::QUEUE_ROW_HEIGHT
            })
            .flex_none()
            .mt_2()
            .px_2p5()
            .rounded_2xl()
            .bg(if current {
                rgb(palette.selection)
            } else {
                rgb(palette.surface)
            })
            .when(!current, |row| {
                row.hover(|style| style.bg(rgb(palette.surface_hover)))
            })
            .flex()
            .items_center()
            .gap_3()
            .child(components::artwork(
                palette,
                &self.image_cache,
                track.artwork_url.as_deref(),
                if current {
                    tokens::QUEUE_CURRENT_ARTWORK
                } else {
                    tokens::TRACK_ARTWORK
                },
                RiddimIcon::MusicNote,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .text_size(tokens::BODY_TEXT)
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(rgb(palette.text_primary))
                            .child(track.title.clone()),
                    )
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .text_xs()
                            .text_color(rgb(if current {
                                palette.text
                            } else {
                                palette.text_muted
                            }))
                            .child(track.artist.clone()),
                    ),
            )
            .child(
                div()
                    .w_11()
                    .flex_none()
                    .text_right()
                    .text_xs()
                    .text_color(rgb(palette.text_muted))
                    .child(format_duration(track.duration_ms)),
            )
            .when(track.provider == model::Provider::Spotify, |row| {
                // The heart mirrors the track-list rows: filled when the
                // account has saved the track, an outline inviting it
                // otherwise. Liking is a library write on the track itself,
                // so unlike move and remove it ignores context mode's daemon
                // ownership.
                let liked = self.library.read(cx).is_track_liked(&track);
                let like_track = track.clone();
                row.child(
                    div().size(QUEUE_ACTIONS_SIZE).flex_none().child(
                        components::labelled(
                            components::button(palette, like_id),
                            if liked {
                                "Remove from Liked Songs"
                            } else {
                                "Add to Liked Songs"
                            },
                        )
                        .aria_toggled(if liked {
                            gpui_kit::Toggled::True
                        } else {
                            gpui_kit::Toggled::False
                        })
                        .test_support()
                        .size(QUEUE_ACTIONS_SIZE)
                        .rounded_full()
                        .hover(|style| style.bg(rgb(palette.control)))
                        .active(|style| style.bg(rgb(palette.control_hover)))
                        .child(components::icon(
                            if liked {
                                RiddimIcon::HeartFilled
                            } else {
                                RiddimIcon::Heart
                            },
                            tokens::CONTROL_ICON,
                            if liked {
                                palette.text_primary
                            } else {
                                palette.text_muted
                            },
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            // The heart is not the row: starting the
                            // track underneath would be a surprise.
                            cx.stop_propagation();
                            this.menu_open = None;
                            this.library.update(cx, |library, cx| {
                                library.set_track_liked(like_track.clone(), !liked, cx)
                            });
                            cx.notify();
                        })),
                    ),
                )
            })
    }

    /// An upcoming row with the hover-revealed More button at its end and,
    /// when this row's menu is open, the anchored edit menu. Click-to-play is
    /// attached by the caller; the More button stops propagation so opening
    /// the menu does not also start the track.
    fn upcoming_row(
        &mut self,
        palette: RiddimPalette,
        track: model::Track,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let row_group: SharedString = format!("queue-row:{}:{}", track.source_id, index).into();
        let menu_open = self
            .menu_open
            .as_ref()
            .is_some_and(|(source_id, menu_index)| {
                menu_index == &index && source_id == &track.source_id
            });
        let menu = menu_open
            .then(|| self.queue_menu(palette, index, &track, cx))
            .map(IntoElement::into_any_element);
        let source_id = track.source_id.clone();
        let rem_size = window.rem_size();
        let movable = !self.player.read(cx).queue_daemon_owned();
        let drag = QueueDrag {
            from: index,
            title: track.title.clone(),
            palette,
        };

        self.row(
            palette,
            ("queue-track", index),
            ("queue-like", index),
            track,
            false,
            cx,
        )
        .group(row_group.clone())
        // Drag a row onto another to move it there. The daemon's own queue
        // (a playing playlist) takes no reorders, so its rows do not drag.
        .when(movable, |row| {
            row.on_drag(drag, |drag, _, _, cx| cx.new(|_| drag.clone()))
                .drag_over::<QueueDrag>(move |style, _, _, _| {
                    style.border_t_2().border_color(rgb(palette.focus_ring))
                })
                .on_drop(cx.listener(move |this, drag: &QueueDrag, _, cx| {
                    this.menu_open = None;
                    this.player.update(cx, |player, cx| {
                        player.move_queue_track_to(drag.from, index, cx)
                    });
                }))
        })
        .child(
            div()
                .relative()
                .size(QUEUE_ACTIONS_SIZE)
                .flex_none()
                .child(
                    components::labelled(
                        components::button(palette, ("queue-actions", index)),
                        "More actions",
                    )
                    .aria_expanded(menu_open)
                    .test_support()
                    .size(QUEUE_ACTIONS_SIZE)
                    .rounded_full()
                    .hover(|style| style.bg(rgb(palette.control)))
                    .active(|style| style.bg(rgb(palette.control_hover)))
                    .when(menu_open, |button| button.bg(rgb(palette.control)))
                    .when(!menu_open, |button| {
                        button
                            // Hidden with opacity rather than
                            // visibility, which would take the button
                            // off the tab ring entirely; keyboard
                            // focus then reveals it the way a
                            // pointer's hover does.
                            .opacity(0.)
                            .group_hover(row_group, |style| style.opacity(1.))
                            .focus_visible(|style| style.opacity(1.))
                    })
                    .child(components::icon(
                        RiddimIcon::More,
                        tokens::CONTROL_ICON,
                        palette.text_primary,
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.menu_open = if menu_open {
                            None
                        } else {
                            Some((source_id.clone(), index))
                        };
                        cx.notify();
                    })),
                )
                .when_some(menu, |anchor, menu| {
                    let menu_offset = point(
                        QUEUE_ACTIONS_SIZE.to_pixels(rem_size),
                        QUEUE_MENU_OFFSET.to_pixels(rem_size),
                    );
                    let menu_window_margin = QUEUE_MENU_WINDOW_MARGIN.to_pixels(rem_size);
                    anchor.child(deferred(
                        anchored()
                            .offset(menu_offset)
                            .anchor(Anchor::TopRight)
                            .snap_to_window_with_margin(menu_window_margin)
                            .child(menu),
                    ))
                }),
        )
    }

    /// The edit menu for an upcoming row: move it within the queue or drop
    /// it. The move entries gray out at the edges of the upcoming list,
    /// mirroring the playlist row menu.
    fn queue_menu(
        &self,
        palette: RiddimPalette,
        index: usize,
        track: &model::Track,
        cx: &mut Context<Self>,
    ) -> Div {
        let queue_len = self.player.read(cx).queue().len();
        // While a whole context plays, the drawer mirrors the daemon's own
        // queue; its API takes additions only, so move and remove belong to
        // the daemon.
        let daemon_owned = self.player.read(cx).queue_daemon_owned();
        let movable = !daemon_owned;
        let up_id = ("queue-menu-up", index);
        let down_id = ("queue-menu-down", index);
        let remove_id = ("queue-menu-remove", index);
        // Liking is a library write, not a queue edit, so it ignores
        // `movable`: a track the daemon queued is still the account's to
        // save.
        let like_id = ("queue-menu-like", index);
        let like_track = track.clone();
        let liked = track.provider == model::Provider::Spotify
            && self.library.read(cx).is_track_liked(track);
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
                cx.listener(|this, _, _, cx| {
                    if this.menu_open.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .child(
                if index > 0 && movable {
                    components::text_menu_item(palette, up_id, "Move up").on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.menu_open = None;
                            this.player
                                .update(cx, |player, cx| player.move_queue_track(index, true, cx));
                            cx.notify();
                        },
                    ))
                } else {
                    components::disabled_text_menu_item(palette, up_id, "Move up")
                }
                .test_support(),
            )
            .child(
                if index + 1 < queue_len && movable {
                    components::text_menu_item(palette, down_id, "Move down").on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.menu_open = None;
                            this.player
                                .update(cx, |player, cx| player.move_queue_track(index, false, cx));
                            cx.notify();
                        },
                    ))
                } else {
                    components::disabled_text_menu_item(palette, down_id, "Move down")
                }
                .test_support(),
            )
            .child(separator())
            .child(
                if movable {
                    components::text_menu_item(palette, remove_id, "Remove from queue").on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.menu_open = None;
                            this.player
                                .update(cx, |player, cx| player.remove_from_queue(index, cx));
                            cx.notify();
                        }),
                    )
                } else {
                    components::disabled_text_menu_item(palette, remove_id, "Remove from queue")
                }
                .test_support(),
            )
            .child(separator())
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
    }
}

impl Render for QueueDrawer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.drawer(cx)
    }
}

impl PlayerBar {
    /// One volume step per wheel notch, up for louder. Touchpads report
    /// pixels, so those are summed into notches of about one line.
    fn scroll_volume(
        &mut self,
        event: &gpui_kit::ScrollEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta = event.delta.pixel_delta(window.line_height()).y;
        let steps = (f32::from(delta) / f32::from(window.line_height())).round();
        if steps != 0. {
            self.player
                .update(cx, |player, cx| player.step_volume(steps * VOLUME_STEP, cx));
        }
    }

    /// Abandons an in-flight scrub. The seek commits on release, so a cancelled
    /// gesture never moved playback and has nothing to undo. Reports whether
    /// there was one, so Escape does not also close an overlay behind it.
    pub(super) fn cancel_scrub(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.scrubber.cancel() {
            return false;
        }
        cx.notify();
        true
    }

    pub(super) fn seek_by(&mut self, delta_ms: i64, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let current = i64::from(self.player.read(cx).position_ms(now));
        let target = current.saturating_add(delta_ms).max(0);
        self.seek_to(u32::try_from(target).unwrap_or(u32::MAX), cx);
    }

    fn seek_to(&mut self, position_ms: u32, cx: &mut Context<Self>) {
        let position_ms = match self.playing_duration_ms(cx) {
            Some(duration_ms) => position_ms.min(duration_ms),
            None => position_ms,
        };
        self.player
            .update(cx, |player, cx| player.seek(position_ms, cx));
        cx.notify();
    }

    /// The duration of the live track, when there is one to seek within.
    fn playing_duration_ms(&self, cx: &App) -> Option<u32> {
        self.player
            .read(cx)
            .now_playing()
            .map(|track| track.duration_ms)
            .filter(|duration| *duration > 0)
    }

    pub(super) fn seek_bar(
        &mut self,
        palette: RiddimPalette,
        position_ms: u32,
        duration_ms: u32,
        width: Rems,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        // A press whose release never arrives, because the track ended or the
        // window lost it, must not leave the bar stuck on its preview.
        let stale = self.scrubber.gesture_track().is_some_and(|track| {
            self.player
                .read(cx)
                .now_playing()
                .map(|playing| playing.source_id.as_str())
                != Some(track)
        });
        if stale {
            self.scrubber.cancel();
        }

        let focus_visible = components::is_focus_visible(&self.scrubber.focus_handle, window);
        // Hover alone collapses mid-drag: gpui stops reporting hover once a drag
        // is active, but the control is still in use.
        let active = self.scrubber.hovered || self.scrubber.dragging();
        let seekable = duration_ms > 0;

        let grow = gpui_kit::base::transition(
            "scrubber-grow",
            f32::from(active && seekable),
            gpui_kit::base::Transition::new(GROW_DURATION),
            window,
            cx,
        );
        let track_height = TRACK_HEIGHT + (TRACK_HEIGHT_ACTIVE - TRACK_HEIGHT) * grow;
        let thumb_size = THUMB_SIZE * grow;
        let rem_size = window.rem_size();
        let thumb_visible = thumb_size.to_pixels(rem_size) > MIN_VISIBLE_THUMB_SIZE;
        let hit_top = (TRACK_HEIGHT.to_pixels(rem_size) - HIT_HEIGHT) / 2.;

        let shown_ms = self.scrubber.displayed_ms(position_ms, duration_ms);
        let fraction = if seekable {
            (shown_ms as f32 / duration_ms as f32).clamp(0., 1.)
        } else {
            0.
        };
        let track_bounds = self.scrubber.track_bounds.clone();

        // The row reserves only the resting track height, so neither the larger
        // target nor the growth on hover can reflow the bar.
        div().relative().w(width).h(TRACK_HEIGHT).flex_none().child(
            div()
                .id("progress-slider")
                .test_support()
                .track_focus(&self.scrubber.focus_handle)
                .key_context(SCRUBBER_KEY_CONTEXT)
                .role(gpui_kit::Role::Slider)
                .aria_label("Seek")
                .aria_orientation(gpui_kit::Orientation::Horizontal)
                .aria_min_numeric_value(0.)
                .aria_max_numeric_value(f64::from(duration_ms) / 1000.)
                .aria_numeric_value(f64::from(shown_ms) / 1000.)
                .aria_value(format!(
                    "{} of {}",
                    format_duration(shown_ms),
                    format_duration(duration_ms)
                ))
                .on_action(cx.listener(|this, _: &SeekBackward, _, cx| {
                    this.seek_by(-i64::from(ARROW_STEP_MS), cx);
                }))
                .on_action(cx.listener(|this, _: &SeekForward, _, cx| {
                    this.seek_by(i64::from(ARROW_STEP_MS), cx);
                }))
                .on_action(cx.listener(|this, _: &SeekBackwardLarge, _, cx| {
                    this.seek_by(-i64::from(PAGE_STEP_MS), cx);
                }))
                .on_action(cx.listener(|this, _: &SeekForwardLarge, _, cx| {
                    this.seek_by(i64::from(PAGE_STEP_MS), cx);
                }))
                .on_action(cx.listener(|this, _: &SeekToStart, _, cx| this.seek_to(0, cx)))
                .on_action(cx.listener(|this, _: &SeekToEnd, _, cx| {
                    if let Some(duration_ms) = this.playing_duration_ms(cx) {
                        this.seek_to(duration_ms, cx);
                    }
                }))
                .on_a11y_action(gpui_kit::AccessibleAction::Increment, {
                    let handle = cx.entity().downgrade();
                    move |_, _, cx| {
                        handle
                            .update(cx, |this, cx| this.seek_by(i64::from(ARROW_STEP_MS), cx))
                            .ok();
                    }
                })
                .on_a11y_action(gpui_kit::AccessibleAction::Decrement, {
                    let handle = cx.entity().downgrade();
                    move |_, _, cx| {
                        handle
                            .update(cx, |this, cx| this.seek_by(-i64::from(ARROW_STEP_MS), cx))
                            .ok();
                    }
                })
                // Lifted out of the row's flow: the target is wider than the track
                // it wraps, and letting it size the row would push the transport up.
                .absolute()
                .left_0()
                .top(hit_top)
                .w(width)
                .h(HIT_HEIGHT)
                .flex()
                .items_center()
                // gpui raises this only when hover actually changes.
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                    this.scrubber.hovered = *hovered;
                    cx.notify();
                }))
                .when(seekable, |scrubber| {
                    scrubber
                        .on_drag(scrubber::ScrubberDrag, |_, _, _, cx| {
                            cx.new(|_| scrubber::NoDragPreview)
                        })
                        .on_mouse_down(
                            gpui_kit::MouseButton::Left,
                            cx.listener(
                                move |this, event: &gpui_kit::MouseDownEvent, window, cx| {
                                    // The click that activates a background window
                                    // should not also move playback. gpui accepts the
                                    // first mouse for the whole window, so the control
                                    // has to decline it itself.
                                    if event.first_mouse {
                                        return;
                                    }
                                    window.focus(&this.scrubber.focus_handle, cx);
                                    let Some(track) = this
                                        .player
                                        .read(cx)
                                        .now_playing()
                                        .map(|track| track.source_id.clone())
                                    else {
                                        return;
                                    };
                                    this.scrubber.begin(event.position.x, track, duration_ms);
                                    cx.notify();
                                },
                            ),
                        )
                        .on_drag_move(cx.listener(
                            move |this,
                                  event: &gpui_kit::DragMoveEvent<scrubber::ScrubberDrag>,
                                  _,
                                  cx| {
                                this.scrubber.drag_to(event.event.position.x);
                                cx.notify();
                            },
                        ))
                })
                // Outside `when(seekable)`: a frame that cannot start a gesture must
                // still be able to end one that a previous frame started.
                .on_mouse_up(
                    gpui_kit::MouseButton::Left,
                    cx.listener(|this, _: &gpui_kit::MouseUpEvent, _, cx| {
                        this.commit_scrub(cx);
                    }),
                )
                .on_mouse_up_out(
                    gpui_kit::MouseButton::Left,
                    cx.listener(|this, _: &gpui_kit::MouseUpEvent, _, cx| {
                        this.commit_scrub(cx);
                    }),
                )
                .child(
                    div()
                        .relative()
                        .w_full()
                        .h(track_height)
                        .rounded_full()
                        .bg(rgb(palette.surface_raised))
                        .on_prepaint(move |bounds, _, _| track_bounds.set(bounds))
                        .child(
                            div()
                                .w(relative(fraction))
                                .h_full()
                                .rounded_full()
                                .bg(rgb(palette.text_primary)),
                        )
                        .when(thumb_visible, |track| {
                            track.child(
                                div()
                                    .absolute()
                                    .left(relative(fraction))
                                    .ml(-(thumb_size / 2.))
                                    .top((track_height - thumb_size) / 2.)
                                    .size(thumb_size)
                                    .rounded_full()
                                    .bg(rgb(palette.text_primary)),
                            )
                        }),
                )
                .border_1()
                .border_color(if focus_visible {
                    rgb(palette.focus_ring)
                } else {
                    gpui_kit::transparent_black().into()
                }),
        )
    }

    fn commit_scrub(&mut self, cx: &mut Context<Self>) {
        let track = self
            .player
            .read(cx)
            .now_playing()
            .map(|track| track.source_id.clone());
        let Some(target) = self.scrubber.release(track.as_deref()) else {
            return;
        };
        self.seek_to(target, cx);
    }
}
