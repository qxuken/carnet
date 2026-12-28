//! The window's chrome: the library on the left (its search, its cards,
//! each card's menu) and the strip over the page — the toolbar and the
//! window's own buttons. A child of `app`, so it reads the app's state.

use super::*;
use crate::icons::icon;
use crate::keys;

impl Carnet {
    /// The library beside the page, in a pane that slides shut when it is
    /// hidden and open again when it is shown: its column keeps its width
    /// inside, so nothing in it squeezes as the pane goes.
    pub(super) fn library_pane(&mut self, ui: &mut Ui<'_>, l: &Look) {
        let shown = self.side_shown();
        let key = ui.child_key("library-pane");
        let open = ui.layout_of(key).is_some_and(|r| r.w > 0.5);
        // Its edge dragged, or the window resized (which a library held
        // to the window's width follows): at once.
        let dragging = self.library_from.is_some() || self.view_resized;
        ui.with_keyed(
            "library-pane",
            NodeSpec::column()
                .width(if shown { self.library_w() } else { 0.0 })
                .grow_height()
                .clip()
                .on_layout(Value::Null)
                // Following the pointer at once while its edge is dragged.
                .transition(if dragging { 0.0 } else { 220.0 }),
            |ui| {
                if shown || open {
                    self.sidebar(ui, l, false);
                }
                // Its edge: dragged, the library wider or narrower. Just
                // past the column, over the page's margin, so it never
                // sits on the lists' scrollbars at the column's right.
                // Not drawn at rest; under the pointer and while dragged,
                // one solid line the window's height, whatever the window
                // shows through (nothing laid over it: the fade under the
                // toolbar starts past it). Just past the library's side,
                // so out of its clip.
                if shown {
                    let t = l.t;
                    let h = ui.viewport().h;
                    let edge = ui.child_key("library-edge");
                    let hovered = ui.is_hovered(edge);
                    ui.leaf_keyed(
                        "library-edge",
                        NodeSpec::row()
                            .size(EDGE_W, h)
                            .float(FloatConfig::parent().inside(Align::End, Align::Start).offset(EDGE_W, 0.0).escaping())
                            .bg(if self.library_from.is_some() { t.border_strong } else { Color::TRANSPARENT })
                            .hover_bg(t.border_strong)
                            .cursor(kui_native::CursorShape::EwResize)
                            .on_drag(Msg::LibraryDrag)
                            .label("Library width")
                            // Said by a reader; drawn by `edge_hint`.
                            .description(EDGE_HINT),
                    );
                    self.edge_hint(ui, hovered, dragging);
                }
            },
        );
        if !shown {
            if open {
                // Its last frames: drawn until it has gone.
                ui.request_frame_for("library closing");
            } else {
                // Nothing of it is there to take a dragged file.
                self.card_rects.clear();
                self.card_keys.clear();
                self.folder_rects.clear();
            }
        }
    }

    /// What the library's edge does, by the pointer: once it has rested
    /// there a moment, in the style of a tooltip, below and right of it
    /// (above it near the window's foot). Not while the edge is dragged,
    /// nor again after a drag until the pointer has left it — a hint
    /// that came and went with every move of a drag flickered, and kui's
    /// own, hung below a node the window's height, sat at its foot.
    fn edge_hint(&mut self, ui: &mut Ui<'_>, hovered: bool, dragging: bool) {
        if dragging {
            self.edge_hover = Some(f64::INFINITY);
            return;
        }
        if !hovered {
            self.edge_hover = None;
            return;
        }
        let now = ui.now();
        let since = *self.edge_hover.get_or_insert(now);
        if now - since < EDGE_HINT_DELAY {
            ui.request_frame_at(since + EDGE_HINT_DELAY);
            return;
        }
        let Some(at) = ui.core().cursor() else { return };
        let (th, m) = (ui.theme(), ui.metrics());
        let y = if at.y + 48.0 > ui.viewport().h { at.y - 34.0 } else { at.y + 20.0 };
        ui.text_in_keyed(
            "library-edge-hint",
            NodeSpec::row()
                .float(FloatConfig::viewport().offset(at.x + 12.0, y))
                .pad_xy(m.hint_pad_x, m.hint_pad_y)
                .bg(th.raised)
                .radius(m.radius)
                .border(1.0, th.border_strong)
                .role(Role::None),
            EDGE_HINT,
            TextStyle::new(m.hint_text).color(th.fg).nowrap(),
        );
    }

