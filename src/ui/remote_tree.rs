//! Folder-only, lazy tree for one authenticated network connection.
//! Never feed a remote pathname to the Windows shell or local drop targets.
use super::{ftp_pane::join_remote, views, *};
use ndr::remote::RemoteEntry;

const INDENT: f32 = 19.0;
const RETAIN_BRANCHES: usize = 128;
const RETAIN_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(super) struct RemoteTreeRow {
    pub path: Arc<str>,
    pub name: Arc<str>,
    pub depth: usize,
    pub open: bool,
    pub expandable: bool,
    error: Option<Arc<str>>,
}

struct Branch {
    names: Vec<String>,
    error: Option<Arc<str>>,
    touched: u64,
    bytes: usize,
    stale: bool,
}
struct Request {
    path: String,
    cancel: Arc<AtomicBool>,
}

pub(super) struct RemoteTree {
    pub visible: bool,
    open: HashSet<String>,
    collapsed: HashSet<String>,
    branches: HashMap<String, Branch>,
    branch_bytes: usize,
    pending: Option<Request>,
    closed: bool,
    clock: u64,
    current: String,
    hidden: bool,
    caption: String,
    dirty: bool,
    // A clean, fully observed tree has no branch work. Do not walk all
    // visible rows on every idle frame (including very wide directories).
    request_scan_needed: bool,
    rows: Arc<[RemoteTreeRow]>,
    offset: egui::Vec2,
    viewport: egui::Vec2,
    stride: f32,
    width: f32,
    width_key: (u32, u32),
    reveal: bool,
}

impl Default for RemoteTree {
    fn default() -> Self {
        Self {
            visible: true,
            open: HashSet::from(["/".into()]),
            collapsed: HashSet::new(),
            branches: HashMap::new(),
            branch_bytes: 0,
            pending: None,
            closed: false,
            clock: 0,
            current: String::new(),
            hidden: false,
            caption: String::new(),
            dirty: true,
            request_scan_needed: true,
            rows: Arc::from([]),
            offset: egui::Vec2::ZERO,
            viewport: egui::Vec2::ZERO,
            stride: 0.0,
            width: 0.0,
            width_key: (0, 0),
            reveal: true,
        }
    }
}

fn path_key(path: &str) -> String {
    // A Unix backslash is an ordinary filename character. Do not use
    // PathBuf, case folding, or Windows path normalization for this tree.
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        "/".into()
    } else if path.starts_with('/') {
        path.into()
    } else {
        format!("/{path}")
    }
}
fn folder_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or("")
}
fn valid_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/')
}
fn ancestors(path: &str) -> Vec<String> {
    let mut list = vec!["/".into()];
    let mut prefix = String::new();
    for name in path.split('/').filter(|part| !part.is_empty()) {
        prefix.push('/');
        prefix.push_str(name);
        list.push(prefix.clone());
    }
    list
}
fn under(path: &str, parent: &str) -> bool {
    path == parent
        || parent == "/"
        || path
            .strip_prefix(parent)
            .is_some_and(|rest| rest.starts_with('/'))
}
pub(super) fn directory_name(entry: &RemoteEntry) -> Option<&str> {
    (entry.is_dir && valid_name(&entry.name)).then_some(entry.name.as_str())
}
pub(super) fn sort_directory_names(names: &mut Vec<String>) {
    names.sort_unstable();
    names.dedup();
}
pub(super) fn directory_names(items: &[RemoteEntry]) -> Vec<String> {
    let mut names: Vec<_> = items
        .iter()
        .filter_map(directory_name)
        .map(str::to_owned)
        .collect();
    sort_directory_names(&mut names);
    names
}

impl RemoteTree {
    pub(super) fn cancel_pending(&mut self) {
        if let Some(request) = &self.pending {
            request.cancel.store(true, Ordering::Relaxed);
        }
    }
    pub(super) fn invalidate(&mut self) {
        self.cancel_pending();
        // Keep visible observations while an explicit refresh obtains
        // replacements. This avoids collapsing the tree on every F5/edit.
        for branch in self.branches.values_mut() {
            branch.stale = true;
        }
        self.request_scan_needed = true;
    }
    pub(super) fn close(&mut self) {
        self.closed = true;
        self.invalidate();
        self.branches.clear();
        self.branch_bytes = 0;
        self.open.clear();
        self.collapsed.clear();
        self.rows = Arc::from([]);
    }

