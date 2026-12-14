//! Ports the C# NDR pane commands (selection, navigation, view, hidden items, folder size).
use super::*;

/// C# ChangeAttributesAsync progress state.
pub(super) struct AttributeRun {
    pane: usize,
    origin_path: PathBuf,
    origin_tab: usize,
    origin_generation: u64,
    origin_search: bool,
    origin_vault: Option<(PathBuf, i64, PathBuf)>,
    paths: Vec<PathBuf>,
    index: usize,
    completed: usize,
    skipped: usize,
    errors: Vec<String>,
    /// Original FUN_0043657c: applied or skipped items (those that did not fail) are unmarked in the list (Select(index, false)). Items from the cancelled one on stay marked.
    processed: Vec<PathBuf>,
}

impl AttributeRun {
    fn current(&self, app: &App) -> bool {
        let pane = &app.panes[self.pane];
        pane.path == self.origin_path
            && pane.tab == self.origin_tab
            && pane.pending_local_navigation.is_none()
            && pane.archive.is_none()
            && pane.remote.is_none()
            && pane.search_results == self.origin_search
            && (!self.origin_search || pane.generation == self.origin_generation)
            && match (&self.origin_vault, pane.vault.as_ref()) {
                (None, None) => true,
                (Some((file, folder, mount)), Some(vault)) => {
                    vault.file == *file
                        && vault.folder() == *folder
                        && !vault.database.backing_removed()
                        && !vault
                            .database
                            .expired(ndr::vault::SessionPolicy::from_settings(&app.settings))
                        && app.vault_has_filesystem(self.pane)
                        && app.command_directory(self.pane) == *mount
                }
                _ => false,
            }
    }
}

/// Merge the existing ordered marks with the row order. Bulk collection
/// avoids N tree insert/remove pairs and preserves skipped or stale marks
/// exactly as the original loop did.
fn inverted_marks(entries: &[Entry], selected: &RowMarks, folders: bool) -> RowMarks {
    let mut marks = selected.iter().peekable();
    let estimate = entries.len().saturating_sub(selected.len());
    // A nearly full selection generally inverts to a sparse result.
    // Preserve Build235's low-overhead loop instead of allocating a
    // dense result based solely on the directory size.
    if estimate < 2048 {
        let mut rows = Vec::with_capacity(estimate);
        for (index, entry) in entries.iter().enumerate() {
            let marked = marks.next_if_eq(&index).is_some();
            let eligible = !entry.drive && (!entry.is_dir || folders);
            if marked != eligible {
                rows.push(index);
            }
        }
        rows.extend(marks);
        return RowMarks::from_rows(rows);
    }
    let mut source = entries.iter().enumerate();
    let rows = std::iter::from_fn(|| {
        for (index, entry) in source.by_ref() {
            let marked = marks.next_if_eq(&index).is_some();
            let eligible = !entry.drive && (!entry.is_dir || folders);
            if marked != eligible {
                return Some(index);
            }
        }
        marks.next()
    });
    RowMarks::from_bounded_rows(entries.len(), estimate, rows)
}

/// Reference implementation retained only for exact regression comparisons.
#[cfg(test)]
fn button_marks_reference(entries: &[Entry], selected: &mut BTreeSet<usize>, folders_too: bool) {
    let files: Vec<usize> = (0..entries.len())
        .filter(|&i| !entries[i].is_dir && !entries[i].drive)
        .collect();
    let folders: Vec<usize> = (0..entries.len())
        .filter(|&i| entries[i].is_dir && !entries[i].drive && !entries[i].is_parent())
        .collect();
    let add = |selected: &mut BTreeSet<usize>, folders_too: bool| {
        selected.extend(files.iter().copied());
        if folders_too {
            selected.extend(folders.iter().copied());
        }
    };
    if selected.is_empty() {
        return add(selected, folders_too);
    }
    let all_folders = folders.iter().all(|i| selected.contains(i));
    let all_files = files.iter().all(|i| selected.contains(i));
    if all_folders && all_files {
        selected.clear();
        add(selected, false);
    } else {
        add(selected, all_files);
    }
}

