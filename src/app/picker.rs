use super::*;
use gpui_kit::TestSupportExt as _;

/// One playlist row in the picker: the row's 2.5rem plus its 0.125rem gap.
const PICKER_ROW_SLOT: Rems = Rems(2.625);
/// The playlist list's scroll height: the old 20rem list minus the create
/// row that now sits above it.
const PICKER_LIST_MAX_HEIGHT: Rems = Rems(20. - 2.625);

/// What the picker tells the workspace after it closes: the completion
/// notice for the banner, failures for the standing error line, and a bare
/// dismissal so keyboard focus can leave with it.
pub(super) enum PickerEvent {
    /// An add or create finished; the message goes to the notice bar.
    Notice(SharedString),
    /// A create or add was rejected. The picker is already closed — the
    /// error line carries the failure, the way track radio's does.
    Failed(SharedString),
    /// The picker went away without a result to report.
    Closed,
}

/// The modal over the workspace that files a track into one of the
/// listener's playlists, creates a playlist, or edits a playlist's
/// details — opened from a track's action menu, the sidebar's "New
/// playlist" row, or an owned playlist page.
///
/// Submitting closes the picker immediately and lets the write finish in
/// the background; the notice or the error line reports the outcome. A
/// picker that stayed open until the Web API answered would hold keyboard
/// focus hostage to the slowest request.
pub(super) struct PlaylistPicker {
    backend: BackendHandle,
    library: Entity<library::Library>,
    /// The track a pick will add. `None` when opened to create only.
    track: Option<model::Track>,
    /// The surface on show: the list, the create form, or the details
    /// editor for one owned playlist.
    mode: PickerMode,
    search_input: Entity<InputState>,
    name_input: Entity<InputState>,
    description_input: Entity<InputState>,
    open: bool,
    _subscriptions: Vec<Subscription>,
}

/// The picker's surfaces. `Details` carries the playlist being edited, so
/// the form can prefill from the cached copy and the save can address it.
#[derive(Clone)]
enum PickerMode {
    Pick,
    Create,
    Details(model::Playlist),
}

impl EventEmitter<PickerEvent> for PlaylistPicker {}