    /// The library. Beside the page on a wide window; on a narrow one it
    /// is the whole window (`full`), the window's own buttons in its top
    /// row, until a note is chosen.
    pub(super) fn sidebar(&mut self, ui: &mut Ui<'_>, l: &Look, full: bool) {
        // A note's history is a level of its own: the whole column.
        if self.versions.is_some() {
            self.history_level(ui, l, full);
            return;
        }
        let t = l.t;
        let column = NodeSpec::column().grow_height().bg(l.side);
        let column = if full { column.grow_width() } else { column.width(self.library_w()) };
        ui.with(column, |ui| {
            // The top of the column is window chrome: drag it to move. Its
            // left edge, the search's and the cards' text all fall at 26.
            ui.with(
                NodeSpec::row()
                    .grow_width()
                    .height(STRIP_H)
                    // Past the traffic lights on a Mac: they sit over this
                    // corner of the window.
                    .padding(Edges { l: size::GUTTER.max(self.lights), r: if full { 0.0 } else { 14.0 }, t: 0.0, b: 0.0 })
                    .cross_align(Align::Center)
                    // Its buttons have their shortcuts: out of the Tab ring.
                    .focus_region()
                    .window_drag_unless(self.menu_open),
                |ui| {
                    let heading = if !self.query.trim().is_empty() {
                        "Search"
                    } else if self.deleted {
                        "Deleted"
                    } else {
                        self.folder.as_deref().map_or("Notes", folder_name)
                    };
                    let style = TextStyle::new(Type::HEADING.size).family(l.serif).color(t.fg).ellipsis();
                    // A lone ellipsis looks like a menu. Give the heading
                    // away before fewer than three letters fit, keeping
                    // its space flexible and the creation buttons in place.
                    let prefix = format!("{}…", heading.chars().take(3).collect::<String>());
                    let least = ui.measure_text(heading, &style, None).width
                        .min(ui.measure_text(&prefix, &style, None).width);
                    ui.with_keyed(
                        "library-heading",
                        NodeSpec::row().grow_width().min_width(0.0)
                            .when(kui_native::Cond::width_below(least), |s| s.hide("library-heading-text")),
                        |ui| {
                            ui.text_in_keyed("library-heading-text", NodeSpec::row().grow_width().min_width(0.0), heading, style);
                        },
                    );
                    ui.with_keyed(
                        "new-folder",
                        NodeSpec::row()
                            .size(30.0, 30.0)
                            .radius(radius::ROUND)
                            .hover_bg(t.hover)
                            .pressed_bg(t.pressed)
                            .on_click(Msg::NewFolder)
                            .label("New folder")
                            .tooltip(&keys::hint("New folder", keys::NEW_FOLDER))
                            .center(),
                        |ui| icon(ui, Icon::FolderPlus, t.muted, 18.0, false),
                    );
                    ui.with_keyed(
                        "new-note",
                        NodeSpec::row()
                            .size(30.0, 30.0)
                            .radius(radius::ROUND)
                            .hover_bg(t.accent_soft)
                            .pressed_bg(t.accent_soft)
                            .on_click(Msg::NewNote)
                            .label("New note")
                            .tooltip(&keys::hint("New note", keys::NEW_NOTE))
                            .center(),
                        |ui| icon(ui, Icon::Plus, t.accent, 18.0, false),
                    );
                    if full {
                        gap(ui, 8.0);
                        widgets::window_buttons(ui);
                    }
                },
            );
            self.search(ui, l);
            self.availability_banner(ui, l);
            let unavailable = self.unavailable_rows();
            let unavailable_selected = self.unavailable_target();
            let searching = !self.query.trim().is_empty();
            if searching {
                // These rows are absent during search, including from keyboard
                // navigation and range selection.
                self.folder_rows.clear();
                self.folder_rects.clear();
                let count = self.order.len() + unavailable.len();
                ui.with_keyed("search-summary", NodeSpec::row().grow_width().pad_xy(26.0, 10.0), |ui| {
                    ui.text(&format!("{count} {} found", if count == 1 { "note" } else { "notes" }),
                        TextStyle::new(Type::STRONG.size).color(t.fg).nowrap());
                });
            } else {
                self.folders(ui, l);
            }
            if self.deleted {
                self.deleted_list(ui, l);
                self.sidebar_foot(ui, l);
                return;
            }
            if self.order.is_empty() && unavailable.is_empty() {
                ui.with(
                    NodeSpec::column()
                        .grow_width()
                        .padding(Edges { l: 26.0, r: 20.0, t: 18.0, b: 0.0 })
                        .gap(4.0),
                    |ui| {
                        if self.query.trim().is_empty() {
                            let text = if self.store.unavailable.is_empty() { "Nothing here yet." } else { "Notes will appear when this folder is available." };
                            ui.text(text, TextStyle::new(Type::UI.size).color(t.muted));
                        } else {
                            ui.text(
                                &format!("No notes match \u{201c}{}\u{201d}", self.query.trim()),
                                TextStyle::new(Type::UI.size).color(t.fg),
                            );
                            ui.text(
                                "Press Enter to make it a note.",
                                TextStyle::new(Type::SMALL.size).color(t.muted),
                            );
                        }
                    },
                );
                ui.leaf(NodeSpec::row().grow_height());
                self.sidebar_foot(ui, l);
                return;
            }
            let now = SystemTime::now();
            let created = self.settings.dates_created;
            let away = !ui.env().focused;
            let (order, notes, current) = (&self.order, &self.store.notes, self.current);
            let query = self.query.trim();
            let card_width = self.library_w() - 52.0;
            // Every note at once (all of them, or a search): each card says
            // which folder it is in.
            let all = self.folder.is_none() || !self.query.trim().is_empty();
            // A file dragged onto a card: ringed while it rests there.
            let drag_card = self.file_drag.as_ref().and_then(|d| d.card).map(|(n, _)| n);
            let picked: Vec<u64> = self
                .picked
                .iter()
                .filter_map(|p| match p {
                    Pick::Note(id) if self.picked.len() > 1 => Some(*id),
                    _ => None,
                })
                .collect();
            let mut rects: Vec<(usize, Rect)> = Vec::new();
            let mut keys: Vec<Key> = Vec::new();
            widgets::uniform_list_with(
                ui,
                "library",
                NodeSpec::column()
                    .grow_width()
                    .grow_height()
                    .pad_xy(12.0, 6.0)
                    .scrollbar_width(4.0)
                    .role(Role::List)
                    .label("Notes"),
                order.len() + unavailable.len(),
                // Taller or shorter with the density: the air around a
                // card's text, never the text.
                crate::design::Density::library_row(l.d) + if searching { 40.0 } else { 0.0 },
                |_| NodeSpec::column().pad_xy(0.0, 3.0),
                |ui, i| {
                    if i >= order.len() {
                        let (path, title) = &unavailable[i - order.len()];
                        let blocked = self.store.blocked_edits.contains(path);
                        let status = if blocked { "Check file before syncing" } else { "Not available locally" };
                        ui.with_keyed(path.to_string_lossy().as_ref(), NodeSpec::column().grow_width().grow_height()
                            .pad_xy(14.0, 4.0).gap(3.0).radius(radius::CARD).main_align(Align::Center)
                            .bg(if unavailable_selected.as_ref() == Some(path) { t.accent_soft } else { Color::TRANSPARENT })
                            .selected(unavailable_selected.as_ref() == Some(path)).role(Role::ListItem)
                            .hover_bg(t.hover).on_click(Msg::OpenUnavailable { path: path.to_string_lossy().into_owned() })
                            .label(title.as_str()).description(status), |ui| {
                                ui.with(NodeSpec::row().gap(8.0).cross_align(Align::Center), |ui| {
                                    if !blocked { icon(ui, Icon::Cloud, t.muted, 16.0, false); }
                                    ui.text(title, TextStyle::new(Type::UI.size).color(t.fg).ellipsis());
                                });
                                ui.text(status, TextStyle::new(Type::SMALL.size).color(t.muted));
                            });
                        return;
                    }
                    let n = order[i];
                    let note = &notes[n];
                    let selected = n == current;
                    let ago = short_when(now, if created { note.created } else { note.modified });
                    let preview_style = TextStyle::new(Type::SMALL.size).line_height(18.0).color(t.muted);
                    let found = searching.then(|| super::search_view::snippet(&note.doc, query, card_width,
                        |s| ui.measure_text(s, &preview_style, None).width)).flatten();
                    let snippet = found.clone().unwrap_or_else(|| note.doc.snippet());
                    let place = if all && !note.folder.is_empty() {
                        Some(folder_name(&note.folder))
                    } else {
                        None
                    };
                    let mut card = NodeSpec::column()
                        .grow_width()
                        .grow_height()
                        .pad_xy(14.0, 4.0)
                        .gap(3.0)
                        .radius(radius::CARD)
                        .main_align(Align::Center)
                        .on_layout(Value::Null)
                        .on_click(Msg::OpenNote { note: n as u64 })
                        // Dragged to a folder row: moved there.
                        .on_drag(Msg::CardDrag { note: note.id })
                        // Right-click: the row's own menu, opened by the
                        // app on the next frame (`pending_menu`).
                        .on_context_menu(Msg::NoteMenu { note: note.id })
                        .on_menu(Msg::Chose)
                        .label(note.display_title())
                        .selected(selected)
                        .description(format!(
                            "{}{}{} · {}",
                            if note.pinned { "Pinned · " } else { "" },
                            if created { "Created " } else { "" },
                            ago,
                            snippet
                        ));
                    card = if drag_card == Some(n) {
                        // A file resting on it: about to open.
                        card.bg(t.accent_soft)
                    } else if picked.contains(&note.id) {
                        // Chosen with others: the selection's wash.
                        card.bg(t.selection)
                    } else if selected && away {
                        // The window in the background: the chosen note
                        // stays marked, quietly, as the search does.
                        card.bg(l.card.with_alpha(l.card.a * 0.35))
                    } else if selected {
                        card.bg(l.card)
                            .shadow_color(l.shadow)
                            .shadow_blur(16.0)
                            .shadow_y(3.0)
                    } else {
                        card.hover_bg(t.hover)
                    };
                    let ck = ui.child_key_indexed(0);
                    if let Some(r) = ui.layout_of(ck) {
                        rects.push((n, r));
                    }
                    keys.push(ck);
                    ui.with_indexed(0, card, |ui| {
                        ui.with(
                            NodeSpec::row().grow_width().gap(6.0).cross_align(Align::Center),
                            |ui| {
                                if note.pinned {
                                    ui.leaf(NodeSpec::row().size(6.0, 6.0).radius(3.0).bg(t.accent));
                                }
                                if searching {
                                    let style = TextStyle::new(Type::STRONG.size).color(t.fg).ellipsis();
                                    let room = (card_width - ui.measure_text(&ago, &TextStyle::new(Type::CAPTION.size), None).width - 12.0).max(40.0);
                                    let title = super::search_view::excerpt(note.display_title(), query, room, |s| ui.measure_text(s, &style, None).width);
                                    ui.with(NodeSpec::row().grow_width().min_width(0.0).tooltip(note.display_title()), |ui| {
                                        ui.rich_text(&super::search_view::result_spans(&title, query, l), style);
                                    });
                                } else {
                                    ui.text_in(
                                        NodeSpec::row().grow_width(),
                                        note.display_title(),
                                        TextStyle::new(Type::STRONG.size).color(t.fg).ellipsis(),
                                    );
                                }
                                ui.text(&ago, TextStyle::new(Type::CAPTION.size).color(t.muted).nowrap());
                            },
                        );
                        if searching {
                            ui.text(place.unwrap_or("All notes"), TextStyle::new(Type::CAPTION.size).color(t.focus_ring).nowrap());
                            ui.with(NodeSpec::row().grow_width().height(36.0).clip(), |ui| {
                                ui.rich_text(&super::search_view::result_spans(&snippet, query, l), preview_style);
                            });
                            return;
                        }
                        // The folder, then the preview's pieces, drawn dots
                        // between them: a typed "·" sits wherever the
                        // font's metrics put it.
                        let parts = found.map(|s| vec![s]).unwrap_or_else(|| note.doc.snippet_parts());
                        let style = TextStyle::new(Type::SMALL.size).color(t.muted);
                        let mut pieces: Vec<(&str, Color)> = Vec::new();
                        if let Some(place) = place {
                            // The accent deepened for text: 5:1, where the accent is 2.9.
                            pieces.push((place, t.focus_ring));
                        }
                        if parts.is_empty() {
                            pieces.push(("No text", t.faint));
                        }
                        pieces.extend(parts.iter().map(|p| (p.as_str(), t.muted)));
                        ui.with(
                            NodeSpec::row().grow_width().gap(7.0).cross_align(Align::Center).clip(),
                            |ui| {
                                let last = pieces.len().saturating_sub(1);
                                for (k, (text, ink)) in pieces.iter().enumerate() {
                                    if k > 0 {
                                        // Centred on the lowercase letters,
                                        // a pixel under the line's middle.
                                        ui.with(
                                            NodeSpec::row().size(3.0, 5.0).padding(Edges { l: 0.0, r: 0.0, t: 2.0, b: 0.0 }).role(Role::None),
                                            |ui| {
                                                ui.leaf(NodeSpec::row().size(3.0, 3.0).radius(1.5).bg(t.faint));
                                            },
                                        );
                                    }
                                    if k == last {
                                        ui.text_in(
                                            NodeSpec::row().grow_width().min_width(0.0),
                                            text,
                                            style.color(*ink).ellipsis(),
                                        );
                                    } else {
                                        ui.text(text, style.color(*ink).nowrap());
                                    }
                                }
                            },
                        );
                    });
                },
            );
            self.card_rects = rects;
            self.card_keys = keys;
            self.sidebar_foot(ui, l);
        });
    }

    /// The Deleted folder: every note and folder in the trash, the latest
    /// first, each opened by a click to read, put back or delete forever.
    fn deleted_list(&mut self, ui: &mut Ui<'_>, l: &Look) {
        let t = l.t;
        let now = SystemTime::now();
        ui.with_keyed(
            "deleted",
            NodeSpec::column()
                .grow_width()
                .grow_height()
                .pad_xy(12.0, 6.0)
                .gap(2.0)
                .scroll_y()
                .scrollbar_width(4.0)
                .role(Role::List)
                .label("Deleted"),
            |ui| {
                ui.text_in(
                    NodeSpec::row().pad_xy(14.0, 4.0),
                    "Click one to read it, then restore it or delete it forever.",
                    TextStyle::new(Type::SMALL.size).color(t.muted),
                );
                let open = self.peek.as_ref().map(|p| p.path.clone());
                for (i, d) in self.trash.iter().enumerate() {
                    let from = if d.folder.is_empty() { "All notes".to_string() } else { folder_name(&d.folder).to_string() };
                    let on = open.as_ref() == Some(&d.path);
                    // Keyed apart from the line above them: an index key is
                    // the one the `i`th unkeyed child has.
                    ui.with_key(
                        ui.child_key("trashed").index(i as u64),
                        NodeSpec::column()
                            .grow_width()
                            .pad_xy(14.0, 9.0)
                            .gap(3.0)
                            .radius(radius::CARD)
                            .bg(if on { t.accent_soft } else { Color::TRANSPARENT })
                            .hover_bg(if on { t.accent_soft } else { t.hover })
                            .on_click(Msg::OpenDeleted { index: i as u64 })
                            .on_context_menu(Msg::DeletedMenu { index: i as u64 })
                            .on_menu(Msg::Chose)
                            .label(d.title.clone())
                            .description(format!("Deleted {}, from {from} · {}", ago(now, d.when), d.snippet))
                            .selected(on),
                        |ui| {
                            ui.with(NodeSpec::row().grow_width().gap(6.0).cross_align(Align::Center), |ui| {
                                if d.is_folder {
                                    icon(ui, Icon::Folder, t.muted, 14.0, false);
                                }
                                ui.text_in(
                                    NodeSpec::row().grow_width().min_width(0.0),
                                    &d.title,
                                    TextStyle::new(Type::STRONG.size).color(t.fg).ellipsis(),
                                );
                                ui.text(&short_ago(now, d.when), TextStyle::new(Type::CAPTION.size).color(t.muted).nowrap());
                            });
                            let snippet = if d.snippet.is_empty() { "No text" } else { d.snippet.as_str() };
                            ui.text_in(
                                NodeSpec::row().grow_width().min_width(0.0),
                                snippet,
                                TextStyle::new(Type::SMALL.size).color(t.muted).ellipsis(),
                            );
                        },
                    );
                }
            },
        );
    }