    pub(super) fn sync(&mut self, path: &str, hidden: bool, caption: &str) {
        let normalized = path.trim_end_matches('/');
        let same = if normalized.is_empty() {
            self.current == "/"
        } else if normalized.starts_with('/') {
            self.current == normalized
        } else {
            self.current.strip_prefix('/') == Some(normalized)
        };
        if !same {
            self.current = path_key(path);
            let chain = ancestors(&self.current);
            for folder in chain {
                if folder != self.current {
                    self.collapsed.remove(&folder);
                    self.open.insert(folder);
                } else if !self.collapsed.contains(&folder) {
                    self.open.insert(folder);
                }
            }
            self.reveal = true;
            self.dirty = true;
            self.request_scan_needed = true;
            self.prune();
        }
        if self.hidden != hidden || self.caption != caption {
            self.hidden = hidden;
            self.caption = caption.into();
            self.dirty = true;
            self.request_scan_needed = true;
        }
    }

    pub(super) fn record_listing(&mut self, path: &str, names: Vec<String>, cancel: &AtomicBool) {
        if self.closed || cancel.load(Ordering::Relaxed) {
            return;
        }
        self.record(path_key(path), Ok(names));
    }
    fn record(&mut self, path: String, result: Result<Vec<String>, String>) {
        if self.closed {
            return;
        }
        let (names, error) = match result {
            Ok(names) => (names, None),
            Err(error) => (Vec::new(), Some(Arc::<str>::from(error))),
        };
        self.clock = self.clock.wrapping_add(1);
        // Revalidating identical directory membership must not replace
        // every visible row, discard measured widths or shift the viewport.
        if let Some(old) = self.branches.get_mut(&path) {
            if old.names == names && old.error == error {
                old.touched = self.clock;
                old.stale = false;
                self.prune();
                return;
            }
        }
        let bytes = path.capacity()
            + names.capacity() * std::mem::size_of::<String>()
            + names.iter().map(|s| s.capacity()).sum::<usize>()
            + error.as_ref().map_or(0, |s| s.len());
        if let Some(old) = self.branches.insert(
            path,
            Branch {
                names,
                error,
                touched: self.clock,
                bytes,
                stale: false,
            },
        ) {
            self.branch_bytes = self.branch_bytes.saturating_sub(old.bytes);
        }
        self.branch_bytes = self.branch_bytes.saturating_add(bytes);
        self.dirty = true;
        self.request_scan_needed = true;
        self.prune();
    }
    fn prune(&mut self) {
        // Expanded/selected branches remain visible even if a directory
        // has many thousands of children. Only evict disposable snapshots.
        let mut count = self.branches.len();
        if count <= RETAIN_BRANCHES && self.branch_bytes <= RETAIN_BYTES {
            return;
        }
        let mut candidates: Vec<_> = self
            .branches
            .iter()
            .filter(|(path, _)| {
                !under(&self.current, path)
                    && (!self.open.contains(*path)
                        || ancestors(path)
                            .iter()
                            .any(|ancestor| !self.open.contains(ancestor)))
            })
            .map(|(path, b)| (b.touched, path.clone(), b.bytes))
            .collect();
        candidates.sort_unstable();
        for (_, path, weight) in candidates {
            if count <= RETAIN_BRANCHES && self.branch_bytes <= RETAIN_BYTES {
                break;
            }
            self.branches.remove(&path);
            self.open.remove(&path);
            self.collapsed.remove(&path);
            self.dirty = true;
            self.request_scan_needed = true;
            count -= 1;
            self.branch_bytes = self.branch_bytes.saturating_sub(weight);
        }
    }

