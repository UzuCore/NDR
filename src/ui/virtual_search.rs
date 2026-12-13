//! Session-scoped name search. Hits navigate within their original
//! session; they never become ordinary local filesystem entries.
use super::ftp_pane::{PaneFs, join_remote};
use super::*;
use zeroize::Zeroizing;

const HIT_LIMIT: usize = 512;
const ITEM_LIMIT: usize = 100_000;
const DIRECTORY_LIMIT: usize = 8192;
const DEPTH_LIMIT: usize = 64;

#[derive(Clone)]
pub(super) struct RemoteSearchOrigin {
    pane: usize,
    generation: u64,
    tab: usize,
    root: String,
    session: std::sync::Weak<Mutex<Box<dyn PaneFs>>>,
}
impl RemoteSearchOrigin {
    fn capture(app: &App, pane: usize) -> Option<Self> {
        let p = &app.panes[pane];
        let remote = p.remote.as_ref()?;
        (!p.loading && !remote.busy.load(Ordering::Relaxed)).then(|| Self {
            pane,
            generation: p.generation,
            tab: p.tab,
            root: remote.path.clone(),
            session: Arc::downgrade(&remote.fs),
        })
    }
    fn current(&self, app: &App) -> bool {
        let p = &app.panes[self.pane];
        p.tab == self.tab
            && p.generation == self.generation
            && p.remote.as_ref().is_some_and(|remote| {
                remote.path == self.root
                    && self.session.as_ptr() == Arc::as_ptr(&remote.fs)
                    && !remote.busy.load(Ordering::Relaxed)
            })
    }
}

struct RemoteHit {
    parent: String,
    name: String,
}
pub(super) struct RemoteSearchResults {
    hits: Vec<RemoteHit>,
    truncated: bool,
}
struct BusyLease(Arc<AtomicBool>);
impl Drop for BusyLease {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn remote_names(
    fs: &mut dyn PaneFs,
    root: &str,
    masks: &[regex::Regex],
    cancel: &AtomicBool,
    mut progress: impl FnMut(usize, usize, &str),
) -> Result<RemoteSearchResults, String> {
    let mut pending = vec![(root.to_owned(), 0)];
    let mut visited = HashSet::new();
    let mut hits = Vec::new();
    let mut examined = 0;
    let mut truncated = false;
    while let Some((folder, depth)) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        if visited.len() >= DIRECTORY_LIMIT {
            truncated = true;
            break;
        }
        if !visited.insert(folder.clone()) {
            continue;
        }
        let rows = fs.list_browse_cancel(&folder, false, cancel)?;
        for row in rows.iter() {
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            if examined >= ITEM_LIMIT || hits.len() >= HIT_LIMIT {
                return Ok(RemoteSearchResults {
                    hits,
                    truncated: true,
                });
            }
            examined += 1;
            if row.name.is_empty()
                || matches!(row.name.as_str(), "." | "..")
                || row.name.contains(['/', '\\', '\0', '\r', '\n'])
            {
                continue;
            }
            if masks.is_empty() || masks.iter().any(|mask| mask.is_match(&row.name)) {
                hits.push(RemoteHit {
                    parent: folder.clone(),
                    name: row.name.clone(),
                });
            }
            if row.is_dir && !row.is_symlink {
                if depth < DEPTH_LIMIT && pending.len() < DIRECTORY_LIMIT {
                    pending.push((join_remote(&folder, &row.name), depth + 1));
                } else {
                    truncated = true;
                }
            }
        }
        progress(examined, hits.len(), &folder);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    Ok(RemoteSearchResults { hits, truncated })
}

#[derive(Clone)]
struct VaultScope {
    pane: usize,
    generation: u64,
    tab: usize,
    file: PathBuf,
    folder: i64,
}
impl VaultScope {
    fn capture(app: &App, pane: usize) -> Option<Self> {
        let p = &app.panes[pane];
        let v = p.vault.as_ref()?;
        Some(Self {
            pane,
            generation: p.generation,
            tab: p.tab,
            file: v.file.clone(),
            folder: v.folder(),
        })
    }
    fn current(&self, app: &App) -> bool {
        let p = &app.panes[self.pane];
        p.generation == self.generation
            && p.tab == self.tab
            && p.vault.as_ref().is_some_and(|v| {
                v.file == self.file
                    && v.folder() == self.folder
                    && !v.database.backing_removed()
                    && !v
                        .database
                        .expired(ndr::vault::SessionPolicy::from_settings(&app.settings))
            })
            && !(app.settings.flag("VaultLockOnMinimize", false)
                && app
                    .egui_ctx
                    .input(|i| i.viewport().minimized.unwrap_or(false)))
    }
}

impl App {
    pub(super) fn purge_vault_name_search(&mut self, pane: usize) {
        let old = self.original_dialogs.len();
        self.original_dialogs.retain_mut(|dialog| {
            if dialog.vault_search_pane == Some(pane) {
                dialog.wipe_vault_search();
                false
            } else {
                true
            }
        });
        if old != self.original_dialogs.len() {
            egui::Popup::close_all(&self.egui_ctx);
            self.egui_ctx.request_repaint();
        }
    }