    /// A note's history, in the library's place as a level of its own,
    /// as the web app's is: a way back and "History" in the column's top
    /// row, a line saying how to read the versions and what the marks
    /// mean, then the versions, newest first — what made each, when, and
    /// how many words it added and took away. A click (or Enter, the
    /// arrows walking the list) shows one on the page. The library under
    /// it is left as it was, to come back to.
    fn history_level(&mut self, ui: &mut Ui<'_>, l: &Look, full: bool) {
        let t = l.t;
        // Nothing of the library is drawn to take a dragged note or file,
        // nor a folder row for the arrows.
        self.card_rects.clear();
        self.card_keys.clear();
        self.folder_rects.clear();
        self.folder_rows.clear();
        let Some(v) = &self.versions else { return };
        let (rows, shown, focus) = (v.list.clone(), v.shown, v.focus);
        // Words in and out of each version, against the one before it.
        let deltas: Vec<Option<(usize, usize)>> = (0..rows.len())
            .map(|i| {
                let new = self.version_text(i)?;
                let old = if i + 1 < rows.len() { self.version_text(i + 1)? } else { String::new() };
                Some(carnet_core::compare::word_delta(&old, &new))
            })
            .collect();
        let column = NodeSpec::column().grow_height().bg(l.side);
        let column = if full { column.grow_width() } else { column.width(self.library_w()) };
        let mut focus_key = None;
        ui.with_keyed("history-level", column, |ui| {
            // The column's top row, as the library's: window chrome, past
            // the traffic lights on a Mac.
            ui.with(
                NodeSpec::row()
                    .grow_width()
                    .height(STRIP_H)
                    .padding(Edges { l: (size::GUTTER - 7.0).max(self.lights), r: if full { 0.0 } else { 14.0 }, t: 0.0, b: 0.0 })
                    .gap(4.0)
                    .cross_align(Align::Center)
                    .window_drag_unless(self.menu_open),
                |ui| {
                    ui.with_keyed(
                        "history-back",
                        NodeSpec::row()
                            .size(30.0, 30.0)
                            .radius(radius::ROUND)
                            .hover_bg(t.hover)
                            .pressed_bg(t.pressed)
                            .on_click(Msg::CloseHistory)
                            .label("Back to the notes")
                            .tooltip("Back to the notes (Esc)")
                            .center(),
                        |ui| icon(ui, Icon::Back, t.fg, 20.0, false),
                    );
                    ui.text_in(
                        NodeSpec::row().grow_width().min_width(0.0),
                        "History",
                        TextStyle::new(Type::HEADING.size).family(l.serif).color(t.fg).ellipsis(),
                    );
                    if full {
                        gap(ui, 8.0);
                        widgets::window_buttons(ui);
                    }
                },
            );
            ui.text_in(
                NodeSpec::row().grow_width().padding(Edges { l: 26.0, r: 20.0, t: 0.0, b: 8.0 }),
                HISTORY_HINT,
                TextStyle::new(Type::SMALL.size).color(t.muted),
            );
            ui.with_keyed(
                "history",
                NodeSpec::column()
                    .grow_width()
                    .grow_height()
                    .padding(Edges { l: 12.0, r: 12.0, t: 2.0, b: 16.0 })
                    .gap(2.0)
                    .scroll_y()
                    .scrollbar_width(4.0)
                    .role(Role::List)
                    .label("History"),
                |ui| {
                    for (i, r) in rows.iter().enumerate() {
                        let what = self.version_label(r);
                        let when = super::revision_ago(r);
                        let words = match deltas[i] {
                            Some((0, 0)) | None => "no words changed".to_string(),
                            Some((added, 0)) => format!("+{added} words"),
                            Some((0, gone)) => format!("−{gone} words"),
                            Some((added, gone)) => format!("+{added} −{gone} words"),
                        };
                        let detail = if i == 0 { format!("The note as it is · {words}") } else { format!("{when} · {words}") };
                        // An item of the list: one Tab stop, the arrows
                        // moving between them and Enter reading one.
                        let mut row = NodeSpec::column()
                            .grow_width()
                            .pad_xy(14.0, 9.0)
                            .gap(3.0)
                            .radius(radius::CARD)
                            .role(Role::ListItem)
                            .focusable()
                            .on_click(Msg::ShowVersion { index: i as u64 })
                            .label(what.as_str())
                            .description(detail.clone())
                            .selected(i == shown);
                        row = if i == shown {
                            row.bg(l.card).shadow_color(l.shadow).shadow_blur(16.0).shadow_y(3.0)
                        } else {
                            row.hover_bg(t.hover)
                        };
                        let k = ui.with_key(ui.child_key("version").index(i as u64), row, |ui| {
                            ui.with(NodeSpec::row().grow_width().gap(6.0).cross_align(Align::Center), |ui| {
                                ui.text_in(
                                    NodeSpec::row().grow_width().min_width(0.0),
                                    &what,
                                    TextStyle::new(Type::STRONG.size).color(t.fg).ellipsis(),
                                );
                                let age = if i == 0 { "now".to_string() } else { short_ago(SystemTime::now(), super::revision_time(r)) };
                                ui.text(&age, TextStyle::new(Type::CAPTION.size).color(t.muted).nowrap());
                            });
                            ui.text_in(
                                NodeSpec::row().grow_width().min_width(0.0),
                                &detail,
                                TextStyle::new(Type::SMALL.size).color(t.muted).ellipsis(),
                            );
                        });
                        if focus && i == shown {
                            focus_key = Some(k);
                        }
                    }
                },
            );
        });
        if let Some(k) = focus_key {
            ui.focus(k);
            ui.reveal(k);
            if let Some(v) = self.versions.as_mut() {
                v.focus = false;
            }
        }
    }

    /// The column's last row: the way to the settings.
    fn sidebar_foot(&mut self, ui: &mut Ui<'_>, l: &Look) {
        let t = l.t;
        // Out of the Tab ring (it has its shortcut): Tab goes from the
        // search through the notes to the note.
        ui.with(NodeSpec::row().grow_width().pad_xy(12.0, 8.0).focus_region(), |ui| {
            ui.with_keyed(
                "open-settings",
                NodeSpec::row()
                    .height(34.0)
                    .padding(Edges { l: 12.0, r: 14.0, t: 0.0, b: 0.0 })
                    .gap(9.0)
                    .radius(radius::CONTROL)
                    .cross_align(Align::Center)
                    .bg(if self.settings_open { t.accent_soft } else { Color::TRANSPARENT })
                    .hover_bg(if self.settings_open { t.accent_soft } else { t.hover })
                    .on_click(Msg::ShowSettings)
                    .label("Settings")
                    .tooltip(&keys::hint("Settings", keys::SETTINGS)),
                |ui| {
                    icon(ui, Icon::Settings, t.muted, 16.0, false);
                    ui.text("Settings", TextStyle::new(Type::UI.size).color(t.muted).nowrap());
                },
            );
        });
    }