impl PlaylistPicker {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder("Find a playlist"));
        let name_input = cx.new(|cx| InputState::new(window, cx).placeholder("Playlist name"));
        let description_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Description (optional)"));
        // The search query lives in the input state; a change only means the
        // filtered rows must redraw.
        let search_subscription = cx.subscribe(&search_input, |_, _, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                cx.notify()
            }
        });
        let name_subscription = cx.subscribe(&name_input, |this, _, event: &InputEvent, cx| {
            if let InputEvent::PressEnter { .. } = event {
                match &this.mode {
                    PickerMode::Details(_) => this.save_details(cx),
                    _ => this.create(cx),
                }
            }
        });
        Self {
            backend: services::AppServices::backend(cx),
            library: services::AppServices::library(cx),
            track: None,
            mode: PickerMode::Pick,
            search_input,
            name_input,
            description_input,
            open: false,
            _subscriptions: vec![search_subscription, name_subscription],
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    /// Opens over a track menu's "Add to playlist…".
    pub(super) fn open_for_track(
        &mut self,
        track: model::Track,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.track = Some(track);
        self.mode = PickerMode::Pick;
        self.open = true;
        self.clear_inputs(window, cx);
        window.focus(&self.search_input.read(cx).focus_handle(cx), cx);
        cx.notify();
    }

    /// Opens from the sidebar's "New playlist" row, straight to the form.
    pub(super) fn open_for_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.track = None;
        self.mode = PickerMode::Create;
        self.open = true;
        self.clear_inputs(window, cx);
        window.focus(&self.name_input.read(cx).focus_handle(cx), cx);
        cx.notify();
    }

    /// Opens over an owned playlist's details. The cached copy prefills the
    /// name at once; the description arrives with the full playlist the
    /// backend is fetching, because the cheap library walk carries none and
    /// saving without it would blank the description out.
    pub(super) fn open_for_details(
        &mut self,
        playlist: model::Playlist,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.track = None;
        self.mode = PickerMode::Details(playlist.clone());
        self.open = true;
        self.clear_inputs(window, cx);
        self.name_input.update(cx, |input, cx| {
            input.set_value(playlist.name.to_string(), window, cx)
        });
        window.focus(&self.name_input.read(cx).focus_handle(cx), cx);
        let source_id = playlist.source_id.clone();
        let (respond, reply) = tokio::sync::oneshot::channel();
        if self
            .backend
            .send(BackendCommand::LoadPlaylistDetails { source_id, respond })
        {
            cx.spawn_in(window, async move |this, cx| {
                if let Ok(Ok(full)) = reply.await {
                    let _ = this.update_in(cx, |picker, window, cx| {
                        picker.details_arrived(full, window, cx)
                    });
                }
            })
            .detach();
        }
        cx.notify();
    }

    /// Fills the description from the fetched playlist, still open and
    /// still editing the same one — a stale answer is dropped.
    fn details_arrived(
        &mut self,
        full: model::Playlist,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let PickerMode::Details(playlist) = &self.mode else {
            return;
        };
        if self.open && playlist.source_id == full.source_id {
            let description = full.description.clone().unwrap_or_default();
            self.description_input
                .update(cx, |input, cx| input.set_value(description, window, cx));
            cx.notify();
        }
    }

    pub(super) fn close(&mut self, cx: &mut Context<Self>) {
        if self.open {
            self.open = false;
            cx.notify();
        }
    }

    fn clear_inputs(&mut self, window: &mut Window, cx: &mut App) {
        self.search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.name_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.description_input
            .update(cx, |input, cx| input.set_value("", window, cx));
    }

    /// Saves the details form back to the playlist. The description goes
    /// as typed — empty means "clear it", not "leave it", because the
    /// editor prefilled whatever was there.
    fn save_details(&mut self, cx: &mut Context<Self>) {
        let PickerMode::Details(playlist) = self.mode.clone() else {
            return;
        };
        let name = self.name_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            return;
        }
        let mut description = self.description_input.read(cx).value().trim().to_owned();
        description.truncate(300);
        let (respond, reply) = tokio::sync::oneshot::channel();
        if !self.backend.send(BackendCommand::UpdatePlaylistDetails {
            source_id: playlist.source_id.clone(),
            name: name.clone(),
            description: (!description.is_empty()).then_some(description),
            respond,
        }) {
            cx.emit(PickerEvent::Failed(SharedString::new_static(
                BACKEND_UNAVAILABLE,
            )));
            return;
        }
        self.close(cx);
        cx.emit(PickerEvent::Closed);
        cx.spawn(async move |this, cx| {
            let outcome = match reply.await {
                Ok(Ok(())) => PickerEvent::Notice(format!("Updated {}", name).into()),
                Ok(Err(error)) => PickerEvent::Failed(format!("{error:#}").into()),
                Err(_) => PickerEvent::Failed(SharedString::new_static(BACKEND_UNAVAILABLE)),
            };
            let _ = this.update(cx, |picker, cx| {
                if matches!(outcome, PickerEvent::Notice(_)) {
                    // The sidebar and the picker list show the old name
                    // until the catalog catches up.
                    picker.library.update(cx, |library, cx| {
                        library.invalidate();
                        library.revalidate(cx);
                    });
                }
                cx.emit(outcome);
            });
        })
        .detach();
    }

    /// Files the pending track into `playlist`.
    fn add_to(&mut self, playlist: model::Playlist, cx: &mut Context<Self>) {
        let Some(uri) = self.track.clone().and_then(|track| track.spotify_uri) else {
            return;
        };
        let (respond, reply) = tokio::sync::oneshot::channel();
        if !self.backend.send(BackendCommand::AddToPlaylist {
            source_id: playlist.source_id.clone(),
            uris: vec![uri],
            respond,
        }) {
            cx.emit(PickerEvent::Failed(SharedString::new_static(
                BACKEND_UNAVAILABLE,
            )));
            return;
        }
        let name = playlist.name.clone();
        self.close(cx);
        cx.emit(PickerEvent::Closed);
        cx.spawn(async move |this, cx| {
            let outcome = match reply.await {
                Ok(Ok(())) => PickerEvent::Notice(format!("Added to {name}").into()),
                Ok(Err(error)) => PickerEvent::Failed(format!("{error:#}").into()),
                Err(_) => PickerEvent::Failed(SharedString::new_static(BACKEND_UNAVAILABLE)),
            };
            let _ = this.update(cx, |picker, cx| {
                if matches!(outcome, PickerEvent::Notice(_)) {
                    // The playlist's track count changed on Spotify's side;
                    // a refresh shows it without waiting for the next sweep.
                    picker.library.update(cx, |library, cx| {
                        library.invalidate();
                        library.revalidate(cx);
                    });
                }
                cx.emit(outcome);
            });
        })
        .detach();
    }

    /// Creates a playlist from the form, adding the pending track to it when
    /// the picker was opened from a track menu.
    fn create(&mut self, cx: &mut Context<Self>) {
        let name = self.name_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            return;
        }
        let (respond, reply) = tokio::sync::oneshot::channel();
        if !self.backend.send(BackendCommand::CreatePlaylist {
            name: name.clone(),
            description: None,
            respond,
        }) {
            cx.emit(PickerEvent::Failed(SharedString::new_static(
                BACKEND_UNAVAILABLE,
            )));
            return;
        }
        let track = self.track.clone();
        self.close(cx);
        cx.emit(PickerEvent::Closed);
        cx.spawn(async move |this, cx| {
            let created = match reply.await {
                Ok(Ok(playlist)) => Ok(playlist),
                Ok(Err(error)) => Err(format!("{error:#}").into()),
                Err(_) => Err(SharedString::new_static(BACKEND_UNAVAILABLE)),
            };
            let _ = this.update(cx, |picker, cx| match created {
                Ok(playlist) => picker.finish_create(playlist, track, cx),
                Err(error) => cx.emit(PickerEvent::Failed(error)),
            });
        })
        .detach();
    }

    /// The playlist exists; the only remaining work is the pending track,
    /// which reports like any other add.
    fn finish_create(
        &mut self,
        playlist: model::Playlist,
        track: Option<model::Track>,
        cx: &mut Context<Self>,
    ) {
        self.library.update(cx, |library, cx| {
            library.invalidate();
            library.revalidate(cx);
        });
        let Some(uri) = track.and_then(|track| track.spotify_uri) else {
            cx.emit(PickerEvent::Notice(
                format!("Created {}", playlist.name).into(),
            ));
            return;
        };
        let (respond, reply) = tokio::sync::oneshot::channel();
        if !self.backend.send(BackendCommand::AddToPlaylist {
            source_id: playlist.source_id.clone(),
            uris: vec![uri],
            respond,
        }) {
            cx.emit(PickerEvent::Failed(SharedString::new_static(
                BACKEND_UNAVAILABLE,
            )));
            return;
        }
        let name = playlist.name.clone();
        cx.spawn(async move |this, cx| {
            let outcome = match reply.await {
                Ok(Ok(())) => PickerEvent::Notice(format!("Added to {name}").into()),
                Ok(Err(error)) => PickerEvent::Failed(format!("{error:#}").into()),
                Err(_) => PickerEvent::Failed(SharedString::new_static(BACKEND_UNAVAILABLE)),
            };
            let _ = this.update(cx, |_, cx| cx.emit(outcome));
        })
        .detach();
    }

    fn list_row(
        &self,
        index: usize,
        playlist: model::Playlist,
        palette: RiddimPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let detail = count_label(playlist.track_count as usize, "song", "songs");
        components::flush_button(palette, ("picker-playlist", index))
            .test_support()
            .w_full()
            .h_10()
            .rounded_lg()
            .justify_start()
            .gap_2p5()
            .text_sm()
            .text_color(rgb(palette.text))
            .child(components::icon(
                RiddimIcon::Playlist,
                tokens::CONTROL_ICON,
                palette.text_muted,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_ellipsis()
                    .line_clamp(1)
                    .child(playlist.name.clone()),
            )
            .child(
                div()
                    .flex_none()
                    .text_right()
                    .text_xs()
                    .text_color(rgb(palette.text_muted))
                    .child(detail),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.add_to(playlist.clone(), cx);
            }))
            .into_any_element()
    }

    fn search_field(&self, palette: RiddimPalette, window: &Window, cx: &App) -> AnyElement {
        components::text_field_frame(palette, &self.search_input, window, cx)
            .id("picker-search-field")
            .test_support()
            .w_full()
            .h_10()
            .gap_2p5()
            .text_sm()
            .text_color(rgb(palette.text_muted))
            .child(components::icon(
                RiddimIcon::Search,
                tokens::FIELD_ICON,
                palette.text_muted,
            ))
            .child(
                Input::new(&self.search_input)
                    .id("picker-search-input")
                    .appearance(false)
                    .bordered(false)
                    .focus_bordered(false)
                    .flex_1()
                    .min_w_0()
                    .h_full(),
            )
            .into_any_element()
    }

    fn name_field(&self, palette: RiddimPalette, window: &Window, cx: &App) -> AnyElement {
        components::text_field_frame(palette, &self.name_input, window, cx)
            .id("picker-name-field")
            .test_support()
            .w_full()
            .h_10()
            .text_sm()
            .child(
                Input::new(&self.name_input)
                    .id("picker-name-input")
                    .appearance(false)
                    .bordered(false)
                    .focus_bordered(false)
                    .flex_1()
                    .min_w_0()
                    .h_full(),
            )
            .into_any_element()
    }

    fn close_row(&self, palette: RiddimPalette, cx: &mut Context<Self>) -> Div {
        let title = match &self.mode {
            PickerMode::Pick => "Add to playlist",
            PickerMode::Create => "New playlist",
            PickerMode::Details(_) => "Edit details",
        };
        div()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_xl()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(rgb(palette.text_primary))
                    .child(title),
            )
            .child(
                components::icon_button(palette, "picker-close", RiddimIcon::Close, "Close")
                    .test_support()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close(cx);
                        cx.emit(PickerEvent::Closed);
                    })),
            )
    }

    fn pick_surface(
        &mut self,
        palette: RiddimPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let query = self.search_input.read(cx).value().trim().to_lowercase();
        let library_empty = self.library.read(cx).playlists().is_empty();
        let playlists: Arc<[model::Playlist]> = self
            .library
            .read(cx)
            .playlists()
            .iter()
            .filter(|playlist| playlist.name.to_lowercase().contains(&query))
            .cloned()
            .collect();
        let row_count = playlists.len();
        // Virtualized: only the visible rows are built, however many
        // playlists the account has. The list is as tall as its rows, up to
        // the dialog's scroll height.
        let list_height =
            Rems((PICKER_ROW_SLOT.0 * row_count as f32).min(PICKER_LIST_MAX_HEIGHT.0));
        let rows = uniform_list(
            "picker-playlists",
            row_count,
            cx.processor(move |this, range: Range<usize>, _, cx| {
                range
                    .map(|index| {
                        div()
                            .pb_0p5()
                            .child(this.list_row(index, playlists[index].clone(), palette, cx))
                            .into_any_element()
                    })
                    .collect()
            }),
        )
        .h(list_height);
        let empty_line = if library_empty && query.is_empty() {
            Some("No playlists yet — name one to get started")
        } else if row_count == 0 {
            Some("No playlists match the search")
        } else {
            None
        };
        div()
            .w(tokens::DIALOG_WIDTH)
            .p_6()
            .rounded_2xl()
            .border_1()
            .border_color(rgb(palette.border))
            .bg(rgb(palette.surface))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap_4()
            .on_mouse_up_out(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close(cx);
                    cx.emit(PickerEvent::Closed);
                }),
            )
            .child(self.close_row(palette, cx))
            .child(self.search_field(palette, window, cx))
            .child(
                div()
                    .id("picker-list")
                    .test_support()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        components::flush_button(palette, "picker-create-row")
                            .test_support()
                            .w_full()
                            .h_10()
                            .rounded_lg()
                            .justify_start()
                            .gap_2p5()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(rgb(palette.text_primary))
                            .child(components::icon(
                                RiddimIcon::Plus,
                                tokens::CONTROL_ICON,
                                palette.text_primary,
                            ))
                            .child("Create new playlist")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.mode = PickerMode::Create;
                                window.focus(&this.name_input.read(cx).focus_handle(cx), cx);
                                cx.notify();
                            })),
                    )
                    .when(row_count > 0, |list| list.child(rows))
                    .when_some(empty_line, |list, line| {
                        list.child(
                            div()
                                .pt_1()
                                .text_sm()
                                .text_color(rgb(palette.text_muted))
                                .child(line),
                        )
                    }),
            )
    }

    fn create_surface(
        &mut self,
        palette: RiddimPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let name_empty = self.name_input.read(cx).value().trim().is_empty();
        div()
            .w(tokens::DIALOG_WIDTH)
            .p_6()
            .rounded_2xl()
            .border_1()
            .border_color(rgb(palette.border))
            .bg(rgb(palette.surface))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap_4()
            .on_mouse_up_out(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close(cx);
                    cx.emit(PickerEvent::Closed);
                }),
            )
            .child(self.close_row(palette, cx))
            .child(self.name_field(palette, window, cx))
            .when(matches!(self.mode, PickerMode::Details(_)), |form| {
                form.child(self.description_field(palette, window, cx))
            })
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        components::settings_button(palette, "picker-cancel", "Cancel")
                            .test_support()
                            .on_click(cx.listener(|this, _, window, cx| {
                                // Back to the list when a track is waiting to
                                // be filed; otherwise the dismissal stands.
                                if this.track.is_some() && matches!(this.mode, PickerMode::Create) {
                                    this.mode = PickerMode::Pick;
                                    window.focus(&this.search_input.read(cx).focus_handle(cx), cx);
                                    cx.notify();
                                } else {
                                    this.close(cx);
                                    cx.emit(PickerEvent::Closed);
                                }
                            })),
                    )
                    .child(
                        components::filled_button(palette, "picker-create")
                            .test_support()
                            .h_10()
                            .px_3p5()
                            .rounded(tokens::CONTROL_RADIUS)
                            .text_size(tokens::BODY_TEXT)
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .when(name_empty, |button| button.opacity(0.5))
                            .on_click(cx.listener(|this, _, _, cx| match &this.mode {
                                PickerMode::Details(_) => this.save_details(cx),
                                _ => this.create(cx),
                            }))
                            .child(if matches!(self.mode, PickerMode::Details(_)) {
                                "Save"
                            } else {
                                "Create"
                            }),
                    ),
            )
    }

    fn description_field(&self, palette: RiddimPalette, window: &Window, cx: &App) -> AnyElement {
        components::text_field_frame(palette, &self.description_input, window, cx)
            .id("picker-description-field")
            .test_support()
            .w_full()
            .h_10()
            .text_sm()
            .child(
                Input::new(&self.description_input)
                    .id("picker-description-input")
                    .appearance(false)
                    .bordered(false)
                    .focus_bordered(false)
                    .flex_1()
                    .min_w_0()
                    .h_full(),
            )
            .into_any_element()
    }
}

impl Render for PlaylistPicker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::Appearance::palette(cx);
        let surface = match &self.mode {
            PickerMode::Pick => self.pick_surface(palette, window, cx),
            PickerMode::Create | PickerMode::Details(_) => self.create_surface(palette, window, cx),
        };
        div()
            .absolute()
            .inset_0()
            .occlude()
            .bg(palette.scrim)
            .flex()
            .items_center()
            .justify_center()
            .child(surface)
    }
}