    fn virtual_search_message(&self, count: usize, truncated: bool) -> String {
        if truncated {
            format!(
                "{}: {count} ({})",
                self.language_pack.text("RES.SEARCH", "Search"),
                self.language_pack
                    .text("NDR.OP_TRANSFER_PARTIAL", "Operation partially completed")
            )
        } else {
            format!(
                "{}: {count}",
                self.language_pack.text("RES.SEARCH", "Search")
            )
        }
    }

    pub(super) fn virtual_name_search_command(&mut self, pane: usize) {
        let title = self.language_pack.text("RES.SEARCH", "Search");
        let message = format!(
            "{} (*, ?)",
            self.language_pack
                .text("formNDRSearch.Caption.lName", "File name")
        );
        if let Some(scope) = VaultScope::capture(self, pane) {
            if !scope.current(self) {
                return;
            }
            self.prompt(&title, &message, "*", None, false, move |app, value, _| {
                let Some(value) = value.map(Zeroizing::new) else {
                    return;
                };
                if scope.current(app) {
                    app.vault_name_search(scope, &value);
                }
            });
            if let Some(dialog) = self.original_dialogs.last_mut() {
                dialog.vault_search_pane = Some(pane);
            }
        } else if let Some(origin) = RemoteSearchOrigin::capture(self, pane) {
            self.prompt(&title, &message, "*", None, false, move |app, value, _| {
                if let Some(value) = value
                    && origin.current(app)
                {
                    app.start_remote_name_search(origin, &value);
                }
            });
        }
    }

    fn start_remote_name_search(&mut self, origin: RemoteSearchOrigin, pattern: &str) {
        let masks = match ndr::tools::search_name_masks(pattern, false) {
            Ok(masks) => masks,
            Err(error) => {
                self.status = error;
                return;
            }
        };
        let Some(remote) = self.panes[origin.pane].remote.clone() else {
            return;
        };
        if remote
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let lease = BusyLease(remote.busy.clone());
        if let Ok(mut tree) = remote.tree.lock() {
            tree.cancel_pending();
        }
        let tx = self.async_tx.clone();
        let title = self.language_pack.text("RES.SEARCH", "Search");
        let modal = ModalProgress {
            stop: self.language_pack.text("RES.CANCEL", "Cancel"),
            stopping: None,
            stopping_text: self.language_pack.text(
                "formNDRSearch.Progress.Canceling",
                "Canceling the search...",
            ),
            kind: ModalKind::Search,
        };
        self.start_modal_task(title, modal, move |events, cancel| {
            let outcome = (|| {
                let mut fs = loop {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("Cancelled".into());
                    }
                    match remote.fs.try_lock() {
                        Ok(fs) => break fs,
                        Err(std::sync::TryLockError::Poisoned(_)) => {
                            return Err("FTP connection is unavailable".into());
                        }
                        Err(std::sync::TryLockError::WouldBlock) => {
                            thread::sleep(Duration::from_millis(10))
                        }
                    }
                };
                let mut last = None::<Instant>;
                remote_names(
                    fs.as_mut(),
                    &origin.root,
                    &masks,
                    &cancel,
                    |scanned, matches, path| {
                        if last.is_none_or(|at| at.elapsed() >= Duration::from_millis(50)) {
                            last = Some(Instant::now());
                            let _ = events.send(Event::Progress {
                                path: PathBuf::from(path),
                                files: scanned as u64,
                                bytes: matches as u64,
                            });
                        }
                    },
                )
            })();
            drop(lease);
            let _ = tx.send(AsyncResult::RemoteNameSearch {
                origin,
                outcome,
                cancel,
            });
            Ok(())
        });
    }