    pub(super) fn rows(&mut self) -> Arc<[RemoteTreeRow]> {
        if !self.dirty {
            return self.rows.clone();
        }
        let old = self.rows.clone();
        let chain = ancestors(&self.current);
        // The login directory may be reachable even if the server denies
        // LIST of its root. Keep the known current ancestry in the tree.
        let mut lineage = HashMap::<&str, &str>::new();
        for pair in chain.windows(2) {
            lineage.insert(&pair[0], folder_name(&pair[1]));
        }
        let mut rows = Vec::new();
        let mut stack = vec![("/".to_owned(), 0usize)];
        while let Some((path, depth)) = stack.pop() {
            let branch = self.branches.get(&path);
            let known_child = lineage.get(path.as_str()).copied();
            let open = self.open.contains(&path);
            let visible =
                |name: &str| self.hidden || !name.starts_with('.') || Some(name) == known_child;
            // A collapsed branch only needs an expand marker. Do not
            // allocate a vector of all its children or scan past the first
            // visible name. Keep the known current ancestry reachable.
            let expandable = known_child.is_some()
                || branch
                    .is_none_or(|b| b.error.is_some() || b.names.iter().any(|name| visible(name)));
            let name = if depth == 0 {
                self.caption.as_str()
            } else {
                folder_name(&path)
            };
            rows.push(RemoteTreeRow {
                path: Arc::from(path.as_str()),
                name: Arc::from(name),
                depth,
                open,
                expandable,
                error: branch.and_then(|b| b.error.clone()),
            });
            if open {
                let mut children = Vec::<&str>::new();
                if let Some(branch) = branch {
                    children.extend(
                        branch
                            .names
                            .iter()
                            .map(String::as_str)
                            .filter(|name| visible(name)),
                    );
                }
                if let Some(name) = known_child {
                    if !children.contains(&name) {
                        children.push(name);
                        children.sort_unstable();
                    }
                }
                stack.extend(
                    children
                        .into_iter()
                        .rev()
                        .map(|name| (join_remote(&path, name), depth + 1)),
                );
            }
        }
        // Anchor the view to its previous first visible node after a
        // delayed directory result inserts rows above it.
        if self.stride > 0.0 && !self.reveal && !old.is_empty() {
            let at = (self.offset.y / self.stride).floor() as usize;
            if let Some(node) = old.get(at) {
                if let Some(next) = rows.iter().position(|r| r.path == node.path) {
                    self.offset.y = next as f32 * self.stride + self.offset.y % self.stride;
                }
            }
        }
        self.rows = rows.into();
        self.dirty = false;
        self.width = 0.0;
        self.rows.clone()
    }

    pub(super) fn toggle(&mut self, path: &str) {
        if !self.open.remove(path) {
            self.collapsed.remove(path);
            // A deliberate reopen is also an opportunity to fetch fresh
            // directory contents, using the short-lived network cache.
            if let Some(branch) = self.branches.get_mut(path) {
                branch.stale = true;
            }
            self.open.insert(path.to_owned());
        } else {
            self.collapsed.insert(path.to_owned());
            if self.pending.as_ref().is_some_and(|r| under(&r.path, path)) {
                self.cancel_pending();
            }
        }
        self.dirty = true;
        self.request_scan_needed = true;
        self.prune();
    }
    fn next_request(&mut self) -> Option<(String, Arc<AtomicBool>)> {
        if self.closed || !self.visible || self.pending.is_some() || !self.request_scan_needed {
            return None;
        }
        let rows = self.rows();
        let Some(row) = rows
            .iter()
            .find(|r| r.open && self.branches.get(r.path.as_ref()).is_none_or(|b| b.stale))
        else {
            self.request_scan_needed = false;
            return None;
        };
        let path = row.path.to_string();
        let cancel = Arc::new(AtomicBool::new(false));
        self.pending = Some(Request {
            path: path.clone(),
            cancel: cancel.clone(),
        });
        Some((path, cancel))
    }
    fn finish(
        &mut self,
        path: String,
        cancel: &Arc<AtomicBool>,
        result: Result<Vec<String>, String>,
    ) {
        if !self
            .pending
            .as_ref()
            .is_some_and(|r| r.path == path && Arc::ptr_eq(&r.cancel, cancel))
        {
            return;
        }
        self.pending = None;
        if !cancel.load(Ordering::Relaxed) && !self.closed {
            self.record(path, result);
        }
    }
}