/// A linear merge determines the toggle state and builds the next ordered
/// mark set in bulk. Avoid per-row B-tree lookup or insertion.
fn button_marks(entries: &[Entry], selected: &mut RowMarks, folders_too: bool) {
    let (include_folders, retain_old) = if selected.is_empty() {
        (folders_too, false)
    } else {
        let mut marks = selected.iter().peekable();
        let (mut all_files, mut all_folders) = (true, true);
        for (i, entry) in entries.iter().enumerate() {
            let marked = marks.next_if_eq(&i).is_some();
            if entry.drive || entry.is_parent() || marked {
                continue;
            }
            if entry.is_dir {
                all_folders = false;
            } else {
                all_files = false;
            }
            if !all_files && !all_folders {
                break;
            }
        }
        if all_files && all_folders {
            (false, false)
        } else {
            (all_files, true)
        }
    };
    let mut marks = selected.iter().peekable();
    let mut source = entries.iter().enumerate();
    let rows = std::iter::from_fn(|| {
        for (i, entry) in source.by_ref() {
            let marked = marks.next_if_eq(&i).is_some();
            let eligible =
                !entry.drive && (!entry.is_dir || (include_folders && !entry.is_parent()));
            if eligible || (retain_old && marked) {
                return Some(i);
            }
        }
        if retain_old { marks.next() } else { None }
    });
    *selected = RowMarks::from_bounded_rows(entries.len(), entries.len(), rows);
}

#[cfg(test)]
mod invert_marks_tests {
    use super::*;
    fn fixture(count: usize) -> Vec<Entry> {
        (0..count)
            .map(|i| Entry {
                path: (PathBuf::new()).into(),
                name: if i == 0 { "..".into() } else { String::new() },
                is_dir: i % 13 == 0,
                drive: i % 97 == 3,
                size: i as u64,
                modified: None,
                hidden: false,
                attributes: 0,
            })
            .collect()
    }
    #[test]
    fn bulk_select_button_matches_original_toggle_and_preserves_stale_marks() {
        for count in [0, 1, 4, 10, 257, 4096] {
            let entries = fixture(count);
            let mut cases = vec![BTreeSet::new(), (0..count + 3).collect()];
            for step in [2, 3, 7, 17] {
                cases.push((0..count + 3).step_by(step).collect());
            }
            cases.push(
                entries
                    .iter()
                    .enumerate()
                    .filter_map(|(i, e)| (!e.is_dir && !e.drive).then_some(i))
                    .collect(),
            );
            if count <= 10 {
                for bits in 0..(1usize << (count + 2)) {
                    cases.push((0..count + 2).filter(|&i| bits & (1 << i) != 0).collect());
                }
            }
            for marks in cases {
                for folders in [false, true] {
                    let mut small = marks.clone();
                    let mut large: RowMarks = marks.iter().copied().collect();
                    for _ in 0..3 {
                        button_marks_reference(&entries, &mut small, folders);
                        button_marks(&entries, &mut large, folders);
                        assert_eq!(
                            large.iter().collect::<BTreeSet<_>>(),
                            small,
                            "rows={count}, initial={marks:?}, folders={folders}"
                        );
                    }
                }
            }
        }
    }

