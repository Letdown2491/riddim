use super::*;
use gpui_kit::TestSupportExt as _;

use gpui_kit::{ClickEvent, ImageSource};

/// Breathing room between the Title column and whatever follows it.
const COLUMN_GUTTER: Rems = Rems(1.);
/// The fixed columns; Title and Album flex to share whatever remains.
const INDEX_COLUMN_WIDTH: Rems = Rems(2.75);
const TIME_COLUMN_WIDTH: Rems = Rems(3.75);
const ACTIONS_COLUMN_WIDTH: Rems = Rems(2.25);
/// The Liked Songs heart, slimmer than the actions column: it is a
/// single icon with no menu behind it.
const LIKE_COLUMN_WIDTH: Rems = Rems(1.75);
/// How far the actions menu drops below its trigger, and the room it keeps
/// from the window edges.
const ACTIONS_MENU_OFFSET: Rems = Rems(0.25);
const ACTIONS_MENU_WINDOW_MARGIN: Rems = Rems(0.5);

/// The column header for a track list. Lives beside `TrackRow` so the fixed
/// columns cannot drift out of step with the rows they label.
pub(super) fn track_list_header(palette: RiddimPalette, compact: bool) -> Div {
    div()
        .h_10()
        .flex_none()
        .px_3()
        .flex()
        .items_center()
        .bg(rgb(palette.canvas))
        .text_size(tokens::CAPTION_TEXT)
        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        .text_color(rgb(palette.text_muted))
        .child(div().w(INDEX_COLUMN_WIDTH).flex_none().child("#"))
        .child(div().flex_1().min_w_0().pr(COLUMN_GUTTER).child("Title"))
        .when(!compact, |header| {
            header.child(div().flex_1().min_w_0().child("Album"))
        })
        .child(
            div()
                .w(TIME_COLUMN_WIDTH)
                .flex_none()
                .flex()
                .items_center()
                .justify_end()
                .pr_2()
                .child("Time"),
        )
        .child(div().w(LIKE_COLUMN_WIDTH).flex_none())
        .child(div().w(ACTIONS_COLUMN_WIDTH).flex_none())
}

/// A single line that ellipsizes at the column edge. Wrapping text with a
/// one-line clamp rather than `.truncate()`: GPUI's text-measure cache
/// never recomputes truncation for nowrap text first measured at indefinite
/// width (as happens inside nested flex), while a wrap-width change between
/// measure passes forces the recompute.
fn ellipsized_line() -> Div {
    div().text_ellipsis().line_clamp(1)
}

type RowCallback = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Per-row strings a list formats once when it takes a new track slice, so
/// rows share them by clone instead of rebuilding them every frame.
#[derive(Clone, Default)]
pub(super) struct RowAssets {
    /// The row's group name, which the actions button's hover visibility
    /// keys off.
    pub(super) row_group: SharedString,
    /// The track's artwork source, handed to `img` by clone.
    pub(super) artwork: Option<ImageSource>,
}

/// One track in a list.
///
/// Stateless: the list that shows it decides whether it is current or has its
/// menu open, and supplies the behaviour as callbacks. The row never reaches
/// for the player or the library itself.
#[derive(IntoElement)]
pub(super) struct TrackRow {
    index: usize,
    /// The slice the row's track lives in, shared with the list so the row
    /// borrows its track instead of cloning it.
    tracks: Arc<[model::Track]>,
    /// The row's preformatted strings; see [`RowAssets`].
    assets: RowAssets,
    palette: RiddimPalette,
    image_cache: Entity<image_cache::BoundedImageCache>,
    compact: bool,
    current: bool,
    /// The current track is playing rather than paused.
    playing: bool,
    menu_open: bool,
    /// Rendered beside the actions button while the menu is open.
    menu: Option<AnyElement>,
    /// The track's Liked Songs membership, when the row can have a heart
    /// at all (Spotify tracks only). `None` leaves the column empty.
    liked: Option<bool>,
    on_play: Option<RowCallback>,
    on_toggle_menu: Option<RowCallback>,
    on_toggle_like: Option<RowCallback>,
}

impl TrackRow {
    pub(super) fn new(
        index: usize,
        tracks: Arc<[model::Track]>,
        assets: RowAssets,
        palette: RiddimPalette,
        image_cache: Entity<image_cache::BoundedImageCache>,
    ) -> Self {
        Self {
            index,
            tracks,
            assets,
            palette,
            image_cache,
            compact: false,
            current: false,
            playing: false,
            menu_open: false,
            menu: None,
            liked: None,
            on_play: None,
            on_toggle_menu: None,
            on_toggle_like: None,
        }
    }

    pub(super) fn compact(mut self, compact: bool) -> Self {
        self.compact = compact;
        self
    }