    /// The folders, under the search: "All notes", then each folder at its
    /// depth with how many notes it holds. Shown once there is a folder (or
    /// one is being named); a click shows its notes, a right-click its menu.
    /// One with folders inside has a chevron before it, which folds them
    /// away and back — All notes too, every folder being inside it.
    fn folders(&mut self, ui: &mut Ui<'_>, l: &Look) {
        if self.store.folders.is_empty() && self.naming.is_none() && self.trash.is_empty() {
            self.folder_rects.clear();
            return;
        }
        self.reveal_shown();
        self.spring_folder(ui);
        let t = l.t;
        // The folders with folders inside: those with a chevron.
        let parents: std::collections::HashSet<&str> = self.store.folders.iter().filter_map(|f| f.rsplit_once('/').map(|(p, _)| p)).collect();
        let loaded: HashSet<_> = self.store.notes.iter().filter_map(|n| n.path.as_ref()).collect();
        let unavailable_folders: Vec<String> = self.store.unavailable_entries().into_iter()
            .filter(|(p, _)| store::is_markdown(p) && !loaded.contains(p))
            .filter_map(|(p, _)| Some(p.parent()?.strip_prefix(&self.store.dir).ok()?.to_string_lossy().replace('\\', "/")))
            .collect();
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for n in self.store.notes.iter().filter(|n| self.unavailable_sentinel != Some(n.id)) {
            *counts.entry(n.folder.as_str()).or_default() += 1;
        }
        for folder in &unavailable_folders { *counts.entry(folder).or_default() += 1; }
        let all_count = counts.values().sum();
        // A note or a folder carried over a row: it lights up to take it.
        let hover = self.row_drag.as_ref().and_then(|d| d.target.clone());
        let mut rects: Vec<(String, Rect)> = Vec::new();
        let row = |depth: usize, selected: bool| {
            let spec = NodeSpec::row()
                .grow_width()
                .height(30.0)
                .padding(Edges { l: 14.0 + depth as f32 * 14.0, r: 12.0, t: 0.0, b: 0.0 })
                .gap(9.0)
                .radius(radius::CONTROL)
                .cross_align(Align::Center)
                .selected(selected);
            if selected { spec.bg(t.accent_soft) } else { spec.hover_bg(t.hover) }
        };
        // A row of the tree at `depth` (All notes and Deleted 1): the
        // chevron's room (or a blank as wide) in the indent, the folder's
        // icon where it would be without one.
        let tree_pad = |depth: usize| Edges { l: depth as f32 * 14.0 - (FOLD_W + 9.0 - 14.0), r: 12.0, t: 0.0, b: 0.0 };
        // The chevron that folds folder `index` (`ALL`: All notes), said
        // as `said`.
        let chevron = |ui: &mut Ui<'_>, index: u64, open: bool, said: &str| {
            ui.with_keyed(
                "fold",
                // The row's height and all the indent there is: an easy
                // target.
                NodeSpec::row()
                    .size(FOLD_W, 30.0)
                    .radius(radius::CONTROL)
                    .hover_bg(t.pressed)
                    .on_click(Msg::FoldFolder { index })
                    .label(said)
                    .expanded(open)
                    // The rows' ← and → do it from the keyboard: not a Tab
                    // stop of its own, and a press leaves the keyboard
                    // where it was.
                    .focus_region()
                    .keep_focus()
                    .center(),
                |ui| {
                    // Turned a quarter, open; a short turn between.
                    ui.with(
                        NodeSpec::row().size(12.0, 12.0).rotate(if open { 0.25 } else { 0.0 }).transition(120.0).role(Role::None),
                        |ui| icon(ui, Icon::ChevronRight, t.muted, 12.0, false),
                    );
                },
            );
        };
        let label = |ui: &mut Ui<'_>, name: &str, count: usize, selected: bool| {
            ui.text_in(
                NodeSpec::row().grow_width().min_width(0.0),
                name,
                TextStyle::new(Type::UI.size).color(if selected { t.fg } else { t.muted }).ellipsis(),
            );
            ui.text(&count.to_string(), TextStyle::new(Type::CAPTION.size).color(t.muted).nowrap());
        };
        let naming = self.naming.clone();
        let mut name_key = None;
        // The rows in order, for the keys pressed on them.
        let mut rows: Vec<(Key, FolderRow)> = Vec::new();
        ui.with_keyed(
            "folders",
            NodeSpec::column()
                .grow_width()
                .max_height(212.0)
                .scroll_y()
                .scrollbar_width(4.0)
                .pad_xy(12.0, 2.0)
                .role(Role::List)
                .label("Folders"),
            |ui| {
                let all = self.folder.is_none() && !self.deleted;
                if let Some(r) = ui.layout_of(ui.child_key("f-all")) {
                    rects.push((String::new(), r));
                }
                let lit = |spec: NodeSpec, f: &str| {
                    let chosen = !f.is_empty() && self.is_picked(&Pick::Folder(f.to_string()));
                    if hover.as_deref() == Some(f) || chosen { spec.bg(t.selection) } else { spec }
                };
                // Every folder is inside All notes: with one, it folds.
                let any = !self.store.folders.is_empty();
                let all_open = !self.settings.collapsed.contains("");
                let mut spec = lit(row(1, all), "")
                    .padding(tree_pad(1))
                    .on_click(Msg::SelectFolder { index: ALL })
                    .on_context_menu(Msg::FolderMenu { index: ALL })
                    .on_menu(Msg::Chose)
                    .on_layout(Value::Null)
                    .label("All notes");
                if any {
                    spec = spec.expanded(all_open);
                }
                let k = ui.with_keyed("f-all", spec, |ui| {
                    if any {
                        chevron(ui, ALL, all_open, if all_open { "Hide the folders" } else { "Show the folders" });
                    } else {
                        gap(ui, FOLD_W);
                    }
                    icon(ui, Icon::Folder, if all { t.accent } else { t.muted }, 16.0, false);
                    label(ui, "All notes", all_count, all);
                });
                rows.push((k, FolderRow::All));
                // The name as typed so far (a rename's starts as the
                // folder's); each naming its own field, so one starts
                // with no undo history of the last.
                let field = |ui: &mut Ui<'_>, depth: usize, n: &Naming| -> Key {
                    let style = TextStyle::new(Type::UI.size).color(t.fg);
                    let mut k = Key::ROOT;
                    let said = if n.rename.is_some() { "Folder's new name" } else { "New folder's name" };
                    ui.with_keyed("f-name", row(depth, false).bg(l.card), |ui| {
                        icon(ui, Icon::Folder, t.accent, 16.0, false);
                        k = ui.text_edit_value(
                            &format!("folder-name-{}", n.nth),
                            &n.name,
                            &EditOptions { style, placeholder: Some("Folder name".into()), ..Default::default() },
                            Field::Folder.on(NodeSpec::row().grow_width().label(said)),
                        );
                    });
                    k
                };
                for (i, f) in self.store.folders.iter().enumerate() {
                    // Inside a folded folder: not drawn, nor a row for the
                    // arrows or a drag.
                    if self.folder_hidden(f) {
                        continue;
                    }
                    // A level in from All notes.
                    let depth = f.matches('/').count() + 2;
                    let selected = !self.deleted && self.folder.as_deref() == Some(f.as_str());
                    if let Some(r) = ui.layout_of(ui.child_key_indexed(i as u64)) {
                        rects.push((f.clone(), r));
                    }
                    // Being renamed: its field in its place.
                    if let Some(n) = naming.as_ref().filter(|n| n.rename.as_deref() == Some(f.as_str())) {
                        name_key = Some(field(ui, depth.min(5), n));
                        continue;
                    }
                    let parent = parents.contains(f.as_str());
                    let open = !self.settings.collapsed.contains(f);
                    let mut spec = lit(row(depth.min(5), selected), f)
                        .padding(tree_pad(depth.min(5)))
                        .on_layout(Value::Null)
                        .on_click(Msg::SelectFolder { index: i as u64 })
                        // Dragged to another folder row: moved inside it.
                        .on_drag(Msg::FolderDrag { index: i as u64 })
                        .on_context_menu(Msg::FolderMenu { index: i as u64 })
                        .on_menu(Msg::Chose)
                        .label(folder_name(f));
                    if parent {
                        spec = spec.expanded(open);
                    }
                    let k = ui.with_indexed(
                        i as u64,
                        spec,
                        |ui| {
                            if parent {
                                let said = format!("{} the folders inside \u{201c}{}\u{201d}", if open { "Hide" } else { "Show" }, folder_name(f));
                                chevron(ui, i as u64, open, &said);
                            } else {
                                gap(ui, FOLD_W);
                            }
                            icon(ui, Icon::Folder, if selected { t.accent } else { t.muted }, 16.0, false);
                            label(ui, folder_name(f), folder_count(&counts, f, !open), selected);
                        },
                    );
                    rows.push((k, FolderRow::Folder(f.clone())));
                    // A subfolder being named goes under its parent.
                    if let Some(n) = &naming
                        && n.rename.is_none()
                        && n.parent == *f
                    {
                        name_key = Some(field(ui, (depth + 1).min(5), n));
                    }
                }
                if let Some(n) = &naming
                    && n.rename.is_none()
                    && n.parent.is_empty()
                {
                    name_key = Some(field(ui, 2, n));
                }
                // Last, what was deleted: all of it, for as long as it is
                // in the trash.
                if !self.trash.is_empty() {
                    let on = self.deleted;
                    let k = ui.with_keyed(
                        "f-deleted",
                        row(1, on).padding(tree_pad(1)).on_click(Msg::ShowDeleted).label("Deleted"),
                        |ui| {
                            // Level with All notes' icon.
                            gap(ui, FOLD_W);
                            icon(ui, Icon::Trash, if on { t.accent } else { t.muted }, 16.0, false);
                            label(ui, "Deleted", self.trash.len(), on);
                        },
                    );
                    rows.push((k, FolderRow::Deleted));
                }
            },
        );
        self.folder_rects = rects;
        // The row the keyboard was sent to, now that it is drawn.
        if let Some(want) = self.focus_row.take()
            && let Some((k, _)) = rows.iter().find(|(_, r)| *r == want)
        {
            ui.focus(*k);
            ui.reveal(*k);
        }
        self.folder_rows = rows;
        if let Some(k) = name_key {
            self.fields.insert(k, Field::Folder);
            if let Some(n) = &mut self.naming {
                n.key = Some(k);
            }
            self.apply_focus(ui, k, Field::Folder);
        }
    }

    /// A pill with no chrome: a drawn lens, the field ("Search" while it is
    /// empty), and a clear button once there is something to clear.
    pub(super) fn search(&mut self, ui: &mut Ui<'_>, l: &Look) {
        let t = l.t;
        let empty = self.query.is_empty();
        // Quiet until it is used: in a window in the background, or with
        // nothing searched and the keyboard elsewhere.
        let quiet = !ui.env().focused || (self.query.is_empty() && !self.search_active);
        let active = !self.query.trim().is_empty() || self.search_active || self.focus_req == Some(Field::Search);
        ui.with(NodeSpec::column().grow_width().pad_xy(12.0, 8.0).gap(6.0), |ui| {
            if active {
                ui.text_in_keyed("search-scope", NodeSpec::row().pad_xy(4.0, 0.0), "All notes",
                    TextStyle::new(Type::SMALL.size).color(t.fg).nowrap());
            }
            ui.with_keyed(
                "search-pill",
                NodeSpec::row()
                    .grow_width()
                    .height(34.0)
                    .padding(Edges { l: 14.0, r: 6.0, t: 0.0, b: 0.0 })
                    .gap(8.0)
                    .radius(radius::CONTROL)
                    .border(if self.search_active || self.focus_req == Some(Field::Search) { 1.5 } else { 0.0 }, t.focus_ring)
                    // Not in use, the field steps back into the library, as
                    // a Mac's controls do in a window in the background: a
                    // solid pill there is the loudest thing on the screen.
                    // A click, ⌘⇧F or a search brings it whole.
                    .bg(if quiet { l.pill.with_alpha(l.pill.a * 0.35) } else { l.pill })
                    .transition(160.0)
                    .cross_align(Align::Center)
                    .tooltip(&crate::keys::hint("Search all notes", crate::keys::SEARCH))
                    .on_click(Msg::FocusSearch)
                    // A click target for the mouse, not a second Tab stop
                    // in front of the field.
                    .role(Role::Group),
                |ui| {
                    icon(ui, Icon::Search, t.muted, 15.0, false);
                    let k = ui.text_edit_value(
                        "search",
                        &self.query,
                        &EditOptions {
                            style: TextStyle::new(Type::UI.size).color(t.fg),
                            placeholder: Some("Search".into()),
                            // Ctrl+Tab goes round what it found, as from
                            // the title (`root_press` walks plain Tab on).
                            keep_tab: true,
                            ..Default::default()
                        },
                        Field::Search.on(NodeSpec::row().grow_width().label("Search notes")),
                    );
                    self.fields.insert(k, Field::Search);
                    let requested = self.focus_req == Some(Field::Search);
                    self.apply_focus(ui, k, Field::Search);
                    if requested { ui.core().edit.set_selection(k, (0, 0), (0, usize::MAX)); }
                    if !empty {
                        ui.with_keyed(
                            "clear-search",
                            NodeSpec::row()
                                .size(22.0, 22.0)
                                .radius(radius::ROUND)
                                .hover_bg(t.hover)
                                .on_click(Msg::ClearSearch)
                                .label("Clear search")
                                .center(),
                            |ui| icon(ui, Icon::Cross, t.muted, 14.0, false),
                        );
                    }
                },
            );
        });
    }

    /// What the caret is in, as the toolbar reads it: which tools it shows.
    /// A selection is what it touches — words, list items, code, a divider
    /// or a mix — and a picture or a table is so only alone (a selection
    /// out of a table into the words around it is a mix).
    pub(super) fn tool_set(&self) -> ToolSet {
        if self.reading() {
            return ToolSet::Reading;
        }
        if !self.editing {
            return ToolSet::Away;
        }
        if self.picture_here().is_some() {
            return ToolSet::Picture;
        }
        // On a line of files, beside a tile or one chosen: its file's.
        if page::tile_at(self.doc(), self.caret).is_some() {
            return ToolSet::File;
        }
        let (a, h) = (self.caret.anchor.slot, self.caret.head.slot);
        if h.cell.is_some() && a.block == h.block {
            return ToolSet::Table;
        }
        let doc = self.doc();
        let touched = page::touched(doc, self.caret);
        let all = |f: fn(&Kind) -> bool| touched.clone().all(|i| f(&doc.blocks()[i].kind));
        if all(|k| matches!(k, Kind::Text(_) | Kind::Heading { .. } | Kind::Quote(_))) {
            ToolSet::Words
        } else if all(|k| matches!(k, Kind::Item { .. })) {
            ToolSet::List
        } else if all(|k| matches!(k, Kind::Raw(_))) {
            ToolSet::Code
        } else if all(|k| matches!(k, Kind::Divider)) {
            ToolSet::Divider
        } else {
            ToolSet::Blocks
        }
    }

    /// The strip over the page: the window's drag handle, the block tools,
    /// and the window's own buttons. The tools are those for what the caret
    /// is in ([`ToolSet`]): a paragraph's kinds and styles, a list's kinds
    /// and indents, a table's rows and columns, a picture's place. What
    /// does nothing there is not shown; what does but cannot just now (a
    /// row moved past the table's edge) is greyed. As the caret goes from
    /// one to another, the tools that stay slide to their new places and
    /// those that come fade in; within one (along a table, through a
    /// list) nothing moves. On a wide window the tools start where the
    /// page's text does; on a narrow one they give way — what does not fit
    /// goes to More, never the window's buttons — and a button brings
    /// back the library.
    pub(super) fn strip(&mut self, ui: &mut Ui<'_>, l: &Look, narrow: bool) {
        let t = l.t;
        let set = self.tool_set();
        // Another set than the last frame's: a moment of motion. Not the
        // strip's first, which is simply there.
        let now = ui.now();
        if self.tool_set.is_some_and(|s| s != set) {
            self.tool_set_at = now;
        }
        self.tool_set = Some(set);
        let moving = now - self.tool_set_at < SET_MOTION;
        let doc = self.doc();
        // A version in the history is read, not written: no tools for it.
        let editing = self.editing && !self.reading();
        // Inspect the selected blocks by reference. Cloning a table here
        // would copy every row and cell on each keystroke.
        let touched = page::touched(doc, self.caret);
        let kinds = || touched.clone().map(|i| &doc.blocks()[i].kind);
        let in_table = set == ToolSet::Table;
        let convertible = editing && kinds().any(page::can_turn);
        let is_item = editing && kinds().any(|k| matches!(k, Kind::Item { .. }));
        // Words to style: not code's, a picture's or a divider's.
        let styled = editing && kinds().any(|k| !matches!(k, Kind::Raw(_) | Kind::Image { .. } | Kind::Divider));
        let pinned = self.store.notes[self.current].pinned;
        // On when every block the caret touches is that already: a click
        // then takes them all back to paragraphs.
        let on = |to: u64| -> bool {
            if !editing || touched.is_empty() {
                return false;
            }
            if to == TURN_TEXT {
                return kinds().all(|k| matches!(k, Kind::Text(_)));
            }
            page::turned_to(doc, self.caret, to)
        };
        let sorted = match (in_table, self.caret.head.slot.cell, self.last_sort) {
            (true, Some((_, col)), Some((c, desc))) if c == col => Some(desc),
            _ => None,
        };
        let vw = ui.viewport().w;
        let main_w = vw - self.side_w(narrow);
        let lead = ((main_w - l.page_w).max(0.0) / 2.0 + 48.0).max(12.0);
        // The tools, in groups the More menu keeps apart: what the block
        // becomes, its words' styles, what to put in, the block's own
        // moves, and those of a list, a table or a picture. Which of them
        // the strip shows is the set's.
        let def = |key: &'static str, icon: Icon, name: &'static str, hint: Rc<str>, msg: Msg| ToolDef {
            key,
            icon,
            name,
            hint,
            spec: None,
            msg,
            enabled: true,
            toggle: None,
            group: 0,
        };
        let turn = || {
            let mut turn = Vec::with_capacity(9);
            for (key, icon, name, suffix, spec, to) in [
                ("t-text", Icon::Text, "Text", "", keys::TEXT, TURN_TEXT),
                ("t-h1", Icon::H1, "Heading 1", "  \u{b7}  # ", keys::H1, TURN_H1),
                ("t-h2", Icon::H2, "Heading 2", "  \u{b7}  ## ", keys::H2, TURN_H2),
                ("t-h3", Icon::H3, "Heading 3", "  \u{b7}  ### ", keys::H3, TURN_H3),
                ("t-bullet", Icon::Bullets, "Bulleted list", "  \u{b7}  - ", keys::BULLETS, TURN_BULLET),
                ("t-number", Icon::Numbers, "Numbered list", "  \u{b7}  1. ", keys::NUMBERS, TURN_NUMBER),
                ("t-todo", Icon::Todo, "Checklist", "  \u{b7}  [] ", keys::TODO, TURN_TODO),
                ("t-quote", Icon::Quote, "Quote", "  \u{b7}  > ", keys::QUOTE, TURN_QUOTE),
            ] {
                let hint = keys::shortcut_hint(name, spec, suffix);
                let mut d = def(key, icon, name, hint, Msg::Turn { to });
                d.spec = Some(spec);
                d.enabled = convertible;
                d.toggle = Some(on(to));
                turn.push(d);
            }
            // A paragraph's first letter dropped, a few lines tall: greyed on
            // a heading or a quote, which share the paragraph's tools.
            let initial = page::initial_at(self.doc(), self.caret);
            let mut d = def(
                "t-initial",
                Icon::Initial,
                "Drop the first letter",
                keys::hint("Drop the first letter", keys::INITIAL),
                Msg::ToggleInitial,
            );
            d.spec = Some(keys::INITIAL);
            d.enabled = editing && initial.is_some();
            d.toggle = Some(initial == Some(true));
            turn.push(d);
            turn
        };
        let mut styles = Vec::with_capacity(8);
        let caret_style = self.writing.style_at(self.doc(), self.caret);
        for (key, icon, name, spec, which) in [
            ("t-bold", Icon::Bold, "Bold", keys::BOLD, 0),
            ("t-italic", Icon::Italic, "Italic", keys::ITALIC, 1),
            ("t-strike", Icon::Strike, "Strikethrough", keys::STRIKE, 2),
            ("t-underline", Icon::Underline, "Underline", keys::UNDERLINE, 4),
            ("t-code", Icon::Code, "Code", keys::CODE, 3),
        ] {
            let mut d = def(key, icon, name, keys::hint(name, spec), Msg::Style { which });
            d.spec = Some(spec);
            // On where the caret's words have it, or where it is switched
            // on for what is typed next.
            let kind = crate::app::STYLES[which as usize];
            let pending = self
                .writing
                .pending_at(self.caret)
                .and_then(|p| p.layers.iter().find(|l| l.0 == format!("style{which}")));
            d.toggle = Some(match pending {
                Some(l) => l.1 == kind.marker(),
                None => editing && kind.on(&caret_style),
            });
            styles.push(d);
        }
        let mut d = def("t-link", Icon::Link, "Link", keys::hint("Link", keys::LINK), Msg::EditLink);
        d.spec = Some(keys::LINK);
        d.toggle = Some(caret_style.link);
        styles.push(d);
        let mut d = def("t-mark", Icon::Highlight, "Highlight", keys::shortcut_hint("Highlight", keys::HIGHLIGHT, " for yellow"), Msg::TintMenu { ink: 0 });
        d.spec = Some(keys::HIGHLIGHT);
        d.toggle = Some(self.tint_open.is_some_and(|(ink, _)| !ink));
        styles.push(d);
        let mut d = def("t-color", Icon::TextColor, "Text colour", "Text colour".into(), Msg::TintMenu { ink: 1 });
        d.toggle = Some(self.tint_open.is_some_and(|(ink, _)| ink));
        styles.push(d);
        let mut insert = vec![
            def("t-table", Icon::Table, "Table", keys::hint("Table", keys::TABLE), Msg::InsertTable),
            def("t-rule", Icon::Divider, "Divider", keys::shortcut_hint("Divider", keys::DIVIDER, "  \u{b7}  ---"), Msg::InsertDivider),
            def("t-attach", Icon::Attach, "Add pictures or files", "Add pictures or files  \u{b7}  or drop them on the page".into(), Msg::AddFiles),
        ];
        insert[0].spec = Some(keys::TABLE);
        insert[1].spec = Some(keys::DIVIDER);
        // The block's own: up, down, away.
        let mut moves = Vec::new();
        let mut d = def("t-up", Icon::Up, "Move up", keys::hint("Move up", keys::MOVE_UP), Msg::Move { by: -1 });
        d.spec = Some(keys::MOVE_UP);
        moves.push(d);
        let mut d = def("t-down", Icon::Down, "Move down", keys::hint("Move down", keys::MOVE_DOWN), Msg::Move { by: 1 });
        d.spec = Some(keys::MOVE_DOWN);
        moves.push(d);
        let mut d = def("t-del", Icon::Cross, "Remove block", keys::hint("Remove", keys::REMOVE), Msg::DeleteBlock);
        d.spec = Some(keys::REMOVE);
        moves.push(d);
        // A list's: in and out, and a to-do's tick.
        let mut indent = Vec::new();
        let mut d = def("t-out", Icon::Outdent, "Outdent", keys::hint("Outdent", keys::OUTDENT), Msg::Indent { by: -1 });
        d.spec = Some(keys::OUTDENT);
        indent.push(d);
        let mut d = def("t-in", Icon::Indent, "Indent", keys::hint("Indent", keys::INDENT), Msg::Indent { by: 1 });
        d.spec = Some(keys::INDENT);
        indent.push(d);
        let mut table = Vec::new();
        if in_table {
            table.reserve(11);
            table.push(def("t-addrow", Icon::AddRow, "Add row", "Add a row below  \u{b7}  Enter at the bottom".into(), Msg::AddRow));
            table.push(def("t-addcol", Icon::AddCol, "Add column", "Add a column to the right".into(), Msg::AddCol));
            table.push(def("t-delrow", Icon::DelRow, "Remove row", "Remove this row".into(), Msg::DelRow));
            table.push(def("t-delcol", Icon::DelCol, "Remove column", "Remove this column".into(), Msg::DelCol));
            // Past its neighbour: greyed at the table's edge, and the
            // header row, which stays on top, not up or down.
            let moves = self.table_moves();
            for ((key, icon, name, spec, msg), can) in [
                ("t-rowup", Icon::RowUp, "Move row up", keys::ROW_UP, Msg::MoveRow { by: -1 }),
                ("t-rowdown", Icon::RowDown, "Move row down", keys::ROW_DOWN, Msg::MoveRow { by: 1 }),
                ("t-colleft", Icon::ColLeft, "Move column left", keys::COL_LEFT, Msg::MoveCol { by: -1 }),
                ("t-colright", Icon::ColRight, "Move column right", keys::COL_RIGHT, Msg::MoveCol { by: 1 }),
            ]
            .into_iter()
            .zip(moves)
            {
                let mut d = def(key, icon, name, keys::hint(name, spec), msg);
                d.spec = Some(spec);
                d.enabled = can;
                table.push(d);
            }
            let header = self.table_here().is_some_and(|t| t.header);
            let mut d = def("t-header", Icon::TableHeader, "Header row", if header { "Remove the header row" } else { "Add a header row" }.into(), Msg::TableHeader);
            d.toggle = Some(header);
            table.push(d);
            let (glyph, name) = match sorted {
                Some(false) => (Icon::SortUp, "Sort Z to A"),
                Some(true) => (Icon::SortDown, "Sort A to Z"),
                None => (Icon::Sort, "Sort by this column"),
            };
            table.push(def("t-sort", glyph, name, "Sort by this column (again to reverse)".into(), Msg::Sort));
            let mut d = def("t-del", Icon::Cross, "Remove table", keys::hint("Remove the table", keys::REMOVE), Msg::DeleteBlock);
            d.spec = Some(keys::REMOVE);
            table.push(d);
        }
        // A picture: where it sits, beside the words or on its own line.
        let mut place = Vec::new();
        if let Some((_, float, _)) = self.picture_here() {
            for (key, icon, name, spec, to) in [
                ("t-inline", Icon::Inline, "On its own line", None, carnet_core::doc::Float::None),
                ("t-left", Icon::FloatLeft, "Left of the text", Some(keys::FLOAT_LEFT), carnet_core::doc::Float::Left),
                ("t-right", Icon::FloatRight, "Right of the text", Some(keys::FLOAT_RIGHT), carnet_core::doc::Float::Right),
            ] {
                let hint = spec.map_or_else(|| name.into(), |s| keys::hint(name, s));
                let mut d = def(key, icon, name, hint, Msg::Float { to: to as u64 });
                d.spec = spec;
                d.toggle = Some(float == to);
                place.push(d);
            }
        }
        // A file on a line of tiles (the one chosen, or the caret beside):
        // what to do with it. Copy carries it as a line of its own, which a
        // paste puts in as a row of tiles; Copy file the file itself, for a
        // file manager or a mail; Copy path its place on this computer.
        let mut file = Vec::new();
        if set == ToolSet::File {
            let here = self.tile_file().is_some();
            for (key, icon, name, hint, what, can) in [
                ("t-fopen", Icon::External, "Open the file", "Open the file in its own app".into(), FILE_OPEN, here),
                ("t-freveal", Icon::Folder, super::reveal_label(), super::reveal_label().into(), FILE_REVEAL, here),
                ("t-fcopy", Icon::Copy, "Copy", keys::hint("Copy, to paste as a file of its own", "mod+c"), FILE_COPY, true),
                ("t-fclip", Icon::CopyFile, "Copy file", "Copy the file itself, to paste in a folder or a mail".into(), FILE_CLIP, here),
                ("t-fpath", Icon::CopyPath, "Copy path", "Copy the file's full path".into(), FILE_PATH, true),
                ("t-fremove", Icon::Trash, "Remove", keys::hint("Remove the file from the note", "backspace"), FILE_REMOVE, true),
            ] {
                let mut d = def(key, icon, name, hint, Msg::FileTool { what });
                d.enabled = can;
                if what == FILE_COPY {
                    d.spec = Some("mod+c");
                }
                file.push(d);
            }
            // The line's moves: up and down, as other blocks'.
            file.extend(moves.iter().take(2).cloned());
        }
        // What the set shows, in order. Its own tools come first, at the
        // strip's start; the styles, what to put in and the block's moves
        // follow in the same order wherever they apply, so what the sets
        // share stays together as the caret goes between them.
        let mut groups: Vec<Vec<ToolDef>> = match set {
            ToolSet::Reading => Vec::new(),
            ToolSet::Away => vec![insert],
            ToolSet::Words => vec![turn(), styles, insert, moves],
            ToolSet::List => {
                // Its kinds, and back to a paragraph: a heading or a quote
                // is a paragraph's turn, there once it is one.
                let mut turn = turn();
                turn.retain(|d| matches!(d.msg, Msg::Turn { to: TURN_TEXT | TURN_BULLET | TURN_NUMBER | TURN_TODO }));
                let head = doc.index_of(self.caret.head.slot.block).map(|i| &doc.blocks()[i]);
                if let Some(b) = head
                    && let Kind::Item { style: ListStyle::Todo, done, .. } = b.kind
                {
                    let mut d = def("t-tick", Icon::Check, "Done", keys::hint("Tick or untick", keys::TICK), Msg::Toggle { id: b.id });
                    d.spec = Some(keys::TICK);
                    d.toggle = Some(done);
                    indent.push(d);
                }
                vec![turn, indent, styles, insert, moves]
            }
            ToolSet::Blocks => {
                let mut g = Vec::new();
                if convertible {
                    g.push(turn());
                }
                if is_item {
                    g.push(indent);
                }
                if styled {
                    g.push(styles);
                }
                g.push(moves);
                g
            }
            // A picture goes into a cell among its words; a table or a
            // divider would go after the table, not where the caret is.
            ToolSet::Table => {
                let clip = insert.split_off(2);
                vec![table, styles, clip]
            }
            ToolSet::Code | ToolSet::Divider => vec![moves, insert],
            ToolSet::Picture => {
                place.extend(moves);
                vec![place, insert]
            }
            ToolSet::File => vec![file, insert],
        };
        groups.retain(|g| !g.is_empty());
        // The tools start where the text does, less what the strip's
        // start already holds.
        let side = self.side_shown();
        // A note's own window has no library to show, nor zen to go into.
        let own = self.note_window.is_some();
        let held = if side { 8.0 } else { 8.0_f32.max(self.lights) } + if own { 0.0 } else { 61.0 };
        let pad_l = if narrow { 4.0 } else { (lead - held).max(8.0) };
        let lights = self.lights;
        let menu_open = self.menu_open;
        // While words are going down the tools step out of the way: slowly,
        // so the page is not seen to change, and back at once when wanted.
        // In zen they stay away until the pointer comes up to the strip.
        let near = ui.core().cursor().is_some_and(|p| p.y <= STRIP_H + 4.0);
        let busy = self.menu_open || self.tint_open.is_some() || self.link_edit.is_some();
        let calm = (self.settings.fade_tools && self.in_flow()) || (self.zen && !near && !busy);
        let mut hidden: Vec<ToolDef> = Vec::new();
        let mut more = None;
        let mut anchors = [None, None];
        // The tools are the pointer's (each has its shortcut, and a screen
        // reader reaches them): out of the Tab ring, which goes search,
        // notes, title, note. The narrow strip's way back stays in it.
        let mut strip = NodeSpec::row().grow_width().height(STRIP_H).cross_align(Align::Center);
        if !narrow {
            strip = strip.focus_region();
        }
        ui.with(
            strip.window_drag_unless(menu_open),
            |ui| {
                if narrow {
                    gap(ui, 8.0_f32.max(lights));
                    // From a version of a note's history: back to its list.
                    let (name, hint) = if self.versions.is_some() {
                        ("History", "Back to the versions")
                    } else {
                        ("All notes", "Back to the list of notes")
                    };
                    Tool::new("t-back", Icon::Back, name, hint, Msg::ShowList).draw(ui, &t);
                } else if own {
                    gap(ui, 8.0_f32.max(lights));
                } else {
                    // The library's own switch, at the strip's start: past
                    // the traffic lights when the library has gone.
                    gap(ui, if side { 8.0 } else { 8.0_f32.max(lights) });
                    Tool::new(
                        "t-sidebar",
                        Icon::Sidebar,
                        if side { "Hide the notes" } else { "Show the notes" },
                        keys::hint(if side { "Hide the notes" } else { "Show the notes" }, keys::SIDEBAR),
                        Msg::ToggleSidebar,
                    )
                    .calm(calm)
                    .draw(ui, &t);
                }
                if !own {
                    Tool::new("t-zen", Icon::Zen, "Zen mode", keys::hint("Zen mode", keys::ZEN), Msg::ToggleZen)
                        .toggle(self.zen)
                        .calm(calm)
                        .draw(ui, &t);
                }
                // How many tools fit, in order: the row's width as last
                // laid out. A tool is 30 with 1 between; groups 10 apart
                // (+2). When not all fit, room is kept for More.
                let tools_key = ui.child_key("tools");
                let avail = ui.layout_of(tools_key).map_or(f32::MAX, |r| r.w - pad_l - 8.0);
                const SEP: f32 = 12.0;
                let count: usize = groups.iter().map(Vec::len).sum();
                let width_of = |n: usize| -> f32 {
                    // The first `n` tools, with the group gaps among them.
                    let (mut w, mut left) = (0.0, n);
                    for (i, g) in groups.iter().enumerate() {
                        if left == 0 {
                            break;
                        }
                        let k = g.len().min(left);
                        w += if i > 0 { SEP } else { 0.0 } + k as f32 * 31.0 - 1.0;
                        left -= k;
                    }
                    w
                };
                let shown = if width_of(count) <= avail {
                    count
                } else {
                    (0..count).rev().find(|&n| width_of(n) + SEP + 30.0 <= avail).unwrap_or(0)
                };
                ui.with_keyed(
                    "tools",
                    NodeSpec::row()
                        .grow_width()
                        .min_width(0.0)
                        .height(STRIP_H)
                        .padding(Edges { l: pad_l, r: 8.0, t: 0.0, b: 0.0 })
                        .gap(1.0)
                        .cross_align(Align::Center)
                        .on_layout(Value::Null)
                        .clip()
                        // Named for what they are for: "Table tools".
                        .role(Role::Group)
                        .label(set.label()),
                    |ui| {
                        let mut n = 0;
                        for (i, g) in groups.drain(..).enumerate() {
                            for (j, mut d) in g.into_iter().enumerate() {
                                d.group = i;
                                if n >= shown {
                                    hidden.push(d);
                                    continue;
                                }
                                if i > 0 && j == 0 {
                                    gap(ui, 10.0);
                                }
                                n += 1;
                                // The colour picker hangs from its button.
                                if let Some(i) = ["t-mark", "t-color"].iter().position(|k| *k == d.key) {
                                    anchors[i] = ui.layout_of(ui.child_key(d.key)).map(|r| Vec2::new(r.x, r.y + r.h + 4.0));
                                }
                                let mut tool = Tool::new(d.key, d.icon, d.name, d.hint, d.msg)
                                    .enabled(d.enabled)
                                    .calm(calm)
                                    .moving(moving);
                                if let Some(on) = d.toggle {
                                    tool = tool.toggle(on);
                                }
                                tool.draw(ui, &t);
                            }
                        }
                        if !hidden.is_empty() {
                            if shown > 0 {
                                gap(ui, 10.0);
                            }
                            let k = ui.child_key("t-more");
                            more = ui.layout_of(k).map(|r| (k, Vec2::new(r.x, r.y + r.h + 4.0)));
                            Tool::new("t-more", Icon::More, "More tools", "More tools", Msg::ToolsMenu)
                                .calm(calm)
                                .moving(moving)
                                .draw(ui, &t);
                        }
                    },
                );
                // A deleted note on the page has its own ways out, in its
                // line: these are for a note in the list.
                if self.peek.is_none() && self.unavailable_target().is_none() {
                    Tool::new(
                        "t-pin",
                        Icon::Star,
                        "Pin note",
                        keys::hint(if pinned { "Unpin" } else { "Pin to the top" }, keys::PIN),
                        Msg::PinNote,
                    )
                    .toggle(pinned)
                    .filled(pinned)
                    .calm(calm)
                    .draw(ui, &t);
                    // Apart a little: one keeps a note, the other throws it away.
                    gap(ui, 6.0);
                    Tool::new("t-trash", Icon::Trash, "Delete note", keys::hint("Move this note to Deleted", keys::TRASH), Msg::DeleteNote)
                        .calm(calm)
                        .draw(ui, &t);
                }
                gap(ui, 8.0);
                widgets::window_buttons(ui);
            },
        );
        self.overflow = hidden;
        self.more = more;
        self.tint_anchor = anchors;
        // Hanging from its button wherever the strip put it this time.
        if let (Some((_, at)), Some(Some(a))) = (self.tint_open.as_mut(), self.tint_from.map(|i| anchors[i])) {
            *at = a;
        }
    }

    /// The colour picker, hanging from its button: the grid Word and
    /// Obsidian's toolbar share — ten theme colours over five lighter and
    /// darker steps of each, ten standard ones — and a way back to none. One picker, two tabs: the words' colour and
    /// the highlighter's.
    pub(super) fn tint_picker(&self, ui: &mut Ui<'_>, l: &Look) {
        let Some((ink, at)) = self.tint_open else { return };
        let t = l.t;
        // The colour the caret's words have now: ringed in the grid.
        let now = {
            let p = self.caret.head;
            let text = page::text(self.doc(), p.slot);
            let st = carnet_core::inline::styles(text);
            let i = p.byte.min(st.len()).saturating_sub(if p.byte > 0 && p.byte == st.len() { 1 } else { 0 });
            st.get(i).map_or(0, |s| if ink { s.ink } else { s.mark })
        };
        let k = ink as u64;
        // A swatch shows what the colour does: an "A" in it, or an "A" on
        // its wash, as the page would draw it.
        let (dark, page) = (l.c.dark, t.bg);
        let swatch = |ui: &mut Ui<'_>, i: u64, c: u32| {
            let name = crate::design::tint::name(c);
            let (fill, letter) = if ink {
                (t.hover.with_alpha(0.0), crate::design::tint::ink(c, dark, page))
            } else {
                (crate::design::tint::wash(c, dark, page), t.fg)
            };
            ui.with_indexed(
                i,
                NodeSpec::row()
                    .size(26.0, 26.0)
                    .radius(6.0)
                    .center()
                    .bg(fill)
                    .hover_bg(if ink { t.hover } else { fill })
                    .border(1.5, if c == now { t.accent } else if ink { Color::TRANSPARENT } else { t.border })
                    .on_click(Msg::Tint { ink: k, color: c as u64 })
                    .keep_focus()
                    .label(name.clone())
                    .tooltip(&name),
                |ui| {
                    ui.text_in(NodeSpec::row().role(Role::None), "A", TextStyle::new(15.0).family(l.serif).color(letter).nowrap());
                },
            );
        };
        let row = |ui: &mut Ui<'_>, key: &str, colors: &[u32], from: u64| {
            ui.with_keyed(key, NodeSpec::row().gap(3.0), |ui| {
                for (i, &c) in colors.iter().enumerate() {
                    swatch(ui, from + i as u64, c);
                }
            });
        };
        ui.with(
            NodeSpec::column()
                .float(FloatConfig::viewport().offset(at.x, at.y).fit())
                .pad(12.0)
                .gap(6.0)
                .radius(radius::CARD)
                .bg(l.card)
                .border(1.0, t.border)
                .shadow_color(l.shadow)
                .shadow_blur(18.0)
                .shadow_y(4.0)
                // Not modal: the toolbar's colour and highlighter buttons
                // stay in reach and switch it between the two, so a colour
                // and a highlight go on together. A press on it between
                // its swatches is its own; a press anywhere else, typing
                // or Esc put it away.
                .on_click(Value::Null)
                .keep_focus()
                .role(Role::Dialog)
                .label(if ink { "Text colour" } else { "Highlight" }),
            |ui| {
                // The two tabs.
                ui.with(
                    NodeSpec::row()
                        .grow_width()
                        .pad(2.0)
                        .gap(2.0)
                        .radius(radius::CONTROL)
                        .bg(t.sunken)
                        .role(Role::TabList)
                        .label("Colour for"),
                    |ui| {
                        for (key, name, which) in [("tab-ink", "Text colour", true), ("tab-mark", "Highlight", false)] {
                            let on = which == ink;
                            ui.with_keyed(
                                key,
                                NodeSpec::row()
                                    .grow_width()
                                    .pad_xy(10.0, 4.0)
                                    .radius(radius::CONTROL - 2.0)
                                    .center()
                                    .bg(if on { l.card } else { Color::TRANSPARENT })
                                    .hover_bg(if on { l.card } else { t.hover })
                                    .on_click(Msg::TintMenu { ink: which as u64 })
                                    .keep_focus()
                                    .role(Role::Tab)
                                    .checked(on)
                                    .label(name),
                                |ui| {
                                    ui.text(name, TextStyle::new(Type::SMALL.size).color(if on { t.fg } else { t.muted }).nowrap());
                                },
                            );
                        }
                    },
                );
                let hues: Vec<u32> = crate::design::tint::HUES
                    .iter()
                    .map(|h| if ink { (h.ink << 8) | 0xff } else { h.wash })
                    .collect();
                row(ui, "hues", &hues, 0);
                ui.with(NodeSpec::row().grow_width().gap(6.0).padding(Edges { l: 0.0, r: 0.0, t: 4.0, b: 0.0 }), |ui| {
                    let pill = |ui: &mut Ui<'_>, key: &str, name: &str, color: u32, dot: Option<Color>| {
                        ui.with_keyed(
                            key,
                            NodeSpec::row()
                                .pad_xy(10.0, 5.0)
                                .gap(6.0)
                                .radius(radius::CONTROL)
                                .border(1.0, t.border)
                                .hover_bg(t.hover)
                                .cross_align(Align::Center)
                                .on_click(Msg::Tint { ink: k, color: color as u64 })
                                .keep_focus()
                                .label(name),
                            |ui| {
                                match dot {
                                    Some(c) => {
                                        ui.leaf(NodeSpec::row().size(12.0, 12.0).radius(3.0).bg(c).role(Role::None));
                                    }
                                    None => crate::icons::icon(ui, Icon::Cross, t.muted, 12.0, false),
                                }
                                ui.text(name, TextStyle::new(Type::SMALL.size).color(t.fg).nowrap());
                            },
                        );
                    };
                    pill(ui, "none", "No colour", 0, None);
                    if !ink {
                        let wash = crate::design::tint::highlight(l.c.dark);
                        pill(ui, "plain", "Highlight", carnet_core::inline::HIGHLIGHT, Some(wash));
                    }
                });
            },
        );
    }

    /// The tools that did not fit, as a menu under the More button: each
    /// with its shortcut, ticked when on, greyed when it does nothing now.
    pub(super) fn tools_menu(&self) -> Vec<MenuItem> {
        let mut items = Vec::new();
        for (i, d) in self.overflow.iter().enumerate() {
            // The strip's groups, kept apart in the menu too.
            if i > 0 && self.overflow[i - 1].group != d.group {
                items.push(MenuItem::separator());
            }
            let mut item = MenuItem::new(d.name)
                .id(Act::Tool { at: i as u64 })
                .enabled(d.enabled);
            if let Some(spec) = d.spec {
                item = item.accel(spec);
            }
            if d.toggle == Some(true) {
                item = item.checked(true);
            }
            items.push(item);
        }
        items
    }
}