    fn previous(entries: &[Entry], mut marked: BTreeSet<usize>, folders: bool) -> BTreeSet<usize> {
        for (i, entry) in entries.iter().enumerate() {
            if entry.drive || (entry.is_dir && !folders) {
                continue;
            }
            if !marked.insert(i) {
                marked.remove(&i);
            }
        }
        marked
    }
    #[test]
    fn merge_invert_preserves_parent_drive_and_out_of_range_marks() {
        for n in [0, 1, 20, 257, 4096] {
            let rows = fixture(n);
            for stride in [1, 2, 7, 17, 4097] {
                let marks: BTreeSet<_> = (0..n + 3).step_by(stride).collect();
                for folders in [false, true] {
                    let compact: RowMarks = marks.iter().copied().collect();
                    let actual = inverted_marks(&rows, &compact, folders);
                    assert_eq!(
                        actual.iter().collect::<BTreeSet<_>>(),
                        previous(&rows, marks.clone(), folders)
                    );
                    assert_eq!(inverted_marks(&rows, &actual, folders), compact);
                }
            }
        }
    }
    #[test]
    #[ignore = "actual million-row mark creation against Build235 bulk Vec"]
    fn direct_bulk_marks_actual_ab() {
        let rows = fixture(1_000_000);
        for (label, marks) in [
            ("empty", RowMarks::default()),
            ("half", (0..rows.len()).step_by(2).collect()),
            ("all", (0..rows.len()).collect()),
        ] {
            let old = || {
                let mut marks = marks.iter().peekable();
                let mut out = Vec::with_capacity(rows.len().saturating_sub(marks.len()));
                for (i, e) in rows.iter().enumerate() {
                    let marked = marks.next_if_eq(&i).is_some();
                    if marked != (!e.drive) {
                        out.push(i);
                    }
                }
                out.extend(marks);
                RowMarks::from_rows(out)
            };
            let expected = old();
            let mut samples = [Vec::new(), Vec::new()];
            for round in 0..7 {
                for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let t = Instant::now();
                    let actual = if mode == 0 {
                        old()
                    } else {
                        inverted_marks(&rows, &marks, true)
                    };
                    let elapsed = t.elapsed().as_secs_f64() * 1000.0;
                    assert_eq!(actual, expected);
                    if round > 0 {
                        samples[mode].push(elapsed);
                    }
                }
            }
            samples.iter_mut().for_each(|s| s.sort_by(f64::total_cmp));
            eprintln!(
                "DIRECT_MARKS_AB kind={label} old_ms={:.3} new_ms={:.3}",
                (samples[0][2] + samples[0][3]) / 2.0,
                (samples[1][2] + samples[1][3]) / 2.0
            );
        }
    }

    #[test]
    #[ignore = "explicit million-row selection inversion A/B"]
    fn invert_marks_million_ab() {
        // Build234's linear bulk algorithm, not the older N-insert loop.
        fn previous_bulk(entries: &[Entry], selected: &BTreeSet<usize>) -> BTreeSet<usize> {
            let mut marks = selected.iter().copied().peekable();
            let mut rows = Vec::with_capacity(entries.len().saturating_sub(selected.len()));
            for (index, entry) in entries.iter().enumerate() {
                let marked = marks.next_if_eq(&index).is_some();
                if marked != (!entry.drive) {
                    rows.push(index);
                }
            }
            rows.extend(marks);
            rows.into_iter().collect()
        }
        let rows = fixture(1_000_000);
        for (label, marks) in [
            ("all", (0..rows.len()).collect::<BTreeSet<_>>()),
            ("half", (0..rows.len()).step_by(2).collect()),
            ("empty", BTreeSet::new()),
        ] {
            let expected = previous(&rows, marks.clone(), true);
            let mut samples = [Vec::new(), Vec::new()];
            for round in 0..5 {
                for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let compact: RowMarks = marks.iter().copied().collect();
                    let start = Instant::now();
                    if mode == 0 {
                        let result = previous_bulk(&rows, &marks);
                        samples[mode].push(start.elapsed().as_secs_f64() * 1000.0);
                        assert_eq!(result, expected);
                    } else {
                        let result = inverted_marks(&rows, &compact, true);
                        samples[mode].push(start.elapsed().as_secs_f64() * 1000.0);
                        assert!(result.iter().eq(expected.iter().copied()));
                    }
                }
            }
            samples.iter_mut().for_each(|v| v.sort_by(f64::total_cmp));
            eprintln!(
                "INVERT_AB {label} old_ms={:.3} new_ms={:.3} samples={samples:?}",
                samples[0][2], samples[1][2]
            );
        }
    }
}