impl App {
    pub(super) fn pane_tree_shown(&self, index: usize) -> bool {
        if let Some(remote) = &self.panes[index].remote {
            return remote.tree.lock().map_or(true, |tree| tree.visible);
        }
        self.settings.flag(
            if index == 0 {
                "ShowLeftFolderTree"
            } else {
                "ShowRightFolderTree"
            },
            false,
        )
    }
    pub(super) fn toggle_pane_tree(&mut self, index: usize) {
        if let Some(remote) = &self.panes[index].remote {
            if let Ok(mut tree) = remote.tree.lock() {
                tree.visible = !tree.visible;
                if !tree.visible {
                    tree.cancel_pending();
                } else {
                    tree.reveal = true;
                }
            }
            if !self.pane_tree_shown(index) && self.tree_focus == Some(index) {
                self.tree_focus = None;
            }
            self.egui_ctx.request_repaint();
        } else {
            let key = if index == 0 {
                "ShowLeftFolderTree"
            } else {
                "ShowRightFolderTree"
            };
            self.settings.set_flag(key, !self.settings.flag(key, false));
            self.save();
        }
    }

    /// At most one branch read per connection, with the foreground listing
    /// and transfer taking precedence. A cancelled read drains on the worker.
    pub(super) fn request_remote_tree_branch(&mut self, index: usize) {
        let pane = &self.panes[index];
        let Some(remote) = pane.remote.clone() else {
            return;
        };
        if pane.loading || remote.busy.load(Ordering::Acquire) {
            return;
        }
        let request = remote
            .tree
            .lock()
            .ok()
            .and_then(|mut tree| tree.next_request());
        let Some((path, cancel)) = request else {
            return;
        };
        let ctx = self.egui_ctx.clone();
        let owner = remote.tree.clone();
        let worker_path = path.clone();
        let worker_cancel = cancel.clone();
        if let Err(error) = thread::Builder::new()
            .name("ndr-remote-tree".into())
            .spawn(move || {
                let result = (|| {
                    if worker_cancel.load(Ordering::Relaxed) {
                        return Err("Operation cancelled".into());
                    }
                    let mut fs = remote
                        .fs
                        .lock()
                        .map_err(|_| "Network connection unavailable".to_owned())?;
                    if worker_cancel.load(Ordering::Relaxed) || remote.busy.load(Ordering::Acquire)
                    {
                        worker_cancel.store(true, Ordering::Relaxed);
                        return Err("Operation cancelled".into());
                    }
                    let items = fs.list_browse_cancel(&worker_path, true, &worker_cancel)?;
                    // Branch reads never publish file-list permission metadata.
                    Ok(directory_names(&items))
                })();
                if let Ok(mut tree) = remote.tree.lock() {
                    tree.finish(worker_path, &worker_cancel, result);
                }
                ctx.request_repaint();
            })
        {
            if let Ok(mut tree) = owner.lock() {
                tree.finish(path, &cancel, Err(error.to_string()));
            }
        }
    }
    fn select_remote_tree_path(&mut self, index: usize, path: &str) {
        let Some(remote) = self.panes[index].remote.as_ref() else {
            return;
        };
        if remote.busy.load(Ordering::Acquire) {
            return;
        }
        self.active = index;
        self.tree_focus = Some(index);
        if path_key(&remote.path) != path {
            self.defer_network_tab_activation(index);
            self.go_crumb(
                index,
                super::pane_chrome::CrumbTarget::Remote(path.to_owned()),
            );
        }
    }
    fn toggle_remote_tree_path(&mut self, index: usize, path: &str) {
        let Some(remote) = self.panes[index].remote.clone() else {
            return;
        };
        self.active = index;
        self.tree_focus = Some(index);
        let collapse = remote.tree.lock().is_ok_and(|mut tree| {
            let collapse = tree.open.contains(path);
            tree.toggle(path);
            collapse
        });
        if collapse && path_key(&remote.path) != path && under(&path_key(&remote.path), path) {
            self.select_remote_tree_path(index, path);
        }
        self.egui_ctx.request_repaint();
    }