/// Where a menu hung from a button at `at` opens so that it stays inside
/// the window: moved left, as far as needed, from under the button. On a
/// Mac the platform draws the menu and keeps it only on the screen, and
/// says nothing of its width beforehand, so that is measured here, near
/// enough: the widest row's words and shortcut at the menu's size, the
/// tick's room before them and the panel's after.
pub(super) fn keep_in_window(ui: &mut Ui<'_>, at: Vec2, items: &[MenuItem]) -> Vec2 {
    let style = TextStyle::new(MENU_TEXT);
    let (mut words, mut keys) = (0.0f32, 0.0f32);
    for item in items {
        words = words.max(ui.measure_text(&item.label, &style, None).width);
        if let Some(a) = item.accel_text() {
            keys = keys.max(ui.measure_text(a, &style, None).width);
        }
    }
    let keys = if keys > 0.0 { MENU_KEYS_GAP + keys } else { 0.0 };
    let w = (MENU_BEFORE + words + keys + MENU_AFTER).max(ui.metrics().menu_width);
    let room = ui.viewport().w - MENU_MARGIN;
    Vec2::new(at.x.min(room - w).max(MENU_MARGIN), at.y)
}

/// A menu's words, as the platform draws them.
const MENU_TEXT: f32 = 13.0;
/// A menu row's room before its words (the tick's) and after them, the
/// gap to its shortcut, and how far a menu keeps from the window's edge.
const MENU_BEFORE: f32 = 32.0;
const MENU_AFTER: f32 = 24.0;
const MENU_KEYS_GAP: f32 = 24.0;
const MENU_MARGIN: f32 = 8.0;