impl App {
    fn side_name(&self, pane: usize) -> String {
        if pane == 0 {
            self.catalog("NDR.UI_COMPARE_LEFT", "왼쪽", "Left")
        } else {
            self.catalog("NDR.UI_COMPARE_RIGHT", "오른쪽", "Right")
        }
    }

    /// Original bSelectAllClick (0x431450, vertical bar "select all" button, skin theme). Whether folders are included = setting (selectfolder) XOR Shift.
    /// Without marks SelectAll(folders). With marks: if all folders and files are selected, clear and select files only; if all files only, include folders; otherwise add files.
    pub(super) fn original_button_select_all(&mut self, shift: bool) {
        let folders_too = self.settings.flag("SelectFolders", false) != shift;
        let pane = &mut self.panes[self.active];
        button_marks(&pane.entries, &mut pane.selected, folders_too);
    }

    /// Original miInvertSelectionClick (0x43163c, skin theme): flips files always and folders only when the setting (selectfolder) is on.
    /// Drive items are never selected (Select skips kind 4). The memory for "Restore Selection" is not changed.
    pub(super) fn original_invert_selection(&mut self) {
        let folders = self.settings.flag("SelectFolders", false);
        let pane = &mut self.panes[self.active];
        if pane.entries.len() >= 4096 {
            pane.selected = inverted_marks(&pane.entries, &pane.selected, folders);
        } else {
            for (i, entry) in pane.entries.iter().enumerate() {
                if entry.drive || (entry.is_dir && !folders) {
                    continue;
                }
                if !pane.selected.insert(i) {
                    pane.selected.remove(&i);
                }
            }
        }
    }

    /// Original miSelectSameExtClick (0x431720) / miSelectSameNameClick (0x431a04) (skin theme): when the cursor is a file, if any file with the same extension (or the name without extension)
    /// is unmarked, mark them all; if all are marked, unmark them all (other marks stay).
    /// For same extension, when the cursor is a folder, all folders flip the same way. Same name works only on files.
    pub(super) fn original_select_same(&mut self, same_extension: bool) {
        let pane = &mut self.panes[self.active];
        if pane.loading {
            return;
        }
        let Some(focused) = pane
            .entries
            .get(pane.cursor)
            .filter(|e| !e.drive && !e.is_parent())
        else {
            return;
        };
        let rows: Vec<usize> = if !focused.is_dir {
            let key = |name: &str| {
                if same_extension {
                    ndr::parity::list_extension(name).to_owned()
                } else {
                    ndr::parity::list_stem(name).to_owned()
                }
            };
            let wanted = key(&focused.name);
            (0..pane.entries.len())
                .filter(|&i| {
                    !pane.entries[i].is_dir
                        && !pane.entries[i].drive
                        && ndr::names::equals_ignore_case(&key(&pane.entries[i].name), &wanted)
                })
                .collect()
        } else if same_extension {
            (0..pane.entries.len())
                .filter(|&i| {
                    pane.entries[i].is_dir && !pane.entries[i].drive && !pane.entries[i].is_parent()
                })
                .collect()
        } else {
            return;
        };
        let select = rows.iter().any(|i| !pane.selected.contains(i));
        for i in rows {
            if select {
                pane.selected.insert(i);
            } else {
                pane.selected.remove(&i);
            }
        }
    }

    /// Original CopySelection (list -> +0xd08): when a file job starts, the current marks are saved for "Restore Selection" (miRestoreLastSel).
    pub(super) fn remember_marks(&mut self) {
        let pane = &self.panes[self.active];
        let mut rows: Vec<usize> = pane.selected.iter().collect();
        rows.sort_unstable();
        self.last_selection[self.active] = rows
            .into_iter()
            .filter_map(|i| pane.entries.get(i).map(|e| e.path.to_path_buf()))
            .collect();
    }

