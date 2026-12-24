//! User request (not in the original): inside an archive, delete, rename, new folder, empty file, copy or move into the archive (add),
//! move out of the archive (extract then delete), copy or move between archives. Only zip, 7z, tar, which the bundled 7-Zip can modify, are supported
//! (ndr::archive::can_modify). The original NexusFile could only extract archive items.
use super::original_dialogs::{DeleteWarningChoice, DeleteWarningMode};
use super::*;
use ndr::names;

/// Archive to modify: (first volume file, inner path "folder/" or "", known password).
pub(super) type EditableArchive = (PathBuf, String, Option<String>);

/// An archive operation owns only a directory it created exclusively.
/// Windows clock resolution and concurrent jobs cannot be used as
/// proof that a time-derived name is unique.
fn create_archive_stage_at(
    parent: &Path,
    prefix: &str,
    nonce: u128,
    serial: &std::sync::atomic::AtomicU64,
) -> std::io::Result<PathBuf> {
    loop {
        let id = serial.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!("ndr-{prefix}-{}-{nonce}-{id}", std::process::id()));
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

pub(super) fn create_archive_stage(prefix: &str) -> Result<PathBuf, String> {
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    create_archive_stage_at(&std::env::temp_dir(), prefix, nonce, &SERIAL)
        .map_err(|e| e.to_string())
}

/// A skipped child means the selected parent folder must remain in the source.
/// Conversely, skipping a destination folder keeps all selected items below it.
fn skipped_path_intersects(skipped: &[PathBuf], target: &Path) -> bool {
    skipped.iter().any(|path| {
        ndr::fsops::same_or_inside(path, target) || ndr::fsops::same_or_inside(target, path)
    })
}

#[test]
fn clipboard_stages_are_exclusive_even_with_identical_clock_values() {
    use std::sync::atomic::AtomicU64;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "ndr-clipboard-stage-test-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir(&root).unwrap();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let serial = AtomicU64::new(0);
    let occupied = root.join(format!("ndr-clipboard-{}-{nonce}-0", std::process::id()));
    std::fs::create_dir(&occupied).unwrap();
    std::fs::write(occupied.join("sentinel"), b"unowned").unwrap();
    let occupied_file = root.join(format!("ndr-clipboard-{}-{nonce}-1", std::process::id()));
    std::fs::write(&occupied_file, b"unowned file").unwrap();
    let allocated = std::thread::scope(|scope| {
        let jobs = (0..32u8)
            .map(|i| {
                let root = &root;
                let serial = &serial;
                scope.spawn(move || {
                    let stage = create_archive_stage_at(root, "clipboard", nonce, serial).unwrap();
                    std::fs::write(stage.join("a.txt"), [i]).unwrap();
                    (stage, i)
                })
            })
            .collect::<Vec<_>>();
        jobs.into_iter()
            .map(|job| job.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(
        allocated
            .iter()
            .map(|(p, _)| p)
            .collect::<std::collections::HashSet<_>>()
            .len(),
        32
    );
    for (path, i) in &allocated {
        assert_eq!(std::fs::read(path.join("a.txt")).unwrap(), [*i]);
    }
    std::fs::remove_dir_all(&allocated[0].0).unwrap();
    for (path, i) in &allocated[1..] {
        assert_eq!(std::fs::read(path.join("a.txt")).unwrap(), [*i]);
    }
    assert_eq!(
        std::fs::read(occupied.join("sentinel")).unwrap(),
        b"unowned"
    );
    assert_eq!(std::fs::read(occupied_file).unwrap(), b"unowned file");
}

/// Only record OverwriteNewer as skipped when the archive extractor actually
/// skips it. The extracted entry's timestamp is preserved in its staging file.
fn extraction_choice_skips(choice: ConflictChoice, from: &Path, to: &Path) -> bool {
    match choice {
        ConflictChoice::Skip => true,
        ConflictChoice::OverwriteNewer => match (
            std::fs::metadata(from).and_then(|m| m.modified()),
            std::fs::metadata(to).and_then(|m| m.modified()),
        ) {
            (Ok(source), Ok(destination)) => source <= destination,
            _ => true,
        },
        _ => false,
    }
}

impl App {
    /// That archive, when the pane is inside a modifiable archive.
    pub(super) fn editable_archive(&self, pane: usize) -> Option<EditableArchive> {
        let location = self.panes[pane].archive.as_ref()?;
        let file = ndr::archive::first_volume_path(&location.file);
        ndr::archive::can_modify(&file).then(|| {
            (
                file,
                location.prefix.clone(),
                (!location.password.is_empty()).then(|| location.password.clone()),
            )
        })
    }

    pub(super) fn archive_read_only_notice(&mut self) {
        self.notice_operation(&self.language_pack.text("NDR.OP_ARCHIVE_THIS_ARCHIVE_FORMAT_CANNOT_BE_CHANGED_ONLY_SINGLE_VOLUME", "This archive format cannot be changed. Only single-volume ZIP, 7z and TAR support adding, deleting or renaming entries."),
        );
    }

    /// Archive keys ("folder/file") of the selected items (or the cursor item when none).
    fn archive_target_keys(&self, pane: usize) -> Vec<String> {
        self.panes[pane]
            .targets()
            .into_iter()
            .map(|k| {
                k.to_string_lossy()
                    .replace('\\', "/")
                    .trim_end_matches('/')
                    .to_owned()
            })
            .filter(|k| !k.is_empty())
            .collect()
    }

    /// Ctrl+C / Ctrl+X on archive entries: materialize a snapshot for Windows
    /// CF_HDROP, and retain the archive origin for a later paste inside NDR.
    /// The work runs off the UI thread, so large archives don't freeze the UI.
    pub(super) fn copy_archive_to_clipboard(&mut self, pane: usize, moving: bool) {
        // Modeless archive jobs permit clipboard shortcuts. Do not mark an
        // already-running job as a clipboard extraction if admission fails.
        if !self.exclusive_io_available() {
            return;
        }
        self.archive_clipboard_notice = None;
        let Some(location) = self.panes[pane].archive.clone() else {
            return;
        };
        let file = ndr::archive::first_volume_path(&location.file);
        if !ndr::archive::bundled_can_browse(&file) {
            return self.warn_operation(&self.language_pack.text(
                "NDR.OP_ARCHIVE_THIS_ARCHIVE_FORMAT_IS_UNSUPPORTED_CLIPBOARD_COPY_CANNOT_START",
                "This archive format is unsupported; clipboard copy cannot start.",
            ));
        }
        if moving && !ndr::archive::can_modify(&file) {
            return self.archive_read_only_notice();
        }
        let keys = self.archive_target_keys(pane);
        if keys.is_empty() {
            return;
        }
        let sequence_before = native::clipboard_sequence_number();
        let tx = self.async_tx.clone();
        let password = (!location.password.is_empty()).then(|| location.password.clone());
        let title = if moving {
            self.language_pack
                .text("NDR.OP_ARCHIVE_CUT_FROM_ARCHIVE", "Cut from archive")
        } else {
            self.language_pack
                .text("NDR.OP_ARCHIVE_COPY_FROM_ARCHIVE", "Copy from archive")
        };
        self.archive_edit_task(title, &file.clone(), move |events, cancel| {
            let stage = create_archive_stage("clipboard")?;
            let prepared = (|| {
                let revision = if moving {
                    Some(ndr::archive::archive_edit_revision(&file)?)
                } else {
                    None
                };
                // An empty staging directory should never ask to overwrite a
                // file. Treat duplicate archive entries as a failure instead.
                let mut conflicts = |_: &Path, _: &Path| ConflictChoice::Cancel;
                let mut passwords = |archive: &Path, _: Option<&str>| {
                    super::commands::ask_password(events, cancel, archive)
                };
                let mut announced_total = false;
                ndr::archive::extract_entries(
                    &file,
                    &stage,
                    &keys,
                    password.as_deref(),
                    cancel,
                    &mut conflicts,
                    &mut passwords,
                    &mut |done, total, name| {
                        if !announced_total {
                            announced_total = true;
                            let _ = events.send(Event::Totals {
                                files: Some(total as u64),
                                bytes: None,
                            });
                        }
                        if done > 0 {
                            let _ = events.send(Event::Progress {
                                path: PathBuf::from(name),
                                files: done as u64,
                                bytes: 0,
                            });
                        }
                    },
                )?;
                if let Some(missing) = keys
                    .iter()
                    .find(|key| !stage.join(key.rsplit('/').next().unwrap_or(key)).exists())
                {
                    return Err(format!(
                        "Archive clipboard entry was not extracted: {missing}"
                    ));
                }
                if let Some(revision) = &revision {
                    ndr::archive::verify_archive_edit_revision(&file, revision)?;
                }
                tx.send(AsyncResult::ArchiveClipboardReady {
                    location,
                    keys,
                    stage: stage.clone(),
                    sequence_before,
                    moving,
                    revision,
                })
                .map_err(|e| e.to_string())
            })();
            if prepared.is_err() {
                let _ = ndr::archive::remove_staging_tree(&stage);
            }
            prepared
        });
        if let Some(job) = self.job.as_mut().filter(|job| !job.finished) {
            job.archive_clipboard_started = Some(Instant::now());
            job.modeless_progress = false;
        }
    }

    /// Finishing an extraction is not permission to clobber a clipboard that
    /// another application replaced while NDR was preparing virtual files.
    pub(super) fn archive_clipboard_ready(
        &mut self,
        location: ArchiveLocation,
        keys: Vec<String>,
        stage: PathBuf,
        sequence_before: u32,
        moving: bool,
        revision: Option<ndr::archive::ArchiveEditRevision>,
    ) {
        if !cfg!(test) && native::clipboard_sequence_number() != sequence_before {
            let _ = ndr::archive::remove_staging_tree(&stage);
            self.status = self.language_pack.text(
                "NDR.OP_ARCHIVE_THE_CLIPBOARD_CHANGED_WHILE_EXTRACTING_ARCHIVE_COPY_WAS_CANCELLED",
                "The clipboard changed while extracting; archive copy was cancelled.",
            );
            return;
        }
        let files: Vec<PathBuf> = keys
            .iter()
            .map(|key| stage.join(key.rsplit('/').next().unwrap_or(key)))
            .collect();
        // A cut is advertised as a COPY to other Windows apps: moving temp
        // files cannot safely remove items from the originating archive. NDR
        // itself uses `moving` and removes the archive entries only on success.
        if let Err(error) = (self.file_clipboard)(&files, false) {
            let _ = ndr::archive::remove_staging_tree(&stage);
            self.status = error;
            return;
        }
        let latest = ArchiveClipboard {
            location,
            keys,
            stage,
            sequence: native::clipboard_sequence_number(),
            moving,
            revision,
        };
        if let Some(previous) = self.archive_clipboard.replace(latest) {
            let _ = ndr::archive::remove_staging_tree(&previous.stage);
        }
        self.clipboard = None;
        self.clipboard_sequence = None;
        self.status = if moving {
            self.language_pack.text(
                "NDR.OP_ARCHIVE_ARCHIVE_ITEMS_CUT_PASTING_IN_NDR_MOVES_THEM_FROM",
                "Archive items cut. Pasting in NDR moves them from the archive.",
            )
        } else {
            self.language_pack.text(
                "NDR.OP_ARCHIVE_ARCHIVE_ITEMS_COPIED_TO_THE_CLIPBOARD",
                "Archive items copied to the clipboard.",
            )
        };
        self.archive_clipboard_notice = Some((Instant::now(), moving));
        self.egui_ctx.request_repaint();
    }

    pub(super) fn archive_clipboard_move_done(
        &mut self,
        archive: &Path,
        sequence: u32,
        remaining: Vec<String>,
        revision: Option<ndr::archive::ArchiveEditRevision>,
    ) {
        let Some(clip) = self.archive_clipboard.as_mut().filter(|c| {
            c.sequence == sequence
                && ndr::names::equals_ignore_case(
                    &ndr::archive::first_volume_path(&c.location.file).to_string_lossy(),
                    &archive.to_string_lossy(),
                )
        }) else {
            return;
        };
        if !remaining.is_empty() {
            clip.keys = remaining;
            clip.revision = revision;
            return;
        }
        // Do not clear a newer external clipboard, even if a paste job took a
        // long time. Clearing a completed cut matches normal file cut/paste.
        let can_remove_stage = cfg!(test)
            || native::clipboard_sequence_number() != sequence
            || native::clipboard_text("").is_ok();
        if can_remove_stage {
            if let Some(clip) = self.archive_clipboard.take() {
                let _ = ndr::archive::remove_staging_tree(&clip.stage);
            }
        } else if let Some(clip) = self.archive_clipboard.as_mut() {
            // If another program holds the clipboard open, Windows may still
            // advertise these staged file paths. Keep ownership of the stage
            // so a later copy/paste can retry instead of leaking it forever.
            clip.keys.clear();
            clip.moving = false;
        }
    }

    pub(super) fn paste_archive_clipboard(&mut self, pane: usize, clip: ArchiveClipboard) {
        if self.panes[pane].remote.is_some() || super::panes::is_drives(&self.panes[pane].path) {
            self.notice_operation(&self.language_pack.text(
                "NDR.OP_ARCHIVE_ARCHIVE_CLIPBOARD_ITEMS_CANNOT_BE_PASTED_TO_THIS_LOCATION",
                "Archive clipboard items cannot be pasted to this location.",
            ));
            return;
        }
        let into = if self.panes[pane].archive.is_some() {
            let Some(editable) = self.editable_archive(pane) else {
                return self.archive_read_only_notice();
            };
            Some(editable)
        } else {
            None
        };
        let destination = self.panes[pane].path.clone();
        let notify = clip
            .moving
            .then_some((self.async_tx.clone(), clip.sequence));
        if clip.moving && clip.revision.is_none() {
            return self.notice_operation(
                "Archive cut source could not be verified; cut the remaining entries again.",
            );
        }
        self.archive_transfer_out_location(
            clip.location,
            clip.keys,
            destination,
            into,
            clip.moving,
            notify,
            clip.revision,
        );
    }

    /// Job that modifies the archive (progress window, cancellable). Both panes are reread when done (report_job).
    fn archive_edit_task(
        &mut self,
        title: String,
        archive: &Path,
        task: impl FnOnce(&Sender<Event>, &AtomicBool) -> Result<(), String> + Send + 'static,
    ) {
        let progress = super::file_operation::ProgressInfo {
            from: Some(archive.to_string_lossy().into_owned()),
            caption: Some(title.clone()),
            ..Default::default()
        };
        self.start_archive_progress_task(title, progress, move |events, cancel| {
            task(&events, &cancel)
        });
    }

    /// Virtual members cannot be sent to the Windows Recycle Bin. Reuse
    /// the same three-button permanent-delete fallback as remote files.
    pub(super) fn archive_delete(&mut self, pane: usize) {
        let Some((file, _, password)) = self.editable_archive(pane) else {
            return self.archive_read_only_notice();
        };
        let keys = self.archive_target_keys(pane);
        let Some(first) = keys
            .first()
            .map(|k| k.rsplit('/').next().unwrap_or(k).to_owned())
        else {
            return;
        };
        self.delete_warning(
            DeleteWarningMode::NetworkDelete,
            keys.len(),
            &first,
            move |app, choice, _| {
                if choice == DeleteWarningChoice::No {
                    return;
                }
                let title = app
                    .language_pack
                    .text("NDR.OP_ARCHIVE_DELETE_FROM_ARCHIVE", "Delete from archive");
                app.archive_edit_task(title, &file.clone(), move |_, cancel| {
                    ndr::archive::delete_entries(&file, &keys, password.as_deref(), cancel)
                });
            },
        );
    }

    /// Renames archive items (original TfRename, asks per item and renames all at once after every name is decided).
    pub(super) fn archive_rename(&mut self, pane: usize) {
        let Some(archive) = self.editable_archive(pane) else {
            return self.archive_read_only_notice();
        };
        let items: Vec<(String, bool)> = self
            .target_entries(pane)
            .into_iter()
            .map(|e| {
                (
                    e.path
                        .to_string_lossy()
                        .replace('\\', "/")
                        .trim_end_matches('/')
                        .to_owned(),
                    e.is_dir,
                )
            })
            .filter(|(k, _)| !k.is_empty())
            .collect();
        self.archive_rename_step(pane, archive, items, 0, Vec::new());
    }

    fn archive_rename_step(
        &mut self,
        pane: usize,
        archive: EditableArchive,
        items: Vec<(String, bool)>,
        index: usize,
        mut renames: Vec<(String, String)>,
    ) {
        let Some((key, is_dir)) = items.get(index).cloned() else {
            if renames.is_empty() {
                return;
            }
            let (file, _, password) = archive;
            let focus = renames
                .last()
                .map(|(_, to)| to.rsplit('/').next().unwrap_or(to).to_owned());
            self.pending_focus[pane] = focus;
            let title = self
                .language_pack
                .text("NDR.OP_ARCHIVE_RENAME_IN_ARCHIVE", "Rename in archive");
            return self.archive_edit_task(title, &file.clone(), move |_, cancel| {
                // Rename every selected entry in one transaction. Otherwise a
                // later rename failure leaves earlier items permanently changed.
                ndr::archive::rename_entries(&file, &renames, password.as_deref(), cancel)
            });
        };
        let file_name = key.rsplit('/').next().unwrap_or(&key).to_owned();
        let (name, extension) = names::split_for_rename(&file_name, is_dir);
        let count = items.len();
        let shown = file_name.clone();
        self.rename_dialog(
            &shown,
            &name,
            &extension,
            index + 1,
            count,
            move |app, value, _| {
                let Some((new_name, new_extension)) = value else {
                    return app.archive_rename_step(pane, archive, items, usize::MAX, renames);
                };
                let target = if new_extension.is_empty() {
                    new_name
                } else {
                    format!("{new_name}.{new_extension}")
                };
                if !target.is_empty() && target != file_name {
                    let parent = key
                        .rsplit_once('/')
                        .map(|(p, _)| format!("{p}/"))
                        .unwrap_or_default();
                    renames.push((key.clone(), format!("{parent}{target}")));
                }
                app.archive_rename_step(pane, archive, items, index + 1, renames);
            },
        );
    }

    /// New folder in the current archive folder (same text as the original new folder box).
    pub(super) fn archive_new_folder(&mut self, pane: usize) {
        let Some((file, prefix, password)) = self.editable_archive(pane) else {
            return self.archive_read_only_notice();
        };
        let title = self.root_text("TITLE_NEWFOLDER", "New Folder");
        let message = self.root_text("MSG_NEWFOLDER", "Type a folder name to be created.");
        self.prompt_file_name(
            &title,
            &message,
            &names::new_folder_default_name(),
            move |app, value, _| {
                let Some(name) = value.filter(|v| !v.trim().is_empty()) else {
                    return;
                };
                app.pending_focus[pane] = Some(name.clone());
                let title = app.language_pack.text(
                    "NDR.OP_ARCHIVE_NEW_FOLDER_IN_ARCHIVE",
                    "New folder in archive",
                );
                app.archive_edit_task(title, &file.clone(), move |_, cancel| {
                    ndr::archive::add_folder(&file, &prefix, &name, password.as_deref(), cancel)
                });
            },
        );
    }

    /// Empty file in the current archive folder.
    pub(super) fn archive_empty_file(&mut self, pane: usize) {
        let Some((file, prefix, password)) = self.editable_archive(pane) else {
            return self.archive_read_only_notice();
        };
        let title = self.root_text("TITLE_CREATEEMPTYFILE", "Create an empty file");
        let message = self.root_text(
            "MSG_CREATEEMPTYFILE",
            "0 byte file will be created.\nType a new file name to be created.",
        );
        self.prompt_file_name(&title, &message, "", move |app, value, _| {
            let Some(name) = value.filter(|v| !v.trim().is_empty()) else {
                return;
            };
            app.pending_focus[pane] = Some(name.clone());
            let title = app.language_pack.text(
                "NDR.OP_ARCHIVE_EMPTY_FILE_IN_ARCHIVE",
                "Empty file in archive",
            );
            app.archive_edit_task(title, &file.clone(), move |_, cancel| {
                let holder = create_archive_stage("empty")?;
                let result = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(holder.join(&name))
                    .map_err(|e| e.to_string())
                    .and_then(|created| {
                        drop(created);
                        ndr::archive::add_entries(
                            &file,
                            &prefix,
                            &[holder.join(&name)],
                            password.as_deref(),
                            cancel,
                        )
                    });
                let _ = ndr::archive::remove_staging_tree(&holder);
                result
            });
        });
    }

    /// Drop location on an archive pane: an archive folder row (item path = archive key) gives that folder ("folder/"), otherwise None (current folder).
    pub(super) fn archive_drop_prefix(&self, pane: usize, destination: &Path) -> Option<String> {
        self.panes[pane].archive.as_ref()?;
        let row = self.panes[pane]
            .entries
            .iter()
            .find(|e| e.is_dir && !e.is_parent() && !e.drive && e.path == destination)?;
        let key = row.path.to_string_lossy().replace('\\', "/");
        Some(format!("{}/", key.trim_end_matches('/')))
    }

    /// Adds local files and folders to the current folder of the archive pane `target`. A move deletes the sources after everything is added.
    pub(super) fn archive_add_into(&mut self, target: usize, sources: Vec<PathBuf>, moving: bool) {
        self.archive_add_into_at(target, None, sources, moving);
    }

    /// Same as archive_add_into, but with `prefix` the items go into that archive folder ("folder/") (a dropped folder row).
    pub(super) fn archive_add_into_at(
        &mut self,
        target: usize,
        prefix: Option<String>,
        sources: Vec<PathBuf>,
        moving: bool,
    ) {
        let Some((file, current, password)) = self.editable_archive(target) else {
            return self.archive_read_only_notice();
        };
        let prefix = prefix.unwrap_or(current);
        if sources.is_empty() {
            return;
        }
        if sources.iter().any(|s| ndr::fsops::same_or_inside(&file, s)) {
            return self.notice_operation(&self.language_pack.text(
                "NDR.OP_ARCHIVE_AN_ARCHIVE_CANNOT_BE_ADDED_INTO_ITSELF",
                "An archive cannot be added into itself.",
            ));
        }
        let title = if moving {
            self.language_pack
                .text("NDR.OP_ARCHIVE_MOVE_INTO_ARCHIVE", "Move into archive")
        } else {
            self.language_pack
                .text("NDR.OP_ARCHIVE_COPY_INTO_ARCHIVE", "Copy into archive")
        };
        self.archive_edit_task(title, &file.clone(), move |events, cancel| {
            let mut conflicts = |source: &Path, entry: &ndr::archive::ArchiveEntry, retry| {
                ask_add_conflict(events, cancel, &file, source, entry, retry)
            };
            let transfer = if moving {
                ndr::archive::move_entries_with
            } else {
                ndr::archive::add_entries_with
            };
            transfer(
                &file,
                &prefix,
                &sources,
                password.as_deref(),
                cancel,
                &mut conflicts,
            )?;
            Ok(())
        });
    }

    /// Moves or copies the selected items of archive pane `source` to the other side: if the other side is a modifiable archive, extract to a temp folder and add
    /// them to it; if it is a local folder, extract into that folder. A move then deletes them from the original archive (only when it is modifiable).
    pub(super) fn archive_transfer_out(
        &mut self,
        source: usize,
        keys: Vec<String>,
        destination: PathBuf,
        into: Option<EditableArchive>,
        moving: bool,
    ) {
        let Some(location) = self.panes[source].archive.clone() else {
            return;
        };
        self.archive_transfer_out_location(location, keys, destination, into, moving, None, None);
    }

    fn archive_transfer_out_location(
        &mut self,
        location: ArchiveLocation,
        keys: Vec<String>,
        destination: PathBuf,
        into: Option<EditableArchive>,
        moving: bool,
        notify: Option<(WakeSender<AsyncResult>, u32)>,
        cut_revision: Option<ndr::archive::ArchiveEditRevision>,
    ) {
        let file = ndr::archive::first_volume_path(&location.file);
        if moving && !ndr::archive::can_modify(&file) {
            return self.archive_read_only_notice();
        }
        if keys.is_empty() {
            return;
        }
        // Both panes may browse different folders of the very same ZIP/7z/TAR.
        // This is a supported operation, provided no selected source could
        // be overwritten by its projected destination (especially on cut).
        let same_archive = into.as_ref().is_some_and(|(target, _, _)| {
            ndr::names::equals_ignore_case(&file.to_string_lossy(), &target.to_string_lossy())
        });
        if same_archive {
            let prefix = &into.as_ref().expect("same-archive target").1;
            if ndr::archive::validate_same_archive_transfer(&keys, prefix).is_err() {
                return self.notice_operation(&self.language_pack.text("NDR.OP_ARCHIVE_INVALID_SELF_TRANSFER", "An item cannot be copied or moved onto itself or into one of its descendants inside the same archive."));
            }
        }
        let password = (!location.password.is_empty()).then(|| location.password.clone());
        let title = if moving {
            self.language_pack
                .text("NDR.OP_ARCHIVE_MOVE_OUT_OF_ARCHIVE", "Move out of archive")
        } else {
            self.language_pack
                .text("NDR.OP_ARCHIVE_COPY_OUT_OF_ARCHIVE", "Copy out of archive")
        };
        self.archive_edit_task(title, &file.clone(), move |events, cancel| {
            let revision = match cut_revision {
                Some(revision) => {
                    ndr::archive::verify_archive_edit_revision(&file, &revision)?;
                    Some(revision)
                }
                None if moving || same_archive => Some(ndr::archive::archive_edit_revision(&file)?),
                None => None,
            };
            let mut published_revision = None;
            // Destinations that may have been skipped at a conflict (skip, overwrite older). Those items stay in the archive even on a move (a folder keeps the whole folder).
            let mut held: Vec<PathBuf> = Vec::new();
            let mut conflicts = |from: &Path, to: &Path| {
                let choice = super::commands::ask_conflict(events, cancel, from, to);
                if extraction_choice_skips(choice, from, to) {
                    held.push(to.to_path_buf());
                }
                choice
            };
            let mut passwords = |archive: &Path, _: Option<&str>| {
                super::commands::ask_password(events, cancel, archive)
            };
            let name_of = |k: &String| k.rsplit('/').next().unwrap_or(k).to_owned();
            let kept: Vec<String> = match &into {
                Some((target_file, target_prefix, target_password)) => {
                    let stage = create_archive_stage("archive-move")?;
                    let result = (|| {
                        ndr::archive::extract_entries(
                            &file,
                            &stage,
                            &keys,
                            password.as_deref(),
                            cancel,
                            &mut conflicts,
                            &mut passwords,
                            &mut |_, _, _| {},
                        )?;
                        // Every selected root must exist in our empty stage.
                        // Never silently omit a root before a move can delete
                        // its original archive entry.
                        let extracted: Vec<PathBuf> =
                            keys.iter().map(|k| stage.join(name_of(k))).collect();
                        if let Some(missing) = extracted.iter().find(|p| !p.exists()) {
                            return Err(format!(
                                "Archive transfer entry was not extracted: {}",
                                missing.display()
                            ));
                        }
                        let mut add_conflicts =
                            |source: &Path, entry: &ndr::archive::ArchiveEntry, retry| {
                                ask_add_conflict(events, cancel, target_file, source, entry, retry)
                            };
                        // Same archive, different panes: preserve the source's
                        // cached password if the other pane has not opened it.
                        let add_password = target_password.as_deref().or(if same_archive {
                            password.as_deref()
                        } else {
                            None
                        });
                        let skipped = if same_archive {
                            let (skipped, updated) = ndr::archive::transfer_entries_within_archive(
                                target_file,
                                target_prefix,
                                &extracted,
                                &keys,
                                revision.as_ref().ok_or("Missing archive source revision")?,
                                add_password,
                                cancel,
                                &mut add_conflicts,
                                moving,
                            )?;
                            published_revision = updated;
                            skipped
                        } else {
                            if let Some(revision) = &revision {
                                ndr::archive::verify_archive_edit_revision(&file, revision)?;
                            }
                            ndr::archive::add_entries_with(
                                target_file,
                                target_prefix,
                                &extracted,
                                add_password,
                                cancel,
                                &mut add_conflicts,
                            )?
                        };
                        Ok::<_, String>(
                            keys.iter()
                                .filter(|k| {
                                    skipped_path_intersects(&skipped, &stage.join(name_of(k)))
                                })
                                .cloned()
                                .collect(),
                        )
                    })();
                    let _ = ndr::archive::remove_staging_tree(&stage);
                    result?
                }
                None => {
                    std::fs::create_dir_all(&destination).map_err(|e| e.to_string())?;
                    ndr::archive::extract_entries(
                        &file,
                        &destination,
                        &keys,
                        password.as_deref(),
                        cancel,
                        &mut conflicts,
                        &mut passwords,
                        &mut |_, _, _| {},
                    )?;
                    keys.iter()
                        .filter(|k| {
                            let target = destination.join(name_of(k));
                            skipped_path_intersects(&held, &target)
                        })
                        .cloned()
                        .collect()
                }
            };
            if moving {
                let moved: Vec<String> =
                    keys.iter().filter(|k| !kept.contains(k)).cloned().collect();
                if !same_archive {
                    published_revision = ndr::archive::delete_entries_at_revision(
                        &file,
                        &moved,
                        password.as_deref(),
                        cancel,
                        revision.as_ref().ok_or("Missing archive source revision")?,
                        !kept.is_empty(),
                    )
                    .map_err(|error| {
                        format!("Archive transfer committed; source removal incomplete: {error}")
                    })?;
                }
                if let Some((sender, sequence)) = notify {
                    let _ = sender.send(AsyncResult::ArchiveClipboardMoveDone {
                        archive: file.clone(),
                        sequence,
                        remaining: kept,
                        revision: published_revision,
                    });
                }
            }
            Ok(())
        });
    }
}

/// When the archive already has the name (on the job thread): ask with the original TfFileExists. The destination side shows "archive\inner path" with that item's size and time.
/// Overwrite = replace (folders merge), replace folder = delete then add, newer only = only when the source is newer, rename = ask for a new name.
fn ask_add_conflict(
    events: &Sender<Event>,
    cancel: &AtomicBool,
    archive: &Path,
    source: &Path,
    entry: &ndr::archive::ArchiveEntry,
    rename_retry: bool,
) -> ndr::archive::AddConflict {
    use ndr::archive::AddConflict;
    let shown = archive.join(entry.key.replace('/', "\\"));
    let snapshot = fsops::ConflictSnapshot {
        source: fsops::ConflictSide::read(source),
        destination: fsops::ConflictSide::virtual_item(
            entry.is_dir,
            entry.size_known.then_some(entry.size),
            entry.modified,
        ),
        remote: false,
    };
    let choice = if rename_retry {
        ConflictChoice::Rename
    } else {
        super::commands::ask_conflict_snapshot(events, cancel, source, &shown, false, snapshot)
    };
    match choice {
        ConflictChoice::Overwrite | ConflictChoice::Resume => AddConflict::Merge,
        ConflictChoice::ReplaceFolder => AddConflict::Replace,
        ConflictChoice::OverwriteNewer => {
            let newer = match (
                std::fs::metadata(source).and_then(|m| m.modified()).ok(),
                entry.modified,
            ) {
                (Some(new), Some(old)) => new > old,
                _ => true,
            };
            if newer {
                AddConflict::Merge
            } else {
                AddConflict::Skip
            }
        }
        ConflictChoice::Skip => AddConflict::Skip,
        ConflictChoice::Cancel => AddConflict::Cancel,
        ConflictChoice::Rename => {
            let name = source
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let (tx, rx) = std::sync::mpsc::channel();
            let event = if rename_retry {
                Event::RenameTargetRetry {
                    name,
                    occupied: entry
                        .key
                        .trim_end_matches(['/', '\\'])
                        .rsplit(['/', '\\'])
                        .next()
                        .unwrap_or(&entry.key)
                        .to_owned(),
                    reply: tx,
                }
            } else {
                Event::RenameTarget { name, reply: tx }
            };
            if events.send(event).is_err() {
                return AddConflict::Cancel;
            }
            loop {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    return AddConflict::Cancel;
                }
                match rx.recv_timeout(std::time::Duration::from_millis(100)) {
                    Ok(Some(new_name))
                        if !new_name.trim().is_empty()
                            && compat::validate_name(&new_name).is_ok() =>
                    {
                        return AddConflict::Rename(new_name);
                    }
                    Ok(_) => return AddConflict::Skip,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(_) => return AddConflict::Cancel,
                }
            }
        }
    }
}

#[cfg(test)]
mod archive_move_safety_tests {
    use super::*;

    #[test]
    fn skipped_nested_items_keep_the_parent_source_on_a_move() {
        let root = PathBuf::from("C:\\ndr-test\\target");
        let nested = root.join("folder").join("deep").join("unmoved.txt");
        assert!(skipped_path_intersects(&[nested], &root.join("folder")));
        assert!(!skipped_path_intersects(
            &[root.join("other.txt")],
            &root.join("folder")
        ));
        assert!(skipped_path_intersects(
            &[root.join("folder")],
            &root.join("folder").join("deep").join("unmoved.txt")
        ));
    }

    #[test]
    fn newer_only_keeps_source_only_when_not_actually_transferred() {
        let root = std::env::temp_dir().join(format!(
            "ndr-move-conflict-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("source.txt");
        let target = root.join("target.txt");
        std::fs::write(&source, b"source").unwrap();
        std::fs::write(&target, b"target").unwrap();
        filetime::set_file_mtime(&source, filetime::FileTime::from_unix_time(200, 0)).unwrap();
        filetime::set_file_mtime(&target, filetime::FileTime::from_unix_time(100, 0)).unwrap();
        assert!(!extraction_choice_skips(
            ConflictChoice::OverwriteNewer,
            &source,
            &target
        ));
        assert!(extraction_choice_skips(
            ConflictChoice::Skip,
            &source,
            &target
        ));
        filetime::set_file_mtime(&target, filetime::FileTime::from_unix_time(300, 0)).unwrap();
        assert!(extraction_choice_skips(
            ConflictChoice::OverwriteNewer,
            &source,
            &target
        ));
        std::fs::remove_dir_all(root).unwrap();
    }
}