/// A toolbar tool as data: drawn while its group fits, an item of the More
/// menu when it does not.
#[derive(Clone, Debug)]
pub(super) struct ToolDef {
    key: &'static str,
    icon: Icon,
    name: &'static str,
    hint: Rc<str>,
    /// Its shortcut, for the menu.
    spec: Option<&'static str>,
    pub(super) msg: Msg,
    enabled: bool,
    toggle: Option<bool>,
    /// Which group it is in: what the More menu separates by.
    group: usize,
}

/// What the caret is in, for the toolbar: each shows only the tools that
/// do something there ([`Carnet::tool_set`]). The shortcuts work whatever
/// it shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ToolSet {
    /// A version in the history, or a deleted note: read, not written.
    /// No tools.
    Reading,
    /// The page without the keyboard (the title, the search, the
    /// library): what to put in, at the page's caret.
    Away,
    /// A paragraph, a heading or a quote: what the block becomes, the
    /// words' styles, what to put in, the block's moves.
    Words,
    /// List items: a list's kinds and back to text, in and out (and a
    /// to-do's tick), the styles, what to put in, the moves.
    List,
    /// A table's cell: its rows and columns, the styles, a picture.
    Table,
    /// Code: its moves, and what to put in after it.
    Code,
    /// A divider chosen: the same.
    Divider,
    /// A picture: where it sits and its moves, and what to put in.
    Picture,
    /// A file on a line of tiles, chosen or the caret beside it: open it,
    /// show it in its folder, copy it (as a line of its own) or its path,
    /// take it out; the line's moves; what to put in.
    File,
    /// A selection over blocks of different kinds: what the block becomes,
    /// in and out where it has list items, the styles where it has words,
    /// the moves.
    Blocks,
}