    /// C# GoToRootAsync: the archive top inside an archive, otherwise the drive root (unchanged when already at the root). Remote goes to "/".
    pub(super) fn go_root(&mut self) {
        let i = self.active;
        if self.panes[i].remote.is_some() {
            return self.ftp_root(i);
        }
        if let Some(location) = self.panes[i].archive.as_mut() {
            if !location.prefix.is_empty() {
                location.prefix.clear();
                self.refresh(i);
            }
            return;
        }
        let path =
            std::path::absolute(&self.panes[i].path).unwrap_or_else(|_| self.panes[i].path.clone());
        let Some(root) = path.ancestors().last().map(Path::to_path_buf) else {
            return;
        };
        if !ndr::names::equals_ignore_case(
            &root.to_string_lossy(),
            &self.panes[i].path.to_string_lossy(),
        ) {
            self.navigate(i, root, true);
        }
    }

    /// Original FUN_00443f14 case 0x33 (GoToLastDest, Ctrl+Backspace): when the last destination (+0xe20) is set and PathFileExistsW, the active pane
    /// goes there (local mode, FUN_00459968); otherwise nothing happens. Previously NDR showed the C# notice "no last destination folder yet".
    pub(super) fn go_last_destination(&mut self) {
        let destination = self.settings.text("LastDestination", "");
        if destination.trim().is_empty() || !Path::new(&destination).exists() {
            return;
        }
        self.navigate(self.active, destination.into(), true);
    }

    /// C# ToggleHiddenAsync: toggles the active pane's hidden item display, stores it in the settings (Left/RightShowHiddenFiles, ShowHiddenFiles) and refreshes.
    pub(super) fn toggle_hidden(&mut self) {
        let i = self.active;
        let visible = !self.panes[i].show_hidden;
        self.panes[i].show_hidden = visible;
        self.settings.set_flag(
            if i == 0 {
                "LeftShowHiddenFiles"
            } else {
                "RightShowHiddenFiles"
            },
            visible,
        );
        let any = self.panes[0].show_hidden || self.panes[1].show_hidden;
        self.settings.set_flag("ShowHiddenFiles", any);
        // Original miShowHiddenClick (0x4348e0): calls refresh (FUN_00487ce8) with (keep cursor 1, keep marks 0).
        self.panes[i].selected.clear();
        self.refresh(i);
        let side = self.side_name(i);
        self.status = if visible {
            super::file_commands::operation_format(
                &self.language_pack,
                "NDR.OP_PANE_HIDDEN_SHOWN",
                "{0} pane hidden items shown",
                &[&side],
            )
        } else {
            super::file_commands::operation_format(
                &self.language_pack,
                "NDR.OP_PANE_HIDDEN_HIDDEN",
                "{0} pane hidden items hidden",
                &[&side],
            )
        };
    }

    /// C# SetViewStyle: stores "Auto"/"Details"/"Names"/"Thumbnails" in Left/RightViewStyle and reports it in the status line.
    pub(super) fn set_view_style(&mut self, style: &str) {
        let i = self.active;
        self.settings.set_text(
            if i == 0 {
                "LeftViewStyle"
            } else {
                "RightViewStyle"
            },
            style,
        );
        let side = self.side_name(i);
        let shown = match style {
            "Auto" => self.catalog("NDR.OP_PANE_VIEW_AUTO", "자동", "Auto"),
            "Details" => self.catalog("NDR.OP_PANE_VIEW_DETAILS", "자세히", "Details"),
            "Names" => self.catalog("NDR.OP_PANE_VIEW_NAMES", "이름", "Names"),
            "Thumbnails" => self.catalog("NDR.OP_PANE_VIEW_THUMBNAILS", "미리 보기", "Thumbnails"),
            _ => style.to_owned(),
        };
        self.status = super::file_commands::operation_format(
            &self.language_pack,
            "NDR.OP_PANE_STYLE_STATUS",
            "{0} pane view: {1}",
            &[&side, &shown],
        );
    }