    /// Marks the row as the current track, and says whether it is playing.
    /// Activating the current row pauses or resumes it.
    pub(super) fn current(mut self, current: bool, playing: bool) -> Self {
        self.current = current;
        self.playing = current && playing;
        self
    }

    pub(super) fn menu(mut self, open: bool, menu: Option<AnyElement>) -> Self {
        self.menu_open = open;
        self.menu = menu;
        self
    }

    /// States the row's Liked Songs membership; `None` renders no heart.
    pub(super) fn liked(mut self, liked: Option<bool>) -> Self {
        self.liked = liked;
        self
    }

    pub(super) fn on_play(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_play = Some(Box::new(handler));
        self
    }

    pub(super) fn on_toggle_menu(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_toggle_menu = Some(Box::new(handler));
        self
    }

    pub(super) fn on_toggle_like(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_toggle_like = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for TrackRow {
    fn render(self, window: &mut Window, _: &mut App) -> impl IntoElement {
        let palette = self.palette;
        let index = self.index;
        let row_group = self.assets.row_group.clone();
        let track = &self.tracks[index];
        let rem_size = window.rem_size();
        components::button(palette, ("spotify-track", index))
            .test_support()
            .group(row_group.clone())
            .w_full()
            .h_16()
            .px_3()
            .rounded_none()
            .justify_start()
            .border_t_1()
            .border_color(rgb(palette.border))
            .bg(rgb(if self.current {
                palette.selection
            } else {
                palette.surface
            }))
            // The current row keeps its fill under the pointer: it is the
            // only thing marking it as the one playing.
            .hover(|style| {
                style.bg(rgb(if self.current {
                    palette.selection
                } else {
                    palette.surface_hover
                }))
            })
            .child(self.index_cell(row_group.clone()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .pr(COLUMN_GUTTER)
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .child(components::artwork_source(
                        palette,
                        &self.image_cache,
                        self.assets.artwork.clone(),
                        tokens::TRACK_ARTWORK,
                        RiddimIcon::MusicNote,
                    ))
                    .child(
                        // Cross-axis stretch (the default) hands each line a
                        // definite width, which text layout needs to ellipsize
                        // instead of clipping mid-glyph.
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                ellipsized_line()
                                    .text_size(tokens::BODY_TEXT)
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(rgb(palette.text_primary))
                                    .child(track.title.clone()),
                            )
                            .child(
                                ellipsized_line()
                                    .text_xs()
                                    .text_color(rgb(palette.text_muted))
                                    .child(track.artist.clone()),
                            ),
                    ),
            )
            .when(!self.compact, |row| {
                row.child(
                    div().flex_1().min_w_0().flex().flex_col().child(
                        ellipsized_line()
                            .text_size(tokens::BODY_TEXT)
                            .text_color(rgb(palette.text))
                            .child(track.album.clone()),
                    ),
                )
            })
            .child(
                div()
                    .w(TIME_COLUMN_WIDTH)
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_end()
                    .pr_2()
                    .text_size(tokens::BODY_TEXT)
                    .text_color(rgb(palette.text_muted))
                    .child(format_duration(track.duration_ms)),
            )
            .when_some(self.liked, |row, liked| {
                row.child(
                    div()
                        .w(LIKE_COLUMN_WIDTH)
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            components::labelled(
                                components::button(palette, ("track-like", index)),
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
                            .rounded_full()
                            .hover(|style| style.bg(rgb(palette.control)))
                            .active(|style| style.bg(rgb(palette.control_hover)))
                            // Always on screen: a filled heart records
                            // the save, an outline one invites it —
                            // hidden hearts teach nobody the column
                            // exists.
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
                            .when_some(
                                self.on_toggle_like,
                                |button, handler| {
                                    button.on_click(move |event, window, cx| {
                                        cx.stop_propagation();
                                        handler(event, window, cx);
                                    })
                                },
                            ),
                        ),
                )
            })
            .child(
                div()
                    .relative()
                    .size(ACTIONS_COLUMN_WIDTH)
                    .flex_none()
                    .child(
                        components::labelled(
                            components::button(palette, ("track-actions", index)),
                            "More actions",
                        )
                        .aria_expanded(self.menu_open)
                        .test_support()
                        .size(ACTIONS_COLUMN_WIDTH)
                        .rounded_full()
                        .hover(|style| style.bg(rgb(palette.control)))
                        .active(|style| style.bg(rgb(palette.control_hover)))
                        .when(self.menu_open, |button| button.bg(rgb(palette.control)))
                        .when(!self.menu_open, |button| {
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
                        .when_some(
                            self.on_toggle_menu,
                            |button, handler| {
                                button.on_click(move |event, window, cx| {
                                    cx.stop_propagation();
                                    handler(event, window, cx);
                                })
                            },
                        ),
                    )
                    .when_some(self.menu, |anchor, menu| {
                        let menu_offset = point(
                            ACTIONS_COLUMN_WIDTH.to_pixels(rem_size),
                            ACTIONS_MENU_OFFSET.to_pixels(rem_size),
                        );
                        let menu_window_margin = ACTIONS_MENU_WINDOW_MARGIN.to_pixels(rem_size);
                        anchor.child(deferred(
                            anchored()
                                .offset(menu_offset)
                                .anchor(Anchor::TopRight)
                                .snap_to_window_with_margin(menu_window_margin)
                                .child(menu),
                        ))
                    }),
            )
            .when_some(self.on_play, |row, handler| row.on_click(handler))
    }
}

impl TrackRow {
    /// The track number, or a speaker on the current track. Under the
    /// pointer it turns into the glyph for what a click does: play, or pause
    /// for the track that is playing.
    fn index_cell(&self, row_group: SharedString) -> Div {
        let palette = self.palette;
        let resting = if self.current {
            components::icon(
                if self.playing {
                    RiddimIcon::Speaker
                } else {
                    RiddimIcon::Pause
                },
                tokens::CONTROL_ICON,
                palette.text_primary,
            )
            .into_any_element()
        } else {
            div()
                .text_size(tokens::BODY_TEXT)
                .text_color(rgb(palette.text_muted))
                .child((self.index + 1).to_string())
                .into_any_element()
        };
        let hover_glyph = if self.playing {
            RiddimIcon::Pause
        } else {
            RiddimIcon::Play
        };
        div()
            .relative()
            .w(INDEX_COLUMN_WIDTH)
            .h_full()
            .flex_none()
            .flex()
            .items_center()
            .child(
                div()
                    .flex()
                    .items_center()
                    .group_hover(row_group.clone(), |style| style.opacity(0.))
                    .child(resting),
            )
            .child(
                div()
                    .absolute()
                    .left_0()
                    .top_0()
                    .bottom_0()
                    .flex()
                    .items_center()
                    .opacity(0.)
                    .group_hover(row_group, |style| style.opacity(1.))
                    .child(components::icon(
                        hover_glyph,
                        tokens::CONTROL_ICON,
                        palette.text_primary,
                    )),
            )
    }
}

/// One playlist in a list. Stateless, like `TrackRow`. The playlists pane
/// treats activating a row as playing the playlist: Spotify's Development
/// Mode restriction keeps many followed playlists unreadable through the
/// Web API, but the daemon can always resolve the context itself.
#[derive(IntoElement)]
pub(super) struct PlaylistRow {
    index: usize,
    playlist: model::Playlist,
    palette: RiddimPalette,
    image_cache: Entity<image_cache::BoundedImageCache>,
    /// This playlist is the context the daemon is progressing through.
    is_current: bool,
    /// ...and it is actively playing (the row button then offers pause).
    playing: bool,
    on_open: Option<RowCallback>,
    on_play: Option<RowCallback>,
}

/// One saved podcast show in a list. Stateless, like `PlaylistRow`.
#[derive(IntoElement)]
pub(super) struct ShowRow {
    index: usize,
    show: model::Show,
    palette: RiddimPalette,
    image_cache: Entity<image_cache::BoundedImageCache>,
    on_open: Option<RowCallback>,
}

impl ShowRow {
    pub(super) fn new(
        index: usize,
        show: model::Show,
        palette: RiddimPalette,
        image_cache: Entity<image_cache::BoundedImageCache>,
    ) -> Self {
        Self {
            index,
            show,
            palette,
            image_cache,
            on_open: None,
        }
    }

    pub(super) fn on_open(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_open = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for ShowRow {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let palette = self.palette;
        let detail = if self.show.publisher.is_empty() {
            SharedString::new_static("Spotify podcast")
        } else {
            self.show.publisher.clone()
        };
        components::button(palette, ("spotify-show", self.index))
            .w_full()
            .h(tokens::PLAYLIST_ROW_HEIGHT)
            .px_3()
            .justify_start()
            .gap_3p5()
            .rounded_none()
            .border_t_1()
            .border_color(rgb(palette.border))
            .hover(|style| style.bg(rgb(palette.surface_hover)))
            .child(components::artwork(
                palette,
                &self.image_cache,
                self.show.artwork_url.as_deref(),
                tokens::PLAYLIST_ROW_ARTWORK,
                RiddimIcon::Mic,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        ellipsized_line()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(rgb(palette.text_primary))
                            .child(self.show.name.clone()),
                    )
                    .child(
                        ellipsized_line()
                            .text_xs()
                            .text_color(rgb(palette.text_muted))
                            .child(detail),
                    ),
            )
            .when_some(self.on_open, |row, handler| row.on_click(handler))
    }
}

impl PlaylistRow {
    pub(super) fn new(
        index: usize,
        playlist: model::Playlist,
        palette: RiddimPalette,
        image_cache: Entity<image_cache::BoundedImageCache>,
    ) -> Self {
        Self {
            index,
            playlist,
            palette,
            image_cache,
            is_current: false,
            playing: false,
            on_open: None,
            on_play: None,
        }
    }

    pub(super) fn on_open(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_open = Some(Box::new(handler));
        self
    }

    pub(super) fn on_play(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_play = Some(Box::new(handler));
        self
    }

    pub(super) fn current(mut self, is_current: bool) -> Self {
        self.is_current = is_current;
        self
    }

    pub(super) fn playing(mut self, playing: bool) -> Self {
        self.playing = playing;
        self
    }
}

impl RenderOnce for PlaylistRow {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let palette = self.palette;
        let row_group: SharedString = format!(
            "spotify-playlist-row:{}:{}",
            self.playlist.source_id, self.index
        )
        .into();
        let detail = format!(
            "{} · {}",
            count_label(self.playlist.track_count as usize, "song", "songs"),
            self.playlist.owner
        );
        components::button(palette, ("spotify-playlist", self.index))
            .test_support()
            .group(row_group.clone())
            .w_full()
            .h(tokens::PLAYLIST_ROW_HEIGHT)
            .px_3()
            .justify_start()
            .gap_3p5()
            .rounded_none()
            .border_t_1()
            .border_color(rgb(palette.border))
            .bg(rgb(if self.is_current {
                palette.selection
            } else {
                palette.surface
            }))
            .hover(|style| style.bg(rgb(palette.surface_hover)))
            .child(components::artwork(
                palette,
                &self.image_cache,
                self.playlist.artwork_url.as_deref(),
                tokens::PLAYLIST_ROW_ARTWORK,
                RiddimIcon::Playlist,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        ellipsized_line()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(rgb(palette.text_primary))
                            .child(self.playlist.name.clone()),
                    )
                    .child(
                        ellipsized_line()
                            .text_xs()
                            .text_color(rgb(palette.text_muted))
                            .child(detail),
                    ),
            )
            .child(
                components::icon_button_sized(
                    palette,
                    ("playlist-play", self.index),
                    if self.playing {
                        RiddimIcon::Pause
                    } else {
                        RiddimIcon::Play
                    },
                    if self.playing {
                        format!("Pause {}", self.playlist.name)
                    } else {
                        format!("Play {}", self.playlist.name)
                    },
                    tokens::CONTROL_ICON,
                )
                .size_8()
                .when(!self.is_current, |button| {
                    button
                        // Hidden with opacity rather than visibility, which
                        // would take the button off the tab ring entirely;
                        // keyboard focus then reveals it the way a pointer's
                        // hover does.
                        .opacity(0.)
                        .group_hover(row_group, |style| style.opacity(1.))
                        .focus_visible(|style| style.opacity(1.))
                })
                .when_some(self.on_play, |button, handler| {
                    button.on_click(move |event, window, cx| {
                        cx.stop_propagation();
                        handler(event, window, cx);
                    })
                }),
            )
            .when_some(self.on_open, |row, handler| row.on_click(handler))
    }
}

/// One search result that opens a page: an artist, album, or podcast.
#[derive(IntoElement)]
pub(super) struct ResultRow {
    index: usize,
    item: track_list::ResultItem,
    palette: RiddimPalette,
    image_cache: Entity<image_cache::BoundedImageCache>,
    on_open: Option<RowCallback>,
}

impl ResultRow {
    pub(super) fn new(
        index: usize,
        item: track_list::ResultItem,
        palette: RiddimPalette,
        image_cache: Entity<image_cache::BoundedImageCache>,
    ) -> Self {
        Self {
            index,
            item,
            palette,
            image_cache,
            on_open: None,
        }
    }

    pub(super) fn on_open(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_open = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for ResultRow {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let palette = self.palette;
        components::button(palette, ("search-result", self.index))
            .test_support()
            .w_full()
            .h(tokens::PLAYLIST_ROW_HEIGHT)
            .px_3()
            .justify_start()
            .gap_3p5()
            .rounded_none()
            .border_t_1()
            .border_color(rgb(palette.border))
            .hover(|style| style.bg(rgb(palette.surface_hover)))
            .child(components::artwork(
                palette,
                &self.image_cache,
                self.item.artwork_url.as_deref(),
                tokens::PLAYLIST_ROW_ARTWORK,
                self.item.fallback_icon,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        ellipsized_line()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(rgb(palette.text_primary))
                            .child(self.item.name),
                    )
                    .child(
                        ellipsized_line()
                            .text_xs()
                            .text_color(rgb(palette.text_muted))
                            .child(self.item.detail),
                    ),
            )
            .when_some(self.on_open, |row, handler| row.on_click(handler))
    }
}
