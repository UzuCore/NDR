//! Background filesystem job lifecycle. The UI never performs file I/O here.
//! Keep per-job conflict state, bounded event polling and completion reports together.
use super::*;

/// Keep at most one look-ahead control event. Coalesce consecutive
/// progress messages without allocating a per-frame event Vec, while
/// charging the budget for every message removed from the receiver.
fn next_job_event(
    receiver: &mpsc::Receiver<Event>,
    remaining: &mut usize,
    deferred: &mut Option<Event>,
    disconnected: &mut bool,
) -> Option<Event> {
    let mut take = || {
        if *remaining == 0 {
            return None;
        }
        let event = match receiver.try_recv() {
            Ok(event) => event,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                *disconnected = true;
                return None;
            }
        };
        *remaining -= 1;
        Some(event)
    };
    let mut event = deferred.take().or_else(&mut take)?;
    if matches!(event, Event::Progress { .. }) {
        while let Some(next) = take() {
            if matches!(next, Event::Progress { .. }) {
                event = next;
            } else {
                *deferred = Some(next);
                break;
            }
        }
    }
    Some(event)
}

#[cfg(test)]
mod bounded_events_tests {
    use super::*;
    #[test]
    fn batch4981_progress_coalescing_preserves_control_order_and_raw_budget() {
        let (tx, rx) = mpsc::channel();
        for i in 0..3 {
            tx.send(Event::Progress {
                path: PathBuf::from("owned"),
                bytes: i,
                files: i,
            })
            .unwrap();
        }
        tx.send(Event::Fatal("marker".into())).unwrap();
        tx.send(Event::Progress {
            path: PathBuf::from("owned"),
            bytes: 4,
            files: 4,
        })
        .unwrap();
        tx.send(Event::Finished {
            cancelled: false,
            files: 5,
            bytes: 5,
        })
        .unwrap();
        let mut budget = 4;
        let mut deferred = None;
        let mut disconnected = false;
        assert!(matches!(
            next_job_event(&rx, &mut budget, &mut deferred, &mut disconnected),
            Some(Event::Progress { bytes: 2, .. })
        ));
        assert_eq!(budget, 0);
        assert!(
            matches!(next_job_event(&rx,&mut budget,&mut deferred,&mut disconnected),Some(Event::Fatal(s)) if s=="marker")
        );
        assert!(next_job_event(&rx, &mut budget, &mut deferred, &mut disconnected).is_none());
        budget = 2;
        assert!(matches!(
            next_job_event(&rx, &mut budget, &mut deferred, &mut disconnected),
            Some(Event::Progress { bytes: 4, .. })
        ));
        assert!(matches!(
            next_job_event(&rx, &mut budget, &mut deferred, &mut disconnected),
            Some(Event::Finished { bytes: 5, .. })
        ));
        assert!(next_job_event(&rx, &mut budget, &mut deferred, &mut disconnected).is_none());
        assert!(!disconnected);
        drop(tx);
        budget = 1;
        assert!(next_job_event(&rx, &mut budget, &mut deferred, &mut disconnected).is_none());
        assert!(disconnected);
    }
}

impl App {
    /// Shared admission check for native reservations and delete preparation.
    pub(super) fn native_reservation_available(
        &mut self,
        reservation: Option<&file_operation::TransferReservation>,
    ) -> bool {
        self.native_reservation_available_inner(reservation, false)
    }
    fn native_reservation_available_inner(
        &mut self,
        reservation: Option<&file_operation::TransferReservation>,
        independent_archive_peer: bool,
    ) -> bool {
        if self.exclusive_io_busy() {
            self.status = self.language_pack.text(
                "NDR.OP_JOB_FINISH_FIRST",
                "Finish the current operation first.",
            );
            return false;
        }
        let active = self
            .job
            .iter()
            .chain(self.background_jobs.iter())
            .filter(|j| !j.finished);
        let count = active.clone().count();
        // A scoped archive stays the primary job, with at most one
        // verified native operation as its background peer. Other unreserved
        // workers and synchronous mutations remain exclusive.
        let shares_archive = independent_archive_peer
            && reservation.is_some()
            && count == 1
            && self.delete_preparation.is_none()
            && self.delete_route_pending.is_none()
            && self
                .job
                .as_ref()
                .is_some_and(|j| !j.finished && j.archive_copy_scope.is_some());
        if (reservation.is_none() && (count > 0 || self.delete_preparation.is_some()))
            || (active.clone().any(|job| job.reservation.is_none()) && !shares_archive)
        {
            self.status = self.catalog(
                "NDR.OP_JOB_FINISH_FIRST",
                "진행 중인 작업을 먼저 마치세요.",
                "Finish the current operation first.",
            );
            return false;
        }
        if let Some(request) = reservation {
            let conflicts = active
                .filter_map(|job| job.reservation.as_ref())
                .chain(
                    self.delete_preparation
                        .iter()
                        .map(|preparation| &preparation.reservation),
                )
                .any(|running| request.overlaps(running));
            if conflicts {
                self.status = self.catalog(
                    "NDR.OP_JOB_PATH_BUSY",
                    "같은 파일 경로를 사용하는 다른 작업이 진행 중입니다.",
                    "Another operation is using the same file paths.",
                );
                return false;
            }
            if count + usize::from(self.delete_preparation.is_some()) >= 16 {
                self.status = self.catalog(
                    "NDR.OP_JOB_LIMIT",
                    "파일 작업은 최대 16개까지 동시에 실행할 수 있습니다.",
                    "At most 16 concurrent file operations are allowed.",
                );
                return false;
            }
        }
        // Do not keep a copy-first proof after admitting any other
        // native operation or synchronous mutation.
        for job in self.job.iter_mut().chain(self.background_jobs.iter_mut()) {
            job.native_archive_peer = None;
        }
        true
    }