    /// C# CalculateSelectedFolderSizeAsync: each path once, items inside chosen folders left out, counted in a progress window, then a summary box.
    /// The skin theme follows original miCalculateSelectedFolderSizeClick (0x4457d4): collects only folders (kind 1) among the targets (marks, otherwise the cursor),
    /// and if any, clears the marks and hands them to the pane folder size count (FUN_0048efa8). Sizes appear in the list's size cell (no summary box).
    pub(super) fn calculate_folder_size(&mut self) {
        let i = self.active;
        let pane = &self.panes[i];
        if pane.archive.is_some() || pane.remote.is_some() {
            return;
        }
        let mut rows: Vec<usize> = if pane.selected.is_empty() {
            vec![pane.cursor]
        } else {
            pane.selected.iter().collect()
        };
        rows.sort_unstable();
        rows.retain(|&r| {
            pane.entries
                .get(r)
                .is_some_and(|e| e.is_dir && !e.drive && !e.is_parent())
        });
        if rows.is_empty() {
            return;
        }
        self.panes[i].selected.clear();
        for row in rows {
            let path = self.panes[i].entries[row].path.to_path_buf();
            if let Some(token) = self.panes[i].folder_auto_pending.remove(&path) {
                token.store(true, Ordering::Relaxed);
            }
            self.panes[i].folder_auto_times.remove(&path);
            self.panes[i].folder_auto_backoff.remove(&path);
            self.panes[i].folder_auto_visible.remove(&path);
            self.panes[i].folder_auto_paths.remove(&path);
            self.folder_size_cache.remove(&path);
            // Preserve a completed value until the explicit calculation
            // finishes; only a never-measured row uses the progress marker.
            if !self.panes[i]
                .folder_sizes
                .get(&path)
                .is_some_and(Option::is_some)
            {
                self.panes[i].folder_sizes.remove(&path);
                self.panes[i].folder_bytes.remove(&path);
            }
            self.enqueue_folder_size(i, row);
        }
    }

    /// C# ChangeAttributesAsync: an attributes window per item. Cancel stops, skip goes to the next item, apply to all applies to all remaining items (including the current one)
    /// and ends. Applying runs separately and moves on to the next item when done. At the end it refreshes and reports through an error window or the status line.
    pub(super) fn change_attributes(&mut self) {
        let i = self.active;
        if self.panes[i].remote.is_some() {
            return self.ftp_change_attributes(i);
        }
        if self.panes[i].archive.is_some() {
            return self.warn_operation(&self.catalog(
                "NDR.UI_PAIR_366CCD9D479C3750",
                "압축 파일 안에서는 속성을 바꿀 수 없습니다.",
                "Attributes cannot be changed inside an archive.",
            ));
        }
        let paths = self.command_targets(i);
        if paths.is_empty() {
            return self.warn_operation(&self.catalog(
                "NDR.OP_ATTRIBUTES_SELECT",
                "속성을 바꿀 파일이나 폴더를 선택하세요.",
                "Select the files or folders to change.",
            ));
        }
        self.attribute_step(AttributeRun {
            pane: i,
            origin_path: self.panes[i].path.clone(),
            origin_tab: self.panes[i].tab,
            origin_generation: self.panes[i].generation,
            origin_search: self.panes[i].search_results,
            origin_vault: self.panes[i].vault.as_ref().map(|vault| {
                (
                    vault.file.clone(),
                    vault.folder(),
                    self.command_directory(i),
                )
            }),
            paths,
            index: 0,
            completed: 0,
            skipped: 0,
            errors: vec![],
            processed: vec![],
        });
    }