    pub(super) fn remote_tree_ui(&mut self, ui: &mut egui::Ui, index: usize, rect: egui::Rect) {
        let Some(remote) = self.panes[index].remote.clone() else {
            return;
        };
        let (background, text) = (
            self.basic_list_color("NXBACK"),
            self.basic_list_color("NXFORE"),
        );
        ui.painter().rect_filled(rect, 0.0, background);
        let inner = rect.with_max_x(rect.right() - 1.0);
        let font = egui::FontId::new(
            self.tree_font_size,
            egui::FontFamily::Name(super::TREE_FONT_FAMILY.into()),
        );
        let stride = (ui.fonts_mut(|f| f.row_height(&font)).ceil() + 2.0).max(18.0);
        let (rows, mut offset, mut width, current, pending, reveal) = {
            let Ok(mut tree) = remote.tree.lock() else {
                return;
            };
            tree.sync(
                &remote.path,
                self.panes[index].show_hidden,
                &format!("{}:/", remote.host),
            );
            let rows = tree.rows();
            let key = (font.size.to_bits(), ui.pixels_per_point().to_bits());
            if tree.width_key != key {
                tree.width = 0.0;
                tree.width_key = key;
            }
            if tree.stride > 0.0 && tree.stride != stride {
                tree.offset.y *= stride / tree.stride;
            }
            let current = tree.current.clone();
            if tree.reveal {
                if let Some(i) = rows.iter().position(|r| r.path.as_ref() == current) {
                    let viewport = if tree.viewport == egui::Vec2::ZERO {
                        inner.size()
                    } else {
                        tree.viewport.min(inner.size())
                    };
                    tree.offset.y = views::tree_reveal_axis(
                        tree.offset.y,
                        viewport.y,
                        i as f32 * stride,
                        stride,
                    );
                    tree.offset.x = views::tree_reveal_axis(
                        tree.offset.x,
                        viewport.x,
                        rows[i].depth as f32 * INDENT,
                        36.0,
                    );
                    tree.reveal = false;
                }
            }
            (
                rows,
                tree.offset,
                tree.width,
                current,
                tree.pending.as_ref().map(|r| r.path.clone()),
                tree.reveal,
            )
        };
        if width == 0.0 && rows.len() <= 2048 {
            width = ui.fonts_mut(|f| {
                rows.iter()
                    .map(|row| {
                        row.depth as f32 * INDENT
                            + 46.0
                            + f.layout_no_wrap(row.name.to_string(), font.clone(), text)
                                .size()
                                .x
                    })
                    .fold(0.0_f32, f32::max)
            });
        }
        let folder_icon = self.any_path_icon(ui.ctx(), Path::new("A"), true);
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(("ndr-remote-tree", index, Arc::as_ptr(&remote.tree) as usize))
                .max_rect(inner)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        child.set_clip_rect(inner.intersect(ui.clip_rect()));
        child.spacing_mut().item_spacing.y = 0.0;
        let (track, thumb, _edge) = views::tree_scroll_colors(background);
        {
            let style = child.style_mut();
            style.spacing.scroll = egui::style::ScrollStyle {
                floating: false,
                bar_width: 2.0,
                bar_inner_margin: 8.0,
                bar_outer_margin: 7.0,
                handle_min_length: 17.0,
                foreground_color: false,
                ..egui::style::ScrollStyle::solid()
            };
            style.visuals.extreme_bg_color = track;
            for state in [
                &mut style.visuals.widgets.inactive,
                &mut style.visuals.widgets.hovered,
                &mut style.visuals.widgets.active,
            ] {
                state.bg_fill = thumb;
                state.corner_radius = egui::CornerRadius::same(1);
            }
        }
        let selection =
            views::tree_selection_colors(background, text, native::system_color(13), true);
        let mut select = None;
        let mut toggle = None;
        let scrolled = egui::ScrollArea::both()
            .id_salt("remote-tree-scroll")
            .auto_shrink([false, false])
            .max_height(inner.height())
            .horizontal_scroll_offset(offset.x)
            .vertical_scroll_offset(offset.y)
            .show_rows(&mut child, stride, rows.len(), |ui, range| {
                ui.set_min_width(width);
                for node in &rows[range] {
                    let indent = node.depth as f32 * INDENT;
                    let galley =
                        ui.painter()
                            .layout_no_wrap(node.name.to_string(), font.clone(), text);
                    width = width.max(indent + 46.0 + galley.size().x);
                    let (row, response) = ui.allocate_exact_size(
                        egui::vec2(width.max(ui.available_width()), stride),
                        egui::Sense::click(),
                    );
                    let active = node.path.as_ref() == current;
                    let arrow = egui::Rect::from_min_size(
                        row.min + egui::vec2(indent, 0.0),
                        egui::vec2(INDENT, stride),
                    );
                    let c = arrow.center();
                    if active {
                        if let Some((fill, border)) = selection.0 {
                            let box_rect = egui::Rect::from_min_size(
                                row.min + egui::vec2(indent + 19.0, 0.0),
                                egui::vec2(23.0 + galley.size().x, stride),
                            );
                            ui.painter().rect(
                                box_rect,
                                1.0,
                                fill,
                                egui::Stroke::new(1.0_f32, border),
                                egui::StrokeKind::Inside,
                            );
                        }
                    }
                    if node.expandable {
                        let points = if node.open {
                            vec![
                                c + egui::vec2(-4.0, -2.0),
                                c + egui::vec2(0.0, 2.0),
                                c + egui::vec2(4.0, -2.0),
                            ]
                        } else {
                            vec![
                                c + egui::vec2(-2.0, -4.0),
                                c + egui::vec2(2.0, 0.0),
                                c + egui::vec2(-2.0, 4.0),
                            ]
                        };
                        ui.painter().add(egui::Shape::line(
                            points,
                            egui::Stroke::new(
                                1.4_f32,
                                views::tree_glyph_color(background, node.open),
                            ),
                        ));
                    }
                    if let Some(icon) = &folder_icon {
                        ui.painter().image(
                            icon.id(),
                            egui::Rect::from_center_size(
                                egui::pos2(row.left() + indent + 29.0, row.center().y),
                                egui::vec2(16.0, 16.0),
                            ),
                            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    }
                    let label_at = egui::pos2(
                        row.left() + indent + 40.0,
                        row.center().y - galley.size().y / 2.0,
                    );
                    ui.painter().galley(
                        label_at,
                        galley.clone(),
                        if active { selection.1 } else { text },
                    );
                    if pending.as_deref() == Some(node.path.as_ref()) || node.error.is_some() {
                        ui.painter().text(
                            label_at + egui::vec2(galley.size().x + 3.0, 0.0),
                            egui::Align2::LEFT_TOP,
                            if node.error.is_some() {
                                "!"
                            } else {
                                "\u{2026}"
                            },
                            font.clone(),
                            text,
                        );
                    }
                    if response.clicked() {
                        let on_arrow = response
                            .interact_pointer_pos()
                            .is_some_and(|p| arrow.contains(p));
                        if on_arrow && node.expandable {
                            toggle = Some(node.path.clone());
                        } else {
                            select = Some(node.path.clone());
                        }
                    }
                    if response.double_clicked() && node.expandable {
                        toggle = Some(node.path.clone());
                    }
                    response.on_hover_ui(|ui| {
                        let mut tip = remote.url(&node.path);
                        if let Some(error) = &node.error {
                            tip.push('\n');
                            tip.push_str(error);
                        }
                        ui.label(tip);
                    });
                }
                ui.set_min_width(width);
            });
        offset = scrolled.state.offset;
        if let Ok(mut tree) = remote.tree.lock() {
            tree.offset = offset;
            tree.viewport = scrolled.inner_rect.size();
            tree.stride = stride;
            tree.width = width;
            tree.reveal |= reveal;
        }
        self.panes[index].tree_rect = Some(rect);
        if let Some(skin) = self.current_skin() {
            ui.painter().vline(
                rect.right() - 0.5,
                rect.y_range(),
                egui::Stroke::new(
                    1.0_f32,
                    super::skin_pane::skin_color(&skin, "lframetree", Color32::from_gray(0x3c)),
                ),
            );
        }
        if let Some(path) = select {
            self.select_remote_tree_path(index, &path);
        }
        if let Some(path) = toggle {
            self.toggle_remote_tree_path(index, &path);
        }
        self.request_remote_tree_branch(index);
    }

    pub(super) fn remote_tree_keys(&mut self, ctx: &egui::Context, index: usize) -> bool {
        let Some(remote) = self.panes[index].remote.clone() else {
            return false;
        };
        let (key, typed) = ctx.input(|i| {
            let key = i.events.iter().find_map(|e| match e {
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } if !modifiers.ctrl && !modifiers.alt => Some(*key),
                _ => None,
            });
            let typed = i.events.iter().find_map(|e| {
                if let egui::Event::Text(t) = e {
                    t.chars().next()
                } else {
                    None
                }
            });
            (key, typed.filter(|_| !i.modifiers.ctrl && !i.modifiers.alt))
        });
        // In the focused tree, keyboard polling runs every frame. Skip
        // the row search and lock when no navigation or text is present.
        if key.is_none() && typed.is_none() {
            return false;
        }
        let (rows, at, page) = {
            let Ok(mut tree) = remote.tree.lock() else {
                return false;
            };
            tree.sync(
                &remote.path,
                self.panes[index].show_hidden,
                &format!("{}:/", remote.host),
            );
            let rows = tree.rows();
            let at = rows
                .iter()
                .position(|r| r.path.as_ref() == tree.current)
                .or_else(|| rows.iter().rposition(|r| under(&tree.current, &r.path)))
                .unwrap_or(0);
            (
                rows,
                at,
                (tree.viewport.y / tree.stride.max(1.0)).floor().max(1.0) as usize,
            )
        };
        if rows.is_empty() {
            return false;
        }
        let row = &rows[at];
        let last = rows.len() - 1;
        let target = match key {
            Some(egui::Key::ArrowUp) => Some(at.saturating_sub(1)),
            Some(egui::Key::ArrowDown) => Some((at + 1).min(last)),
            Some(egui::Key::Home) => Some(0),
            Some(egui::Key::End) => Some(last),
            Some(egui::Key::PageUp) => Some(at.saturating_sub(page)),
            Some(egui::Key::PageDown) => Some((at + page).min(last)),
            Some(egui::Key::ArrowLeft) if row.open => {
                self.toggle_remote_tree_path(index, &row.path);
                return true;
            }
            Some(egui::Key::ArrowLeft) => rows[..at].iter().rposition(|r| r.depth + 1 == row.depth),
            Some(egui::Key::ArrowRight) if row.expandable && !row.open => {
                self.toggle_remote_tree_path(index, &row.path);
                return true;
            }
            Some(egui::Key::ArrowRight) => rows
                .get(at + 1)
                .filter(|r| r.depth == row.depth + 1)
                .map(|_| at + 1),
            Some(egui::Key::Plus | egui::Key::Minus) => {
                if (row.expandable || row.open) && row.open == (key == Some(egui::Key::Minus)) {
                    self.toggle_remote_tree_path(index, &row.path);
                }
                return true;
            }
            _ => {
                let Some(c) = typed.filter(|c| !c.is_control() && *c != ' ') else {
                    return false;
                };
                let lower: String = c.to_lowercase().collect();
                (1..=rows.len())
                    .map(|n| (at + n) % rows.len())
                    .find(|&i| rows[i].name.to_lowercase().starts_with(&lower))
            }
        };
        if let Some(target) = target {
            self.select_remote_tree_path(index, &rows[target].path);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn folder(name: &str) -> RemoteEntry {
        RemoteEntry {
            name: name.into(),
            is_dir: true,
            ..Default::default()
        }
    }
    #[test]
    fn remote_tree_exact_paths_lazy_hidden_and_denied_ancestors() {
        let mut tree = RemoteTree::default();
        tree.sync("/home/User", false, "server:/");
        let cancel = AtomicBool::new(false);
        tree.record_listing(
            "/home/User",
            directory_names(&[
                folder("Docs"),
                folder("docs"),
                folder("a\\b"),
                folder(".secret"),
                folder(".."),
                RemoteEntry {
                    name: "file.txt".into(),
                    ..Default::default()
                },
            ]),
            &cancel,
        );
        let (path, token) = tree.next_request().unwrap();
        assert_eq!(path, "/");
        tree.finish(path, &token, Err("550 Permission denied".into()));
        let (path, token) = tree.next_request().unwrap();
        assert_eq!(path, "/home");
        tree.finish(path, &token, Ok(vec!["User".into(), "other".into()]));
        let rows = tree.rows();
        let paths = rows.iter().map(|r| r.path.as_ref()).collect::<Vec<_>>();
        assert_eq!(
            paths,
            [
                "/",
                "/home",
                "/home/User",
                "/home/User/Docs",
                "/home/User/a\\b",
                "/home/User/docs",
                "/home/other"
            ]
        );
        assert!(tree.next_request().is_none());
        assert!(Arc::ptr_eq(&rows, &tree.rows()));
        tree.toggle("/home/User");
        assert!(
            !tree
                .rows()
                .iter()
                .any(|r| r.path.as_ref() == "/home/User/Docs")
        );
        tree.sync("/home", false, "server:/");
        tree.sync("/home/User", false, "server:/");
        assert!(
            !tree
                .rows()
                .iter()
                .any(|r| r.path.as_ref() == "/home/User/Docs")
        );
        tree.toggle("/home/User");
        let (path, token) = tree.next_request().unwrap();
        assert_eq!(path, "/home/User");
        tree.finish(
            path,
            &token,
            Ok(vec![
                ".secret".into(),
                "Docs".into(),
                "a\\b".into(),
                "docs".into(),
            ]),
        );
        tree.sync("/home/User", true, "server:/");
        assert!(
            tree.rows()
                .iter()
                .any(|r| r.path.as_ref() == "/home/User/.secret")
        );
        tree.toggle("/home/User/Docs");
        let (path, token) = tree.next_request().unwrap();
        assert_eq!(path, "/home/User/Docs");
        tree.invalidate();
        tree.finish(path, &token, Ok(vec!["stale".into()]));
        assert!(!tree.rows().iter().any(|r| r.name.as_ref() == "stale"));
        tree.close();
        assert!(tree.next_request().is_none());
    }
    #[test]
    fn unchanged_remote_tree_skips_idle_scan_and_preserves_rows_on_refresh() {
        let mut tree = RemoteTree::default();
        tree.sync("/", false, "server:/");
        let names = (0..50_000)
            .map(|n| format!("folder-{n:05}"))
            .collect::<Vec<_>>();
        tree.record("/".into(), Ok(names.clone()));
        let rows = tree.rows();
        assert!(tree.next_request().is_none());
        assert!(!tree.request_scan_needed);
        for _ in 0..1000 {
            assert!(tree.next_request().is_none());
        }
        tree.width = 987.0;
        tree.invalidate();
        let (path, token) = tree.next_request().unwrap();
        assert_eq!(path, "/");
        tree.finish(path, &token, Ok(names));
        assert!(Arc::ptr_eq(&rows, &tree.rows()));
        assert_eq!(tree.width, 987.0);
        assert!(tree.next_request().is_none());
        assert!(!tree.request_scan_needed);
        tree.toggle("/folder-00000");
        let (path, token) = tree.next_request().unwrap();
        assert_eq!(path, "/folder-00000");
        tree.finish(path, &token, Ok(vec!["new".into()]));
        assert!(
            tree.rows()
                .iter()
                .any(|row| row.path.as_ref() == "/folder-00000/new")
        );
        assert!(tree.next_request().is_none());
        tree.sync("folder-00000/", false, "server:/");
        let rows = tree.rows();
        tree.sync("/folder-00000/", false, "server:/");
        assert!(Arc::ptr_eq(&rows, &tree.rows()));
        tree.invalidate();
        let (path, token) = tree.next_request().unwrap();
        tree.cancel_pending();
        tree.finish(path.clone(), &token, Ok(vec![]));
        let (retry, retry_token) = tree.next_request().unwrap();
        assert_eq!(retry, path);
        assert!(!Arc::ptr_eq(&token, &retry_token));
    }
    #[test]
    fn remote_tree_large_branch_and_closed_cache_budget() {
        let mut tree = RemoteTree::default();
        tree.sync("/", false, "server:/");
        let names = (0..50_000)
            .map(|n| format!("folder-{n:05}"))
            .collect::<Vec<_>>();
        tree.record("/".into(), Ok(names));
        assert_eq!(tree.rows().len(), 50_001);
        for i in 0..300 {
            tree.record(format!("/folder-{i:05}"), Ok(vec!["child".into()]));
        }
        assert!(tree.branches.len() <= RETAIN_BRANCHES);
        assert_eq!(
            tree.branch_bytes,
            tree.branches.values().map(|b| b.bytes).sum::<usize>()
        );
        assert_eq!(tree.rows().len(), 50_001);
        tree.record("/".into(), Ok(vec!["one".into()]));
        assert_eq!(
            tree.branch_bytes,
            tree.branches.values().map(|b| b.bytes).sum::<usize>()
        );
        tree.close();
        assert_eq!(tree.branch_bytes, 0);
    }
}