impl ToolSet {
    /// What a screen reader calls the strip's tools.
    pub(super) fn label(self) -> &'static str {
        match self {
            ToolSet::Reading => "No tools while reading",
            ToolSet::Away => "Insert tools",
            ToolSet::Words => "Text tools",
            ToolSet::List => "List tools",
            ToolSet::Table => "Table tools",
            ToolSet::Code => "Code block tools",
            ToolSet::Divider => "Divider tools",
            ToolSet::Picture => "Picture tools",
            ToolSet::File => "File tools",
            ToolSet::Blocks => "Block tools",
        }
    }
}

/// What a file's tool does to the tile chosen, or the one the caret is
/// beside (`Msg::FileTool`): opens it, shows it in its folder, copies it
/// as a line of its own, copies its path, takes it out, copies the file.
pub(super) const FILE_OPEN: u64 = 0;
pub(super) const FILE_REVEAL: u64 = 1;
pub(super) const FILE_COPY: u64 = 2;
pub(super) const FILE_PATH: u64 = 3;
pub(super) const FILE_REMOVE: u64 = 4;
pub(super) const FILE_CLIP: u64 = 5;

/// How long the tools move after their set changes, seconds: well past
/// their 140 ms ease, so they have arrived before it ends. (Faded for the
/// writing, they ease for 900, out of sight.)
const SET_MOTION: f64 = 0.4;
/// Toolbar icons are drawn outlines (crate::icons), never glyphs from a
/// font: the same on every machine.
pub(super) use crate::icons::Glyph as Icon;