    pub(super) fn attribute_step(&mut self, mut run: AttributeRun) {
        if !run.current(self) {
            return;
        }
        let Some(path) = run.paths.get(run.index).cloned() else {
            return self.finish_attributes(run);
        };
        self.attribute_dialog(&path, move |app, action, changes, _| {
            if !run.current(app) {
                return;
            }
            match (action, changes) {
                (super::original_dialogs::AttributeAction::Cancel, _) => app.finish_attributes(run),
                (super::original_dialogs::AttributeAction::Skip, _) | (_, None) => {
                    if action == super::original_dialogs::AttributeAction::Skip {
                        run.skipped += 1;
                    }
                    run.processed.push(run.paths[run.index].clone());
                    run.index += 1;
                    app.attribute_step(run);
                }
                (action, Some(changes)) => {
                    let all = action == super::original_dialogs::AttributeAction::ApplyToAll;
                    let targets: Vec<PathBuf> = if all {
                        run.paths[run.index..].to_vec()
                    } else {
                        vec![run.paths[run.index].clone()]
                    };
                    if !app.mutation_paths_available(&targets) {
                        return app.finish_attributes(run);
                    }
                    let tx = app.async_tx.clone();
                    thread::spawn(move || {
                        let errors = ndr::tools::change_attributes_and_time(&targets, &changes);
                        let failed = |path: &PathBuf| {
                            errors
                                .iter()
                                .any(|e| e.starts_with(&format!("{}: ", path.display())))
                        };
                        run.processed
                            .extend(targets.iter().filter(|p| !failed(p)).cloned());
                        run.errors.extend(errors);
                        run.completed += targets.len();
                        run.index = if all { run.paths.len() } else { run.index + 1 };
                        let _ = tx.send(AsyncResult::AttributesApplied(run));
                    });
                }
            }
        });
    }

    pub(super) fn finish_attributes(&mut self, run: AttributeRun) {
        if !run.current(self) {
            return;
        }
        let pane = &mut self.panes[run.pane];
        let processed: HashSet<&Path> = run.processed.iter().map(PathBuf::as_path).collect();
        let rows: Vec<usize> = pane
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| processed.contains(e.path.as_path().as_ref()))
            .map(|(row, _)| row)
            .collect();
        for row in rows {
            pane.selected.remove(&row);
        }
        // Skip/cancel did not change the filesystem. In particular, a
        // refresh would discard a recursive result set and all remaining
        // marks even though the user only skipped one of its rows.
        if run.completed > 0 {
            self.refresh(run.pane);
        }
        let n = |value: usize| {
            ndr::parity::format_size(value as u64, "B", true)
                .trim_end_matches(" B")
                .to_owned()
        };
        if !run.errors.is_empty() {
            let title = self.catalog(
                "NDR.UI_PAIR_1628D71196EA0682",
                "일부 항목의 속성을 변경하지 못했습니다.",
                "Some attributes could not be changed.",
            );
            let text = run
                .errors
                .iter()
                .take(80)
                .cloned()
                .collect::<Vec<_>>()
                .join("\r\n");
            self.text = Some(TextDocument { title, text });
        } else if run.completed > 0 && run.skipped > 0 {
            self.status = super::file_commands::operation_format(
                &self.language_pack,
                "NDR.OP_ATTRIBUTES_CHANGED_SKIPPED",
                "Changed {0} items and skipped {1}.",
                &[&n(run.completed), &n(run.skipped)],
            );
        } else if run.completed > 0 {
            self.status = super::file_commands::operation_format(
                &self.language_pack,
                "NDR.OP_ATTRIBUTES_CHANGED",
                "Changed the attributes of {0} items.",
                &[&n(run.completed)],
            );
        } else if run.skipped > 0 {
            self.status = super::file_commands::operation_format(
                &self.language_pack,
                "NDR.OP_ATTRIBUTES_SKIPPED",
                "Skipped {0} items.",
                &[&n(run.skipped)],
            );
        }
    }
}