    pub(super) fn remote_name_search_done(
        &mut self,
        origin: RemoteSearchOrigin,
        outcome: Result<RemoteSearchResults, String>,
        cancelled: bool,
    ) {
        if cancelled || !origin.current(self) {
            return;
        }
        let results = match outcome {
            Ok(value) => value,
            Err(error) => {
                self.status = error;
                return;
            }
        };
        let message = self.virtual_search_message(results.hits.len(), results.truncated);
        self.status = message.clone();
        if results.hits.is_empty() {
            return;
        }
        let labels = results
            .hits
            .iter()
            .map(|hit| join_remote(&hit.parent, &hit.name))
            .collect();
        let title = self.language_pack.text("RES.SEARCH", "Search");
        self.choice_dialog(&title, &message, labels, 0, move |app, selection, _| {
            if !origin.current(app) {
                return;
            }
            let Some(hit) = selection.and_then(|i| results.hits.get(i)) else {
                return;
            };
            app.defer_network_tab_activation(origin.pane);
            let remote = app.panes[origin.pane].remote.as_mut().unwrap();
            remote.path = hit.parent.clone();
            app.panes[origin.pane].address = remote.address();
            app.pending_focus[origin.pane] = Some(hit.name.clone());
            app.refresh(origin.pane);
        });
    }

    fn vault_name_search(&mut self, scope: VaultScope, pattern: &str) {
        let masks = match ndr::tools::search_name_masks(pattern, false) {
            Ok(masks) => masks,
            Err(error) => {
                self.status = error;
                return;
            }
        };
        let Some(state) = self.panes[scope.pane].vault.as_mut() else {
            return;
        };
        let (ids, truncated) = match state.database.search_name_ids(
            scope.folder,
            &masks,
            HIT_LIMIT,
            Instant::now() + Duration::from_millis(40),
        ) {
            Ok(value) => value,
            Err(error) => {
                self.status = error;
                return;
            }
        };
        let mut labels = Vec::new();
        let mut valid = Vec::new();
        for id in ids {
            if let Ok((parent, name)) = state.database.search_name_location(scope.folder, id) {
                labels.push(parent.join(name).to_string_lossy().into_owned());
                valid.push(id);
            }
        }
        state.database.touch();
        let message = self.virtual_search_message(valid.len(), truncated);
        self.status = message.clone();
        if valid.is_empty() {
            return;
        }
        let pane = scope.pane;
        let title = self.language_pack.text("RES.SEARCH", "Search");
        self.choice_dialog(&title, &message, labels, 0, move |app, selection, _| {
            if !scope.current(app) {
                return;
            }
            let Some(id) = selection.and_then(|i| valid.get(i)).copied() else {
                return;
            };
            let Some(state) = app.panes[pane].vault.as_ref() else {
                return;
            };
            let Ok((parent, name)) = state.database.search_name_location(scope.folder, id) else {
                return;
            };
            let address = Zeroizing::new(state.file.join(parent).to_string_lossy().into_owned());
            app.pending_focus[pane] = Some(name);
            app.navigate_vault_address(pane, &address);
        });
        if let Some(dialog) = self.original_dialogs.last_mut() {
            dialog.vault_search_pane = Some(pane);
        }
    }
}
