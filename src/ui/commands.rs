use super::*;

/// Homepage in the Help menu (user request: the NDR repository).
pub(super) const HOMEPAGE_URL: &str = "https://github.com/UzuCore/NDR";

const BACKGROUND_FIND_ROWS: usize = 16_384;

enum ListFindScope {
    Local(PathBuf),
    Remote(
        std::sync::Weak<Mutex<Box<dyn super::ftp_pane::PaneFs>>>,
        String,
    ),
    Archive(PathBuf, String),
}
impl ListFindScope {
    fn capture(pane: &Pane) -> Self {
        if let Some(remote) = &pane.remote {
            Self::Remote(Arc::downgrade(&remote.fs), remote.path.clone())
        } else if let Some(archive) = &pane.archive {
            Self::Archive(archive.file.clone(), archive.prefix.clone())
        } else {
            Self::Local(pane.path.clone())
        }
    }
    fn current(&self, pane: &Pane) -> bool {
        match self {
            Self::Local(path) => {
                pane.remote.is_none() && pane.archive.is_none() && &pane.path == path
            }
            Self::Remote(session, path) => pane
                .remote
                .as_ref()
                .is_some_and(|r| session.as_ptr() == Arc::as_ptr(&r.fs) && &r.path == path),
            Self::Archive(file, prefix) => {
                pane.remote.is_none()
                    && pane
                        .archive
                        .as_ref()
                        .is_some_and(|a| &a.file == file && &a.prefix == prefix)
            }
        }
    }
}

/// A large non-vault list search borrows the immutable row snapshot. Only the
/// result index crosses back to the UI, and only for the same live snapshot.
pub(super) struct PendingListFind {
    pane: usize,
    generation: u64,
    revision: u64,
    cursor: usize,
    tab: usize,
    scope: ListFindScope,
    rows: std::sync::Weak<Vec<Entry>>,
    text: String,
    typed_query: String,
    cancel: Arc<AtomicBool>,
    result: Receiver<Option<usize>>,
    next: bool,
}
impl Drop for PendingListFind {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
impl PendingListFind {
    fn current(&self, app: &App) -> bool {
        let pane = &app.panes[self.pane];
        self.pane == app.active
            && !pane.loading
            && pane.vault.is_none()
            && !pane.item_pressed
            && pane.tab == self.tab
            && self.scope.current(pane)
            && pane.generation == self.generation
            && pane.thumb_content_revision == self.revision
            && pane.cursor == self.cursor
            && app.typed_search[self.pane].query == self.typed_query
            && self.rows.as_ptr() == Arc::as_ptr(&pane.entries.0)
    }
}

impl App {
    /// Items of the original miSortBy (miSortByNone ... miSortByColor, separator, miSortDescend), checked by the current sort. Returns the chosen command.
    pub(super) fn sort_items(&mut self, ui: &mut egui::Ui, ko: bool) -> Option<String> {
        let i = self.active;
        let mut choices = super::skin_pane::MenuChoices::new(ui, "sort");
        let mode = self.settings.text(&App::side_key(i, "SortMode"), "Name");
        let shortcuts = self.shortcut_map();
        for (value, command, fallback) in [
            (
                "None",
                "sortNone",
                if ko { "정렬 안 함" } else { "No sort" },
            ),
            ("Name", "sortName", if ko { "이름순" } else { "By name" }),
            (
                "Extension",
                "sortExtension",
                if ko { "확장자순" } else { "By extension" },
            ),
            ("Size", "sortSize", if ko { "크기순" } else { "By size" }),
            (
                "Modified",
                "sortTime",
                if ko { "시간순" } else { "By time" },
            ),
            (
                "Attributes",
                "sortAttributes",
                if ko { "속성순" } else { "By attributes" },
            ),
            ("Color", "sortColor", if ko { "색상순" } else { "By color" }),
        ] {
            let key = menu_data::ORIGINAL_ACTIONS
                .iter()
                .find(|(_, action)| *action == command)
                .map(|(name, _)| format!("Menu.{name}"));
            let label = key
                .map(|key| self.language_pack.text(&key, fallback))
                .unwrap_or_else(|| fallback.into())
                .replace('&', "");
            let response = super::skin_pane::menu_check_button(
                ui,
                true,
                mode == value,
                true,
                egui::Button::new(label)
                    .shortcut_text(Self::menu_shortcut_text(command, &shortcuts)),
            );
            let hit = response.clicked() || self.take_item_letter(command, &response);
            choices.item(&response, format!("sort:{value}"), hit);
        }
        ui.separator();
        let descend = self.raw_menu(
            "miSortDescend",
            if ko {
                "&D. 내림차순"
            } else {
                "&D. Descend"
            },
        );
        let descending = self
            .settings
            .flag(&App::side_key(i, "SortDescending"), false);
        let response = super::skin_pane::menu_check_button(
            ui,
            true,
            descending,
            false,
            egui::Button::new(super::favorites_dialog::access_key(&descend).0)
                .shortcut_text(shortcuts.effective_menu_text("miSortDescend")),
        );
        let hit = response.clicked() || self.take_menu_letter(&descend, &response);
        choices.item(&response, "sortDescending".to_owned(), hit);
        choices.finish(ui)
    }

    /// Original pmSortPopup (0x437464): pmSort of the vertical bar sort button (bSort) copies the miSortBy items as they are (without submenus) and
    /// checks the active pane's sort type (GetSortType) and descending flag (GetSortDescend). Clicking runs the original item's OnClick (miSortByClick and so on).
    pub(super) fn original_sort_popup(&mut self, ui: &mut egui::Ui, ko: bool) {
        if let Some(command) = self.sort_items(ui, ko) {
            self.sort_command(&command);
        }
    }

    /// C# AddSortMenu / AddFolderSortMenu / AddGroupMenu: menus checked by the active pane settings.
    pub(super) fn sort_group_menus(&mut self, ui: &mut egui::Ui, ko: bool) {
        let mut chosen: Option<String> = None;
        // Original miSortBy ("&A. Sort by"): items miSortByNone ... miSortByColor, miSortDescend.
        let raw = self.raw_menu("miSortBy", if ko { "&A. 정렬" } else { "&A. Sort by" });
        self.access_submenu(ui, &raw, |app, ui| {
            chosen = app.sort_items(ui, ko);
        });
        if let Some(command) = chosen {
            self.sort_command(&command);
        }
    }
    pub(super) fn original_internal(&mut self, name: &str, ctx: &egui::Context) -> bool {
        // r62 internal commands: same table as C# ExecuteFunctionKeyMacroAsync (ndr::parity::internal_command).
        use ndr::parity::InternalCommand as C;
        match ndr::parity::internal_command(name) {
            C::None => {}
            C::Unknown => return false,
            C::CopyToOther { source, moving } => self.original_copy_to_other(source, moving, ctx),
            C::CopyActiveToOther { moving } => self.copy_to_other(self.active, moving, ctx),
            C::FindNext => self.find_next(),
            C::ExchangePath => {
                /* Original FUN_0043d5ec (shortcut command 0x23): the panes swap folders only when both are in local mode (0). */
                if self
                    .panes
                    .iter()
                    .all(|p| p.archive.is_none() && p.remote.is_none())
                {
                    let paths = self.panes.each_ref().map(|p| p.path.clone());
                    self.navigate(0, paths[1].clone(), true);
                    self.navigate(1, paths[0].clone(), true);
                }
            }
            C::ShowPathHistory => {
                /* Original case 0x24: WM_LBUTTONDOWN/UP to the history button (+0x324), so the menu opens under that ▼ button. */
                let at = ctx.data(|d| {
                    d.get_temp::<egui::Pos2>(egui::Id::new(("ndr-history-anchor", self.active)))
                });
                self.show_history_menu(self.active, at)
            }
            C::FocusAddressBar => {
                /* C# BeginAddressEdit(side) = original shortcut command 0x25 FUN_0048d3c8 (active pane). */
                self.begin_address_edit(self.active, ctx)
            }
            C::SelectAll { with_folders } => {
                let i = self.active;
                let folders = with_folders || self.settings.flag("SelectFolders", false);
                let pane = &mut self.panes[i];
                pane.selected = RowMarks::from_bounded_rows(
                    pane.entries.len(),
                    pane.entries.len(),
                    pane.entries
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| !e.drive && !e.is_parent() && (folders || !e.is_dir))
                        .map(|(j, _)| j),
                );
            }
            C::SelectCurrentAndMove => self.select_current_and_move(),
            C::SelectCurrent => self.toggle_focused_selection(),
            C::DeselectAll => self.panes[self.active].selected.clear(),
            C::CloseTab => self.dispatch("closeTab", ctx),
            C::Back => self.dispatch("back", ctx),
            C::Forward => self.dispatch("forward", ctx),
            C::NewTab => self.dispatch("newTab", ctx),
            C::FavoritesMenu => self.show_favorites_menu(),
            C::Menu(action) => self.dispatch(action, ctx),
        }
        true
    }
    /// C# CopyToOtherAsync / MoveToOtherAsync: ConfirmDragDrop asks the original TfMsgBox
    /// (TITLE_FILEOPERATION, MSG_TORIGHT / MSG_TOLEFT, MB_YESNO | MB_ICONQUESTION) when both panes are local folders.
    /// Original FUN_0042d518 (to the right) / FUN_0042d910 (to the left): the vertical bar copy buttons and shortcut command (FUN_00443f14), skin theme:
    /// nothing with a single pane. When both are local folders, always ask with TITLE_FILEOPERATION / MSG_TORIGHT or MSG_TOLEFT (%s = COPY or MOVE);
    /// local<->FTP uploads or downloads. The original did nothing when an archive location was involved; per user request NDR adds into or extracts from archives.
    pub(super) fn original_copy_to_other(
        &mut self,
        source: usize,
        moving: bool,
        ctx: &egui::Context,
    ) {
        if !self.dual {
            return;
        }
        if self.defer_list_command(
            source,
            super::keyboard::DeferredListAction::CopyOther {
                source,
                moving,
                confirm: true,
            },
            ctx,
        ) {
            return;
        }
        let target = 1 - source;
        if self.panes[source].archive.is_some() || self.panes[target].archive.is_some() {
            self.archive_route_to_other(source, moving);
            return;
        }
        if self.ftp_route_copy(source) {
            return;
        }
        let sources = self.panes[source].targets();
        if sources.is_empty() {
            return;
        }
        let destination = self.panes[target].path.clone();
        self.confirm_copy_to_other(source, sources, destination, moving);
    }
    fn confirm_copy_to_other(
        &mut self,
        source: usize,
        sources: Vec<PathBuf>,
        destination: PathBuf,
        moving: bool,
    ) {
        let verb = self.language_pack.text(
            if moving { "RES.MOVE" } else { "RES.COPY" },
            if moving { "Move" } else { "Copy" },
        );
        let message = if source == 0 {
            self.language_pack
                .text("RES.MSG_TORIGHT", "Do you want to %s to the right?")
        } else {
            self.language_pack
                .text("RES.MSG_TOLEFT", "Do you want to %s to the left?")
        }
        .replace("%s", &verb);
        let title = self
            .language_pack
            .text("RES.TITLE_FILEOPERATION", "File Operation");
        self.message_box(
            &title,
            "",
            &message,
            ndr::msgbox::MB_YESNO | ndr::msgbox::MB_ICONQUESTION,
            move |app, result, _| {
                if result == ndr::msgbox::IDYES {
                    app.transfer_from(
                        source,
                        sources,
                        destination,
                        moving,
                        super::file_operation::TransferKind::OtherPane,
                    );
                }
            },
        );
    }
    pub(super) fn copy_to_other(&mut self, source: usize, moving: bool, ctx: &egui::Context) {
        if self.defer_list_command(
            source,
            super::keyboard::DeferredListAction::CopyOther {
                source,
                moving,
                confirm: false,
            },
            ctx,
        ) {
            return;
        }
        if self.panes.iter().any(|pane| pane.vault.is_some()) {
            self.status = self.catalog(
                "NDR.UI_VAULT_CLIPBOARD_COPY",
                "암호화 폴더와의 복사·이동은 클립보드 붙여넣기를 이용하세요.",
                "Use clipboard paste to copy or move items to or from an encrypted folder.",
            );
            return;
        }
        // Original FUN_0042d518/FUN_0042d910: when one side is FTP, upload/download (a move becomes a copy).
        if self.ftp_route_copy(source) {
            return;
        }
        if self.archive_route_to_other(source, moving) {
            return;
        }
        let target = 1 - source;
        let sources = self.panes[source].targets();
        if sources.is_empty() {
            return;
        }
        let destination = self.panes[target].path.clone();
        let local = |p: &Pane| p.archive.is_none();
        if local(&self.panes[source])
            && local(&self.panes[target])
            && self.settings.flag("ConfirmDragDrop", true)
        {
            return self.confirm_copy_to_other(source, sources, destination, moving);
        }
        self.transfer_from(
            source,
            sources,
            destination,
            moving,
            super::file_operation::TransferKind::OtherPane,
        );
    }
    /// C# CopyPathToClipboard (original 0x43317c): items like FUN_00485bbc, Shift doubles every backslash,
    /// CRLF between lines, nothing copied without items, clipboard failures are silent.
    pub(super) fn copy_item_paths(&mut self, part: ndr::parity::PathPart, escape: bool) {
        if self.panes[self.active].remote.is_some() {
            return self.ftp_copy_paths(self.active, part);
        }
        let pane = &self.panes[self.active];
        let indices = ndr::parity::collect_ordered_items(
            pane.entries.len(),
            pane.selected.iter(),
            (!pane.loading).then_some(pane.cursor),
        );
        let archive_file = pane
            .archive
            .as_ref()
            .map(|a| a.file.to_string_lossy().into_owned());
        let working = self.command_directory(self.active);
        let strings: Vec<(String, String)> = indices
            .iter()
            .filter_map(|i| pane.entries.get(*i))
            .filter(|e| !e.is_parent())
            .map(|e| {
                (
                    if pane.vault.is_some() {
                        working.join(&e.name).to_string_lossy().into_owned()
                    } else {
                        e.path.to_string_lossy().into_owned()
                    },
                    e.name.clone(),
                )
            })
            .collect();
        let items: Vec<ndr::parity::ItemPath> = strings
            .iter()
            .map(|(path, name)| {
                if let Some(archive) = &archive_file {
                    ndr::parity::ItemPath::Archive {
                        archive,
                        key: path,
                        name,
                    }
                } else {
                    ndr::parity::ItemPath::Local(path)
                }
            })
            .collect();
        if let Some(text) = ndr::parity::copy_path_text(&items, part, escape) {
            let _ = (self.clipboard_writer)(&text);
        }
    }
    /// C# OriginalFindAsync (miFindClick 0x437b2c): TfGetText(TITLE_FIND, MSG_FIND, ""), clears the typed quick-search
    /// text, then FUN_00437828 substring search. The last find text is stored only on a hit.
    pub(super) fn original_find(&mut self, text: &str) {
        self.typed_search[self.active] = TypedSearch::default();
        self.find_in_active(text, false);
    }
    fn find_in_active(&mut self, text: &str, prefix: bool) {
        self.cancel_list_find();
        // This explicit command supersedes any earlier click on the list.
        self.panes[self.active].item_pressed = false;
        let pane = &self.panes[self.active];
        if pane.loading || (!prefix && text.is_empty()) {
            return;
        }
        if pane.entries.len() >= BACKGROUND_FIND_ROWS && pane.vault.is_none() {
            let rows = Arc::clone(&pane.entries.0);
            let generation = pane.generation;
            let revision = pane.thumb_content_revision;
            let cursor = pane.cursor;
            let weak = Arc::downgrade(&rows);
            let cancel = Arc::new(AtomicBool::new(false));
            let worker_cancel = Arc::clone(&cancel);
            let query = text.to_owned();
            let ctx = self.egui_ctx.clone();
            let (tx, rx) = mpsc::channel();
            let scope = ListFindScope::capture(pane);
            let tab = pane.tab;
            self.list_find_lane.submit(Box::new(move || {
                let result = ndr::parity::find_in_list_by_cancel(
                    &rows,
                    |e| e.name.as_str(),
                    Some(cursor),
                    &query,
                    prefix,
                    &worker_cancel,
                );
                drop(rows);
                if !worker_cancel.load(Ordering::Relaxed) {
                    let _ = tx.send(result);
                    ctx.request_repaint();
                }
            }));
            self.pending_list_find = Some(PendingListFind {
                pane: self.active,
                generation,
                revision,
                cursor,
                tab,
                scope,
                rows: weak,
                text: text.to_owned(),
                typed_query: self.typed_search[self.active].query.clone(),
                cancel,
                result: rx,
                next: false,
            });
            self.egui_ctx
                .request_repaint_after(Duration::from_millis(16));
            return;
        }
        let pane = &mut self.panes[self.active];
        if let Some(index) = ndr::parity::find_in_list_by(
            &pane.entries,
            |e| e.name.as_str(),
            Some(pane.cursor),
            text,
            prefix,
        ) {
            pane.cursor = index;
            // SetItemIndex also reveals the matched row, even when it is
            // the current cursor on a page scrolled out of view.
            pane.reveal = true;
            self.last_find = text.to_owned();
        }
    }