/// A quiet toolbar button: an icon in `muted` that darkens under the
/// pointer, on the accent's wash while it names the active block's kind.
/// Its name contains what it shows ("H1 heading"), its tooltip says how to
/// type it, and a toggle tells a screen reader whether it is on.
pub(super) struct Tool<'a> {
    key: &'a str,
    icon: Icon,
    name: &'a str,
    hint: Rc<str>,
    msg: Msg,
    enabled: bool,
    toggle: Option<bool>,
    filled: bool,
    /// Faded out while the reader writes.
    calm: bool,
    /// The strip's set of tools just changed: it slides to its new place,
    /// or fades in if it is new there.
    moving: bool,
}

impl<'a> Tool<'a> {
    pub(super) fn new(key: &'a str, icon: Icon, name: &'a str, hint: impl Into<Rc<str>>, msg: Msg) -> Self {
        Self {
            key,
            icon,
            name,
            hint: hint.into(),
            msg,
            enabled: true,
            toggle: None,
            filled: false,
            calm: false,
            moving: false,
        }
    }

    /// The set of tools changed a moment ago: from where it was to where it
    /// is now, or in from nothing. Only then — the strip following the
    /// window's edge as it is dragged would trail behind it.
    pub(super) fn moving(mut self, on: bool) -> Self {
        self.moving = on;
        self
    }

    /// Out of sight while words are going down: it fades slowly, so the
    /// page is not seen to change, and is back at once when wanted.
    pub(super) fn calm(mut self, calm: bool) -> Self {
        self.calm = calm;
        self
    }

    /// The icon filled in, not only outlined (a pinned star).
    pub(super) fn filled(mut self, on: bool) -> Self {
        self.filled = on;
        self
    }

    pub(super) fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    pub(super) fn toggle(mut self, on: bool) -> Self {
        self.toggle = Some(on);
        self
    }

    pub(super) fn draw(self, ui: &mut Ui<'_>, t: &Theme) {
        let on = self.toggle == Some(true);
        let ink = if on { t.fg } else { t.muted };
        let mut spec = NodeSpec::row()
            .min_width(30.0)
            .height(30.0)
            .radius(radius::CONTROL)
            .center()
            // Off is the wash with no alpha, not clear black: an eased
            // colour goes from one to the other channel by channel, and
            // from black it would pass through a dark grey.
            .bg(if on { t.accent_soft } else { t.accent_soft.with_alpha(0.0) })
            .hover_bg(if on { t.accent_soft } else { t.hover })
            .pressed_bg(t.pressed)
            .on_click(self.msg)
            // A click leaves the keyboard where the writing is.
            .keep_focus()
            .disabled(!self.enabled)
            .opacity(match (self.calm, self.enabled) {
                (true, _) => 0.0,
                (false, true) => 1.0,
                (false, false) => crate::design::DISABLED_OPACITY,
            })
            .transition(if self.calm { 900.0 } else { 140.0 })
            .label(self.name)
            // Where it is: what a menu it opens hangs from, and where the
            // row chosen in it comes back.
            .on_layout(Value::Null)
            .on_menu(Msg::Chose);
        if let Some(state) = self.toggle {
            spec = spec.role(Role::Checkbox).checked(state);
        }
        if self.moving {
            spec = spec.slide().enter(kui_native::Enter::default().opacity(0.0));
        }
        // Not while a menu is open: the pointer, still over the button
        // that opened it to the window, would call one up behind it. Nor
        // while it has faded away for the writing: kui alpha.62 draws a
        // hint at the strip's opacity, not the button's, so one would stay
        // over a toolbar that is gone. The words are still its
        // description. (alpha.63 floats no hint over a box at opacity 0:
        // with it, `!self.calm` and the description can go.)
        if ui.core().menu().is_none() && !self.calm {
            spec = spec.tooltip(&self.hint);
        } else {
            spec = spec.description(&*self.hint);
        }
        let (icon, filled) = (self.icon, self.filled);
        let ink = if filled { t.accent } else { ink };
        ui.with_keyed(self.key, spec.width(30.0).center(), |ui| {
            crate::icons::icon(ui, icon, ink, 18.0, filled);
        });
    }
}
/// The library's edge: how wide a band the pointer takes it by.
pub(super) const EDGE_W: f32 = 6.0;

/// A folder's chevron's width, in its row's indent.
const FOLD_W: f32 = 19.0;

/// The count beside folder `f`: its own notes; folded, those in the
/// folders inside it too, which are out of sight (open, they show theirs).
pub(super) fn folder_count(counts: &HashMap<&str, usize>, f: &str, folded: bool) -> usize {
    if !folded {
        return counts.get(f).copied().unwrap_or(0);
    }
    let inside = format!("{f}/");
    counts.iter().filter(|(k, _)| **k == f || k.starts_with(&inside)).map(|(_, n)| n).sum()
}
/// What it does, by the pointer.
pub(super) const EDGE_HINT: &str = "Drag to make the notes wider or narrower  \u{b7}  double-click for the usual width";
/// How long the pointer rests on the edge before that shows, seconds.
pub(super) const EDGE_HINT_DELAY: f64 = 0.5;

/// Over the history's versions: the web app's words, for a pointer.
pub(super) const HISTORY_HINT: &str =
    "Click one to read it. What changed is marked: added words in green, removed ones struck through in red.";

/// "just now", "5 minutes ago", "3 hours ago", "2 days ago".
pub(super) fn ago(now: SystemTime, then: SystemTime) -> String {
    let s = now.duration_since(then).unwrap_or_default().as_secs();
    let unit = |n: u64, one: &str| {
        if n == 1 {
            format!("1 {one} ago")
        } else {
            format!("{n} {one}s ago")
        }
    };
    match s {
        0..60 => "just now".into(),
        60..3600 => unit(s / 60, "minute"),
        3600..86_400 => unit(s / 3600, "hour"),
        86_400..1_209_600 => unit(s / 86_400, "day"),
        _ => unit(s / 604_800, "week"),
    }
}

const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

/// A day as people write it: "12 January 2027" (UTC).
pub(super) fn date_words(t: SystemTime) -> String {
    let (year, month, day) = civil(t);
    format!("{day} {} {year}", MONTHS[(month - 1) as usize])
}

/// When, as a note's line says it: within a day, how long ago ("3 hours
/// ago"); older, the day ("9 October"), with its year when that is not
/// this one's ("9 October 2025").
pub(super) fn when_words(now: SystemTime, then: SystemTime) -> String {
    if now.duration_since(then).unwrap_or_default().as_secs() < 86_400 {
        return ago(now, then);
    }
    let ((y, m, d), (this, _, _)) = (civil(then), civil(now));
    let month = MONTHS[(m - 1) as usize];
    if y == this { format!("{d} {month}") } else { format!("{d} {month} {y}") }
}

/// The library's terse form of the same: "now", "5m", "3h"; older, "9
/// Oct" ("9 Oct 2025").
pub(super) fn short_when(now: SystemTime, then: SystemTime) -> String {
    if now.duration_since(then).unwrap_or_default().as_secs() < 86_400 {
        return short_ago(now, then);
    }
    let ((y, m, d), (this, _, _)) = (civil(then), civil(now));
    let month = &MONTHS[(m - 1) as usize][..3];
    if y == this { format!("{d} {month}") } else { format!("{d} {month} {y}") }
}

/// The year, month (1–12) and day of `t` (UTC).
fn civil(t: SystemTime) -> (i64, i64, i64) {
    let days = (t.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs() / 86_400) as i64;
    // Days to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// The library's terse form: "now", "5m", "3h", "2d", "6w".
pub(super) fn short_ago(now: SystemTime, then: SystemTime) -> String {
    let s = now.duration_since(then).unwrap_or_default().as_secs();
    match s {
        0..60 => "now".into(),
        60..3600 => format!("{}m", s / 60),
        3600..86_400 => format!("{}h", s / 3600),
        86_400..1_209_600 => format!("{}d", s / 86_400),
        _ => format!("{}w", s / 604_800),
    }
}