    /// Synchronous native changes (rename, creation, attributes) must not
    /// mutate a path reserved by another worker or a delete preflight.
    pub(super) fn mutation_paths_available(&mut self, paths: &[PathBuf]) -> bool {
        let request = file_operation::TransferReservation::deleting(paths);
        self.native_reservation_available(Some(&request))
    }

    /// Permanent delete goes through its original warning, protected-item
    /// scan and final worker admission. Read-only eligibility checks here
    /// do not replace any of those steps. Shell recycling stays exclusive.
    pub(super) fn delete_paths_available(&mut self, paths: &[PathBuf], recycle: bool) -> bool {
        let reservation = file_operation::TransferReservation::deleting(paths);
        let independent_archive_peer = !recycle
            && self.archive_peer_scope().is_some_and(|scope| {
                scope.allows_delete(paths, self.settings.flag("UseDescriptionFile", true))
            });
        self.native_reservation_available_inner(Some(&reservation), independent_archive_peer)
    }
    fn archive_peer_scope(&self) -> Option<&archive_concurrency::ArchiveCopyScope> {
        if self.exclusive_io_busy()
            || self.delete_preparation.is_some()
            || self.delete_route_pending.is_some()
            || self.background_jobs.iter().any(|j| !j.finished)
        {
            return None;
        }
        self.job
            .as_ref()
            .filter(|j| !j.finished)
            .and_then(|j| j.archive_copy_scope.as_ref())
    }
    pub(super) fn start_job(
        &mut self,
        title: String,
        operation: Operation,
        report: file_operation::JobReport,
        progress: Option<file_operation::ProgressInfo>,
    ) {
        let reservation = file_operation::TransferReservation::from_operation(&operation);
        let independent_archive_peer = self.archive_peer_scope().is_some_and(|scope| {
            scope.allows_operation(&operation, self.settings.flag("UseDescriptionFile", true))
        });
        if !self.native_reservation_available_inner(reservation.as_ref(), independent_archive_peer)
        {
            return;
        }
        let active = self.job.as_ref().is_some_and(|j| !j.finished);
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let mut job = Job::new(rx, cancel, title);
        self.next_job_serial = self.next_job_serial.wrapping_add(1);
        job.serial = self.next_job_serial;
        job.reservation = reservation;
        job.folder_mutations = Some(pane_chrome::FolderMutationScope::from_operation(&operation));
        // C# ErrorResolver: copy/move/delete ask on each error (wipe asks all at once at the end).
        let options = fsops::OperationOptions {
            remove_read_only: self.settings.flag("RemoveReadOnlyWhenCopying", true),
            use_descriptions: self.settings.flag("UseDescriptionFile", true),

            interactive_errors: matches!(
                operation,
                Operation::Copy { .. }
                    | Operation::Delete { .. }
                    | Operation::DeleteSkipping { .. }
            ),
            prompt_rename: matches!(operation, Operation::Copy { .. }),
            incremental_progress: matches!(
                &operation,
                Operation::Copy { .. }
                    | Operation::Delete { .. }
                    | Operation::DeleteSkipping { .. }
            ),
            delete_files_hint: if matches!(
                &operation,
                Operation::Delete { recycle: false, .. } | Operation::DeleteSkipping { .. }
            ) {
                progress.as_ref().and_then(|p| p.total_files)
            } else {
                None
            },
            copy_conflict_policy: job
                .reservation
                .as_ref()
                .map(|r| Arc::clone(&r.conflict_policy)),
        };
        let language = self.language_pack.clone();
        if !active {
            self.conflict_all = None;
        }
        job.report = report;
        job.progress = progress;
        // Collect the optional copy-first reservation on the I/O worker,
        // before it starts writing. No extra metadata probes on the UI.
        let peer_candidate = (!self.native_jobs_busy()
            && matches!(
                &operation,
                Operation::Copy {
                    move_files: false,
                    ..
                }
            ))
        .then(|| Arc::new(std::sync::OnceLock::new()));
        job.native_archive_peer = peer_candidate.clone();
        if independent_archive_peer {
            // Keep both cancel buttons visible by default, and preserve
            // user drag offsets. Tiny viewports can still drag the areas.
            let offset = self.archive_peer_offset();
            if let Some(archive) = self.job.as_mut() {
                archive.progress_offset = -offset;
            }
            job.progress_offset = offset;
        }
        if active {
            self.background_jobs.push(job);
        } else {
            self.job = Some(job);
        }
        // Cancel speculative recursive I/O before launching the writer.
        self.sync_folder_size_activity();
        thread::spawn(move || {
            if let Some(slot) = peer_candidate
                && !flag.load(Ordering::Relaxed)
                && let Some(scope) = archive_concurrency::ArchiveCopyScope::for_native_copy(
                    &operation,
                    options.use_descriptions,
                )
            {
                let _ = slot.set(scope);
            }
            fsops::run_with_locale(operation, tx, flag, options, Some(language));
        });
    }
    pub(super) fn archive_peer_offset(&self) -> egui::Vec2 {
        if self.egui_ctx.content_rect().height() >= 420.0 {
            egui::vec2(0.0, 100.0)
        } else {
            egui::vec2(35.0, 55.0)
        }
    }
    pub(super) fn poll_active_job_events(&mut self) {
        let mut finished = None;
        let mut close_modal = false;
        let mut failed_modal = false;
        // Never drain an unbounded number of filesystem notifications inside
        // one UI frame. Retain the last progress snapshot between important
        // events, but preserve the ordering of conflicts, errors and finish.
        const MAX_EVENTS_PER_JOB_PER_FRAME: usize = 96;
        let mut remaining = MAX_EVENTS_PER_JOB_PER_FRAME;
        let mut deferred = None;
        let mut disconnected = false;
        while let Some(event) = self.job.as_ref().and_then(|job| {
            next_job_event(
                &job.receiver,
                &mut remaining,
                &mut deferred,
                &mut disconnected,
            )
        }) {
            let Some(job) = self.job.as_mut() else { break };
            match event {
                Event::Progress { path, bytes, files } => {
                    job.path = path.to_string_lossy().into_owned();
                    job.bytes = bytes;
                    job.files = files;
                }
                Event::Conflict {
                    source,
                    destination,
                    allow_resume,
                    snapshot,
                    reply,
                } => self.ask_file_conflict_snapshot(
                    source,
                    destination,
                    allow_resume,
                    snapshot,
                    reply,
                ),
                Event::Target {
                    source,
                    destination,
                } => job.target = Some((source, destination)),
                Event::Error { path, message } => job.errors.push(if path.as_os_str().is_empty() {
                    message
                } else {
                    format!("{}: {message}", path.display())
                }),
                Event::DeleteCommentWarning { path, message } => {
                    if let Some((count, _)) = job.delete_comment_warning.as_mut() {
                        *count = count.saturating_add(1);
                    } else {
                        job.delete_comment_warning =
                            Some((1, format!("{}: {message}", path.display())));
                    }
                }
                Event::Failure {
                    path,
                    message,
                    can_continue,
                    reply,
                } => {
                    job.errors.push(format!("{}: {message}", path.display()));
                    job.interactive += 1;
                    self.ask_file_failure(path, message, can_continue, reply);
                }
                Event::Skipped { .. } => job.skipped += 1,
                Event::SkippedCount { count } => job.skipped += count,
                Event::Inventory(inventory) => {
                    job.inventory = Some(inventory);
                    if let Some(progress) = job.progress.as_mut() {
                        progress.total_files = inventory.complete().then_some(inventory.files);
                        progress.total_bytes = (inventory.complete() && progress.prefer_bytes)
                            .then_some(inventory.bytes);
                    }
                }
                Event::Totals { files, bytes } => {
                    if let Some(progress) = job.progress.as_mut() {
                        if files.is_some() {
                            progress.total_files = files;
                        }
                        if bytes.is_some() {
                            progress.total_bytes = bytes;
                        }
                    }
                }
                Event::RenameTarget { name, reply } => self.ask_rename_target(name, reply),
                Event::RenameTargetRetry {
                    name,
                    occupied,
                    reply,
                } => {
                    self.rename_collision_notice(&occupied);
                    self.ask_rename_target(name, reply);
                }
                Event::Fatal(message) => job.fatal = Some(message),
                Event::Password { archive, reply } => {
                    self.password_request = Some(PasswordRequest { archive, reply });
                }
                Event::ChangeVolume { volume, reply } => {
                    // Original 0x439593: wsprintf(ARC_CHANGEVOL, volume name) -> TfMsgBox(TITLE_ERROR, "", text, 0x31). OK (1) retries.
                    let title = self.language_pack.text("RES.TITLE_ERROR", "Error");
                    let text = self
                        .language_pack
                        .text(
                            "RES.ARC_CHANGEVOL",
                            "%s\nPlease, insert a disk containing this file and click 'OK'",
                        )
                        .replacen("%s", &volume, 1);
                    self.message_box(
                        &title,
                        "",
                        &text,
                        ndr::msgbox::MB_OKCANCEL | ndr::msgbox::MB_ICONEXCLAMATION,
                        move |_, answer, _| {
                            let _ = reply.send(answer == ndr::msgbox::IDOK);
                        },
                    );
                }
                Event::Finished {
                    cancelled,
                    files,
                    bytes,
                } => {
                    job.finished = true;
                    if job.modal.is_some() {
                        close_modal = true;
                        continue;
                    }
                    // File operations report committed terminal counts, even
                    // zero after cancellation/rollback. Legacy generic jobs
                    // may send zero as a sentinel and retain their own status.
                    let authoritative = job.reservation.is_some()
                        || matches!(
                            &job.report,
                            file_operation::JobReport::Delete { .. }
                                | file_operation::JobReport::Shred
                                | file_operation::JobReport::Transfer { .. }
                        );
                    if files > 0 || authoritative {
                        job.files = files;
                    }
                    if bytes > 0 || authoritative {
                        job.bytes = bytes;
                    }
                    finished = Some(cancelled);
                }
            }
        }
        // A panic or an early worker exit can close the channel without
        // sending Finished. Release the reservation and report failure,
        // rather than leaving a permanently busy progress window. A normal
        // Finished followed by disconnect is not a second completion.
        if disconnected
            && let Some(job) = self.job.as_mut()
            && !job.finished
        {
            job.finished = true;
            failed_modal = job.modal.take().is_some();
            if job.fatal.is_none() {
                job.fatal = Some(
                    self.language_pack
                        .text("NDR.OP_TRANSFER_OPERATION_FAILED", "Operation failed"),
                );
            }
            finished = Some(false);
        }
        if close_modal || finished.is_some() {
            if let Some(path) = self.job.as_mut().and_then(|job| job.tree_delete.take()) {
                let tx = self.async_tx.clone();
                thread::spawn(move || {
                    let gone = std::fs::symlink_metadata(&path)
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
                    let _ = tx.send(AsyncResult::TreeDeleteChecked { path, gone });
                });
            }
            if let Some(scope) = self
                .job
                .as_mut()
                .and_then(|job| job.folder_mutations.take())
            {
                self.invalidate_folder_mutations(&scope);
            }
        }
        if close_modal {
            self.job = None;
        }
        if let Some(cancelled) = finished {
            self.report_job(cancelled);
        }
        if failed_modal {
            self.job = None;
        }
    }
    pub(super) fn poll_background_jobs(&mut self) {
        if self.background_jobs.is_empty() {
            return;
        }
        let primary = self.job.take();
        // Keep the existing allocation across frames. Taking the whole Vec
        // discarded its capacity and allocated a new Vec on every repaint
        // while concurrent copies were running. There are at most 15
        // background jobs, so shifting these few Job handles in place is
        // preferable to a heap allocation on every 33 ms frame.
        let mut index = 0;
        let mut remaining = self.background_jobs.len();
        while remaining > 0 {
            let job = self.background_jobs.remove(index);
            self.job = Some(job);
            self.poll_active_job_events();
            if let Some(job) = self.job.take() {
                if !job.finished {
                    self.background_jobs.insert(index, job);
                    index += 1;
                }
            }
            remaining -= 1;
        }
        self.job = primary;
    }
}