    pub(super) fn list_find_pending_for(&self, index: usize) -> bool {
        self.pending_list_find
            .as_ref()
            .is_some_and(|pending| pending.pane == index)
    }

    pub(super) fn cancel_list_find(&mut self) {
        self.pending_list_find = None;
        self.list_find_lane.cancel_pending();
    }
    pub(super) fn cancel_list_find_for(&mut self, index: usize) {
        if self
            .pending_list_find
            .as_ref()
            .is_some_and(|pending| pending.pane == index)
        {
            self.cancel_list_find();
        }
    }

    pub(super) fn poll_list_find(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.pending_list_find.take() else {
            return;
        };
        if !pending.current(self) {
            self.list_find_lane.cancel_pending();
            return;
        }
        if self.keyboard_blocked(ctx)
            || self.file_drag.is_some()
            || ctx.input(|i| i.pointer.any_down())
        {
            self.pending_list_find = Some(pending);
            ctx.request_repaint_after(Duration::from_millis(16));
            return;
        }
        let result = match pending.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                self.pending_list_find = Some(pending);
                ctx.request_repaint_after(Duration::from_millis(16));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => return,
        };
        if let Some(index) = result.filter(|&i| i < self.panes[pending.pane].entries.len()) {
            let pane = &mut self.panes[pending.pane];
            pane.cursor = index;
            pane.reveal = true;
            self.last_find.clone_from(&pending.text);
            ctx.request_repaint();
        }
        if pending.next {
            self.find_next();
        }
    }
    /// Pack localized menu titles into complete rows rather than shrinking
    /// fonts or hiding the final commands on compact logical displays.
    pub(super) fn menu_rows(&self, ctx: &egui::Context, width: f32) -> Vec<std::ops::Range<usize>> {
        let ko = self.language == "ko";
        let style = ctx.style();
        let font = egui::TextStyle::Button.resolve(&style);
        let gap = style.spacing.item_spacing.x + 6.0;
        let mut widths: Vec<f32> = menu_data::MENUS
            .iter()
            .map(|(key, kt, et, _)| {
                let title = self
                    .language_pack
                    .text(key, if ko { kt } else { et })
                    .trim()
                    .replace('&', "");
                ctx.fonts_mut(|f| {
                    f.layout_no_wrap(title, font.clone(), Color32::WHITE)
                        .size()
                        .x
                }) + gap
            })
            .collect();
        if self.update_available.is_some() {
            let label = self
                .language_pack
                .text(
                    "ToolButton.tbNewUpdateAvailable",
                    if ko { "? ????" } else { "New Update Available" },
                )
                .trim()
                .to_owned();
            widths.push(
                ctx.fonts_mut(|f| f.layout_no_wrap(label, font, Color32::WHITE).size().x) + gap,
            );
        }
        let mut rows = Vec::new();
        let mut start = 0;
        let mut used = 0.0;
        for (i, w) in widths.iter().enumerate() {
            if i > start && used + *w > width {
                rows.push(start..i);
                start = i;
                used = 0.0;
            }
            used += *w;
        }
        rows.push(start..widths.len());
        rows
    }

    #[cfg(test)]
    pub(super) fn menu(&mut self, ui: &mut egui::Ui) {
        let rows = self.menu_rows(ui.ctx(), ui.available_width());
        self.menu_with_rows(ui, rows);
    }

    /// Use the same measured rows for panel sizing and painting. Return
    /// the actual unoccupied right edge of the last row for quick find.
    pub(super) fn menu_with_rows(
        &mut self,
        ui: &mut egui::Ui,
        rows: Vec<std::ops::Range<usize>>,
    ) -> egui::Rect {
        let ko = self.language == "ko";
        let ctx = ui.ctx().clone();
        let access = self.menu_access.take();
        // The menu holds only original items (items the original hides stay hidden).
        let skin = self.current_skin();
        let shortcut_colors = skin
            .as_ref()
            .map(super::skin_pane::skin_menu_shortcut_colors);
        let bar_open_id = egui::Id::new("ndr-menubar-open");
        let bar_was_open = ui
            .data(|d| d.get_temp::<bool>(bar_open_id))
            .unwrap_or(false)
            && egui::Popup::is_any_open(&ctx);
        let mut any_open = false;
        let mut gap = egui::Rect::NOTHING;
        for row in rows {
            let includes_update = row.end > menu_data::MENUS.len();
            let mut bar = egui::MenuBar::new();
            if let Some((_, bar_style, popup_style)) =
                super::skin_pane::prepare_menu_style(&ctx, skin.as_ref())
            {
                bar = bar
                    .style(bar_style)
                    .config(egui::containers::menu::MenuConfig::new().style(popup_style));
            }
            let mut row_end = ui.min_rect().left();
            let row_rect = bar
                .ui(ui, |ui| {
                    // Original TfMain: menu buttons tbFile ... tbHelp (text " 파일(&F) ") and their DropdownMenu pmFile ... pmHelp.
                    for (title_key, ko_title, en_title, items) in menu_data::MENUS
                        [row.start.min(menu_data::MENUS.len())..row.end.min(menu_data::MENUS.len())]
                        .iter()
                    {
                        let raw_title = self
                            .language_pack
                            .raw(title_key)
                            .unwrap_or_else(|| (if ko { *ko_title } else { *en_title }).to_owned());
                        let title = self
                            .language_pack
                            .text(title_key, if ko { ko_title } else { en_title })
                            .trim()
                            .replace('&', "");
                        let opened = ui.menu_button(title, |ui| {
                            // Windows menu keyboard (original TToolBar menu buttons with pmFile ... pmHelp): a menu opened from the keyboard (Alt+letter) highlights
                            // its first row; ↑/↓ move the highlight over every shown row (greyed rows too, wrapping); Enter runs the highlighted command when it is
                            // enabled. Previously nothing was highlighted and Enter and the arrows did nothing.
                            let row_id = egui::Id::new(("ndr-menu-row", *title_key));
                            let count_id = egui::Id::new(("ndr-menu-rows", *title_key));
                            let mut highlight = ui.data(|d| d.get_temp::<usize>(row_id));
                            if ui
                                .data_mut(|d| {
                                    d.remove_temp::<bool>(egui::Id::new((
                                        "ndr-menu-focus-first",
                                        *title_key,
                                    )))
                                })
                                .unwrap_or(false)
                            {
                                highlight = Some(0);
                            }
                            // C# UpdateArchiveMenuItems (when the archive menu opens): enable or hide items by the selected archive and the current archive.
                            let mut archive_state = self.archive_menu_state();
                            archive_state.original = true;
                            let shortcuts = self.shortcut_map();
                            // Separators only when visible items are on both sides (so hidden items leave no doubled or trailing separator).
                            let (mut shown, mut pending) = (false, false);
                            // While a submenu is open, typed letters go to that submenu's items.
                            let sub_open = Self::submenu_open(ui);
                            let rows_last = ui.data(|d| d.get_temp::<usize>(count_id)).unwrap_or(0);
                            // Enter is not consumed: when an access letter has put the egui focus on an item, egui clicks that item; otherwise the highlighted
                            // command runs after the rows are drawn.
                            let (down, up, enter_key) = if sub_open {
                                (false, false, false)
                            } else {
                                ui.input_mut(|i| {
                                    (
                                        i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                                        i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                                        i.key_pressed(egui::Key::Enter),
                                    )
                                })
                            };
                            let (mut any_focus, mut highlighted_command) = (false, None);
                            if rows_last > 0 {
                                if down {
                                    highlight = Some(highlight.map_or(0, |h| (h + 1) % rows_last));
                                } else if up {
                                    highlight = Some(highlight.map_or(rows_last - 1, |h| {
                                        (h + rows_last - 1) % rows_last
                                    }));
                                }
                            }
                            // Access letters move the egui focus between items sharing a letter (menu_target); the arrows take over from there, so drop that focus.
                            if down || up {
                                ui.memory_mut(|m| {
                                    if let Some(focused) = m.focused() {
                                        m.surrender_focus(focused);
                                    }
                                });
                            }
                            let mut row = 0usize;
                            let mut gap = super::skin_pane::MenuGap::new(ui, *title_key);
                            let mut commands = Vec::new();
                            let mut chosen_command = None;
                            // Paint the normal shortcut column behind the menu rows so
                            // each row's highlight also covers its shortcut.
                            let column_slot =
                                shortcut_colors.map(|_| ui.painter().add(egui::Shape::Noop));
                            let mut widest = 0.0f32;
                            // Original MenuMeasureItem (0x42df68): item width = text + 0x20 + shortcut column (widest shortcut + 0xe). Each row reserves that menu's widest
                            // shortcut text plus two blanks transparently so the name text does not run into the shortcut column background.
                            let font = egui::TextStyle::Button.resolve(ui.style());
                            let reserve = items
                                .iter()
                                .map(|(id, _, _)| Self::menu_shortcut_text(id, &shortcuts))
                                .max_by(|a, b| {
                                    let w = |s: &str| {
                                        ui.fonts_mut(|f| {
                                            f.layout_no_wrap(
                                                s.to_owned(),
                                                font.clone(),
                                                Color32::WHITE,
                                            )
                                            .size()
                                            .x
                                        })
                                    };
                                    w(a).total_cmp(&w(b))
                                })
                                .unwrap_or_default();
                            let reserve = format!("{reserve}    ");
                            for (id, ko_label, en_label) in *items {
                                if *id == "-" {
                                    pending = shown;
                                    continue;
                                }
                                let (visible, enabled) = archive_state.item(id);
                                if !visible
                                    || Self::csharp_only_menu_item(id)
                                    || menu_data::ORIGINAL_HIDDEN.contains(id)
                                {
                                    continue;
                                }
                                if pending {
                                    ui.separator();
                                    pending = false;
                                }
                                shown = true;
                                if let Some(submenu) = id.strip_prefix('@') {
                                    let start = ui.cursor().top();
                                    if enabled {
                                        self.original_submenu(submenu, ui, &ctx, ko);
                                    } else {
                                        // Render the disabled row without registering
                                        // an access key or creating a child popup.
                                        let raw = if submenu == "checksum" {
                                            self.raw_menu("miChecksum", "Checksum")
                                        } else {
                                            submenu.to_owned()
                                        };
                                        ui.add_enabled(
                                            false,
                                            egui::Button::new(
                                                super::favorites_dialog::access_key(&raw).0,
                                            )
                                            .right_text(
                                                egui::containers::menu::SubMenuButton::RIGHT_ARROW,
                                            ),
                                        );
                                    }
                                    gap.block(egui::Rect::from_min_max(
                                        egui::pos2(ui.min_rect().left(), start),
                                        egui::pos2(
                                            ui.min_rect().right(),
                                            ui.cursor().top() - ui.spacing().item_spacing.y,
                                        ),
                                    ));
                                    row += 1;
                                    continue;
                                }
                                // Original miLanguage and miSkin are submenus (FUN_00441830, FUN_0043e580).
                                if *id == "language" || *id == "theme" {
                                    let start = ui.cursor().top();
                                    self.original_submenu(
                                        if *id == "language" {
                                            "language"
                                        } else {
                                            "skin"
                                        },
                                        ui,
                                        &ctx,
                                        ko,
                                    );
                                    gap.block(egui::Rect::from_min_max(
                                        egui::pos2(ui.min_rect().left(), start),
                                        egui::pos2(
                                            ui.min_rect().right(),
                                            ui.cursor().top() - ui.spacing().item_spacing.y,
                                        ),
                                    ));
                                    row += 1;
                                    continue;
                                }
                                let label =
                                    self.menu_label(id, if ko { ko_label } else { en_label });
                                // Original pmViewPopup: toggles and view styles are checkable items.
                                let shortcut = Self::menu_shortcut_text(id, &shortcuts);
                                // Original MenuDrawItem: checkable items draw like ordinary items with a CHECK image on the left when checked (radio items like view style use RCHECK).
                                let button = if shortcut_colors.is_some() {
                                    egui::Button::new(label).shortcut_text(
                                        RichText::new(reserve.clone()).color(Color32::TRANSPARENT),
                                    )
                                } else {
                                    egui::Button::new(label).shortcut_text(shortcut.clone())
                                };
                                let selected = highlight == Some(row);
                                let button = button.selected(selected);
                                let response = match self.menu_checked(id) {
                                    Some(checked) => super::skin_pane::menu_check_button(
                                        ui,
                                        enabled,
                                        checked,
                                        Self::radio_menu_item(id),
                                        button,
                                    ),
                                    None => ui.add_enabled(enabled, button),
                                };
                                let key = egui::Id::new(*id);
                                gap.row(&response, key, enabled);
                                if enabled {
                                    commands.push((key, *id));
                                }
                                // A moving mouse takes the keyboard highlight too (Windows menus share one highlighted row); a resting pointer does not.
                                if response.hovered()
                                    && ui.input(|i| i.pointer.delta() != egui::Vec2::ZERO)
                                {
                                    highlight = Some(row);
                                }
                                any_focus |= response.has_focus();
                                if enabled && highlight == Some(row) {
                                    highlighted_command = Some(*id);
                                }
                                row += 1;
                                if let Some(colors) = shortcut_colors {
                                    let emphasized =
                                        selected || response.hovered() || response.has_focus();
                                    // The shortcut column is painted manually in the
                                    // original skin. Disabled rows must be dim there too.
                                    let colors = if enabled {
                                        colors
                                    } else {
                                        (
                                            colors.0,
                                            colors.1.gamma_multiply(0.5),
                                            colors.2.gamma_multiply(0.5),
                                        )
                                    };
                                    widest = widest.max(super::skin_pane::paint_menu_shortcut(
                                        ui,
                                        response.rect,
                                        &shortcut,
                                        colors,
                                        enabled && emphasized,
                                    ));
                                }
                                let letter_hit = !sub_open && enabled && {
                                    let letter = self.menu_access_letter(id);
                                    self.menu_target(letter, &response)
                                };
                                if enabled && (response.clicked() || letter_hit) {
                                    chosen_command = Some(*id);
                                }
                            }
                            if any_focus {
                                highlight = None;
                            } else if chosen_command.is_none() && enter_key {
                                chosen_command = highlighted_command;
                            }
                            if let Some(id) = gap.finish(ui, !sub_open, chosen_command.is_some()) {
                                chosen_command = commands
                                    .into_iter()
                                    .find(|(key, _)| *key == id)
                                    .map(|(_, command)| command);
                            }
                            if let Some(id) = chosen_command {
                                Self::drop_menu_keys(ui);
                                self.menu_letter = None;
                                self.dispatch(id, &ctx);
                                ui.close();
                            }
                            ui.data_mut(|d| {
                                d.insert_temp(count_id, row);
                                match highlight {
                                    Some(h) => d.insert_temp(row_id, h),
                                    None => d.remove::<usize>(row_id),
                                }
                            });
                            if let (Some(slot), Some(colors)) = (column_slot, shortcut_colors) {
                                super::skin_pane::fill_menu_shortcut_column(
                                    ui, slot, widest, colors,
                                );
                            }
                        });
                        let letter = super::favorites_dialog::access_key(&raw_title)
                            .1
                            .map(|c| c.to_ascii_lowercase());
                        if access.is_some() && letter == access {
                            egui::Popup::open_id(
                                &ctx,
                                egui::Popup::default_response_id(&opened.response),
                            );
                            ctx.data_mut(|d| {
                                d.insert_temp(
                                    egui::Id::new(("ndr-menu-focus-first", *title_key)),
                                    true,
                                )
                            });
                            ctx.request_repaint();
                        }
                        // Windows menu bar (original TToolBar menu buttons): while one menu is open, hovering another menu title switches to that menu.
                        row_end = row_end.max(opened.response.rect.right());
                        let popup_id = egui::Popup::default_response_id(&opened.response);
                        if opened.inner.is_some() {
                            any_open = true;
                        } else {
                            // A closed menu forgets its keyboard highlight (a menu opened by the mouse starts with none).
                            ctx.data_mut(|d| {
                                d.remove::<usize>(egui::Id::new(("ndr-menu-row", *title_key)))
                            });
                            if bar_was_open && opened.response.hovered() {
                                egui::Popup::open_id(&ctx, popup_id);
                                any_open = true;
                                ctx.request_repaint();
                            }
                        }
                    }
                    // Original tbNewUpdateAvailable: only show the additional text for a new version.
                    if let Some(url) = self.update_available.clone().filter(|_| includes_update) {
                        let label = self
                            .language_pack
                            .text(
                                "ToolButton.tbNewUpdateAvailable",
                                if ko {
                                    "새 업데이트"
                                } else {
                                    "New Update Available"
                                },
                            )
                            .trim()
                            .to_owned();
                        let update_button = ui.button(label);
                        row_end = row_end.max(update_button.rect.right());
                        if update_button.clicked() {
                            if url.starts_with(
                                "https://github.com/UzuCore/NDR/releases/download/build-",
                            ) {
                                self.start_update_check(false);
                            } else {
                                let _ = (self.shell_runner)(Path::new(&url), "", Path::new(""));
                            }
                        }
                    }
                })
                .response
                .rect;
            gap = egui::Rect::from_min_max(
                egui::pos2(row_end + 8.0, row_rect.top()),
                egui::pos2(row_rect.right() - 6.0, row_rect.bottom()),
            );
        }
        ui.data_mut(|d| d.insert_temp(bar_open_id, any_open));
        gap
    }

    /// Original item name of a menu command (MENU_CAPTIONS, else ORIGINAL_ACTIONS). None for commands only in the C# version.
    pub(super) fn original_menu_name(id: &str) -> Option<&'static str> {
        menu_data::MENU_CAPTIONS
            .iter()
            .find(|(command, _)| *command == id)
            .map(|(_, name)| *name)
            .or_else(|| {
                menu_data::ORIGINAL_ACTIONS
                    .iter()
                    .find(|(_, action)| *action == id)
                    .map(|(name, _)| *name)
            })
    }

    /// Menu commands not in the original menu (only in the C# version). Submenus ("@...") exist in the original.
    pub(super) fn csharp_only_menu_item(id: &str) -> bool {
        id != "newVault"
            && id != "vaultCompact"
            && !id.starts_with('@')
            && Self::original_menu_name(id).is_none()
    }

    /// Menu item text: the Menu.* text of the original item name, else the C# version text. & is removed.
    pub(super) fn menu_label(&self, id: &str, fallback: &str) -> String {
        if id == "vaultCompact" {
            return self.catalog(
                "NDR.UI_VAULT_COMPACT_MENU",
                "암호화 폴더 안전 정리...",
                "Compact Encrypted Folder...",
            );
        }
        if id == "newVault" {
            let label = self.language_pack.text("NDRVault.MenuCreate", fallback);
            return format!("K. {}", label.replace('&', ""));
        }
        Self::original_menu_name(id)
            .map(|name| self.language_pack.text(&format!("Menu.{name}"), fallback))
            .unwrap_or_else(|| fallback.into())
            .replace('&', "")
    }

    /// Access letter of a menu item (q in the original text "&Q. Open"). None without original text (C# version items).
    pub(super) fn menu_access_letter(&self, id: &str) -> Option<char> {
        if id == "newVault" {
            return Some('k');
        }
        let raw = self
            .language_pack
            .raw(&format!("Menu.{}", Self::original_menu_name(id)?))?;
        super::favorites_dialog::access_key(&raw)
            .1
            .map(|c| c.to_ascii_lowercase())
    }

    /// Original Menu.<name> text (with &), else fallback.
    pub(super) fn raw_menu(&self, name: &str, fallback: &str) -> String {
        self.language_pack
            .raw(&format!("Menu.{name}"))
            .unwrap_or_else(|| fallback.to_owned())
    }

    /// True when the letter typed while the menu is open is the access letter of this original text (with &). Consumes the letter. `response` = the item (to move between items sharing a letter).
    pub(super) fn take_menu_letter(&mut self, raw: &str, response: &egui::Response) -> bool {
        let letter = super::favorites_dialog::access_key(raw)
            .1
            .map(|c| c.to_ascii_lowercase());
        self.menu_target(letter, response)
    }

    /// Matches the typed letter against the access letter (menu_access_letter) of a menu command item. Consumes the letter on a match.
    pub(super) fn take_item_letter(&mut self, id: &str, response: &egui::Response) -> bool {
        let letter = self.menu_access_letter(id);
        self.menu_target(letter, response)
    }

    /// One menu item that can take letters: adds it to this frame's list (with several items on one letter, keyboard only moves the selection),
    /// focuses it when the focus request is this item, and consumes the typed letter and returns true when it is this item's letter.
    pub(super) fn menu_target(&mut self, letter: Option<char>, response: &egui::Response) -> bool {
        let hit = self.note_menu_target(letter, response);
        if hit {
            self.menu_letter = None;
        }
        hit
    }

    /// Like menu_target without consuming the letter (for menus drawn with &self): adds to the list, focuses, and only reports whether the typed letter matches.
    pub(super) fn note_menu_target(&self, letter: Option<char>, response: &egui::Response) -> bool {
        let Some(letter) = letter else { return false };
        self.menu_targets.borrow_mut().push((letter, response.id));
        if self.menu_focus.get() == Some(response.id) {
            response.request_focus();
            self.menu_focus.set(None);
        }
        self.menu_letter == Some(letter)
    }

    /// Original submenu item (sub-items of a TMenuItem, e.g. "&H. Checksum"). While the menu is open and no other submenu is open,
    /// typing this name's access letter opens the submenu like a Windows menu (egui MenuState.open_item). While the submenu is open
    /// its items take the letters (take_menu_letter / take_item_letter).
    pub(super) fn access_submenu(
        &mut self,
        ui: &mut egui::Ui,
        raw_title: &str,
        add: impl FnOnce(&mut Self, &mut egui::Ui),
    ) {
        use egui::containers::menu::{MenuState, SubMenu, SubMenuButton};
        let id = SubMenu::id_from_widget_id(ui.next_auto_id());
        let another_open = MenuState::from_ui(ui, |state, _| {
            state.open_item.is_some_and(|open| open != id)
        });
        let level_active = !Self::submenu_open(ui);
        let letter = super::favorites_dialog::access_key(raw_title)
            .1
            .map(|c| c.to_ascii_lowercase());
        if !another_open && letter.is_some() && self.menu_letter == letter {
            self.menu_letter = None;
            // MenuState resets a submenu that was never drawn to closed, so mark it as drawn.
            MenuState::mark_shown(ui.ctx(), id);
            MenuState::from_ui(ui, |state, _| state.open_item = Some(id));
            ui.ctx().request_repaint();
        }
        let title = super::favorites_dialog::access_key(raw_title).0;
        let (response, _) = SubMenuButton::new(title).ui(ui, |ui| add(self, ui));
        // Submenu names are also targets for moving between items sharing a letter (C = function key bar and columns in the original View menu).
        if level_active {
            self.menu_target(letter, &response);
        }
    }

    /// Whether a submenu is open in the current menu (then parent-level items do not take typed letters).
    pub(super) fn submenu_open(ui: &egui::Ui) -> bool {
        egui::containers::menu::MenuState::from_ui(ui, |state, _| state.open_item.is_some())
    }

    /// A menu item has run from the keyboard or the mouse: this frame's key presses and typed text belong to the menu, so they are removed before
    /// the window the command opens reads them. Previously the Enter (or the access letter) that picked the item also reached that window: Enter
    /// pressed its OK (FTP quick connect closed at once, the FTP download destination box picked its first row).
    pub(super) fn drop_menu_keys(ui: &egui::Ui) {
        ui.input_mut(|i| {
            i.events.retain(|e| {
                !matches!(
                    e,
                    egui::Event::Key { pressed: true, .. } | egui::Event::Text(_)
                )
            })
        });
    }

    /// Items with RadioItem = True in the original TfMain DFM (miListStyleAuto, Names, Details, Thumbs). Checked items use RCHECK instead of CHECK.
    pub(super) fn radio_menu_item(command: &str) -> bool {
        matches!(
            command,
            "viewAuto" | "viewDetails" | "viewNames" | "viewThumbnails"
        )
    }

    /// Shortcut text at the right of an original menu item (TMenuItem.ShortCut, as changed by shortcut.ini, via Delphi ShortCutToText). Empty when none.
    pub(super) fn menu_shortcut_text(id: &str, shortcuts: &compat::ShortcutMap) -> String {
        Self::original_menu_name(id)
            .map(|name| shortcuts.effective_menu_text(name))
            .unwrap_or_default()
    }

    /// Submenus of the original menu: checksum (miChecksum), work folders (miSetWorkFolder, miGoToWorkFolder), view style (miListStyle),
    /// columns (miColumn), sort (miSortBy, including the C# folder sort and grouping), filter (miFilter).
    fn original_submenu(&mut self, name: &str, ui: &mut egui::Ui, ctx: &egui::Context, ko: bool) {
        let shortcuts = self.shortcut_map();
        match name {
            "workFolders" => self.work_folder_menus(ui, ctx),
            "skin" => {
                // Original FUN_0043e580: one item per folder under skin\, the current skin checked. Clicking runs FUN_0043e510 (apply that skin).
                let raw = self.raw_menu("miSkin", if ko { "&N. 스킨" } else { "&N. Skin" });
                let names = self.skin_names();
                let saved = self.settings.text("Theme", ndr::styles::DEFAULT_THEME);
                let current = ndr::styles::canonical_theme_name(&saved);
                let mut chosen = None;
                self.access_submenu(ui, &raw, |_, ui| {
                    let mut choices = super::skin_pane::MenuChoices::new(ui, "skin");
                    for name in &names {
                        let response = super::skin_pane::menu_check_button(
                            ui,
                            true,
                            name.eq_ignore_ascii_case(current),
                            true,
                            egui::Button::new(*name),
                        );
                        choices.item(&response, *name, response.clicked());
                    }
                    chosen = choices.finish(ui);
                });
                if let Some(name) = chosen {
                    self.apply_theme(name);
                }
            }
            "toolbarDesign" => {
                let title = self
                    .language_pack
                    .text("NDR.UI_SETTINGS_TOOLBAR_ICON_SET", "Toolbar");
                let saved = self
                    .settings
                    .text_ref("ToolbarIconSet", ndr::commands::DEFAULT_TOOLBAR_ICON_SET);
                let current = ndr::commands::toolbar_icon_set_id(saved).unwrap_or(1);
                let mut chosen = None;
                let mut chosen_size = None;
                let size_title = self.language_pack.text("NDR.UI_TOOLBAR_ICON_SIZE", "Size");
                let size = self.settings.toolbar_icon_size();
                self.access_submenu(ui, &title, |app, ui| {
                    app.access_submenu(ui, &size_title, |_, ui| {
                        let mut choices = super::skin_pane::MenuChoices::new(ui, "toolbar-size");
                        for value in [16, 24, 32] {
                            let response = super::skin_pane::menu_check_button(
                                ui,
                                true,
                                size == value,
                                true,
                                egui::Button::new(format!("{value}px")),
                            );
                            choices.item(&response, value, response.clicked());
                        }
                        chosen_size = choices.finish(ui);
                    });
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .id_salt("ndr-toolbar-design-menu")
                        .max_height((ctx.content_rect().height() * 0.65).clamp(100.0, 440.0))
                        .auto_shrink([true, true])
                        .show(ui, |ui| {
                            let mut choices =
                                super::skin_pane::MenuChoices::new(ui, "toolbar-design");
                            for (index, name) in
                                ndr::commands::TOOLBAR_ICON_SET_NAMES.iter().enumerate()
                            {
                                let id = (index + 1) as u8;
                                let label = format!("{id:02}. {name}");
                                let response = super::skin_pane::menu_check_button(
                                    ui,
                                    true,
                                    current == id,
                                    true,
                                    egui::Button::new(label),
                                );
                                choices.item(&response, format!("{id:02}"), response.clicked());
                            }
                            chosen = choices.finish(ui);
                        });
                });
                if let Some(value) = chosen {
                    self.apply_toolbar_icon_set(&value, ctx);
                }
                if let Some(size) = chosen_size {
                    self.apply_toolbar_icon_size(size, ctx);
                }
            }
            "language" => {
                // Original FUN_00441830: one item per language (current language checked), then N23 ("-") and miMoreLanguages (FUN_00445b88: xiles.app/languages).
                let raw = self.raw_menu(
                    "miLanguage",
                    if ko { "&O. 언어" } else { "&O. UI Language" },
                );
                let languages = super::settings_window::available_languages(&self.resources);
                let current = self.language.clone();
                let more = self.raw_menu(
                    "miMoreLanguages",
                    if ko {
                        "&M. 다른 언어..."
                    } else {
                        "&M. More Languages..."
                    },
                );
                let mut chosen = None;
                let mut open_more = false;
                self.access_submenu(ui, &raw, |app, ui| {
                    let mut choices = super::skin_pane::MenuChoices::new(ui, "language");
                    egui::ScrollArea::vertical()
                        .id_salt("ndr-language-menu")
                        .max_height(340.0)
                        .auto_shrink([true, true])
                        .show(ui, |ui| {
                            for (code, name) in &languages {
                                let selected = code.eq_ignore_ascii_case(&current);
                                let button = egui::Button::new(name.as_str());
                                let response = super::skin_pane::menu_check_button(
                                    ui, true, selected, true, button,
                                );
                                choices.item(&response, Some(code.clone()), response.clicked());
                            }
                        });
                    ui.separator();
                    let response = ui.add(
                        egui::Button::new(super::favorites_dialog::access_key(&more).0)
                            .shortcut_text(shortcuts.effective_menu_text("miMoreLanguages")),
                    );
                    let hit = response.clicked() || app.take_menu_letter(&more, &response);
                    choices.item(&response, None, hit);
                    if let Some(value) = choices.finish(ui) {
                        open_more = value.is_none();
                        chosen = value;
                    }
                });
                if let Some(code) = chosen {
                    self.apply_language(&code);
                }
                if open_more {
                    self.dispatch("moreLanguages", ctx);
                }
            }
            "ftpSites" => {
                // Original miFTPConnect: site rows built by FUN_00440734 ("&1. name" ...), N18 ("-"), miFTPManageSites.
                let raw = self.raw_menu(
                    "miFTPConnect",
                    if ko {
                        "&C. FTP 연결하기"
                    } else {
                        "&C. FTP Connect"
                    },
                );
                let items = self.ftp_site_items();
                let mut chosen = None;
                self.access_submenu(ui, &raw, |app, ui| {
                    let mut choices = super::skin_pane::MenuChoices::new(ui, "ftp-sites");
                    for (index, caption) in &items {
                        let response = ui.button(super::favorites_dialog::access_key(caption).0);
                        let hit = response.clicked() || app.take_menu_letter(caption, &response);
                        choices.item(&response, format!("ftpConnect:{index}"), hit);
                    }
                    ui.separator();
                    let manage = app.raw_menu(
                        "miFTPManageSites",
                        if ko {
                            "&Z. FTP 사이트 관리..."
                        } else {
                            "&Z. FTP Site Manager..."
                        },
                    );
                    let response = ui.add(
                        egui::Button::new(super::favorites_dialog::access_key(&manage).0)
                            .shortcut_text(shortcuts.effective_menu_text("miFTPManageSites")),
                    );
                    let hit = response.clicked() || app.take_menu_letter(&manage, &response);
                    choices.item(&response, "sites".to_owned(), hit);
                    chosen = choices.finish(ui);
                });
                if let Some(id) = chosen {
                    self.dispatch(&id, ctx);
                }
            }
            "columns" => self.column_menu(ui, ctx),
            "sort" => self.sort_group_menus(ui, ko),
            "listStyle" => {
                let raw = self.raw_menu(
                    "miListStyle",
                    if ko {
                        "&S. 보기 방식"
                    } else {
                        "&S. List Style"
                    },
                );
                let mut chosen = None;
                self.access_submenu(ui, &raw, |app, ui| {
                    let mut choices = super::skin_pane::MenuChoices::new(ui, "list-style");
                    for (id, ko_label, en_label) in [
                        ("viewAuto", "Auto List", "Auto List"),
                        ("viewNames", "이름 목록", "Names"),
                        ("viewDetails", "상세 목록", "Details"),
                        ("viewThumbnails", "미리 보기 목록", "Thumbnails"),
                    ] {
                        let label = app.menu_label(id, if ko { ko_label } else { en_label });
                        let response = super::skin_pane::menu_check_button(
                            ui,
                            true,
                            app.menu_checked(id).unwrap_or(false),
                            true,
                            egui::Button::new(label)
                                .shortcut_text(Self::menu_shortcut_text(id, &shortcuts)),
                        );
                        let hit = response.clicked() || app.take_item_letter(id, &response);
                        choices.item(&response, id, hit);
                    }
                    chosen = choices.finish(ui);
                });
                if let Some(id) = chosen {
                    self.dispatch(id, ctx);
                }
            }
            _ => {
                let raw = self.raw_menu("miFilter", if ko { "&F. 필터" } else { "&F. Filter" });
                let mut chosen = false;
                self.access_submenu(ui, &raw, |app, ui| {
                    let response = ui.add(
                        egui::Button::new(
                            app.menu_label("filter", if ko { "폴더 필터…" } else { "Custom..." }),
                        )
                        .shortcut_text(Self::menu_shortcut_text("filter", &shortcuts)),
                    );
                    if response.clicked() || app.take_item_letter("filter", &response) {
                        chosen = true;
                        ui.close();
                    }
                });
                if chosen {
                    self.dispatch("filter", ctx);
                }
            }
        }
    }
    pub(super) fn dispatch(&mut self, id: &str, ctx: &egui::Context) {
        // A pending navigation still exposes the old committed path. Check
        // before reading or clearing any clipboard state, including archive
        // and Vault clipboard routes. A same-folder refresh remains usable.
        if matches!(id, "paste" | "contextPaste")
            && (self.panes[self.active].pending_local_navigation.is_some()
                || self
                    .navigation_auth_pending
                    .iter()
                    .any(|(pane, generation, _)| {
                        *pane == self.active && *generation == self.panes[self.active].generation
                    }))
        {
            self.status = self.language_pack.text(
                "NDR.OP_JOB_FINISH_FIRST",
                "Finish the current operation first.",
            );
            return;
        }
        if self.shortcut_routing
            && self.panes[self.active].loading
            && super::keyboard::selection_command(id)
            && self.defer_list_command(
                self.active,
                super::keyboard::DeferredListAction::Dispatch(id.to_owned()),
                ctx,
            )
        {
            return;
        }
        if matches!(
            id,
            "copyToOther" | "moveToOther" | "contextCopyTo" | "contextMoveTo"
        ) && self.panes.iter().any(|pane| pane.vault.is_some())
        {
            let source = self.active;
            let target = 1 - source;
            let moving = id.contains("move") || id.contains("Move");
            if self.panes[source].vault.is_some() && self.panes[target].vault.is_some() {
                return self.vault_transfer_between_panes(source, target, moving);
            }
            if self.panes[target].vault.is_some()
                && self.panes[source].vault.is_none()
                && self.panes[source].archive.is_none()
                && self.panes[source].remote.is_none()
            {
                let sources = self.panes[source].targets();
                return self.vault_transfer_from_local(source, target, sources, moving);
            }
            if self.panes[source].vault.is_some() {
                return self.vault_export_to_other(source, moving);
            }
            self.status = self.catalog(
                "NDR.UI_VAULT_COPY_COMBINATION",
                "이 조합의 암호화 폴더 복사 작업은 지원하지 않습니다.",
                "This encrypted-folder copy combination is not supported.",
            );
            return;
        }
        if self.panes[self.active].vault.is_some() {
            match id {
                "vaultCompact" => return self.vault_compact_confirm(),
                "newFolder" => return self.vault_new_item(true),
                "newEmpty" => return self.vault_new_item(false),
                "rename" | "contextRename" => return self.vault_rename_item(),
                "deleteRecycle" | "deletePermanent" | "contextDelete" | "deleteToolbar" => {
                    return self.vault_remove_items();
                }
                "paste" | "contextPaste" => return self.vault_paste_files(),
                "copy" | "contextCopy" => return self.vault_copy_selection(false),
                "cut" | "contextCut" => return self.vault_copy_selection(true),
                "copyToFolder" => return self.vault_transfer_inside(false),
                "moveToFolder" => return self.vault_transfer_inside(true),
                "open" | "textView" | "textEdit" | "contextView" | "contextEdit" => {
                    return self.open_current();
                }
                "goParent" => return self.parent(),
                "refresh" => return self.refresh_explicit(self.active),
                // These commands operate on pane rows/marks or the UI, not
                // physical entry paths. The exact same keyboard shortcuts
                // must continue to work after authenticating a vault.
                "select"
                | "selectAll"
                | "invertSelection"
                | "advancedSelect"
                | "advancedDeselect"
                | "selectSameName"
                | "selectSameExt"
                | "restoreSelection"
                | "toggleDual"
                | "viewAuto"
                | "viewDetails"
                | "viewNames"
                | "viewThumbnails"
                | "toggleHidden"
                | "toggleFolderInfoBar"
                | "toggleFileInfoBar"
                | "toggleExtensionInfoBar"
                | "toggleFolderTree"
                | "toggleFolders"
                | "toggleToolBar"
                | "toggleFunctionBar"
                | "toggleVerticalBar"
                | "toggleDriveButtons"
                | "options"
                | "shortcuts"
                | "exit"
                | "back"
                | "forward"
                | "historyBack"
                | "historyForward"
                | "goRoot"
                | "goLastDestination"
                | "find"
                | "findNext"
                | "search"
                | "newTab"
                | "closeTab"
                | "openInNewTab"
                | "desktop"
                | "documents"
                | "pictures"
                | "music"
                | "videos"
                | "downloads"
                | "about"
                | "help"
                | "homepage"
                | "showInfo"
                | "filter" => (),
                // File-based commands require the authenticated virtual
                // drive, not a pseudo path beneath the physical .ndr file.
                "advancedRename"
                | "batchRename"
                | "extractSelected"
                | "extractCurrent"
                | "extractNewFolder"
                | "extractAuto"
                | "extractEach"
                | "extractToolbar"
                | "contextAutoExtract"
                | "compressEach"
                | "archiveAdd"
                | "archiveMove"
                | "contextArchiveAdd"
                | "createArchive"
                | "createZip"
                | "checksum"
                | "archiveProperties"
                | "properties"
                | "attributes"
                | "contextAttributes"
                | "copyFullPath"
                | "copyPathOnly"
                | "copyName"
                | "copyFolder"
                | "explorerMenu"
                | "openAll"
                | "description"
                | "contextDescription"
                | "clearDescriptions"
                | "calculateFolderSize"
                | "saveList"
                | "split"
                | "join"
                | "merge"
                | "openWith"
                | "openWithParameters"
                | "command"
                | "shortcut" => {
                    if !self.vault_has_filesystem(self.active) {
                        self.status = self.vault_status(
                            "암호화 파일 작업을 위해 WinFsp 가상 드라이브가 필요합니다. 드라이브 연결 상태를 확인해 주세요.",
                            "Connect the unlocked encrypted folder through WinFsp to use this command.");
                        return;
                    }
                }
                _ if id.starts_with("sort:") || id.starts_with("folderSort:") => (),
                _ if id.starts_with("checksum:") && self.vault_has_filesystem(self.active) => (),
                _ => {
                    // A valid unlocked WinFsp directory is a regular writable
                    // Windows filesystem to every standard NDR command. Do
                    // not introduce another per-command whitelist: those
                    // blocks break custom keyboard shortcuts and menus.
                    // Without a mount, retain the safety guard against
                    // passing pseudo '.ndr/filename' paths to Windows.
                    if !self.vault_has_filesystem(self.active) {
                        self.status = self.vault_status(
                            "암호화 폴더를 Windows 드라이브로 연결해야 이 작업을 사용할 수 있습니다.",
                            "This command requires the unlocked WinFsp virtual drive.");
                        return;
                    }
                }
            }
        }
        if matches!(id, "paste" | "contextPaste")
            && self.vault_clipboard.is_some()
            && self.panes[self.active].vault.is_none()
        {
            if self.panes[self.active].remote.is_some() {
                let detail = self.language_pack.text(
                    "NDR.NET_SELECT_LOCAL_FILES_OR_FOLDERS_TO_UPLOAD",
                    "Select local files or folders to upload.",
                );
                self.warn_operation(&detail);
                return;
            }
            if self.vault_paste_selection_to_local() {
                return;
            }
        }
        if matches!(id, "copy" | "cut" | "contextCopy" | "contextCut") {
            self.vault_clipboard = None;
        }
        // Original pane FTP mode: commands that work on local files do nothing (seen in the running original: Insert on an FTP pane sends nothing
        // and shows nothing). Previously a C# status notice appeared.
        if self.panes[self.active].remote.is_some() && !super::ftp_pane::ftp_allows(id) {
            return;
        }
        // Original pmConnect: site connect (FUN_00440734 rows -> FUN_0043e720), quick connect, disconnect, download, upload.
        if let Some(index) = id
            .strip_prefix("ftpConnect:")
            .and_then(|n| n.parse::<usize>().ok())
        {
            return self.ftp_connect_site(index);
        }
        match id {
            "ftpQuickConnect" => return self.ftp_quick_connect(String::new()),
            "ftpDisconnect" => return self.ftp_disconnect(),
            "ftpDownload" => return self.ftp_download_command(),
            "ftpUpload" => return self.ftp_upload_command(),
            "ftpUploadFiles" => return self.ftp_choose_upload_files(self.active),
            "ftpUploadFolder" => return self.ftp_choose_upload_folder(self.active),
            "toggleResults" => return self.toggle_results(),
            _ => {}
        }
        // C# AddChecksumSubmenu: "checksum:Crc32|Md5|Sha1|Sha256".
        if matches!(
            id,
            "checksum:Crc32" | "checksum:Md5" | "checksum:Sha1" | "checksum:Sha256"
        ) || id.strip_prefix("checksum:").is_some_and(|name| {
            ["crc32", "md5", "sha1", "sha256"]
                .iter()
                .any(|a| a.eq_ignore_ascii_case(name))
        }) {
            return self.checksum_command();
        }
        // C# ExecuteMenuCommandAsync: favoriteOpen:/workOpen:/workSet:/column:.
        if self.prefixed_command(id) {
            return;
        }
        // Fixed: when the original shortcut table (shortcut.ini) bound a key to a popup item (mipEditCopy etc.) or a submenu name, no one handled that name's command id
        // and it became "Unknown command". Send it to the same command as the popup menu (pane_chrome).
        let alias = match id {
            "contextView" => Some("textView"),
            "contextEdit" => Some("textEdit"),
            "contextCopy" => Some("copy"),
            "contextCut" => Some("cut"),
            "contextPaste" => Some("paste"),
            "contextCopyTo" => Some("copyToFolder"),
            "contextMoveTo" => Some("moveToFolder"),
            "contextDelete" => Some("deleteRecycle"),
            "contextRename" => Some("rename"),
            "contextAttributes" => Some("attributes"),
            "contextDescription" => Some("description"),
            "contextArchiveAdd" => Some("archiveAdd"),
            "contextAutoExtract" => Some("extractAuto"),
            "contextProperties" => Some("properties"),
            "lastDestination" => Some("goLastDestination"),
            "shortcutsHelp" => Some("shortcuts"),
            _ => None,
        };
        if let Some(target) = alias {
            return self.dispatch(target, ctx);
        }
        // Items that open submenus (set work folder, FTP connect, skin), drag-and-drop menu items (only shown on drop) and folder tree window items
        // (miTreeRefresh, miSubRefresh, not in TfMain) do nothing from main window keys.
        if matches!(
            id,
            "setWorkFolder"
                | "ftpConnect"
                | "theme"
                | "dropCopy"
                | "dropMove"
                | "dropShortcut"
                | "dropCancel"
                | "treeRefresh"
                | "treeRefreshRecursive"
        ) {
            return;
        }
        let i = self.active;
        // Original CopySelection (-> +0xd08): starting copy, move, delete, shred, description, advanced rename, rename, attributes, extract, add to archive or
        // create shortcut saves the current marks for "Restore Selection" (skin theme). Save list and merge save them only when confirmed.
        const REMEMBERS: [&str; 27] = [
            "copyToOther",
            "moveToOther",
            "copyToFolder",
            "moveToFolder",
            "contextCopyTo",
            "contextMoveTo",
            "deleteRecycle",
            "deletePermanent",
            "contextDelete",
            "shred",
            "description",
            "contextDescription",
            "advancedRename",
            "rename",
            "contextRename",
            "attributes",
            "contextAttributes",
            "extractSelected",
            "extractCurrent",
            "extractNewFolder",
            "extractAuto",
            "extractEach",
            "contextAutoExtract",
            "archiveAdd",
            "compressEach",
            "shortcut",
            "batchRename",
        ];
        if REMEMBERS.contains(&id) {
            self.remember_marks();
        }
        let targets = self.command_targets(i);
        let path = self.command_directory(i);
        let mut result = Ok(());
        if id.contains(':') && self.sort_command(id) {
            return;
        }
        match id {
            "historyBack" => self.dispatch("back", ctx),
            "historyForward" => self.dispatch("forward", ctx),
            "batchRename" => self.dispatch("advancedRename", ctx),
            "deleteToolbar" => {
                // Original Recycle Bin button FUN_0042f13c: chooses by Shift/Ctrl/Alt at the time of the click.
                let Some(target) = recycle_button_target(self.command_modifiers(ctx)) else {
                    return;
                };
                self.dispatch(target, ctx)
            }
            "extractToolbar" => self.dispatch("extractSelected", ctx),
            "open" => self.open_current(),
            "openAll" => self.open_all_command(),
            "explorerMenu" => self.request_shell_menu(ctx, targets),
            "sortNone"
            | "sortName"
            | "sortExtension"
            | "sortSize"
            | "sortTime"
            | "sortAttributes"
            | "sortColor"
            | "folderSortDescending"
            | "groupDescending"
            | "groupShowName" => {
                self.sort_command(id);
            }
            "sortDescending" => {
                self.sort_command(id);
            }
            // Original miShowFoldersClick (0x445258): toggles the current pane's (+0xe08) tree and stores it in that pane's setting (+0x50 + pane index).
            "toggleFolders" | "toggleFolderTree" => {
                self.toggle_pane_tree(self.active);
            }
            "toggleToolBar" | "toggleFunctionBar" | "toggleVerticalBar" | "toggleDriveButtons" => {
                let (key, default) = match id {
                    "toggleToolBar" => ("ShowToolBar", true),
                    "toggleFunctionBar" => ("ShowFunctionBar", true),
                    "toggleVerticalBar" => ("ShowVerticalBar", true),
                    _ => ("ShowDriveButtons", false),
                };
                let old = self.settings.flag(key, default);
                self.settings.set_flag(key, !old);
                self.save();
            }
            "exit" => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            "refresh" => {
                super::panes::DriveListCache::invalidate(&self.drive_list);
                self.refresh_explicit(i)
            }
            "goParent" => self.parent(),
            "goRoot" => self.go_root(),
            "back" => self.navigate_history_step(i, true),
            "forward" => self.navigate_history_step(i, false),
            "goLastDestination" => self.go_last_destination(),
            "newTab" => {
                if self.settings.flag("UseTabs", true) || !self.panes[i].remote_tabs.is_empty() {
                    let tab = self.panes[i].tab;
                    self.tab_command(i, &format!("newTabFrom:{tab}"), ctx);
                }
            }
            "closeTab" => {
                if self.settings.flag("UseTabs", true) || !self.panes[i].remote_tabs.is_empty() {
                    let tab = self.panes[i].tab;
                    self.tab_command(i, &format!("closeTab:{tab}"), ctx);
                }
            }
            "openInNewTab" => self.open_in_new_tab(i),
            "newFolder" => self.new_folder(),
            "newEmpty" => self.create_empty_file(),
            "rename" => self.rename_items(),
            "advancedRename" => self.advanced_rename(),
            // Original miCopyToClick (0x432e68) / miMoveToClick (0x432f40): at a local location FUN_0042bdc4 (no destination) = TfSelectDest (path field starts with
            // the other pane, editable to a folder in the same pane); at an archive location FUN_00439bac (choose the extraction destination). FTP locations upload/download.
            "copyToOther" | "moveToOther"
                if self.panes[i].remote.is_none() && self.panes[1 - i].remote.is_none() =>
            {
                self.copy_move_to_folder(id == "moveToOther")
            }
            "copyToOther" | "moveToOther" => self.copy_to_other(i, id == "moveToOther", ctx),
            "copyToFolder" if self.panes[i].remote.is_some() => self.ftp_download_command(),
            "copyToFolder" | "moveToFolder" => self.copy_move_to_folder(id == "moveToFolder"),
            "copy" | "cut" => {
                if !targets.is_empty() {
                    if self.panes[i].archive.is_some() {
                        // Archive entry paths are virtual, not local CF_HDROP
                        // files. Extract to a real staging folder first.
                        self.copy_archive_to_clipboard(i, id == "cut");
                    } else {
                        result = (self.file_clipboard)(&targets, id == "cut");
                        if result.is_ok() {
                            self.clipboard = Some((targets.clone(), id == "cut"));
                            self.clipboard_sequence = Some(native::clipboard_sequence_number());
                            if let Some(previous) = self.archive_clipboard.take() {
                                let _ = ndr::archive::remove_staging_tree(&previous.stage);
                            }
                            // Original 0x433dd8: cut items have dimmed icons until a new listing.
                            if id == "cut" && self.panes[i].remote.is_none() {
                                self.panes[i].cut_marks.extend(targets.iter().cloned());
                            }
                        }
                    }
                }
            }
            "paste" => {
                let archive_copy = self.archive_clipboard.clone().filter(|c| {
                    !c.keys.is_empty()
                        && (cfg!(test) || native::clipboard_sequence_number() == c.sequence)
                });
                if let Some(clip) = archive_copy {
                    if self.panes[i].remote.is_some() {
                        let files = clip
                            .keys
                            .iter()
                            .map(|key| clip.stage.join(key.rsplit('/').next().unwrap_or(key)))
                            .collect();
                        let paste = super::ftp_pane::PasteUpload {
                            moving: clip.moving,
                            sequence: clip.sequence,
                            archive: Some(clip),
                        };
                        self.ftp_upload_paths(i, files, Some(paste));
                    } else {
                        self.paste_archive_clipboard(i, clip);
                    }
                } else {
                    if let Some(stale) = self.archive_clipboard.take() {
                        let can_remove_stage = cfg!(test)
                            || native::clipboard_sequence_number() != stale.sequence
                            || native::clipboard_text("").is_ok();
                        if can_remove_stage {
                            let _ = ndr::archive::remove_staging_tree(&stale.stage);
                        } else {
                            self.archive_clipboard = Some(stale);
                        }
                    }
                    let now = native::clipboard_sequence_number();
                    let internal = self
                        .clipboard
                        .clone()
                        .filter(|_| self.clipboard_sequence == Some(now));
                    let copied = (self.clipboard_files_reader)()
                        .ok()
                        .filter(|(p, _)| !p.is_empty())
                        .or(internal);
                    if self.clipboard_sequence != Some(now) {
                        self.clipboard = None;
                        self.clipboard_sequence = None;
                    }
                    if let Some((sources, moving)) = copied {
                        if self.panes[i].remote.is_some() {
                            self.ftp_upload_paths(
                                i,
                                sources,
                                Some(super::ftp_pane::PasteUpload {
                                    moving,
                                    archive: None,
                                    sequence: now,
                                }),
                            );
                        } else if self.panes[i].archive.is_some() {
                            self.archive_add_into(i, sources, moving);
                        } else {
                            self.transfer_from(
                                i,
                                sources,
                                path,
                                moving,
                                super::file_operation::TransferKind::Paste,
                            );
                        }
                    }
                }
            }
            // Original miDeleteClick (0x431c04): if Shift (GetKeyState 0x10) is down when chosen, the last argument of FUN_0042c734 is 1 = permanent delete.
            "deleteRecycle" | "deletePermanent" => {
                self.delete_items(id == "deleteRecycle" && !self.command_modifiers(ctx).shift)
            }
            "shred" => self.shred_items(),
            "copyFullPath" | "copyPathOnly" | "copyName" => {
                let escape = self.command_modifiers(ctx).shift;
                self.copy_item_paths(
                    match id {
                        "copyName" => ndr::parity::PathPart::Name,
                        "copyPathOnly" => ndr::parity::PathPart::Folder,
                        _ => ndr::parity::PathPart::Full,
                    },
                    escape,
                );
            }
            "copyFolder" => {
                let value = if let Some(remote) = &self.panes[i].remote {
                    remote.address()
                } else {
                    path.to_string_lossy().into_owned()
                };
                result = (self.clipboard_writer)(&value);
            }
            "selectAll" => {
                let shift = self.command_modifiers(ctx).shift;
                self.cycle_selection(shift);
            }
            "invertSelection" => self.original_invert_selection(),
            // Original Edit menu miSelect ("Select\tSpacebar"): toggles the current item's mark like Space.
            "select" => self.select_current_and_move(),
            // Original miRestoreLastSelClick (0x43742c): changes only when saved marks exist (skin theme).
            "restoreSelection" if self.last_selection[i].is_empty() => {}
            "restoreSelection" => {
                let last = &self.last_selection[i];
                self.panes[i].selected = self.panes[i]
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| last.iter().any(|p| e.path == *p))
                    .map(|(j, _)| j)
                    .collect();
            }
            "selectSameName" | "selectSameExt" => self.original_select_same(id == "selectSameExt"),
            "advancedSelect" | "advancedDeselect" => self.advanced_select(id == "advancedDeselect"),
            "toggleFolderInfoBar" => self.toggle_info_bar("ShowFolderDiskInfoBar"),
            "toggleFileInfoBar" => self.toggle_info_bar("ShowFileInfoBar"),
            "toggleExtensionInfoBar" => self.toggle_info_bar("ShowExtensionInfoBar"),
            "toggleHidden" => self.toggle_hidden(),
            "toggleDual" => self.dual = !self.dual,
            "viewAuto" | "viewDetails" | "viewNames" | "viewThumbnails" => {
                self.set_view_style(&id[4..])
            }
            // Original miFolderTreeClick 0x43c81a: at a local location (FUN_00481948 == 0) FUN_0040ca90 (current folder) -> with a chosen path FUN_0048d6e4 (go to that folder).
            "folderTree" | "browseFolder" => {
                if self.panes[i].archive.is_none() && self.panes[i].remote.is_none() {
                    let start = self.panes[i].path.clone();
                    self.folder_tree_main_dialog(&start, move |app, path, _| {
                        if let Some(path) = path.filter(|p| !p.as_os_str().is_empty()) {
                            app.navigate(i, path, true);
                        }
                    });
                }
            }
            "filter" => self.show_filter_prompt(),
            "find" => self.find_command(),
            "findNext" => self.find_next(),
            // Original miFavoritesClick (0x4339d0): if a toolbar button has the command favorites, drop down that button (below it),
            // otherwise pmFavorites.Popup(GetCursorPos).
            "favorites" => self.manage_favorites(),
            "favoritesMenu" => {
                self.show_favorites_menu();
                let at = self
                    .favorites_button
                    .or_else(|| ctx.input(|i| i.pointer.latest_pos()));
                if let Some(popup) = self.popup.as_mut() {
                    popup.position = at;
                }
            }
            "addToFavorites" => self.add_to_favorites_command(),

            "options" => self.open_settings_window(),
            "newVault" => {
                if self.panes[self.active].archive.is_none()
                    && self.panes[self.active].remote.is_none()
                {
                    self.open_vault(
                        self.command_directory(self.active)
                            .join("새 암호화 폴더.ndr"),
                        true,
                    );
                }
            }
            "importLegacy" => self.import_legacy_command(),
            "shortcuts" => self.show_shortcut_window(),
            "textView" | "textEdit" => self.text_command(id == "textEdit"),
            "properties" => self.properties_command(),
            "attributes" => self.change_attributes(),
            "archiveProperties" => self.archive_properties_command(),
            "description" => self.edit_descriptions(),
            "clearDescriptions" => self.clear_descriptions_confirmed(i),
            "calculateFolderSize" => self.calculate_folder_size(),
            "checksum" => self.checksum_command(),
            "search" => self.search_command(),
            "synchronize" => self.synchronize_command(),
            "saveList" => self.save_list_command(),
            "split" => self.split_command(),
            "join" => self.join_command(),
            "merge" => self.merge_text_files_command(),
            "archiveAdd" => self.archive_command(super::archive_dialog::ArchiveKind::Add),
            "archiveMove" => self.archive_command(super::archive_dialog::ArchiveKind::Move),
            "createArchive" => self.archive_command(super::archive_dialog::ArchiveKind::Create),
            "createZip" => self.archive_command(super::archive_dialog::ArchiveKind::Zip),
            "extractSelected" => self.extract_command(super::archive_dialog::ExtractMode::Selected),
            "extractCurrent" => {
                self.extract_command(super::archive_dialog::ExtractMode::CurrentFolder)
            }
            "extractNewFolder" => {
                self.extract_command(super::archive_dialog::ExtractMode::NewFolder)
            }
            "extractAuto" => self.extract_command(super::archive_dialog::ExtractMode::Auto),
            "compressEach" => self.compress_each_command(),
            "extractEach" => self.extract_command(super::archive_dialog::ExtractMode::Each),
            "archiveInstall" => self.install_archive_command(),
            "command" => self.command_prompt(),
            "openWithParameters" => self.open_with_parameters(),
            "openWith" => self.open_with_command(),
            "remote" => self.ftp_quick_connect(String::new()),
            "sites" => self.open_remote_sites(),
            "remoteCommand" => self.run_remote_command(),
            "shortcut" => self.shortcut_command(),
            "diskCopy" => self.open_disk_copy(),
            // User request: Disk Cleanup (original miCleanupDisk, TfCleanup) was removed.
            "desktop" | "documents" | "pictures" | "music" | "videos" | "downloads" => {
                self.special_folder_command(id)
            }
            "openRecycle" => {
                result = (self.system.run_verb)(Path::new("shell:RecycleBinFolder"), "open")
            }
            "emptyRecycle" => self.empty_recycle_command(),
            "browseNetwork" => self.browse_network_command(),
            "mapDrive" => self.map_drive_command(),
            "unmapDrive" => self.unmap_drive_command(),
            // Original miControlPanelClick runs control.exe, miAddRemovePorgClick (0x432fc8) runs rundll32.exe "shell32.dll,Control_RunDLL appwiz.cpl".
            "controlPanel" => result = (self.system.run_verb)(Path::new("control.exe"), "open"),
            "addRemovePrograms" => {
                result = (self.shell_runner)(
                    Path::new("rundll32.exe"),
                    "shell32.dll,Control_RunDLL appwiz.cpl",
                    Path::new(""),
                )
            }
            "shellIntegration" => self.explorer_integration_command(),
            // User request: the homepage is the NDR repository (original miHomepage was xiles.app); the original miEmail (copy the support address) was removed.
            "homepage" => result = (self.shell_runner)(Path::new(HOMEPAGE_URL), "", Path::new("")),
            // User request: Help also opens the NDR repository (original miHelpClick (0x445b60) opened "https://www.xiles.app/help/nexusfile/").
            "help" => result = (self.shell_runner)(Path::new(HOMEPAGE_URL), "", Path::new("")),
            "moreLanguages" => {
                self.status = self.catalog(
                    "NDR.UI_MORE_LANGUAGES_HELP",
                    "설정 또는 도구 → 언어에서 NDR 표시 언어를 선택하세요.",
                    "Choose your NDR display language in Settings or Tools → Language.",
                )
            }
            "about" => self.about_command(),
            "update" => self.check_for_updates(),
            _ => {
                self.status = self
                    .catalog(
                        "NDR.UI_UNKNOWN_COMMAND",
                        "알 수 없는 명령: {0}",
                        "Unknown command: {0}",
                    )
                    .replace("{0}", id)
            }
        }
        if let Err(e) = result {
            self.status = e;
        }
    }
    /// C# FindNextQuickSearchMatch (miFindNextClick 0x437cd8, internal FindNext): typed quick-search text -> prefix
    /// search, else the last find text -> substring search, else nothing.
    pub(super) fn find_next(&mut self) {
        if self
            .pending_list_find
            .as_ref()
            .is_some_and(|p| p.current(self))
        {
            // One additional Find Next is enough to coalesce key-repeat
            // while a long search is pending, without queuing stale scans.
            self.pending_list_find.as_mut().unwrap().next = true;
            return;
        }
        self.cancel_list_find();
        let query =
            ndr::parity::find_next_query(&self.typed_search[self.active].query, &self.last_find)
                .map(|(text, prefix)| (text.to_owned(), prefix));
        if let Some((text, prefix)) = query {
            self.find_in_active(&text, prefix);
        }
    }
    /// C# ClearDescriptionsAsync (original FUN_00434ca0): only when descript.dat exists, TfMsgBox(TITLE_DELDESCFILE, '',
    /// MSG_DELDESCFILE, MB_YESNO | MB_ICONQUESTION), then descript.dat is deleted.
    pub(super) fn clear_descriptions_confirmed(&mut self, pane: usize) {
        if self.panes[pane].archive.is_some() {
            self.status = self.catalog(
                "NDR.UI_CLEAR_COMMENT_LIMIT",
                "압축 파일이나 원격 폴더에서는 설명을 지울 수 없습니다.",
                "Comments cannot be cleared inside an archive or a remote folder.",
            );
            return;
        }
        let folder = self.command_directory(pane);
        if !folder.join("descript.dat").is_file() {
            return;
        }
        let title = self
            .language_pack
            .text("RES.TITLE_DELDESCFILE", "Delete Comments");
        let text = self.language_pack.text(
            "RES.MSG_DELDESCFILE",
            "Are you sure you want to delete all comment of files in this folder?",
        );
        self.message_box(
            &title,
            "",
            &text,
            ndr::msgbox::MB_YESNO | ndr::msgbox::MB_ICONQUESTION,
            move |app, result, _| {
                if result != ndr::msgbox::IDYES {
                    return;
                }
                match compat::clear_descriptions(&folder) {
                    Ok(()) => app.refresh(pane),
                    Err(error) => app.status = error,
                }
            },
        );
    }
    pub(super) fn transfer_from(
        &mut self,
        i: usize,
        sources: Vec<PathBuf>,
        destination: PathBuf,
        moving: bool,
        kind: super::file_operation::TransferKind,
    ) {
        if self.panes.iter().any(|pane| pane.vault.is_some()) {
            self.status = self.catalog(
                "NDR.UI_VAULT_REGULAR_MOVE",
                "암호화 폴더를 열어 둔 상태에서는 일반 파일 이동을 시작할 수 없습니다.",
                "Close encrypted folders before starting a regular file move.",
            );
            return;
        }
        if sources.is_empty() {
            return;
        }
        if self.panes[i].archive.is_some() {
            // Original and C#: copying archive items extracted to that folder, moving was not possible. Per user request a modifiable archive is extracted and the items removed from it.
            if moving {
                let keys = sources
                    .iter()
                    .map(|k| k.to_string_lossy().replace('\\', "/"))
                    .collect();
                return self.archive_transfer_out(i, keys, destination, None, true);
            }
            return self.extract_keys_to(i, sources, destination);
        }
        self.local_transfer_from(i, sources, destination, moving, kind);
    }
    /// Copy/move to the other pane when an archive is involved (user request, not in the original): if the destination is inside an archive, add into that folder;
    /// if the source is inside an archive, extract (or add to the destination archive) and on a move delete from the original archive. False when no archive is involved.
    pub(super) fn archive_route_to_other(&mut self, source: usize, moving: bool) -> bool {
        let target = 1 - source;
        if self.panes[source].archive.is_none() && self.panes[target].archive.is_none() {
            return false;
        }
        if self.panes[source].remote.is_some() || self.panes[target].remote.is_some() {
            return false;
        }
        let sources = self.panes[source].targets();
        if sources.is_empty() {
            return true;
        }
        if self.panes[target].archive.is_some() {
            let Some(into) = self.editable_archive(target) else {
                self.archive_read_only_notice();
                return true;
            };
            if self.panes[source].archive.is_some() {
                // Same-archive F3/F4 now follows the same guarded transfer
                // path as Ctrl+C/Ctrl+X. All source/destination overlap is
                // checked before any archive mutation there.
                let keys = sources
                    .iter()
                    .map(|k| k.to_string_lossy().replace('\\', "/"))
                    .collect();
                let destination = self.panes[target].path.clone();
                self.archive_transfer_out(source, keys, destination, Some(into), moving);
            } else {
                self.archive_add_into(target, sources, moving);
            }
            return true;
        }
        let destination = self.panes[target].path.clone();
        self.transfer_from(
            source,
            sources,
            destination,
            moving,
            super::file_operation::TransferKind::OtherPane,
        );
        true
    }
    pub(super) fn native_jobs_busy(&self) -> bool {
        self.job.as_ref().is_some_and(|j| !j.finished)
            || self.background_jobs.iter().any(|j| !j.finished)
            || self.delete_preparation.is_some()
            || self.delete_route_pending.is_some()
    }
    pub(super) fn exclusive_io_busy(&self) -> bool {
        self.external_copy_scope.is_some()
            || self.list_export_busy()
            || self
                .vault_transfer
                .as_ref()
                .is_some_and(|j| j.finished.is_none())
            || self.disk_copy_active()
            || self.original_dialogs.iter().any(|d| {
                matches!(
                    &d.kind,
                    super::original_dialogs::DialogKind::RemoteTransfer(_)
                )
            })
    }
    pub(super) fn exclusive_io_available(&mut self) -> bool {
        if self.exclusive_io_busy() || self.native_jobs_busy() {
            self.status = self.language_pack.text(
                "NDR.OP_JOB_FINISH_FIRST",
                "Finish the current operation first.",
            );
            false
        } else {
            true
        }
    }

    pub(super) fn start_task(
        &mut self,
        title: String,
        task: impl FnOnce(Sender<Event>, Arc<AtomicBool>) -> Result<(), String> + Send + 'static,
    ) -> bool {
        if self.exclusive_io_busy() || self.native_jobs_busy() {
            self.status = self.catalog(
                "NDR.UI_OPERATION_RUNNING",
                "이미 다른 작업을 진행 중입니다.",
                "An operation is already running",
            );
            return false;
        }
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        thread::spawn(move || {
            if let Err(message) = task(tx.clone(), flag.clone()) {
                let _ = tx.send(Event::Error {
                    path: PathBuf::new(),
                    message,
                });
            }
            let _ = tx.send(Event::Finished {
                cancelled: flag.load(Ordering::Relaxed),
                files: 0,
                bytes: 0,
            });
        });
        self.job = Some(Job::new(rx, cancel, title));
        true
    }
    /// Runs start_task as a modal progress window (closes by itself when done). Does not start while another job is running.
    pub(super) fn start_modal_task(
        &mut self,
        title: String,
        modal: ModalProgress,
        task: impl FnOnce(Sender<Event>, Arc<AtomicBool>) -> Result<(), String> + Send + 'static,
    ) -> bool {
        if !self.start_task(title, task) {
            return false;
        }
        if let Some(job) = self.job.as_mut() {
            job.modal = Some(modal);
            job.progress = None;
        }
        true
    }
    /// Job that runs while showing the original TfProgress (cancel button only).
    pub(super) fn start_progress_task(
        &mut self,
        title: String,
        progress: super::file_operation::ProgressInfo,
        task: impl FnOnce(Sender<Event>, Arc<AtomicBool>) -> Result<(), String> + Send + 'static,
    ) -> bool {
        if !self.start_task(title, task) {
            return false;
        }
        if let Some(job) = self.job.as_mut() {
            job.progress = Some(progress);
        }
        true
    }
    /// Archive output volumes and extracted members may not be known in advance.
    /// Keep exclusive write admission, but never disable normal file navigation.
    pub(super) fn start_archive_progress_task(
        &mut self,
        title: String,
        progress: super::file_operation::ProgressInfo,
        task: impl FnOnce(Sender<Event>, Arc<AtomicBool>) -> Result<(), String> + Send + 'static,
    ) -> bool {
        if !self.start_progress_task(title, progress, task) {
            return false;
        }
        self.next_job_serial = self.next_job_serial.wrapping_add(1);
        if let Some(job) = self.job.as_mut() {
            job.modeless_progress = true;
            job.serial = self.next_job_serial;
        }
        true
    }
    /// A fresh-file native copy can precede a scoped archive. Promote the
    /// archive without changing the native job's serial, reply channels,
    /// cancellation flag, or conflict policy. Other jobs stay exclusive.
    pub(super) fn start_scoped_archive_progress_task(
        &mut self,
        title: String,
        progress: super::file_operation::ProgressInfo,
        scope: Option<archive_concurrency::ArchiveCopyScope>,
        task: impl FnOnce(Sender<Event>, Arc<AtomicBool>) -> Result<(), String> + Send + 'static,
    ) -> bool {
        let promote = !self.exclusive_io_busy()
            && !self.modal_keyboard_blocked()
            && self.background_jobs.is_empty()
            && self.delete_preparation.is_none()
            && self.delete_route_pending.is_none()
            && self.job.as_ref().is_some_and(|job| {
                !job.finished
                    && !job.cancel.load(Ordering::Relaxed)
                    && job
                        .native_archive_peer
                        .as_ref()
                        .and_then(|slot| slot.get())
                        .zip(scope.as_ref())
                        .is_some_and(|(peer, archive)| archive.shares_with(peer))
            });
        let mut peer = if promote { self.job.take() } else { None };
        if !self.start_archive_progress_task(title, progress, task) {
            if let Some(peer) = peer {
                self.job = Some(peer);
            }
            return false;
        }
        let offset = self.archive_peer_offset();
        if let Some(job) = self.job.as_mut() {
            job.archive_copy_scope = scope;
            if peer.is_some() {
                job.progress_offset = -offset;
            }
        }
        if let Some(mut peer) = peer.take() {
            peer.native_archive_peer = None;
            peer.progress_offset = offset;
            self.background_jobs.push(peer);
        }
        true
    }
}
/// Original Recycle Bin button FUN_0042f13c (GetKeyState): no key = Recycle Bin (FUN_0042c734 mode 0), Shift only = delete (1),
/// Shift+Ctrl = shred (2), Ctrl+Alt = open the Recycle Bin (FUN_00432fe4). Other combinations do nothing.
pub(super) fn recycle_button_target(m: egui::Modifiers) -> Option<&'static str> {
    match (m.shift, m.ctrl, m.alt) {
        (false, false, false) => Some("deleteRecycle"),
        (true, false, false) => Some("deletePermanent"),
        (true, true, false) => Some("shred"),
        (false, true, true) => Some("openRecycle"),
        _ => None,
    }
}
/// C# FileOperationControl.WaitIfPausedAsync: waits while paused (returns at once on cancel).
pub(super) fn wait_while_paused(pause: &AtomicBool, cancel: &AtomicBool) {
    while pause.load(Ordering::Relaxed) && !cancel.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(50));
    }
}
/// Run a nested filesystem operation on the archive worker while forwarding
/// its progress/conflict events to the same progress window.
pub(super) fn run_nested(
    operation: Operation,
    events: &Sender<Event>,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    let (tx, rx) = mpsc::channel();
    let flag = cancel.clone();
    thread::spawn(move || fsops::run(operation, tx, flag));
    let mut failure = None;
    for event in rx {
        match event {
            Event::Finished { .. } => {}
            Event::Error { ref message, .. } => {
                failure = Some(message.clone());
                let _ = events.send(event);
            }
            _ => {
                let _ = events.send(event);
            }
        }
    }
    failure.map_or(Ok(()), Err)
}
pub(super) fn ask_conflict(
    events: &Sender<Event>,
    cancel: &AtomicBool,
    source: &Path,
    destination: &Path,
) -> ConflictChoice {
    ask_conflict_resumable(events, cancel, source, destination, false)
}
/// `allow_resume`: shows the resume button in the conflict window (remote transfers, original btnResume).
pub(super) fn ask_conflict_resumable(
    events: &Sender<Event>,
    cancel: &AtomicBool,
    source: &Path,
    destination: &Path,
    allow_resume: bool,
) -> ConflictChoice {
    if cancel.load(Ordering::Relaxed) {
        return ConflictChoice::Cancel;
    }
    ask_conflict_snapshot(
        events,
        cancel,
        source,
        destination,
        allow_resume,
        fsops::ConflictSnapshot::read(source, destination),
    )
}
/// Every conflict carries its own snapshot; pseudo-paths must never be
/// looked up on the current Windows drive or shared in a global registry.
pub(super) fn ask_conflict_snapshot(
    events: &Sender<Event>,
    cancel: &AtomicBool,
    source: &Path,
    destination: &Path,
    allow_resume: bool,
    snapshot: fsops::ConflictSnapshot,
) -> ConflictChoice {
    if cancel.load(Ordering::Relaxed) {
        return ConflictChoice::Cancel;
    }
    let (tx, rx) = mpsc::channel();
    if events
        .send(Event::Conflict {
            source: source.to_path_buf(),
            destination: destination.to_path_buf(),
            allow_resume,
            snapshot,
            reply: tx,
        })
        .is_err()
    {
        return ConflictChoice::Cancel;
    }
    loop {
        if cancel.load(Ordering::Relaxed) {
            return ConflictChoice::Cancel;
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(choice) => return choice,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => return ConflictChoice::Cancel,
        }
    }
}
/// Original ARC_CHANGEVOL: true when the user inserts the next volume and confirms (retry). False on cancel or job cancel.
pub(super) fn ask_change_volume(events: &Sender<Event>, cancel: &AtomicBool, volume: &str) -> bool {
    let (tx, rx) = mpsc::channel();
    if events
        .send(Event::ChangeVolume {
            volume: volume.to_owned(),
            reply: tx,
        })
        .is_err()
    {
        return false;
    }
    loop {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(retry) => return retry,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => return false,
        }
    }
}
pub(super) fn ask_password(
    events: &Sender<Event>,
    cancel: &AtomicBool,
    archive: &Path,
) -> Option<String> {
    let (tx, rx) = mpsc::channel();
    if events
        .send(Event::Password {
            archive: archive.to_path_buf(),
            reply: tx,
        })
        .is_err()
    {
        return None;
    }
    loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(password) => return password,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => return None,
        }
    }
}
