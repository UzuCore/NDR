use super::*;

#[test]
fn tilde_fit_matches_legacy_unicode_scalar_boundaries() {
    fn legacy(ui: &egui::Ui, text: &str, max: f32, font: &egui::FontId) -> String {
        let chars: Vec<char> = text.chars().collect();
        let fit = (1..=chars.len())
            .take_while(|&n| text_width(ui, &chars[..n].iter().collect::<String>(), font) <= max)
            .last()
            .unwrap_or(0);
        if fit == 0 {
            return "~".into();
        }
        let mut out: String = chars[..fit - 1].iter().collect();
        out.push('~');
        out
    }
    let ctx = egui::Context::default();
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let font = egui::FontId::proportional(14.0);
            for text in [
                "",
                "a",
                "a-long-folder-name",
                "A\u{00e9}B",
                "\u{d55c}\u{ae00}\u{d3f4}\u{b354}",
                "e\u{0301}x\u{1f680}",
            ] {
                for width in [0.0, 1.0, 8.0, 16.0, 30.0, 64.0, 160.0, 1024.0] {
                    assert_eq!(
                        fit_with_tilde(ui, text, width, &font),
                        legacy(ui, text, width, &font),
                        "{text:?} at {width}"
                    );
                }
            }
        });
    });
}

#[test]
fn batch1131_ordered_background_tree_save_and_warm_acknowledgment() {
    let root = std::env::temp_dir().join(format!(
        "ndr-tree-writer-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let settings = ndr::settings::Settings::default();
    let mut form = FolderTreeForm::new(&settings, &root, vec![], vec![]);
    form.drive = root.to_string_lossy().into_owned();
    form.tree = Tree::with_root(&form.drive);
    let parent = form.tree.root.unwrap();
    form.tree.add_child(parent, "a");
    form.tree.assign_rows();
    form.cache_file = Some(folder_tree::cache_file(
        &form.tree_folder,
        &root,
        None,
        &form.options,
    ));
    form.dirty = true;
    form.writer = TreeWriter::start();
    assert!(form.writer.is_some());
    let warm = form.finish_tree().expect("warm tree");
    let until = Instant::now() + Duration::from_secs(5);
    while !warm.saved.as_ref().unwrap().load(Ordering::Acquire) {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(5));
    }
    let mut changed = (*warm.tree).clone();
    changed.add_child(changed.root.unwrap(), "b");
    changed.assign_rows();
    form.tree = changed;
    form.dirty = true;
    let newest = form.finish_tree().unwrap();
    while !newest.saved.as_ref().unwrap().load(Ordering::Acquire) {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        folder_tree::load_file(&newest.file).unwrap().to_lines(),
        newest.tree.to_lines()
    );
    drop(form);
    thread::sleep(Duration::from_millis(50));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn f10_shutdown_retries_latest_partial_cache_after_writer_backpressure() {
    let (root, _ctx, mut app) = super::super::tools_tests::fixture("f10-exit-backpressure", "en");
    let drive = root.join("drive");
    let profile = root.join("profile");
    fs::create_dir_all(drive.join("a/deep")).unwrap();
    fs::create_dir_all(drive.join("b/unvisited")).unwrap();
    let mut form = lazy_form(&drive, &profile);
    form.start_scan_cached(None, None, true);
    wait_scan(&mut form);
    let file = form.cache_file.clone().unwrap();
    assert!(form.partial.is_some());
    // Hold the bounded receiver until one accepted write fills it.
    // Two later snapshots then fail enqueue deterministically.
    let (tx, rx) = mpsc::sync_channel::<TreeWrite>(1);
    let pending = Arc::new(AtomicUsize::new(0));
    let writer = TreeWriter {
        tx,
        pending: pending.clone(),
    };
    form.writer = Some(writer.clone());
    let accepted = form.finish_tree().unwrap();
    fn restore(form: &mut FolderTreeForm, warm: &WarmTree) {
        form.tree = (*warm.tree).clone();
        form.partial = warm.partial.clone();
        form.persistent = warm.persistent.clone();
        form.dirty = true;
    }
    restore(&mut form, &accepted);
    let stale = form.finish_tree().unwrap();
    assert!(!stale.saved.as_ref().unwrap().load(Ordering::Acquire));
    restore(&mut form, &stale);
    folder_snapshot::extend(
        &mut form.tree,
        form.partial.as_mut().unwrap(),
        &mut form.persistent,
        &drive.join("a"),
        &form.options,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    let newest = form.finish_tree().unwrap();
    assert!(!newest.saved.as_ref().unwrap().load(Ordering::Acquire));
    assert!(pending.load(Ordering::Acquire) > 0);
    // An older same-file entry deliberately follows the latest one:
    // shutdown must not retry it later and overwrite newer coverage.
    app.folder_browse_cache.entries = vec![newest, stale];
    app.folder_tree_writer = Some(writer.clone());
    let worker_pending = pending.clone();
    let worker = thread::spawn(move || {
        while let Ok(job) = rx.recv() {
            if write_tree_cache(
                &job.tree,
                job.partial.as_ref(),
                &job.persistent,
                &job.options,
                &job.folder,
                &job.file,
            ) {
                job.saved.store(true, Ordering::Release);
            }
            worker_pending.fetch_sub(job.bytes, Ordering::AcqRel);
        }
    });
    eframe::App::on_exit(&mut app, None);
    assert_eq!(pending.load(Ordering::Acquire), 0);
    assert!(
        app.folder_browse_cache.entries[0]
            .saved
            .as_ref()
            .unwrap()
            .load(Ordering::Acquire)
    );
    let restored =
        folder_snapshot::load(&file, &drive, &form.options, &AtomicBool::new(false)).unwrap();
    assert!(restored.partial.is_some());
    assert!(
        restored
            .tree
            .find_path(&drive.join("a/deep").to_string_lossy())
            .is_some(),
        "newest partial coverage survives exit"
    );
    assert!(
        restored
            .tree
            .find_path(&drive.join("b/unvisited").to_string_lossy())
            .is_none(),
        "unknown branches stay partial"
    );
    drop(app);
    drop(form);
    drop(writer);
    drop(accepted);
    worker.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch1020_async_cache_reopen_and_cancel_preserve_tree() {
    let root = std::env::temp_dir().join(format!(
        "ndr-f10-cache-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let drive = root.join("drive");
    let profile = root.join("profile");
    fs::create_dir_all(drive.join("a/child")).unwrap();
    let settings = ndr::settings::Settings::default();
    let mut form = FolderTreeForm::new(&settings, &profile, vec![], vec![]);
    form.drive = drive.to_string_lossy().into_owned();
    let target = drive.join("a").to_string_lossy().into_owned();
    let wait = |f: &mut FolderTreeForm| {
        let until = Instant::now() + Duration::from_secs(20);
        while f.scan.is_some() {
            assert!(Instant::now() < until);
            f.poll_scan();
            thread::sleep(Duration::from_millis(1));
        }
    };
    // This regression specifically exercises a completed persistent
    // snapshot, not the new memory-only lazy initial preview.
    form.start_scan(None, Some(target.clone()));
    wait(&mut form);
    assert_eq!(form.address.trim_end_matches('\\'), target);
    form.save();
    let file = form.cache_file.clone().unwrap();
    assert!(file.is_file() && file.starts_with(profile.join("cache/folder_tree")));
    assert!(!profile.join("treedata").exists());
    assert!(!drive.join("treeinfo.xcd").exists());
    let before = form.tree.to_lines();
    form.start_scan(None, Some(target.clone()));
    form.scan
        .as_ref()
        .unwrap()
        .cancel
        .store(true, Ordering::Relaxed);
    wait(&mut form);
    assert_eq!(form.tree.to_lines(), before);
    let warm = form.take_warm().expect("bounded tree fits");
    fs::create_dir(drive.join("a/new-child")).unwrap();
    let mut reopened = FolderTreeForm::new(&settings, &profile, vec![], vec![]);
    reopened.drive = drive.to_string_lossy().into_owned();
    reopened.warm.insert(warm);
    reopened.start_scan_cached(None, Some(target.clone()), true);
    wait(&mut reopened);
    let until = Instant::now() + Duration::from_secs(20);
    while reopened.validation.is_some() {
        assert!(Instant::now() < until);
        reopened.poll_validation();
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(reopened.address.trim_end_matches('\\'), target);
    assert!(
        reopened
            .tree
            .find_path(&drive.join("a/new-child").to_string_lossy())
            .is_some()
    );
    reopened.save();
    drop(reopened);
    drop(form);
    fs::remove_dir_all(root).unwrap();
}

fn owned_root(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "ndr-f10-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    root
}
fn wait_scan(form: &mut FolderTreeForm) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while form.scan.is_some() {
        assert!(Instant::now() < deadline, "tree scan timeout");
        form.poll_scan();
        thread::sleep(Duration::from_millis(1));
    }
}
fn wait_validation(form: &mut FolderTreeForm) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while form.validation.is_some() || form.retry_validation.is_some() {
        assert!(Instant::now() < deadline, "validation timeout");
        form.poll_validation();
        thread::sleep(Duration::from_millis(1));
    }
}
fn new_form(root: &Path, profile: &Path) -> FolderTreeForm {
    let mut settings = ndr::settings::Settings::default();
    settings.set_flag("SaveFolderTreeState", true);
    settings.values.insert("FolderTreeDepth".into(), 0.into());
    let mut form = FolderTreeForm::new(&settings, profile, vec![], vec![]);
    form.drive = root.to_string_lossy().into_owned();
    form.defer_cold_scan = false;
    form
}
fn pump_auto(
    form: &mut FolderTreeForm,
    ctx: &egui::Context,
    done: impl Fn(&FolderTreeForm) -> bool,
) {
    let until = Instant::now() + Duration::from_secs(25);
    loop {
        form.poll_validation();
        form.update_branch(ctx);
        if done(form) {
            return;
        }
        assert!(
            Instant::now() < until,
            "automatic F10 refresh timed out: {}",
            form.address
        );
        thread::sleep(Duration::from_millis(10));
    }
}
fn auto_idle(form: &FolderTreeForm) -> bool {
    form.auto.read.is_none()
        && form.auto.dirty.is_empty()
        && form.auto.visible.is_empty()
        && form.auto.monitor.as_ref().is_none_or(|m| {
            m.inbox
                .lock()
                .is_ok_and(|inbox| !inbox.resync && inbox.parents.is_empty())
        })
}
fn lazy_form(root: &Path, profile: &Path) -> FolderTreeForm {
    let mut form = new_form(root, profile);
    form.defer_cold_scan = true;
    form
}

#[test]
fn batch45584_quick_find_replaces_pending_lookup_without_moving_view() {
    let owned = owned_root("prefix-slice");
    let ctx = egui::Context::default();
    let mut form = new_form(&owned, &owned);
    let mut lines = vec![(true, 0, "D:\\".to_owned()), (false, 1, "alpha".into())];
    lines.extend((0..100_000).map(|i| (false, 1, format!("folder-{i:06}"))));
    lines.push((false, 1, "zzz-target".into()));
    form.tree = Tree::from_owned_lines(lines).unwrap();
    let alpha = form.tree.find_path("D:\\alpha").unwrap();
    form.focus(Some(alpha), 0);
    form.find = "zzz".into();
    form.quick_search(true);
    assert!(form.find_work.is_some());
    assert_eq!(form.focused, Some(alpha));
    let top = form.top_row;
    form.find = "al".into();
    form.quick_search(true);
    assert!(form.find_work.is_none());
    assert_eq!(form.focused, Some(alpha));
    assert_eq!(form.top_row, top);
    form.find = "zzz".into();
    form.quick_search(true);
    for _ in 0..1000 {
        if form.find_work.is_none() {
            break;
        }
        form.advance_quick_find(&ctx, Instant::now());
    }
    assert!(form.find_work.is_none() && !form.find_missing);
    assert_eq!(form.address, "D:\\zzz-target");
    form.find = "missing".into();
    form.quick_search(true);
    assert!(form.find_work.is_some());
    form.clear_quick_find();
    assert!(form.find_work.is_none());
    assert!(!form.find_active());
    assert!(form.scan.is_none());
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn batch45084_f10_quick_find_pauses_ready_auto_read_and_resumes_dirty_changes() {
    let owned = owned_root("find-auto-pause");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    fs::create_dir_all(drive.join("alpha/selected")).unwrap();
    fs::create_dir_all(drive.join("beta/old")).unwrap();
    let ctx = egui::Context::default();
    let mut form = new_form(&drive, &profile);
    form.tree =
        folder_tree::build_checked(&drive, &form.options, &AtomicBool::new(false), &mut |_| {})
            .unwrap();
    form.focus(form.tree.root, 0);
    form.wake = Some(ctx.clone());
    let beta = drive.join("beta");
    let old = beta.join("old");
    let new = beta.join("new");
    fs::rename(&old, &new).unwrap();
    // A physical observation may already be waiting to reconcile on
    // the exact frame that typing begins. Never publish it now.
    let (tx, rx) = mpsc::channel();
    let flag = Arc::new(AtomicBool::new(false));
    tx.send(vec![BranchObservation {
        path: beta.clone(),
        names: vec!["new".into()],
        at: Instant::now(),
        stamp: None,
    }])
    .unwrap();
    form.auto.read = Some(AutoRead {
        cancel: flag.clone(),
        receiver: rx,
        paths: vec![beta.clone()],
    });
    form.apply_find_events(&[egui::Event::Text("al".into())]);
    let selected = form.focused;
    let lines = form.tree.to_lines();
    let top = form.top_row;
    assert!(flag.load(Ordering::Relaxed));
    assert!(form.auto.read.is_none());
    assert!(form.auto.dirty.contains(&beta));
    assert_eq!(form.address, drive.join("alpha").to_string_lossy());
    form.find_due = Some(Instant::now() - Duration::from_secs(2));
    for _ in 0..8 {
        form.update_branch(&ctx);
        form.advance_quick_find(&ctx, Instant::now());
        assert!(!form.poll_validation());
    }
    assert_eq!(form.tree.to_lines(), lines);
    assert_eq!(form.focused, selected);
    assert_eq!(form.top_row, top);
    assert!(form.tree.find_path(&old.to_string_lossy()).is_some());
    assert!(form.tree.find_path(&new.to_string_lossy()).is_none());
    assert!(form.scan.is_none());
    assert_eq!(form.find, "al");
    form.clear_quick_find();
    pump_auto(&mut form, &ctx, |f| {
        f.tree.find_path(&new.to_string_lossy()).is_some()
            && f.tree.find_path(&old.to_string_lossy()).is_none()
    });
    assert_eq!(form.focused, selected);
    assert!(form.find.is_empty());
    drop(form);
    thread::sleep(Duration::from_millis(200));
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn batch45084_f10_quick_find_lazy_discovery_is_debounced_once_and_uses_latest_text() {
    let owned = owned_root("find-lazy");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    let selected = drive.join("a/selected");
    let needle = drive.join("b/hidden/needle");
    fs::create_dir_all(&selected).unwrap();
    fs::create_dir_all(&needle).unwrap();
    fs::create_dir_all(drive.join("b/hidden/nexus")).unwrap();
    let ctx = egui::Context::default();
    let mut form = lazy_form(&drive, &profile);
    form.start_scan_cached(None, Some(selected.to_string_lossy().into_owned()), true);
    wait_scan(&mut form);
    assert!(form.partial.is_some());
    assert!(form.tree.find_path(&needle.to_string_lossy()).is_none());
    let lines = form.tree.to_lines();
    form.apply_find_events(&[egui::Event::Text("n".into())]);
    let first = form.find_due.unwrap();
    assert!(form.find_missing);
    assert!(form.scan.is_none());
    form.advance_quick_find(&ctx, first - Duration::from_millis(1));
    assert!(form.scan.is_none());
    form.apply_find_events(&[egui::Event::Text("e".into())]);
    let due = form.find_due.unwrap();
    assert!(due >= first);
    form.advance_quick_find(&ctx, due - Duration::from_millis(1));
    assert!(form.scan.is_none());
    form.advance_quick_find(&ctx, due);
    assert!(form.find_scan() && form.find_attempted);
    let flag = form.scan.as_ref().unwrap().cancel.clone();
    form.apply_find_events(&[egui::Event::Text("edle".into())]);
    assert_eq!(form.find, "needle");
    assert!(!form.poll_scan());
    assert_eq!(form.tree.to_lines(), lines);
    assert!(
        Arc::ptr_eq(&flag, &form.scan.as_ref().unwrap().cancel),
        "more typing must not restart the scan"
    );
    form.find_due = Some(Instant::now());
    wait_scan(&mut form);
    assert_eq!(Path::new(&form.address), needle);
    assert_eq!(form.find, "needle");
    assert!(!form.find_missing);
    assert!(form.partial.is_none() && form.scan.is_none());
    form.apply_find_events(&[egui::Event::Text("zzz".into())]);
    form.advance_quick_find(&ctx, form.find_due.unwrap());
    assert!(
        form.scan.is_none() && form.find_missing,
        "a complete snapshot must not scan on a miss"
    );
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_confirmation_labels_fit_one_row_in_header_and_compact_footer() {
    let owned = owned_root("confirmation-labels");
    let languages = Path::new(env!("CARGO_MANIFEST_DIR")).join("Resources/Languages");
    let colors = TreeColors::read(&ndr::settings::Settings::default());
    fn collect(shape: &egui::epaint::Shape, texts: &mut Vec<(String, usize, bool, egui::Rect)>) {
        match shape {
            egui::epaint::Shape::Text(text) => texts.push((
                text.galley.job.text.clone(),
                text.galley.rows.len(),
                text.galley.elided,
                text.galley.rect.translate(text.pos.to_vec2()),
            )),
            egui::epaint::Shape::Vec(items) => {
                for item in items {
                    collect(item, texts);
                }
            }
            _ => {}
        }
    }
    for font_size in [12.0, 14.0] {
        let ctx = egui::Context::default();
        let mut fonts = egui::FontDefinitions::default();
        let proportional = fonts.families[&egui::FontFamily::Proportional].clone();
        fonts.families.insert(
            egui::FontFamily::Name(super::super::TREE_FONT_FAMILY.into()),
            proportional.clone(),
        );
        fonts.families.insert(
            egui::FontFamily::Name(super::super::BOLD_FONT_FAMILY.into()),
            proportional,
        );
        ctx.set_fonts(fonts);
        let mut style = (*ctx.style()).clone();
        for font in style.text_styles.values_mut() {
            font.size = font_size;
        }
        ctx.set_style(style);
        for locale in ["en", "de", "fr", "nl", "pl", "ru", "ko", "tr"] {
            let language = compat::Language::load(&languages, locale);
            let labels = ["btnOk", "btnCancel"].map(|key| {
                super::super::favorites_dialog::access_key(
                    &language
                        .raw(&format!("formFolderTree.Caption.{key}"))
                        .unwrap(),
                )
                .0
            });
            for size in [
                egui::vec2(360.0, 620.0),
                egui::vec2(640.0, 620.0),
                egui::vec2(850.0, 620.0),
                egui::vec2(1380.0, 800.0),
            ] {
                let mut form = new_form(&owned, &owned);
                form.tree = Tree::with_root("D:\\");
                form.tree.assign_rows();
                form.drive = "D:\\".into();
                form.focus(form.tree.root, 0);
                let mut area = egui::Rect::NOTHING;
                let output = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            size + egui::vec2(16.0, 16.0),
                        )),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            super::super::form_widgets::apply_style(ui, false);
                            area = egui::Rect::from_min_size(ui.cursor().min, size);
                            assert!(
                                folder_tree_ui(ui, &mut form, &language, &colors, size, true, &[])
                                    .is_none()
                            );
                        });
                    },
                );
                let mut texts = Vec::new();
                for shape in &output.shapes {
                    collect(&shape.shape, &mut texts);
                }
                for label in &labels {
                    let (_, rows, elided, rect) = texts
                        .iter()
                        .find(|(text, ..)| text == label)
                        .expect("confirmation label painted");
                    assert_eq!(*rows, 1, "{locale}/{font_size}/{size:?}: {label}");
                    assert!(
                        !elided,
                        "{locale}/{font_size}/{size:?}: {label} was truncated"
                    );
                    assert!(
                        area.expand(0.5).contains_rect(*rect),
                        "{locale}: {label} {rect:?} outside {area:?}"
                    );
                    if rect.center().y < area.center().y {
                        assert!(
                            rect.top() >= area.top() + 26.0 && rect.bottom() <= area.top() + 48.5,
                            "{locale}: {label} {rect:?} escaped the header button row"
                        );
                    }
                }
            }
        }
    }
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn batch54084_f10_quick_find_real_input_keeps_tree_geometry_and_paints_below_close() {
    let owned = owned_root("find-input");
    let ctx = egui::Context::default();
    let mut form = new_form(&owned, &owned);
    form.tree = Tree::from_owned_lines(vec![
        (true, 0, "D:\\".into()),
        (false, 1, "alpha".into()),
        (false, 1, "alphabet".into()),
        (false, 1, "beta".into()),
    ])
    .unwrap();
    form.drive = "D:\\".into();
    form.focus(form.tree.root, 0);
    let mut fonts = egui::FontDefinitions::default();
    let proportional = fonts.families[&egui::FontFamily::Proportional].clone();
    fonts.families.insert(
        egui::FontFamily::Name(super::super::TREE_FONT_FAMILY.into()),
        proportional.clone(),
    );
    fonts.families.insert(
        egui::FontFamily::Name(super::super::BOLD_FONT_FAMILY.into()),
        proportional,
    );
    ctx.set_fonts(fonts);
    let lang = compat::Language::load(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("Resources/Languages"),
        "en",
    );
    let colors = TreeColors::read(&ndr::settings::Settings::default());
    fn collect(shape: &egui::epaint::Shape, texts: &mut Vec<(String, egui::Rect)>) {
        match shape {
            egui::epaint::Shape::Text(text) => texts.push((
                text.galley.job.text.clone(),
                text.galley.rect.translate(text.pos.to_vec2()),
            )),
            egui::epaint::Shape::Vec(items) => {
                for item in items {
                    collect(item, texts);
                }
            }
            _ => {}
        }
    }
    let frame = |form: &mut FolderTreeForm, events: Vec<egui::Event>| {
        let mut title = egui::Rect::NOTHING;
        let mut right = 0.;
        let mut action = None;
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(960., 720.),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    title = super::super::modal_title_start(ui, "Folder Tree");
                    action =
                        folder_tree_ui(ui, form, &lang, &colors, egui::vec2(850., 620.), true, &[]);
                    right = ui.min_rect().right().max(title.right()) - title.height();
                });
            },
        );
        let mut texts = Vec::new();
        for shape in &output.shapes {
            collect(&shape.shape, &mut texts);
        }
        (action, texts, title, right)
    };
    frame(&mut form, vec![]);
    frame(&mut form, vec![]);
    let rows = form.rows_visible;
    let (tx, rx) = mpsc::channel();
    let flag = Arc::new(AtomicBool::new(false));
    let result = Tree::from_owned_lines(vec![
        (true, 0, "D:\\".into()),
        (false, 1, "alpha".into()),
        (false, 1, "alphabet".into()),
        (false, 1, "beta".into()),
        (false, 1, "other".into()),
    ])
    .unwrap();
    form.partial = Some(CoverageSet::new());
    form.scan = Some(TreeScan {
        cancel: flag.clone(),
        count: Arc::new(AtomicUsize::new(0)),
        current: Arc::new(Mutex::new(String::new())),
        receiver: rx,
        part: None,
        then_path: Some(form.address.clone()),
        preview_ready: true,
        incremental_refresh: false,
        initial_load: false,
        work: None,
    });
    form.after_full = Some(AfterFullScan::Find);
    form.find_attempted = true;
    tx.send(TreeLoad {
        tree: result,
        refresh_unchanged: false,
        file: None,
        dirty: false,
        cached: false,
        preview: false,
        observed: Observations::new(),
        view: None,
        parked: None,
        partial: None,
        persistent: PersistentState::default(),
    })
    .unwrap();
    let (action, texts, title, right) = frame(&mut form, vec![egui::Event::Text("al".into())]);
    assert!(action.is_none());
    assert_eq!(form.find, "al");
    assert_eq!(form.address, "D:\\alpha");
    assert!(form.scan.is_some());
    assert!(form.tree.find_path("D:\\other").is_none());
    assert_eq!(form.rows_visible, rows);
    for caption in ["Folder", "Tree"] {
        let (_, menu) = texts
            .iter()
            .find(|(text, _)| text == caption)
            .expect("menu title painted");
        assert!(
            menu.top() >= title.bottom() && menu.bottom() <= title.bottom() + 28.0,
            "{caption}: {menu:?} title={title:?}"
        );
    }
    let (_, rect) = texts
        .iter()
        .find(|(s, _)| s == "AL")
        .expect("typed text appears in same frame");
    assert!(
        rect.right() <= right + title.height()
            && rect.top() >= title.bottom()
            && rect.bottom() <= title.bottom() + 32.0,
        "{rect:?} {title:?} {right}"
    );
    // Keep accepting keys even when the worker is already finished.
    frame(&mut form, vec![egui::Event::Text("pha".into())]);
    assert_eq!(form.find, "alpha");
    assert!(form.scan.is_some());
    let back = egui::Event::Key {
        key: egui::Key::Backspace,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Default::default(),
    };
    frame(&mut form, vec![back]);
    assert_eq!(form.find, "alph");
    assert_eq!(form.rows_visible, rows);
    form.find_due = Some(Instant::now());
    frame(&mut form, vec![]);
    assert!(form.scan.is_none());
    assert_eq!(form.address, "D:\\alpha");
    assert_eq!(form.find, "alph");
    assert!(form.tree.find_path("D:\\other").is_some());
    // A regular navigation key ends the search and clears its feedback.
    let down = egui::Event::Key {
        key: egui::Key::ArrowDown,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Default::default(),
    };
    let (_, texts, _, _) = frame(&mut form, vec![down]);
    assert!(form.find.is_empty());
    assert!(!texts.iter().any(|(s, _)| s == "ALPH"));
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn batch45084_f10_quick_find_ime_composition_and_clear_are_nonblocking() {
    let owned = owned_root("find-ime");
    let ctx = egui::Context::default();
    let mut form = new_form(&owned, &owned);
    let folder = "\u{d55c}\u{ae00}";
    form.tree =
        Tree::from_owned_lines(vec![(true, 0, "D:\\".into()), (false, 1, folder.into())]).unwrap();
    form.drive = "D:\\".into();
    form.focus(form.tree.root, 0);
    form.partial = Some(CoverageSet::new());
    let ime = |e| egui::Event::Ime(e);
    form.apply_find_events(&[ime(egui::ImeEvent::Preedit("\u{314e}".into()))]);
    assert_eq!(form.find, "\u{314e}");
    assert!(form.find_ime_base.is_some());
    form.advance_quick_find(&ctx, Instant::now() + Duration::from_secs(5));
    assert!(form.scan.is_none());
    form.apply_find_events(&[ime(egui::ImeEvent::Preedit("\u{d55c}".into()))]);
    assert_eq!(form.find, "\u{d55c}");
    form.apply_find_events(&[
        ime(egui::ImeEvent::Commit("\u{d55c}".into())),
        egui::Event::Text("\u{d55c}".into()),
    ]);
    assert_eq!(form.find, "\u{d55c}");
    assert!(form.find_ime_base.is_none());
    assert!(form.selected_matches_find());
    form.apply_find_events(&[ime(egui::ImeEvent::Preedit("\u{3131}".into()))]);
    form.apply_find_events(&[ime(egui::ImeEvent::Disabled)]);
    assert_eq!(form.find, "\u{d55c}");
    form.apply_find_events(&[egui::Event::Key {
        key: egui::Key::Backspace,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Default::default(),
    }]);
    assert!(form.find.is_empty() && !form.find_active() && form.find_due.is_none());
    assert!(form.scan.is_none());
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_commit_echo_preserves_independent_text_in_the_same_frame() {
    let owned = owned_root("find-ime-text");
    let mut form = new_form(&owned, &owned);
    let folder = "a\u{d55c}b";
    form.tree =
        Tree::from_owned_lines(vec![(true, 0, "D:\\".into()), (false, 1, folder.into())]).unwrap();
    form.drive = "D:\\".into();
    form.focus(form.tree.root, 0);
    let ime = |e| egui::Event::Ime(e);
    form.apply_find_events(&[
        egui::Event::Text("a".into()),
        ime(egui::ImeEvent::Preedit("\u{314e}".into())),
        ime(egui::ImeEvent::Commit("\u{d55c}".into())),
        egui::Event::Text("\u{d55c}".into()),
        egui::Event::Text("b".into()),
    ]);
    assert_eq!(form.find, folder);
    assert!(form.find_ime_base.is_none());
    assert!(form.selected_matches_find());
    form.apply_find_events(&[
        ime(egui::ImeEvent::Preedit("\u{3131}".into())),
        egui::Event::Text("\u{3131}".into()),
        ime(egui::ImeEvent::Disabled),
    ]);
    assert_eq!(form.find, folder);
    assert!(form.find_ime_base.is_none());
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_forced_manual_rescan_keeps_live_selection_and_scroll() {
    let owned = owned_root("forced-live-view");
    let drive = owned.join("drive");
    for i in 0..40 {
        fs::create_dir_all(drive.join(format!("branch-{i:02}/child"))).unwrap();
    }
    let mut form = new_form(&drive, &owned.join("profile"));
    form.main_window = true;
    form.start_scan(None, None);
    wait_scan(&mut form);
    assert!(form.cache_file.is_some());
    form.rows_visible = 5;
    let chosen = drive.join("branch-12/child");
    let selected = form.tree.find_path(&chosen.to_string_lossy()).unwrap();
    form.focus(Some(selected), 1);
    form.top_row = 10;
    form.scroll_x = 17.;
    form.reveal_focus = false;
    let old = form.tree.items.storage_id();
    let old_rows = form.tree.row_starts.clone();
    fs::create_dir_all(drive.join("z-new/leaf")).unwrap();
    form.request_manual_refresh(ManualRefreshKind::Full);
    assert!(
        form.scan
            .as_ref()
            .is_some_and(|s| s.preview_ready && !s.incremental_refresh)
    );
    assert_eq!(form.tree.items.storage_id(), old);
    assert_eq!(form.tree.row_starts, old_rows);
    let newer = drive.join("branch-14/child");
    let next = form.tree.find_path(&newer.to_string_lossy()).unwrap();
    form.focus(Some(next), 1);
    form.top_row = 11;
    form.reveal_focus = false;
    let anchor = form.tree.full_path(form.tree.row_starts[form.top_row]);
    wait_scan(&mut form);
    assert_eq!(Path::new(&form.address), newer);
    assert_eq!(
        form.tree.full_path(form.tree.row_starts[form.top_row]),
        anchor
    );
    assert_eq!(form.scroll_x, 17.);
    assert!(!form.reveal_focus);
    assert!(
        form.tree
            .find_path(&drive.join("z-new/leaf").to_string_lossy())
            .is_some()
    );
    assert!(form.manual_refresh.is_some_and(|r| {
        r.finished
            .is_some_and(|(o, _)| o == ManualRefreshOutcome::Done)
    }));
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_incremental_refresh_preserves_unchanged_live_model_and_view() {
    let owned = owned_root("f5-no-change");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    for i in 0..40 {
        fs::create_dir_all(drive.join(format!("branch-{i:02}/child"))).unwrap();
    }
    let mut form = new_form(&drive, &profile);
    form.start_scan(None, None);
    wait_scan(&mut form);
    let selected = form
        .tree
        .find_path(&drive.join("branch-12/child").to_string_lossy())
        .unwrap();
    let collapsed = form
        .tree
        .find_path(&drive.join("branch-03").to_string_lossy())
        .unwrap();
    form.tree.set_expanded(collapsed, false, false);
    form.rows_visible = 5;
    form.focus(Some(selected), 1);
    form.top_row = 10;
    form.scroll_x = 17.0;
    form.reveal_focus = false;
    form.address = drive
        .join("typed-not-opened")
        .to_string_lossy()
        .into_owned();
    let address = form.address.clone();
    let lines = form.tree.to_lines();
    let ptr = form.tree.items.storage_id();
    form.persistent.cursor = None; // deterministic no-journal fallback
    form.refresh_incremental();
    assert!(form.scan.as_ref().unwrap().incremental_refresh);
    wait_scan(&mut form);
    assert_eq!(form.persistent.stats.enumerated, 0);
    assert_eq!(form.persistent.stats.changed, 0);
    assert_eq!(
        form.tree.items.storage_id(),
        ptr,
        "unchanged model was replaced"
    );
    assert_eq!(form.tree.to_lines(), lines);
    assert_eq!(form.focused, Some(selected));
    assert_eq!(
        (form.top_row, form.scroll_x, form.reveal_focus),
        (10, 17.0, false)
    );
    assert_eq!(form.address, address);
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_incremental_refresh_applies_create_delete_rename_move_and_nested_additions() {
    let owned = owned_root("f5-delta");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    for i in 0..40 {
        fs::create_dir_all(drive.join(format!("stable-{i:02}/leaf"))).unwrap();
    }
    fs::create_dir_all(drive.join("a/deleted/leaf")).unwrap();
    fs::create_dir_all(drive.join("a/moving/leaf")).unwrap();
    fs::create_dir_all(drive.join("b/old-name/leaf")).unwrap();
    let mut form = new_form(&drive, &profile);
    form.start_scan(None, None);
    wait_scan(&mut form);
    let find =
        |form: &FolderTreeForm, p: &str| form.tree.find_path(&drive.join(p).to_string_lossy());
    let stable = find(&form, "stable-20/leaf").unwrap();
    let deleted = find(&form, "a/deleted/leaf").unwrap();
    form.focus(Some(deleted), 1);
    form.persistent.cursor = None;
    fs::remove_dir_all(drive.join("a/deleted")).unwrap();
    fs::rename(drive.join("a/moving"), drive.join("b/moved")).unwrap();
    fs::rename(drive.join("b/old-name"), drive.join("b/new-name")).unwrap();
    fs::create_dir_all(drive.join("new/deep/leaf")).unwrap();
    let before = Instant::now();
    form.refresh_incremental();
    wait_scan(&mut form);
    let elapsed = before.elapsed();
    assert!(
        form.partial.is_none(),
        "a complete model must discover new nested subtrees"
    );
    assert_eq!(find(&form, "stable-20/leaf"), Some(stable));
    assert_eq!(form.focused, find(&form, "a"));
    for path in ["a/deleted", "a/moving", "b/old-name"] {
        assert!(find(&form, path).is_none(), "retired {path}");
    }
    for path in ["b/moved/leaf", "b/new-name/leaf", "new/deep/leaf"] {
        assert!(find(&form, path).is_some(), "missing {path}");
    }
    assert!(!form.tree.items[find(&form, "new").unwrap()].expanded);
    let cancel = AtomicBool::new(false);
    let (reference, _) =
        folder_snapshot::build_fresh(&drive, &form.options, &cancel, &mut |_| {}).unwrap();
    let paths = |tree: &Tree| {
        let mut paths = Vec::new();
        let mut i = tree.root;
        while let Some(n) = i {
            paths.push(tree.full_path(n));
            i = tree.next_any(n);
        }
        paths
    };
    assert_eq!(paths(&form.tree), paths(&reference));
    assert!(form.persistent.stats.enumerated < form.tree.count() / 2);
    eprintln!(
        "F5 delta: {} parents re-enumerated, {} final folders, {:.3}ms",
        form.persistent.stats.enumerated,
        form.tree.count(),
        elapsed.as_secs_f64() * 1000.0
    );
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_incremental_refresh_keeps_partial_unknown_branches_lazy_and_cancel_safe() {
    let owned = owned_root("f5-partial");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    fs::create_dir_all(drive.join("a/old")).unwrap();
    fs::create_dir_all(drive.join("b/unknown/deep")).unwrap();
    let target = drive.join("a").to_string_lossy().into_owned();
    let mut form = lazy_form(&drive, &profile);
    form.start_scan_cached(None, Some(target.clone()), true);
    wait_scan(&mut form);
    assert!(form.partial.is_some());
    let before = form.tree.to_lines();
    let coverage = form.partial.clone();
    form.refresh_incremental();
    form.scan
        .as_ref()
        .unwrap()
        .cancel
        .store(true, Ordering::Relaxed);
    wait_scan(&mut form);
    assert_eq!(form.tree.to_lines(), before);
    assert_eq!(form.partial, coverage);
    assert_eq!(form.address, target);
    fs::remove_dir_all(drive.join("a/old")).unwrap();
    fs::create_dir_all(drive.join("a/new/deep")).unwrap();
    fs::create_dir_all(drive.join("b/new-unvisited")).unwrap();
    form.persistent.cursor = None;
    form.refresh_incremental();
    wait_scan(&mut form);
    let find = |p: &str| form.tree.find_path(&drive.join(p).to_string_lossy());
    assert!(form.partial.is_some());
    assert!(find("a/new").is_some());
    assert!(find("a/old").is_none());
    assert!(find("a/new/deep").is_none());
    assert!(find("b/unknown").is_none());
    assert!(find("b/new-unvisited").is_none());
    assert_eq!(form.address, target);
    assert_eq!(form.persistent.stats.enumerated, 1);
    // The Ctrl+F5 path is the existing forced full scan.
    form.start_scan(None, Some(target));
    wait_scan(&mut form);
    assert!(form.partial.is_none());
    assert!(
        form.tree
            .find_path(&drive.join("b/new-unvisited").to_string_lossy())
            .is_some()
    );
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}
#[test]
fn f10_f6_incremental_is_scoped_and_retains_global_change_history() {
    let owned = owned_root("f6-scoped-delta");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    for i in 0..50 {
        fs::create_dir_all(drive.join(format!("outside-{i:02}/leaf"))).unwrap();
    }
    fs::create_dir_all(drive.join("a/old/leaf")).unwrap();
    fs::create_dir_all(drive.join("a/keep/leaf")).unwrap();
    fs::create_dir_all(drive.join("b/old")).unwrap();
    let mut form = new_form(&drive, &profile);
    form.start_scan(None, None);
    wait_scan(&mut form);
    let find =
        |form: &FolderTreeForm, p: &str| form.tree.find_path(&drive.join(p).to_string_lossy());
    let a = find(&form, "a").unwrap();
    let keep = find(&form, "a/keep/leaf").unwrap();
    let outside = find(&form, "outside-20/leaf").unwrap();
    form.focus(Some(a), 1);
    let scope = form.tree.full_path(a);
    let cursor = form.persistent.cursor.clone();
    let outside_stamp = form
        .persistent
        .stamps
        .get(&drive.join("outside-20"))
        .map(|s| serde_json::to_vec(s).unwrap());
    fs::rename(drive.join("a/old"), drive.join("a/renamed")).unwrap();
    fs::create_dir_all(drive.join("a/new/deep/leaf")).unwrap();
    fs::remove_dir_all(drive.join("b/old")).unwrap();
    fs::create_dir_all(drive.join("b/new/leaf")).unwrap();
    form.refresh_scope(Some(scope.clone()));
    wait_scan(&mut form);
    assert_eq!(form.focused, Some(a));
    assert_eq!(find(&form, "a/keep/leaf"), Some(keep));
    assert_eq!(find(&form, "outside-20/leaf"), Some(outside));
    assert!(find(&form, "a/old").is_none());
    assert!(find(&form, "a/renamed/leaf").is_some());
    assert!(find(&form, "a/new/deep/leaf").is_some());
    assert!(find(&form, "b/old").is_some());
    assert!(find(&form, "b/new").is_none());
    assert!(form.partial.is_none());
    assert!(form.persistent.stats.checked < 20);
    assert!(form.persistent.stats.enumerated < 10);
    assert_eq!(form.persistent.cursor, cursor);
    assert_eq!(
        form.persistent
            .stamps
            .get(&drive.join("outside-20"))
            .map(|s| serde_json::to_vec(s).unwrap()),
        outside_stamp
    );
    let ptr = form.tree.items.storage_id();
    let lines = form.tree.to_lines();
    form.refresh_scope(Some(scope.clone()));
    wait_scan(&mut form);
    assert_eq!(form.tree.items.storage_id(), ptr);
    assert_eq!(form.tree.to_lines(), lines);
    assert_eq!(form.persistent.stats.enumerated, 0);
    assert_eq!(form.persistent.cursor, cursor);
    form.refresh_incremental();
    wait_scan(&mut form);
    assert!(find(&form, "b/old").is_none());
    assert!(
        find(&form, "b/new/leaf").is_some(),
        "F6 must not consume unrelated F5 journal history"
    );
    let lines = form.tree.to_lines();
    form.refresh_scope(Some(scope));
    form.scan
        .as_ref()
        .unwrap()
        .cancel
        .store(true, Ordering::Relaxed);
    wait_scan(&mut form);
    assert_eq!(form.tree.to_lines(), lines);
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_f6_explicit_depth_and_missing_scope_are_safe() {
    let owned = owned_root("f6-depth");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    fs::create_dir_all(drive.join("a/child/deep/leaf")).unwrap();
    fs::create_dir_all(drive.join("b/child/deep")).unwrap();
    let mut form = new_form(&drive, &profile);
    form.options.max_level = Some(2);
    form.start_scan(None, None);
    wait_scan(&mut form);
    let a = form
        .tree
        .find_path(&drive.join("a").to_string_lossy())
        .unwrap();
    form.focus(Some(a), 1);
    let scope = form.tree.full_path(a);
    assert!(
        form.tree
            .find_path(&drive.join("a/child/deep").to_string_lossy())
            .is_none()
    );
    form.refresh_scope(Some(scope.clone()));
    wait_scan(&mut form);
    assert!(
        form.tree
            .find_path(&drive.join("a/child/deep/leaf").to_string_lossy())
            .is_some()
    );
    assert!(
        form.tree
            .find_path(&drive.join("b/child/deep").to_string_lossy())
            .is_none()
    );
    assert!(form.partial.is_some());
    let lines = form.tree.to_lines();
    let known = form.partial.clone();
    form.refresh_scope(Some(drive.join("missing").to_string_lossy().into_owned()));
    wait_scan(&mut form);
    assert_eq!(form.tree.to_lines(), lines);
    assert_eq!(form.partial, known);
    fs::rename(drive.join("a"), drive.join("moved-a")).unwrap();
    form.refresh_scope(Some(scope));
    wait_scan(&mut form);
    assert_eq!(
        form.tree.to_lines(),
        lines,
        "unreadable branch must not replace the tree"
    );
    form.refresh_incremental();
    wait_scan(&mut form);
    assert!(
        form.tree
            .find_path(&drive.join("a").to_string_lossy())
            .is_none()
    );
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
#[ignore = "owned WSL fixture specified by NDR_F10_QA_ROOT"]
fn f10_f6_wsl_scoped_refresh() {
    let root = PathBuf::from(std::env::var_os("NDR_F10_QA_ROOT").expect("owned WSL fixture"));
    assert!(
        root.to_string_lossy()
            .starts_with(r"\\wsl.localhost\Ubuntu\tmp\ndr-f10-qa-")
    );
    assert_eq!(
        fs::read_to_string(root.join(".ndr-fixture-owner")).unwrap(),
        "ndr-f10-owned"
    );
    let drive = root.join("manual-f6");
    let profile = owned_root("manual-f6-wsl-profile");
    fs::create_dir_all(drive.join("a/old/leaf")).unwrap();
    fs::create_dir_all(drive.join("b/unvisited/deep")).unwrap();
    let mut form = lazy_form(&drive, &profile);
    form.start_scan_cached(None, None, true);
    wait_scan(&mut form);
    let a = form
        .tree
        .find_path(&drive.join("a").to_string_lossy())
        .unwrap();
    form.focus(Some(a), 1);
    let scope = form.tree.full_path(a);
    form.refresh_scope(Some(scope.clone()));
    wait_scan(&mut form);
    assert!(
        form.tree
            .find_path(&drive.join("a/old/leaf").to_string_lossy())
            .is_some()
    );
    assert!(
        form.tree
            .find_path(&drive.join("b/unvisited").to_string_lossy())
            .is_none()
    );
    fs::remove_dir_all(drive.join("a/old")).unwrap();
    fs::create_dir_all(drive.join("a/new/deep/leaf")).unwrap();
    form.refresh_scope(Some(scope));
    wait_scan(&mut form);
    assert!(
        form.tree
            .find_path(&drive.join("a/old").to_string_lossy())
            .is_none()
    );
    assert!(
        form.tree
            .find_path(&drive.join("a/new/deep/leaf").to_string_lossy())
            .is_some()
    );
    assert!(
        form.tree
            .find_path(&drive.join("b/unvisited").to_string_lossy())
            .is_none()
    );
    assert!(form.partial.is_some());
    eprintln!(
        "F6_WSL scoped_checked={} enumerated={} total_visible_model={}",
        form.persistent.stats.checked,
        form.persistent.stats.enumerated,
        form.tree.count()
    );
    drop(form);
    fs::remove_dir_all(drive).unwrap();
    fs::remove_dir_all(profile).unwrap();
}

#[test]
#[ignore = "owned local F6 subtree delta versus forced subtree scan benchmark"]
fn f10_f6_scoped_owned_benchmark() {
    let owned = owned_root("f6-benchmark");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    for i in 0..20 {
        for j in 0..9 {
            fs::create_dir_all(drive.join(format!("a/b{i:02}/leaf{j:02}"))).unwrap();
        }
    }
    for i in 0..40 {
        for j in 0..19 {
            fs::create_dir_all(drive.join(format!("outside/b{i:02}/leaf{j:02}"))).unwrap();
        }
    }
    let mut form = new_form(&drive, &profile);
    form.start_scan(None, None);
    wait_scan(&mut form);
    let scope = drive.join("a");
    let target = scope.to_string_lossy().into_owned();
    for round in 0..3 {
        fs::create_dir(scope.join(format!("extra-{round}"))).unwrap();
        if round > 0 {
            fs::remove_dir(scope.join(format!("extra-{}", round - 1))).unwrap();
        }
        let t = Instant::now();
        form.refresh_scope(Some(target.clone()));
        wait_scan(&mut form);
        let delta = t.elapsed().as_secs_f64() * 1000.0;
        let stats = form.persistent.stats;
        assert_eq!(stats.enumerated, 2);
        assert_eq!(stats.checked, 202);
        let paths = |tree: &Tree| {
            let mut p = Vec::new();
            let mut at = tree.root;
            while let Some(i) = at {
                p.push(tree.full_path(i));
                at = tree.next_any(i);
            }
            p
        };
        let expected = paths(&form.tree);
        // This is the previous F6 worker/graft path, including startup
        // and publication costs rather than timing only the decoder.
        let t = Instant::now();
        form.start_scan(Some(target.clone()), Some(target.clone()));
        wait_scan(&mut form);
        let full = t.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(paths(&form.tree), expected);
        let lines = form.tree.to_lines();
        let t = Instant::now();
        form.refresh_scope(Some(target.clone()));
        wait_scan(&mut form);
        let clean = t.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(form.persistent.stats.enumerated, 0);
        assert_eq!(form.tree.to_lines(), lines);
        eprintln!(
            "F6_BENCH round={} total={} scope=202 enumerated={} delta_ms={:.3} fresh_ms={:.3} clean_ms={:.3}",
            round + 1,
            form.tree.count(),
            stats.enumerated,
            delta,
            full,
            clean
        );
    }
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_incremental_and_forced_refresh_keyboard_dispatch_and_localization() {
    let owned = owned_root("f5-keyboard");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    fs::create_dir_all(drive.join("a/deep")).unwrap();
    let mut form = lazy_form(&drive, &profile);
    form.start_scan_cached(None, None, true);
    wait_scan(&mut form);
    assert!(form.partial.is_some());
    let languages = Path::new(env!("CARGO_MANIFEST_DIR")).join("Resources/Languages");
    for &(code, _) in compat::BUILTIN_LANGUAGES {
        let lang = compat::Language::load(&languages, code);
        let label = lang
            .raw("formFolderTree.Menu.miTreeRefreshFull")
            .expect("forced rescan label");
        assert!(!label.is_empty() && !label.contains('?'), "{code}: {label}");
        for key in [
            "formTreeScan.Form.Caption",
            "NDR.OP_TRANSFER_DONE",
            "NDR.OP_TRANSFER_OPERATION_FAILED",
            "NDR.NET_FTP_CANCELLED",
        ] {
            assert!(
                lang.raw(key).is_some_and(|label| !label.trim().is_empty()),
                "{code}: {key}"
            );
        }
    }
    let ctx = egui::Context::default();
    let mut fonts = egui::FontDefinitions::default();
    let proportional = fonts.families[&egui::FontFamily::Proportional].clone();
    fonts.families.insert(
        egui::FontFamily::Name(crate::ui::TREE_FONT_FAMILY.into()),
        proportional,
    );
    ctx.set_fonts(fonts);
    let lang = compat::Language::load(&languages, "en");
    let colors = TreeColors::read(&ndr::settings::Settings::default());
    let paint = |form: &mut FolderTreeForm, events: Vec<egui::Event>| {
        let raw = egui::RawInput {
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(960.0, 720.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                assert!(
                    folder_tree_ui(
                        ui,
                        form,
                        &lang,
                        &colors,
                        egui::vec2(850.0, 620.0),
                        true,
                        &[]
                    )
                    .is_none()
                );
            });
        });
    };
    let key = |modifiers| egui::Event::Key {
        key: egui::Key::F5,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    };
    paint(&mut form, vec![]);
    paint(&mut form, vec![key(egui::Modifiers::NONE)]);
    assert!(
        form.scan
            .as_ref()
            .is_some_and(|s| s.incremental_refresh && s.preview_ready)
    );
    wait_scan(&mut form);
    assert!(form.partial.is_some());
    paint(
        &mut form,
        vec![egui::Event::Key {
            key: egui::Key::F5,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    paint(&mut form, vec![key(egui::Modifiers::CTRL)]);
    assert!(
        form.scan
            .as_ref()
            .is_some_and(|s| !s.incremental_refresh && !s.preview_ready)
    );
    wait_scan(&mut form);
    assert!(form.partial.is_none());
    assert!(
        form.tree
            .find_path(&drive.join("a/deep").to_string_lossy())
            .is_some()
    );
    let a = form
        .tree
        .find_path(&drive.join("a").to_string_lossy())
        .unwrap();
    form.focus(Some(a), 1);
    fs::create_dir_all(drive.join("a/new/leaf")).unwrap();
    paint(
        &mut form,
        vec![egui::Event::Key {
            key: egui::Key::F6,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert!(
        form.scan
            .as_ref()
            .is_some_and(|s| s.incremental_refresh && s.preview_ready)
    );
    wait_scan(&mut form);
    assert!(
        form.tree
            .find_path(&drive.join("a/new/leaf").to_string_lossy())
            .is_some()
    );
    assert!(form.persistent.stats.checked < 10);
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_manual_refresh_keys_queue_before_preview_and_report_outcomes() {
    let owned = owned_root("cold-manual-refresh");
    let drive = owned.join("drive");
    let branch = drive.join("a");
    fs::create_dir_all(branch.join("original")).unwrap();
    let mut form = new_form(&drive, &owned.join("profile"));
    form.main_window = true;
    // Hold a cold load open until the test has delivered actual keys.
    let (tx, rx) = mpsc::channel();
    let flag = Arc::new(AtomicBool::new(false));
    form.scan = Some(TreeScan {
        cancel: flag.clone(),
        count: Arc::new(AtomicUsize::new(0)),
        current: Arc::new(Mutex::new(String::new())),
        receiver: rx,
        part: None,
        then_path: Some(branch.to_string_lossy().into_owned()),
        preview_ready: false,
        incremental_refresh: false,
        initial_load: true,
        work: None,
    });
    let ctx = egui::Context::default();
    let mut fonts = egui::FontDefinitions::default();
    let proportional = fonts.families[&egui::FontFamily::Proportional].clone();
    fonts.families.insert(
        egui::FontFamily::Name(crate::ui::TREE_FONT_FAMILY.into()),
        proportional,
    );
    ctx.set_fonts(fonts);
    let languages = Path::new(env!("CARGO_MANIFEST_DIR")).join("Resources/Languages");
    let lang = compat::Language::load(&languages, "en");
    let colors = TreeColors::read(&ndr::settings::Settings::default());
    let paint = |form: &mut FolderTreeForm, events: Vec<egui::Event>| {
        let raw = egui::RawInput {
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(960.0, 720.0),
            )),
            ..Default::default()
        };
        ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                assert!(
                    folder_tree_ui(
                        ui,
                        form,
                        &lang,
                        &colors,
                        egui::vec2(850.0, 620.0),
                        true,
                        &[]
                    )
                    .is_none()
                );
            });
        })
    };
    let key = |key, pressed, modifiers| egui::Event::Key {
        key,
        pressed,
        physical_key: None,
        repeat: false,
        modifiers,
    };
    let _ = paint(&mut form, vec![]);
    let output = paint(
        &mut form,
        vec![key(egui::Key::F5, true, egui::Modifiers::NONE)],
    );
    fn feedback_text(shape: &egui::epaint::Shape, key: &str) -> bool {
        match shape {
            egui::epaint::Shape::Text(t) => {
                let text = t.galley.text();
                text.starts_with(&format!("{key}:"))
                    || text == format!("{key} ...")
                    || text == format!("{key} OK")
            }
            egui::epaint::Shape::Vec(shapes) => shapes.iter().any(|s| feedback_text(s, key)),
            _ => false,
        }
    }
    assert!(
        output.shapes.iter().any(|s| feedback_text(&s.shape, "F5")),
        "refresh feedback must paint immediately"
    );
    assert!(form.queued_refresh.tree);
    assert!(
        form.manual_refresh
            .is_some_and(|r| r.kind == ManualRefreshKind::Tree && r.finished.is_none())
    );
    let _ = paint(
        &mut form,
        vec![key(egui::Key::F5, false, egui::Modifiers::NONE)],
    );
    let output = paint(
        &mut form,
        vec![key(egui::Key::F6, true, egui::Modifiers::NONE)],
    );
    assert!(output.shapes.iter().any(|s| feedback_text(&s.shape, "F6")));
    assert_eq!(form.queued_refresh.branch.as_deref(), branch.to_str());
    assert!(
        form.manual_refresh
            .is_some_and(|r| r.kind == ManualRefreshKind::Branch && r.finished.is_none())
    );
    let _ = paint(
        &mut form,
        vec![key(egui::Key::F6, false, egui::Modifiers::NONE)],
    );
    assert!(!flag.load(Ordering::Relaxed));
    let stop = AtomicBool::new(false);
    let (tree, persistent) =
        folder_snapshot::build_fresh(&drive, &form.options, &stop, &mut |_| {}).unwrap();
    fs::create_dir_all(branch.join("added")).unwrap();
    tx.send(TreeLoad {
        tree,
        refresh_unchanged: false,
        file: None,
        dirty: false,
        cached: false,
        preview: false,
        observed: Observations::new(),
        view: None,
        parked: None,
        partial: None,
        persistent,
    })
    .ok()
    .unwrap();
    wait_scan(&mut form);
    assert!(form.queued_refresh.is_empty());
    assert!(
        form.tree
            .find_path(&branch.join("added").to_string_lossy())
            .is_some()
    );
    assert!(form.manual_refresh.is_some_and(|r| {
        r.finished
            .is_some_and(|(o, _)| o == ManualRefreshOutcome::Done)
    }));
    let output = paint(&mut form, vec![]);
    assert!(
        output.shapes.iter().any(|s| feedback_text(&s.shape, "F6")),
        "completion feedback remains visible even on a fast worker"
    );
    // A manual no-op scan must retain the same visible row capacity.
    let rows = form.rows_visible;
    let _ = paint(
        &mut form,
        vec![key(egui::Key::F5, true, egui::Modifiers::NONE)],
    );
    assert!(form.scan.is_some());
    let _ = paint(
        &mut form,
        vec![key(egui::Key::F5, false, egui::Modifiers::NONE)],
    );
    assert_eq!(form.rows_visible, rows);
    wait_scan(&mut form);
    assert!(form.manual_refresh.is_some_and(|r| {
        r.finished
            .is_some_and(|(o, _)| o == ManualRefreshOutcome::Done)
    }));
    // A removed branch cannot report a successful scoped refresh.
    form.focus(form.tree.find_path(&branch.to_string_lossy()), 1);
    fs::remove_dir_all(&branch).unwrap();
    form.request_manual_refresh(ManualRefreshKind::Branch);
    wait_scan(&mut form);
    assert!(form.manual_refresh.is_some_and(|r| {
        r.finished
            .is_some_and(|(o, _)| o == ManualRefreshOutcome::Failed)
    }));
    form.request_manual_refresh(ManualRefreshKind::Tree);
    form.cancel_tree_scan();
    assert!(form.manual_refresh.is_some_and(|r| {
        r.finished
            .is_some_and(|(o, _)| o == ManualRefreshOutcome::Cancelled)
    }));
    // Expiration uses the UI clock, not a new filesystem operation.
    form.manual_refresh.as_mut().unwrap().finished = Some((
        ManualRefreshOutcome::Done,
        Instant::now() - Duration::from_secs(4),
    ));
    let _ = paint(&mut form, vec![]);
    assert!(form.manual_refresh.is_none());
    // Force refresh must be accepted while a cold load owns input.
    let (_tx, rx) = mpsc::channel();
    let flag = Arc::new(AtomicBool::new(false));
    form.scan = Some(TreeScan {
        cancel: flag.clone(),
        count: Arc::new(AtomicUsize::new(0)),
        current: Arc::new(Mutex::new(String::new())),
        receiver: rx,
        part: None,
        then_path: Some(drive.to_string_lossy().into_owned()),
        preview_ready: false,
        incremental_refresh: false,
        initial_load: true,
        work: None,
    });
    let output = paint(
        &mut form,
        vec![key(egui::Key::F5, true, egui::Modifiers::CTRL)],
    );
    assert!(
        output
            .shapes
            .iter()
            .any(|s| feedback_text(&s.shape, "Ctrl+F5"))
    );
    assert!(flag.load(Ordering::Relaxed));
    assert!(
        form.manual_refresh
            .is_some_and(|r| r.kind == ManualRefreshKind::Full && r.finished.is_none())
    );
    wait_scan(&mut form);
    assert!(form.manual_refresh.is_some_and(|r| {
        r.finished
            .is_some_and(|(o, _)| o == ManualRefreshOutcome::Done)
    }));
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_incremental_refresh_replaced_root_cannot_reuse_old_coverage() {
    let owned = owned_root("f5-replaced-root");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    fs::create_dir_all(drive.join("old/leaf")).unwrap();
    let mut form = lazy_form(&drive, &profile);
    form.start_scan_cached(None, None, true);
    wait_scan(&mut form);
    assert!(form.partial.is_some());
    fs::rename(&drive, owned.join("previous-drive")).unwrap();
    fs::create_dir_all(drive.join("new/leaf")).unwrap();
    form.refresh_incremental();
    wait_scan(&mut form);
    assert!(form.partial.is_some());
    assert!(
        form.tree
            .find_path(&drive.join("old").to_string_lossy())
            .is_none()
    );
    assert!(
        form.tree
            .find_path(&drive.join("new").to_string_lossy())
            .is_some()
    );
    assert!(
        form.tree
            .find_path(&drive.join("new/leaf").to_string_lossy())
            .is_none()
    );
    assert!(owned.join("previous-drive/old/leaf").is_dir());
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
#[ignore = "owned local F5 versus forced full real directory benchmark"]
fn f10_manual_refresh_owned_benchmark() {
    let owned = owned_root("f5-benchmark");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    for i in 0..50 {
        for j in 0..19 {
            fs::create_dir_all(drive.join(format!("b{i:02}/leaf{j:02}"))).unwrap();
        }
    }
    let mut form = new_form(&drive, &profile);
    form.start_scan(None, None);
    wait_scan(&mut form);
    assert_eq!(form.tree.count(), 1001);
    let parent = drive.join("b00");
    for round in 0..3 {
        let name = format!("extra-{round}");
        fs::create_dir(parent.join(&name)).unwrap();
        if round > 0 {
            fs::remove_dir(parent.join(format!("extra-{}", round - 1))).unwrap();
        }
        let t = Instant::now();
        form.refresh_incremental();
        wait_scan(&mut form);
        let delta = t.elapsed().as_secs_f64() * 1000.0;
        let stats = form.persistent.stats;
        let paths = |tree: &Tree| {
            let mut p = Vec::new();
            let mut i = tree.root;
            while let Some(n) = i {
                p.push(tree.full_path(n));
                i = tree.next_any(n);
            }
            p
        };
        let expected = paths(&form.tree);
        assert_eq!(expected.len(), 1002);
        assert!(form.partial.is_none());
        assert!(stats.enumerated <= 3);
        let t = Instant::now();
        form.start_scan(None, None);
        wait_scan(&mut form);
        let full = t.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(paths(&form.tree), expected);
        let t = Instant::now();
        form.refresh_incremental();
        wait_scan(&mut form);
        let clean = t.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(form.persistent.stats.enumerated, 0);
        assert_eq!(paths(&form.tree), expected);
        eprintln!(
            "F5_BENCH round={} folders={} journal={} delta_reads={} delta_ms={:.3} full_ms={:.3} clean_ms={:.3}",
            round + 1,
            expected.len(),
            stats.journal,
            stats.enumerated,
            delta,
            full,
            clean
        );
    }
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_lazy_cold_open_expands_only_demanded_parents_then_search_completes() {
    let root = owned_root("lazy-cold");
    let drive = root.join("drive");
    let selected = drive.join("a/selected");
    fs::create_dir_all(selected.join("local-child")).unwrap();
    fs::create_dir_all(drive.join("b/sub/deep/needle")).unwrap();
    // A realistic unrelated tree, not touched by the first open.
    for i in 0..60 {
        for j in 0..8 {
            fs::create_dir_all(drive.join(format!("bulk/branch-{i:03}/child-{j:02}/deep")))
                .unwrap();
        }
    }
    let profile = root.join("profile");
    let ctx = egui::Context::default();
    let mut form = lazy_form(&drive, &profile);
    form.wake = Some(ctx.clone());
    let start = Instant::now();
    form.start_scan_cached(None, Some(selected.to_string_lossy().into_owned()), true);
    wait_scan(&mut form);
    let cold = start.elapsed();
    assert!(form.scan.is_none() && form.partial.is_some());
    assert_eq!(Path::new(&form.address), selected);
    assert!(
        form.tree
            .find_path(&drive.join("bulk/branch-000").to_string_lossy())
            .is_none()
    );
    let b = form
        .tree
        .find_path(&drive.join("b").to_string_lossy())
        .unwrap();
    assert!(form.unknown_children(b) && form.expandable(b) && !form.tree.items[b].expanded);
    assert_eq!(form.partial.as_ref().unwrap().len(), 3);
    let initial = form.tree.count();
    pump_auto(&mut form, &ctx, auto_idle);
    assert!(
        form.tree
            .find_path(&drive.join("b/sub").to_string_lossy())
            .is_none()
    );
    let start = Instant::now();
    form.expand(b, true, false);
    pump_auto(&mut form, &ctx, |f| auto_idle(f) && !f.unknown_children(b));
    let expand = start.elapsed();
    let sub = form
        .tree
        .find_path(&drive.join("b/sub").to_string_lossy())
        .unwrap();
    assert!(form.expandable(sub) && form.unknown_children(sub));
    assert!(
        form.tree
            .find_path(&drive.join("b/sub/deep").to_string_lossy())
            .is_none()
    );
    assert!(form.scan.is_none() && form.partial.is_some());
    // A partial tree must never be mistaken for a disk snapshot.
    form.dirty = true;
    let file = form.cache_file.clone().unwrap();
    let pool = form.finish_cache();
    assert!(!file.exists());
    drop(form);
    let mut reopened = lazy_form(&drive, &profile);
    reopened.warm = pool;
    reopened.wake = Some(ctx.clone());
    let start = Instant::now();
    reopened.start_scan_cached(None, Some(selected.to_string_lossy().into_owned()), true);
    wait_scan(&mut reopened);
    let warm = start.elapsed();
    assert!(
        reopened.partial.is_some()
            && reopened
                .tree
                .find_path(&drive.join("b/sub").to_string_lossy())
                .is_some()
    );
    assert!(
        reopened
            .tree
            .find_path(&drive.join("b/sub/deep").to_string_lossy())
            .is_none()
    );
    wait_validation(&mut reopened);
    let start = Instant::now();
    reopened.open_search();
    assert!(reopened.search.is_some() && reopened.scan.is_none());
    reopened.request_full(AfterFullScan::CompleteCoverage);
    assert!(reopened.scan.is_some());
    wait_scan(&mut reopened);
    let full = start.elapsed();
    assert!(reopened.partial.is_none() && reopened.scan.is_none());
    let count = reopened.tree.count();
    let mut search = reopened
        .search
        .take()
        .expect("search remains open after complete scan");
    search.query = "needle".into();
    search.run(&reopened.tree);
    assert_eq!(search.results.len(), 1);
    assert_eq!(
        Path::new(&search.results[0]),
        drive.join("b/sub/deep/needle")
    );
    assert_eq!(Path::new(&reopened.address), selected);
    reopened.dirty = true;
    drop(reopened.finish_cache());
    assert!(file.is_file(), "only complete scans are persisted");
    println!(
        "F10_LAZY initial_nodes={initial} full_nodes={count} cold_ms={:.3} expand_ms={:.3} warm_ms={:.3} demand_full_ms={:.3}",
        cold.as_secs_f64() * 1000.,
        expand.as_secs_f64() * 1000.,
        warm.as_secs_f64() * 1000.,
        full.as_secs_f64() * 1000.
    );
    drop(reopened);
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn f10_lazy_recursive_and_f6_keep_scope_and_cancel_preserves_partial() {
    let root = owned_root("lazy-actions");
    let drive = root.join("drive");
    fs::create_dir_all(drive.join("a/x/y/z")).unwrap();
    fs::create_dir_all(drive.join("b/x/y/z")).unwrap();
    let profile = root.join("profile");
    let mut form = lazy_form(&drive, &profile);
    form.start_scan_cached(None, Some(drive.to_string_lossy().into_owned()), true);
    wait_scan(&mut form);
    let a = form
        .tree
        .find_path(&drive.join("a").to_string_lossy())
        .unwrap();
    let target = form.tree.full_path(a);
    assert!(form.partial.is_some() && form.unknown_children(a));
    form.focus(Some(a), 1);
    form.refresh_scope(Some(target.clone()));
    wait_scan(&mut form);
    let z = form
        .tree
        .find_path(&drive.join("a/x/y/z").to_string_lossy())
        .unwrap();
    assert!(!form.unknown_children(z) && !form.expandable(z));
    assert!(
        form.partial.is_some()
            && form
                .tree
                .find_path(&drive.join("b/x").to_string_lossy())
                .is_none()
    );
    let before = form.tree.to_lines();
    form.open_search();
    assert!(form.scan.is_none());
    form.request_full(AfterFullScan::CompleteCoverage);
    assert!(form.scan.is_some());
    form.scan
        .as_ref()
        .unwrap()
        .cancel
        .store(true, Ordering::Relaxed);
    form.poll_scan();
    assert!(
        form.scan.is_none()
            && form.partial.is_some()
            && form.search.is_some()
            && form.after_full.is_none()
    );
    form.close_search();
    assert_eq!(form.tree.to_lines(), before);
    let b = form
        .tree
        .find_path(&drive.join("b").to_string_lossy())
        .unwrap();
    form.expand(b, true, true);
    wait_scan(&mut form);
    assert!(form.partial.is_none());
    let b = form
        .tree
        .find_path(&drive.join("b").to_string_lossy())
        .unwrap();
    let x = form
        .tree
        .find_path(&drive.join("b/x/y/z").to_string_lossy())
        .unwrap();
    assert!(form.tree.items[b].expanded && form.tree.is_visible(x));
    drop(form.finish_cache());
    drop(form);
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn f10_lazy_missing_root_never_persists_false_empty_snapshot() {
    let root = owned_root("lazy-missing");
    let drive = root.join("missing");
    let mut form = lazy_form(&drive, &root.join("profile"));
    form.start_scan_cached(None, None, true);
    wait_scan(&mut form);
    assert!(form.partial.as_ref().is_some_and(CoverageSet::is_empty));
    let file = form.cache_file.clone().unwrap();
    form.dirty = true;
    form.open_search();
    assert!(form.scan.is_none());
    form.request_full(AfterFullScan::CompleteCoverage);
    wait_scan(&mut form);
    assert!(form.partial.is_some() && form.search.is_some());
    drop(form.finish_cache());
    assert!(!file.exists());
    assert!(!folder_snapshot::has_file(&file));
    drop(form);
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn f10_live_changes_update_collapsed_branches_and_removed_selection_without_f5() {
    let root = owned_root("automatic-live-tree");
    let drive = root.join("drive");
    let target = drive.join("a/selected");
    let hidden_parent = drive.join("b/deep");
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(&hidden_parent).unwrap();
    let ctx = egui::Context::default();
    let mut form = new_form(&drive, &root.join("profile"));
    form.tree =
        folder_tree::build_checked(&drive, &form.options, &AtomicBool::new(false), &mut |_| {})
            .unwrap();
    form.wake = Some(ctx.clone());
    form.rows_visible = 2;
    let selected = form.tree.find_path(&target.to_string_lossy()).unwrap();
    let b = form
        .tree
        .find_path(&drive.join("b").to_string_lossy())
        .unwrap();
    form.tree.set_expanded(b, false, true);
    form.focus(Some(selected), 1);
    pump_auto(&mut form, &ctx, |f| {
        f.auto
            .monitor
            .as_ref()
            .is_some_and(|m| m.ready.load(Ordering::Acquire))
            && auto_idle(f)
    });
    assert!(
        !form.auto.demand.contains(&hidden_parent),
        "collapsed parent is not in visible polling set"
    );
    let start = Instant::now();
    fs::create_dir_all(hidden_parent.join("new/sub")).unwrap();
    pump_auto(&mut form, &ctx, |f| {
        f.tree
            .find_path(&hidden_parent.join("new/sub").to_string_lossy())
            .is_some()
            && auto_idle(f)
    });
    println!(
        "F10_AUTO offscreen create_ms={:.3}",
        start.elapsed().as_secs_f64() * 1000.
    );
    assert_eq!(form.focused, Some(selected));
    assert_eq!(Path::new(&form.address), target);
    let start = Instant::now();
    fs::rename(hidden_parent.join("new"), hidden_parent.join("renamed")).unwrap();
    pump_auto(&mut form, &ctx, |f| {
        f.tree
            .find_path(&hidden_parent.join("renamed/sub").to_string_lossy())
            .is_some()
            && f.tree
                .find_path(&hidden_parent.join("new").to_string_lossy())
                .is_none()
            && auto_idle(f)
    });
    println!(
        "F10_AUTO offscreen rename_ms={:.3}",
        start.elapsed().as_secs_f64() * 1000.
    );
    assert_eq!(form.focused, Some(selected));
    assert!(!form.tree.items[b].expanded);
    let start = Instant::now();
    fs::remove_dir(&target).unwrap();
    pump_auto(&mut form, &ctx, |f| {
        !f.tree.is_live(selected) && Path::new(&f.address) == drive.join("a") && auto_idle(f)
    });
    println!(
        "F10_AUTO selected deletion_ms={:.3}",
        start.elapsed().as_secs_f64() * 1000.
    );
    assert!(form.scan.is_none());
    assert!(form.focused.is_some_and(|i| form.tree.is_live(i)));
    let monitor = form.auto.monitor.as_ref().unwrap().stop.clone();
    let done = form.auto.monitor.as_ref().unwrap().finished.clone();
    drop(form);
    assert!(monitor.load(Ordering::Relaxed));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn f10_auto_warm_view_revalidation_keeps_typed_path_and_selection() {
    let root = owned_root("automatic-warm-tree");
    let drive = root.join("drive");
    let target = drive.join("a/selected");
    let other = drive.join("b");
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(other.join("old")).unwrap();
    let ctx = egui::Context::default();
    let mut form = new_form(&drive, &root.join("profile"));
    form.tree =
        folder_tree::build_checked(&drive, &form.options, &AtomicBool::new(false), &mut |_| {})
            .unwrap();
    let selected = form.tree.find_path(&target.to_string_lossy()).unwrap();
    form.focus(Some(selected), 1);
    form.rows_visible = 30;
    // Simulate a fresh in-memory snapshot after F10 was closed.
    for p in [
        drive.clone(),
        drive.join("a"),
        target.clone(),
        other.clone(),
    ] {
        observe(&mut form.observed, p, Instant::now());
    }
    fs::rename(other.join("old"), other.join("new")).unwrap();
    let typed = drive
        .join("not-yet-accepted")
        .to_string_lossy()
        .into_owned();
    form.address = typed.clone();
    form.wake = Some(ctx.clone());
    pump_auto(&mut form, &ctx, |f| {
        f.tree
            .find_path(&other.join("new").to_string_lossy())
            .is_some()
            && f.tree
                .find_path(&other.join("old").to_string_lossy())
                .is_none()
            && auto_idle(f)
    });
    assert_eq!(form.focused, Some(selected));
    assert_eq!(form.address, typed);
    assert!(form.scan.is_none());
    assert!(form.auto.demand.len() <= AUTO_BRANCH_LIMIT);
    drop(form);
    thread::sleep(Duration::from_millis(200));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn f10_closed_warm_tree_observes_offscreen_changes_and_resumes_same_monitor() {
    let root = owned_root("parked-watch");
    let drive = root.join("drive");
    let target = drive.join("a/selected");
    let offscreen = drive.join("b/deep");
    let profile = root.join("profile");
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(offscreen.join("old/sub")).unwrap();
    let ctx = egui::Context::default();
    let mut form = new_form(&drive, &profile);
    form.wake = Some(ctx.clone());
    form.rows_visible = 2;
    form.start_scan_cached(None, Some(target.to_string_lossy().into_owned()), true);
    wait_scan(&mut form);
    wait_validation(&mut form);
    let b = form
        .tree
        .find_path(&drive.join("b").to_string_lossy())
        .unwrap();
    form.tree.set_expanded(b, false, true);
    pump_auto(&mut form, &ctx, |f| {
        f.auto
            .monitor
            .as_ref()
            .is_some_and(|m| m.ready.load(Ordering::Acquire))
            && auto_idle(f)
    });
    assert!(!form.auto.demand.contains(&offscreen));
    let stop = form.auto.monitor.as_ref().unwrap().stop.clone();
    let done = form.auto.monitor.as_ref().unwrap().finished.clone();
    let mailbox = form.auto.monitor.as_ref().unwrap().inbox.clone();
    let mut pool = form.finish_cache();
    drop(form);
    assert!(
        !stop.load(Ordering::Relaxed),
        "closing transfers a live observer"
    );
    assert!(
        pool.entries[0]
            .parked
            .as_ref()
            .unwrap()
            .monitor
            .as_ref()
            .unwrap()
            .parked_until
            .lock()
            .unwrap()
            .is_some()
    );
    let start = Instant::now();
    fs::rename(offscreen.join("old"), offscreen.join("renamed")).unwrap();
    fs::create_dir_all(offscreen.join("created/sub")).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while !mailbox
        .lock()
        .unwrap()
        .parents
        .contains(Path::new(r"b\deep"))
    {
        assert!(
            Instant::now() < until,
            "parked watcher did not record notification"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let captured = start.elapsed();
    let mut reopened = new_form(&drive, &profile);
    reopened.warm = pool;
    reopened.wake = Some(ctx.clone());
    reopened.rows_visible = 2;
    let start = Instant::now();
    reopened.start_scan_cached(None, Some(target.to_string_lossy().into_owned()), true);
    wait_scan(&mut reopened);
    let display = start.elapsed();
    assert!(
        reopened
            .auto
            .monitor
            .as_ref()
            .is_some_and(|m| Arc::ptr_eq(&m.stop, &stop))
    );
    assert!(
        reopened
            .tree
            .find_path(&offscreen.join("old/sub").to_string_lossy())
            .is_some(),
        "warm display precedes refresh"
    );
    pump_auto(&mut reopened, &ctx, |f| {
        f.tree
            .find_path(&offscreen.join("renamed/sub").to_string_lossy())
            .is_some()
            && f.tree
                .find_path(&offscreen.join("created/sub").to_string_lossy())
                .is_some()
            && f.tree
                .find_path(&offscreen.join("old").to_string_lossy())
                .is_none()
            && auto_idle(f)
    });
    assert_eq!(Path::new(&reopened.address), target);
    assert!(reopened.scan.is_none());
    println!(
        "F10_PARKED capture_ms={:.3} warm_display_ms={:.3} reopen_reconcile_ms={:.3}",
        captured.as_secs_f64() * 1000.,
        display.as_secs_f64() * 1000.,
        start.elapsed().as_secs_f64() * 1000.
    );
    pool = reopened.finish_cache();
    drop(reopened);
    assert!(!stop.load(Ordering::Relaxed));
    drop(pool);
    assert!(stop.load(Ordering::Relaxed));
    let until = Instant::now() + Duration::from_secs(5);
    while !done.load(Ordering::Acquire) {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(10));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn f10_parked_watch_budget_evicts_oldest_and_keeps_known_dirty_paths() {
    let root = owned_root("parked-budget");
    let mut pool = WarmTrees::default();
    let mut stops = Vec::new();
    for n in 0..3 {
        let drive = root.join(format!("drive-{n}"));
        let mut form = new_form(&drive, &root);
        form.tree = Tree::with_root(&form.drive);
        form.tree.assign_rows();
        form.cache_file = Some(folder_tree::cache_file(
            &form.tree_folder,
            &drive,
            Some(n),
            &form.options,
        ));
        let mut snapshot = form.take_warm().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        stops.push(stop.clone());
        let mut inbox = ChangeInbox::default();
        inbox.parents.insert(PathBuf::from("changed"));
        snapshot.parked = Some(ParkedRefresh {
            monitor: Some(BranchWatch {
                root: drive,
                stop,
                inbox: Arc::new(Mutex::new(inbox)),
                ready: Arc::new(AtomicBool::new(true)),
                finished: Arc::new(AtomicBool::new(false)),
                parked_until: Arc::new(Mutex::new(Some(Instant::now() + PARKED_WATCH_AGE))),
            }),
            dirty: Default::default(),
            resync: false,
        });
        pool.insert(snapshot);
    }
    assert!(
        stops[0].load(Ordering::Relaxed)
            && !stops[1].load(Ordering::Relaxed)
            && !stops[2].load(Ordering::Relaxed)
    );
    let evicted = pool.entries[0].parked.as_ref().unwrap();
    assert!(evicted.resync && evicted.monitor.is_none());
    assert_eq!(evicted.dirty.front(), Some(&root.join("drive-0/changed")));
    drop(pool);
    assert!(stops.iter().all(|s| s.load(Ordering::Relaxed)));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn f10_live_search_debounces_refines_and_matches_paths() {
    let tree = Tree::from_owned_lines(vec![
        (true, 0, "D:\\".into()),
        (true, 1, "Projects".into()),
        (true, 2, "NDR".into()),
        (true, 3, "Assets".into()),
        (true, 3, "Sources".into()),
        (true, 2, "NSRP".into()),
        (true, 2, "\u{d55c}\u{ae00}\u{c790}\u{b8cc}".into()),
        (true, 1, "NDR-other".into()),
    ])
    .unwrap();
    let now = Instant::now();
    let mut search = SearchFolder::with_query("ndr".into());
    search.schedule(&tree, now, false);
    assert_eq!(search.advance(&tree, now, 4096, Duration::MAX), 0);
    let later = now + SEARCH_DEBOUNCE;
    assert_eq!(search.advance(&tree, later, 2, Duration::MAX), 2);
    assert!(search.pending());
    while search.pending() {
        search.advance(&tree, later, 2, Duration::MAX);
    }
    assert_eq!(search.results, ["D:\\NDR-other", "D:\\Projects\\NDR"]);
    assert!(!search.list_focus, "live input keeps edit focus");
    search.query = "ndr-o".into();
    search.schedule(&tree, later, true);
    assert!(matches!(
        search.work.as_ref().unwrap().candidates,
        SearchCandidates::Matches { .. }
    ));
    assert_eq!(search.advance(&tree, later, 4096, Duration::MAX), 2);
    assert_eq!(search.results, ["D:\\NDR-other"]);
    search.query = "Projects NDR assets".into();
    search.schedule(&tree, later, true);
    assert!(matches!(
        search.work.as_ref().unwrap().candidates,
        SearchCandidates::Tree(_)
    ));
    search.advance(&tree, later, 4096, Duration::MAX);
    assert_eq!(search.results, ["D:\\Projects\\NDR\\Assets"]);
    search.query = "Projects/NSRP".into();
    search.run(&tree);
    assert_eq!(search.results, ["D:\\Projects\\NSRP"]);
    search.query = "\u{d55c}\u{ae00}".into();
    search.run(&tree);
    assert_eq!(
        search.results,
        ["D:\\Projects\\\u{d55c}\u{ae00}\u{c790}\u{b8cc}"]
    );
    search.query = "old".into();
    search.schedule(&tree, later, true);
    search.advance(&tree, later, 1, Duration::MAX);
    search.query = "".into();
    search.schedule(&tree, later, false);
    assert!(!search.pending() && search.results.is_empty() && search.selected.is_none());
}

#[test]
fn f10_queued_refresh_coalesces_and_never_crosses_cancelled_drive() {
    let root = owned_root("queued-refresh");
    let mut form = new_form(&root, &root.join("profile"));
    form.tree = Tree::with_root(&form.drive);
    form.tree.assign_rows();
    let (_tx, rx) = mpsc::channel();
    let flag = Arc::new(AtomicBool::new(false));
    form.scan = Some(TreeScan {
        cancel: flag.clone(),
        count: Arc::new(AtomicUsize::new(0)),
        current: Arc::new(Mutex::new(String::new())),
        receiver: rx,
        part: None,
        then_path: None,
        preview_ready: true,
        incremental_refresh: true,
        initial_load: false,
        work: None,
    });
    form.refresh_scope(Some(root.join("child").to_string_lossy().into_owned()));
    assert!(form.queued_refresh.branch.is_some());
    form.refresh_incremental();
    assert!(form.queued_refresh.tree);
    form.refresh_scope(Some(root.to_string_lossy().into_owned()));
    assert!(form.queued_refresh.tree);
    assert_eq!(form.queued_refresh.branch.as_deref(), root.to_str());
    flag.store(true, Ordering::Relaxed);
    assert!(form.poll_scan());
    assert!(form.scan.is_none() && form.queued_refresh.is_empty());
    drop(form);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn f10_search_after_f5_reuses_committed_tree_without_reads_or_expansion() {
    let owned = owned_root("shared-search-f5");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    fs::create_dir_all(drive.join("a/old-needle")).unwrap();
    fs::create_dir_all(drive.join("b/unseen/deep")).unwrap();
    let mut form = lazy_form(&drive, &profile);
    form.start_scan_cached(
        None,
        Some(drive.join("a").to_string_lossy().into_owned()),
        true,
    );
    wait_scan(&mut form);
    fs::remove_dir(drive.join("a/old-needle")).unwrap();
    fs::create_dir(drive.join("a/new-needle")).unwrap();
    form.refresh_incremental();
    wait_scan(&mut form);
    assert!(form.partial.is_some());
    assert!(
        form.tree
            .find_path(&drive.join("a/new-needle").to_string_lossy())
            .is_some()
    );
    assert!(
        form.tree
            .find_path(&drive.join("b/unseen").to_string_lossy())
            .is_none()
    );
    let before = form.tree.to_lines();
    let coverage = form.partial.clone();
    let ptr = form.tree.items.storage_id();
    let stats = form.persistent.stats;
    let selected = form.focused;
    let address = form.address.clone();
    let now = Instant::now();
    for query in ["needle", "new-needle", "needle"] {
        form.open_search();
        assert!(form.scan.is_none() && form.after_full.is_none());
        let search = form.search.as_mut().unwrap();
        search.query = query.into();
        search.schedule(&form.tree, now, true);
        while search.pending() {
            search.advance(&form.tree, now, 4096, Duration::MAX);
        }
        assert_eq!(search.results.len(), 1);
        assert_eq!(
            Path::new(&search.results[0]),
            drive.join("a").join("new-needle")
        );
        form.close_search();
        assert!(form.scan.is_none());
    }
    assert_eq!(form.tree.items.storage_id(), ptr);
    assert_eq!(form.tree.to_lines(), before);
    assert_eq!(form.partial, coverage);
    assert_eq!(form.focused, selected);
    assert_eq!(form.address, address);
    assert_eq!(form.persistent.stats.metadata_checks, stats.metadata_checks);
    assert_eq!(form.persistent.stats.enumerated, stats.enumerated);
    // A real shared-tree update invalidates result IDs, not the query.
    form.open_search();
    form.search.as_mut().unwrap().query = "needle".into();
    form.search.as_mut().unwrap().run(&form.tree);
    fs::rename(drive.join("a/new-needle"), drive.join("a/changed-needle")).unwrap();
    assert!(form.apply_auto_observations(vec![BranchObservation {
        path: drive.join("a"),
        names: vec!["changed-needle".into()],
        at: Instant::now(),
        stamp: None
    }]));
    assert!(form.search.as_ref().unwrap().results.is_empty());
    let search = form.search.as_mut().unwrap();
    assert_eq!(search.query, "needle");
    search.run(&form.tree);
    assert_eq!(search.results.len(), 1);
    assert_eq!(
        Path::new(&search.results[0]),
        drive.join("a").join("changed-needle")
    );
    assert!(form.scan.is_none());
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_search_escape_preserves_unrelated_refresh_and_menu_gates_match() {
    let root = owned_root("search-refresh-ownership");
    let mut form = new_form(&root, &root.join("profile"));
    form.tree = Tree::with_root(&form.drive);
    form.tree.assign_rows();
    let (_tx, rx) = mpsc::channel();
    let flag = Arc::new(AtomicBool::new(false));
    form.scan = Some(TreeScan {
        cancel: flag.clone(),
        count: Arc::new(AtomicUsize::new(0)),
        current: Arc::new(Mutex::new(String::new())),
        receiver: rx,
        part: None,
        then_path: None,
        preview_ready: true,
        incremental_refresh: true,
        initial_load: false,
        work: None,
    });
    form.open_search();
    form.close_search();
    assert!(form.scan.is_some() && !flag.load(Ordering::Relaxed));
    assert!(tree_command_enabled(&form, "close") && tree_command_enabled(&form, "showHidden"));
    assert!(!tree_command_enabled(&form, "rename") && !tree_command_enabled(&form, "delete"));
    form.after_full = Some(AfterFullScan::ExpandAll);
    form.open_search();
    form.close_search();
    assert!(matches!(form.after_full, Some(AfterFullScan::ExpandAll)));
    assert!(form.scan.is_some() && !flag.load(Ordering::Relaxed));
    flag.store(true, Ordering::Relaxed);
    assert!(form.poll_scan());
    assert!(form.scan.is_none() && form.after_full.is_none());
    assert!(tree_command_enabled(&form, "rename"));
    drop(form);
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "explicit warm F10 model publication benchmark"]
fn f10_large_warm_model_reopen_benchmark() {
    let owned = owned_root("large-warm-model");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    fs::create_dir_all(&drive).unwrap();
    let mut lines = Vec::with_capacity(200_001);
    lines.push((true, 0, drive.to_string_lossy().into_owned()));
    for i in 0..100_000 {
        lines.push((true, 1, format!("branch-{i:06}")));
        lines.push((false, 2, "child".into()));
    }
    let mut seed = new_form(&drive, &profile);
    seed.main_window = true;
    seed.tree = Tree::from_owned_lines(lines).unwrap();
    seed.cache_file = Some(folder_tree::cache_file(
        &seed.tree_folder,
        &drive,
        native::volume_serial(&drive),
        &seed.options,
    ));
    seed.persistent = PersistentState::begin(&drive, &AtomicBool::new(false));
    seed.focus(seed.tree.root, 0);
    let nodes = seed.tree.count();
    let mut snapshot = seed.take_warm().unwrap();
    let mut times = Vec::new();
    for _ in 0..5 {
        let mut form = new_form(&drive, &profile);
        form.main_window = true;
        form.warm.insert(snapshot);
        let started = Instant::now();
        form.start_scan_cached(None, Some(drive.to_string_lossy().into_owned()), true);
        wait_scan(&mut form);
        times.push(started.elapsed().as_secs_f64() * 1000.);
        assert_eq!(form.tree.count(), nodes);
        assert!(form.scan.is_none());
        form.cancel_validation();
        snapshot = form.take_warm().unwrap();
    }
    times.sort_by(f64::total_cmp);
    eprintln!(
        "F10_WARM_REOPEN nodes={nodes} median_ms={:.3} max_ms={:.3}",
        times[2], times[4]
    );
    drop(snapshot);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_session_warm_reopen_preserves_view_and_audits_only_after_gap() {
    let root = owned_root("f10-session-view");
    let drive = root.join("drive");
    let profile = root.join("profile");
    let selected = drive.join("a/selected");
    let other = drive.join("z");
    fs::create_dir_all(&selected).unwrap();
    fs::create_dir_all(other.join("child/leaf")).unwrap();
    for name in ["zz0", "zz1", "zz2"] {
        fs::create_dir_all(drive.join(name)).unwrap();
    }
    let mut form = new_form(&drive, &profile);
    form.main_window = true;
    form.expand_on_open = true;
    form.save_state = false;
    form.rows_visible = 2;
    form.start_scan_cached(None, Some(selected.to_string_lossy().into_owned()), true);
    wait_scan(&mut form);
    wait_validation(&mut form);
    assert!(form.partial.is_none());
    let item = form.tree.find_path(&other.to_string_lossy()).unwrap();
    assert!(form.tree.items[item].expanded);
    form.expand(item, false, false);
    assert!(form.tree.row_starts.len() >= 3);
    form.top_row = 1;
    form.scroll_x = 25.0;
    let key = form.warm_key();
    let mut reopened = new_form(&drive, &profile);
    reopened.main_window = true;
    reopened.expand_on_open = true;
    reopened.save_state = false;
    reopened.rows_visible = 2;
    reopened.warm = form.finish_cache();
    reopened.start_scan_cached(None, Some(selected.to_string_lossy().into_owned()), true);
    wait_scan(&mut reopened);
    assert!(reopened.scan.is_none() && reopened.partial.is_none());
    assert_eq!((reopened.top_row, reopened.scroll_x), (1, 25.0));
    assert_eq!(Path::new(&reopened.address), selected);
    assert!(
        !reopened.tree.items[reopened.tree.find_path(&other.to_string_lossy()).unwrap()].expanded
    );
    let mut pool = reopened.finish_cache();
    let mut snapshot = pool.take(&key).unwrap();
    snapshot.at = Instant::now() - PARKED_WATCH_AGE - Duration::from_secs(1);
    pool.insert(snapshot);
    assert!(
        !pool.is_empty(),
        "main F10 cache survives the old five-minute expiry"
    );
    fs::create_dir(other.join("added")).unwrap();
    let mut again = new_form(&drive, &profile);
    again.main_window = true;
    again.expand_on_open = true;
    again.save_state = false;
    again.rows_visible = 2;
    again.warm = pool;
    again.start_scan_cached(None, Some(selected.to_string_lossy().into_owned()), true);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !again.poll_scan() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!((again.top_row, again.scroll_x), (1, 25.0));
    assert!(
        again
            .scan
            .as_ref()
            .is_some_and(|s| s.incremental_refresh && s.preview_ready)
    );
    wait_scan(&mut again);
    wait_validation(&mut again);
    assert!(
        again
            .tree
            .find_path(&other.join("added").to_string_lossy())
            .is_some()
    );
    assert!(!again.tree.items[again.tree.find_path(&other.to_string_lossy()).unwrap()].expanded);
    drop(again);
    drop(reopened);
    drop(form);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn f10_unchanged_disk_audit_keeps_exact_preview_allocation() {
    let root = owned_root("disk-preview-no-change");
    let drive = root.join("drive");
    let profile = root.join("profile");
    let selected = drive.join("a");
    fs::create_dir_all(selected.join("child")).unwrap();
    fs::create_dir_all(drive.join("b/deep")).unwrap();
    let mut form = new_form(&drive, &profile);
    form.main_window = true;
    form.expand_on_open = true;
    form.save_state = false;
    let stop = AtomicBool::new(false);
    let (tree, state) =
        folder_snapshot::build_fresh(&drive, &form.options, &stop, &mut |_| {}).unwrap();
    let cache = folder_tree::cache_file(
        &form.tree_folder,
        &drive,
        native::volume_serial(&drive),
        &form.options,
    );
    folder_snapshot::save(&tree, None, &state, &form.options, &cache).unwrap();
    form.start_scan_cached(None, Some(selected.to_string_lossy().into_owned()), true);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !form.poll_scan() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert!(form.disk_hint);
    let b = form
        .tree
        .find_path(&drive.join("b").to_string_lossy())
        .unwrap();
    form.expand(b, false, false);
    form.expand(b, true, false);
    assert!(
        form.auto.dirty.is_empty(),
        "restore already owns the branch audit"
    );
    form.expand(b, false, false);
    // Expansion may detach the live copy from its shared worker
    // snapshot. The unchanged audit must keep this current allocation.
    let pointer = form.tree.items.storage_id();
    wait_scan(&mut form);
    assert!(!form.disk_hint && !form.restoring_disk && form.partial.is_none());
    assert_eq!(form.tree.items.storage_id(), pointer);
    assert!(!form.tree.items[b].expanded);
    assert_eq!(Path::new(&form.address), selected);
    assert!(form.validation.is_none());
    drop(form);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn f10_main_restores_expanded_disk_snapshot_before_background_reconciliation() {
    let root = owned_root("first-live-preview");
    let drive = root.join("drive");
    let profile = root.join("profile");
    let target = drive.join("current/child");
    let unrelated = drive.join("other/deep/leaf");
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(&unrelated).unwrap();
    let mut form = new_form(&drive, &profile);
    form.main_window = true;
    form.expand_on_open = true;
    form.save_state = false;
    let stop = AtomicBool::new(false);
    let (tree, state) =
        folder_snapshot::build_fresh(&drive, &form.options, &stop, &mut |_| {}).unwrap();
    let cache = folder_tree::cache_file(
        &form.tree_folder,
        &drive,
        native::volume_serial(&drive),
        &form.options,
    );
    folder_snapshot::save(&tree, None, &state, &form.options, &cache).unwrap();
    let coverage = folder_snapshot::file(&cache);
    let before = fs::read(&coverage).unwrap();
    let renamed = drive.join("other/deep/new-leaf");
    fs::rename(&unrelated, &renamed).unwrap();
    form.start_scan_cached(None, Some(target.to_string_lossy().into_owned()), true);
    let begin = Instant::now();
    while !form.poll_scan() {
        assert!(begin.elapsed() < Duration::from_secs(5));
        thread::sleep(Duration::from_millis(1));
    }
    assert!(
        form.scan
            .as_ref()
            .is_some_and(|s| s.preview_ready && s.initial_load)
    );
    assert_eq!(Path::new(&form.address), target);
    assert!(
        form.disk_hint,
        "cached view is displayed before audit commits"
    );
    assert!(
        form.tree
            .find_path(&unrelated.to_string_lossy())
            .is_some_and(|i| form.tree.is_visible(i))
    );
    assert!(form.tree.find_path(&renamed.to_string_lossy()).is_none());
    assert!(form.cache_file.is_none());
    assert!(!tree_command_enabled(&form, "rename"));
    assert!(!tree_command_enabled(&form, "deletePermanent"));
    assert_eq!(check_directory(&unrelated), DirectoryCheck::Missing);
    assert_eq!(check_directory(&target), DirectoryCheck::Directory);
    assert!(form.finish_cache().is_empty());
    assert_eq!(fs::read(&coverage).unwrap(), before);
    drop(form);
    let mut form = new_form(&drive, &profile);
    form.main_window = true;
    form.expand_on_open = true;
    form.save_state = false;
    form.start_scan_cached(None, Some(target.to_string_lossy().into_owned()), true);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !form.poll_scan() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert!(form.disk_hint);
    form.set_path(&drive.join("other/deep").to_string_lossy());
    assert!(
        form.validation.is_none() && form.retry_validation.is_none(),
        "navigation never queues a second branch read during disk restore"
    );
    form.set_path(&target.to_string_lossy());
    let other = form
        .tree
        .find_path(&drive.join("other").to_string_lossy())
        .unwrap();
    form.expand(other, false, false);
    form.rows_visible = 1;
    form.top_row = form.tree.items[other].row;
    form.scroll_x = 12.0;
    form.reveal_focus = false;
    wait_scan(&mut form);
    assert!(!form.disk_hint);
    assert!(form.validation.is_none() && form.retry_validation.is_none());
    assert!(form.partial.is_none());
    assert_eq!(form.tree.count(), tree.count());
    assert_eq!(Path::new(&form.address), target);
    assert!(form.tree.find_path(&unrelated.to_string_lossy()).is_none());
    assert!(form.tree.find_path(&renamed.to_string_lossy()).is_some());
    let other = form
        .tree
        .find_path(&drive.join("other").to_string_lossy())
        .unwrap();
    assert_eq!(form.top_row, form.tree.items[other].row);
    assert_eq!(form.scroll_x, 12.0);
    assert!(!form.reveal_focus);
    assert!(
        !form.tree.items[other].expanded,
        "user expansion change survives the audit"
    );
    drop(form);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn f10_search_opens_during_initial_load_and_retains_typed_query() {
    let root = owned_root("initial-search");
    let drive = root.join("drive");
    fs::create_dir_all(drive.join("parent").join("child").join("needle")).unwrap();
    let mut form = new_form(&drive, &root.join("profile"));
    form.save_state = false;
    // Hold the initial cache response so the popup is guaranteed to
    // receive real input before the filesystem model is available.
    let (tx, rx) = mpsc::channel();
    form.scan = Some(TreeScan {
        cancel: Arc::new(AtomicBool::new(false)),
        count: Arc::new(AtomicUsize::new(0)),
        current: Arc::new(Mutex::new(String::new())),
        receiver: rx,
        part: None,
        then_path: None,
        preview_ready: false,
        incremental_refresh: false,
        initial_load: true,
        work: None,
    });
    form.open_search();
    assert!(form.scan.is_some() && form.search.is_some());
    form.search.as_mut().unwrap().query = "needle".into();
    form.search.as_mut().unwrap().focus_when_ready = true;
    let mut tree = Tree::with_root(&drive.to_string_lossy());
    let parent = tree.add_child(tree.root.unwrap(), "parent").unwrap();
    let child = tree.add_child(parent, "child").unwrap();
    let needle = tree.add_child(child, "needle").unwrap();
    tree.assign_rows();
    tx.send(TreeLoad {
        tree,
        refresh_unchanged: false,
        file: None,
        dirty: false,
        cached: false,
        preview: false,
        observed: Observations::new(),
        view: None,
        parked: None,
        partial: None,
        persistent: PersistentState::default(),
    })
    .unwrap();
    assert!(form.poll_scan());
    assert!(form.scan.is_none() && form.tree.is_live(needle));
    let search = form.search.as_mut().unwrap();
    assert_eq!(search.query, "needle");
    assert!(search.focus_when_ready);
    search.schedule(&form.tree, Instant::now(), true);
    search.advance(&form.tree, Instant::now(), 4096, Duration::MAX);
    assert_eq!(
        search.results,
        [drive
            .join("parent")
            .join("child")
            .join("needle")
            .to_string_lossy()
            .into_owned()]
    );
    drop(form);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn f10_cached_selection_verifies_ancestor_chain_without_waiting_for_full_scan() {
    let root = owned_root("priority-path");
    let drive = root.join("drive");
    let target = drive.join("first").join("needle");
    fs::create_dir_all(&target).unwrap();
    let mut form = new_form(&drive, &root.join("profile"));
    form.drive = drive.to_string_lossy().into_owned();
    let (tx, rx) = mpsc::channel();
    let flag = Arc::new(AtomicBool::new(false));
    form.scan = Some(TreeScan {
        cancel: flag.clone(),
        count: Arc::new(AtomicUsize::new(0)),
        current: Arc::new(Mutex::new(String::new())),
        receiver: rx,
        part: None,
        then_path: None,
        preview_ready: false,
        incremental_refresh: false,
        initial_load: true,
        work: None,
    });
    form.search = Some(SearchFolder::default());
    form.select_search_result(&target.to_string_lossy());
    let until = Instant::now() + Duration::from_secs(5);
    while form.validation.is_some() || form.retry_validation.is_some() {
        assert!(Instant::now() < until);
        form.poll_validation();
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(Path::new(&form.address), target);
    assert!(form.scan.as_ref().is_some_and(|s| s.preview_ready));
    assert!(!flag.load(Ordering::Relaxed));
    assert!(form.cache_file.is_none());
    assert!(form.partial.as_ref().is_some_and(|known| known.len() == 3));
    // A later incomplete checkpoint must not replace the verified
    // selected path or lose its pending navigation.
    let preview = Tree::with_root(&form.drive);
    tx.send(TreeLoad {
        tree: preview,
        refresh_unchanged: false,
        file: None,
        dirty: false,
        cached: false,
        preview: true,
        observed: Observations::new(),
        view: None,
        parked: None,
        partial: Some(CoverageSet::new()),
        persistent: PersistentState::default(),
    })
    .unwrap();
    assert!(form.poll_scan());
    assert_eq!(Path::new(&form.address), target);
    drop(tx);
    drop(form);
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn f10_cached_selection_never_accepts_removed_or_excluded_target() {
    let root = owned_root("priority-stale");
    let drive = root.join("drive");
    let target = drive.join("excluded");
    fs::create_dir_all(&target).unwrap();
    let mut form = new_form(&drive, &root.join("profile"));
    form.drive = drive.to_string_lossy().into_owned();
    form.options.excluded = vec![target.to_string_lossy().into_owned()];
    let (_tx, rx) = mpsc::channel();
    form.scan = Some(TreeScan {
        cancel: Arc::new(AtomicBool::new(false)),
        count: Arc::new(AtomicUsize::new(0)),
        current: Arc::new(Mutex::new(String::new())),
        receiver: rx,
        part: None,
        then_path: None,
        preview_ready: false,
        incremental_refresh: false,
        initial_load: true,
        work: None,
    });
    for remove in [false, true] {
        if remove {
            fs::remove_dir(&target).unwrap();
            form.options.excluded.clear();
        }
        form.select_search_result(&target.to_string_lossy());
        let until = Instant::now() + Duration::from_secs(5);
        while form.validation.is_some() || form.retry_validation.is_some() {
            assert!(Instant::now() < until);
            form.poll_validation();
            thread::sleep(Duration::from_millis(1));
        }
        assert!(form.tree.find_path(&target.to_string_lossy()).is_none());
        assert!(form.scan.as_ref().is_some_and(|s| !s.preview_ready));
    }
    drop(form);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn f10_search_never_exposes_unverified_disk_only_names() {
    let root = owned_root("cached-hint");
    let drive = root.join("drive");
    fs::create_dir_all(drive.join("new-needle")).unwrap();
    let mut form = new_form(&drive, &root.join("profile"));
    form.drive = drive.to_string_lossy().into_owned();
    let (tx, rx) = mpsc::channel();
    form.scan = Some(TreeScan {
        cancel: Arc::new(AtomicBool::new(false)),
        count: Arc::new(AtomicUsize::new(0)),
        current: Arc::new(Mutex::new(String::new())),
        receiver: rx,
        part: None,
        then_path: None,
        preview_ready: false,
        incremental_refresh: false,
        initial_load: true,
        work: None,
    });
    let cached = Tree::from_owned_lines(vec![
        (true, 0, form.drive.clone()),
        (true, 1, "old-needle".into()),
    ])
    .unwrap();
    tx.send(TreeLoad {
        tree: cached,
        refresh_unchanged: false,
        file: None,
        dirty: false,
        cached: true,
        preview: true,
        observed: Observations::new(),
        view: None,
        parked: None,
        partial: None,
        persistent: PersistentState::default(),
    })
    .unwrap();
    assert!(form.poll_scan());
    assert!(form.tree.is_empty());
    assert!(form.cache_file.is_none());
    form.open_search();
    let search = form.search.as_mut().unwrap();
    search.query = "needle".into();
    search.schedule(&form.tree, Instant::now(), true);
    search.advance(&form.tree, Instant::now(), 32768, Duration::MAX);
    assert!(search.results.is_empty());
    let fresh = Tree::from_owned_lines(vec![
        (true, 0, form.drive.clone()),
        (true, 1, "new-needle".into()),
    ])
    .unwrap();
    tx.send(TreeLoad {
        tree: fresh,
        refresh_unchanged: false,
        file: None,
        dirty: false,
        cached: false,
        preview: false,
        observed: Observations::new(),
        view: None,
        parked: None,
        partial: None,
        persistent: PersistentState::default(),
    })
    .unwrap();
    assert!(form.poll_scan());
    assert!(form.search.as_ref().unwrap().results.is_empty());
    let search = form.search.as_mut().unwrap();
    search.schedule(&form.tree, Instant::now(), true);
    search.advance(&form.tree, Instant::now(), 32768, Duration::MAX);
    assert_eq!(
        search.results,
        [drive.join("new-needle").to_string_lossy().into_owned()]
    );
    drop(form);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn f10_live_search_typing_populates_existing_dialog_without_search_button() {
    let root = owned_root("search-input");
    let mut form = new_form(&root, &root);
    form.tree = Tree::from_owned_lines(vec![
        (true, 0, "D:\\".into()),
        (false, 1, "needle-one".into()),
        (false, 1, "other".into()),
    ])
    .unwrap();
    form.drive = "D:\\".into();
    form.focus(form.tree.root, 0);
    form.search = Some(SearchFolder {
        first_frame: true,
        ..Default::default()
    });
    let ctx = egui::Context::default();
    let mut fonts = egui::FontDefinitions::default();
    let proportional = fonts.families[&egui::FontFamily::Proportional].clone();
    fonts.families.insert(
        egui::FontFamily::Name(crate::ui::TREE_FONT_FAMILY.into()),
        proportional,
    );
    ctx.set_fonts(fonts);
    let lang = compat::Language::load(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("Resources/Languages"),
        "en",
    );
    let colors = TreeColors::read(&ndr::settings::Settings::default());
    let paint = |form: &mut FolderTreeForm, events: Vec<egui::Event>| {
        let raw = egui::RawInput {
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(960.0, 720.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let action = folder_tree_ui(
                    ui,
                    form,
                    &lang,
                    &colors,
                    egui::vec2(850.0, 620.0),
                    true,
                    &[],
                );
                assert!(action.is_none());
            });
        });
    };
    paint(&mut form, vec![]);
    paint(&mut form, vec![]);
    paint(&mut form, vec![egui::Event::Text("needle".into())]);
    let search = form.search.as_mut().unwrap();
    assert_eq!(search.query, "needle");
    assert!(search.pending());
    search.due = Some(Instant::now());
    paint(&mut form, vec![]);
    let search = form.search.as_ref().unwrap();
    assert_eq!(search.results, ["D:\\needle-one"]);
    assert!(!search.list_focus);
    assert!(!search.pending());
    drop(form);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn f10_rebuilds_retired_privileged_cache_using_normal_tree() {
    let owned = owned_root("retired-index");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    let old = drive.join("old");
    let new = drive.join("new");
    fs::create_dir_all(&old).unwrap();
    let mut seed = new_form(&drive, &profile);
    seed.start_scan(None, None);
    wait_scan(&mut seed);
    seed.dirty = true;
    seed.save();
    let legacy = seed.cache_file.clone().unwrap();
    let cache = folder_snapshot::file(&legacy);
    let retired = legacy.with_extension("coverage-v3");
    // Simulate the original retired privileged JSON cache rather than
    // editing the new binary envelope as if it were JSON.
    let lines = seed.tree.to_lines();
    let disk = serde_json::json!({
        "version":3,"root":drive,"serial":native::volume_serial(&drive),
        "show_hidden":seed.options.show_hidden,"excluded":[],"max_level":seed.options.max_level,
        "root_identity":null,"cursor":null,"lines":lines,
        "known":(0..lines.len()).collect::<Vec<_>>(),"complete":true,"stamps":[],"mft":true
    });
    fs::remove_file(&cache).unwrap();
    fs::write(&retired, serde_json::to_vec(&disk).unwrap()).unwrap();
    drop(seed);
    fs::rename(&old, &new).unwrap();
    let mut form = new_form(&drive, &profile);
    form.main_window = true;
    form.start_scan_cached(None, None, true);
    wait_scan(&mut form);
    wait_validation(&mut form);
    assert!(form.tree.find_path(&old.to_string_lossy()).is_none());
    assert!(form.tree.find_path(&new.to_string_lossy()).is_some());
    assert!(form.partial.is_none());
    form.open_search();
    assert!(form.scan.is_none());
    form.close_search();
    form.dirty = true;
    form.save();
    assert!(fs::read(&cache).unwrap().starts_with(b"NDRFTV4\0"));
    let restored = folder_snapshot::load(&legacy, &drive, &form.options, &AtomicBool::new(false))
        .expect("ordinary verified binary replacement");
    assert!(restored.tree.find_path(&new.to_string_lossy()).is_some());
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_tree_owns_restored_and_f5_coverage_without_search_requests() {
    for warm in [false, true] {
        let owned = owned_root(if warm {
            "tree-coverage-warm"
        } else {
            "tree-coverage-disk"
        });
        let drive = owned.join("drive");
        let profile = owned.join("profile");
        let selected = drive.join("a");
        let target = drive.join("b").join("unseen").join("needle");
        fs::create_dir_all(selected.join("known")).unwrap();
        fs::create_dir_all(&target).unwrap();
        let mut seed = lazy_form(&drive, &profile);
        seed.start_scan_cached(None, Some(selected.to_string_lossy().into_owned()), true);
        wait_scan(&mut seed);
        wait_validation(&mut seed);
        assert!(seed.partial.is_some() && seed.tree.find_path(&target.to_string_lossy()).is_none());
        seed.dirty = true;
        seed.save();
        let file = seed.cache_file.clone().unwrap();
        assert!(folder_snapshot::has_file(&file));
        let pool = seed.finish_cache();
        drop(seed);
        let mut form = new_form(&drive, &profile);
        form.main_window = true;
        form.expand_on_open = true;
        assert!(form.save_state);
        if warm {
            form.warm = pool;
        } else {
            drop(pool);
        }
        form.start_scan_cached(None, Some(selected.to_string_lossy().into_owned()), true);
        if !warm {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !form.poll_scan() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
            assert!(form.disk_hint && form.scan.is_some());
            assert!(
                form.tree
                    .find_path(&selected.join("known").to_string_lossy())
                    .is_some()
            );
            assert!(form.tree.find_path(&target.to_string_lossy()).is_none());
        }
        wait_scan(&mut form);
        wait_validation(&mut form);
        assert!(form.search.is_none() && form.partial.is_none());
        assert!(form.tree.find_path(&target.to_string_lossy()).is_some());
        let ptr = form.tree.items.storage_id();
        form.open_search();
        assert!(form.scan.is_none());
        let search = form.search.as_mut().unwrap();
        search.query = "needle".into();
        search.run(&form.tree);
        assert_eq!(search.results.len(), 1);
        assert_eq!(Path::new(&search.results[0]), target);
        form.close_search();
        assert_eq!(form.tree.items.storage_id(), ptr);
        drop(form);
        fs::remove_dir_all(owned).unwrap();
    }
    // A user-cancelled/incomplete F10 index can be resumed by the
    // existing parent F5. No popup is required to complete coverage.
    let owned = owned_root("tree-coverage-f5");
    let drive = owned.join("drive");
    let selected = drive.join("a");
    let target = drive.join("b").join("unseen").join("needle");
    fs::create_dir_all(selected.join("known")).unwrap();
    fs::create_dir_all(&target).unwrap();
    let mut form = lazy_form(&drive, &owned.join("profile"));
    form.start_scan_cached(None, Some(selected.to_string_lossy().into_owned()), true);
    wait_scan(&mut form);
    wait_validation(&mut form);
    assert!(form.partial.is_some());
    form.main_window = true;
    form.refresh_incremental();
    wait_scan(&mut form);
    assert!(form.search.is_none() && form.partial.is_none() && form.after_full.is_none());
    assert!(form.tree.find_path(&target.to_string_lossy()).is_some());
    form.open_search();
    assert!(form.scan.is_none());
    let search = form.search.as_mut().unwrap();
    search.query = "needle".into();
    search.run(&form.tree);
    assert_eq!(search.results.len(), 1);
    assert_eq!(Path::new(&search.results[0]), target);
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_search_popup_f5_refreshes_shared_tree_and_live_results() {
    for complete in [false, true] {
        let owned = owned_root(if complete {
            "search-f5-complete"
        } else {
            "search-f5-partial"
        });
        let drive = owned.join("drive");
        let profile = owned.join("profile");
        let a = drive.join("a");
        let old = a.join("old-needle");
        let new = a.join("new-needle");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(drive.join("b/unseen/deep")).unwrap();
        let mut form = lazy_form(&drive, &profile);
        let target = Some(a.to_string_lossy().into_owned());
        if complete {
            form.start_scan(None, target);
        } else {
            form.start_scan_cached(None, target, true);
        }
        wait_scan(&mut form);
        wait_validation(&mut form);
        assert_eq!(form.partial.is_none(), complete);
        let ctx = egui::Context::default();
        let mut fonts = egui::FontDefinitions::default();
        let proportional = fonts.families[&egui::FontFamily::Proportional].clone();
        fonts.families.insert(
            egui::FontFamily::Name(crate::ui::TREE_FONT_FAMILY.into()),
            proportional,
        );
        ctx.set_fonts(fonts);
        let lang = compat::Language::load(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("Resources/Languages"),
            "ko",
        );
        let colors = TreeColors::read(&ndr::settings::Settings::default());
        let paint = |form: &mut FolderTreeForm, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(960.0, 720.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    assert!(
                        folder_tree_ui(
                            ui,
                            form,
                            &lang,
                            &colors,
                            egui::vec2(850.0, 620.0),
                            true,
                            &[]
                        )
                        .is_none()
                    );
                });
            });
        };
        let key = |key, pressed| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        form.open_search();
        paint(&mut form, vec![]);
        paint(&mut form, vec![]);
        paint(&mut form, vec![egui::Event::Text("needle".into())]);
        form.search.as_mut().unwrap().due = Some(Instant::now());
        paint(&mut form, vec![]);
        assert_eq!(form.search.as_ref().unwrap().query, "needle");
        assert_eq!(form.search.as_ref().unwrap().results.len(), 1);
        assert_eq!(Path::new(&form.search.as_ref().unwrap().results[0]), old);
        if complete {
            // F5 must work with focus in the results as well as the edit.
            paint(&mut form, vec![key(egui::Key::ArrowDown, true)]);
            paint(&mut form, vec![key(egui::Key::ArrowDown, false)]);
            assert!(form.search.as_ref().unwrap().list_focus);
        } else {
            assert!(ctx.memory(|m| m.has_focus(egui::Id::new("ndr-tree-search-text"))));
        }
        let address = form.address.clone();
        fs::rename(&old, &new).unwrap();
        paint(&mut form, vec![key(egui::Key::F5, true)]);
        assert!(
            form.scan
                .as_ref()
                .is_some_and(|s| s.incremental_refresh && s.preview_ready)
        );
        assert_eq!(form.search.as_ref().unwrap().query, "needle");
        paint(&mut form, vec![key(egui::Key::F5, false)]);
        let deadline = Instant::now() + Duration::from_secs(15);
        while form.scan.is_some() {
            assert!(Instant::now() < deadline, "F5 refresh timeout");
            paint(&mut form, vec![]);
            thread::sleep(Duration::from_millis(1));
        }
        // The same frame that publishes the new tree reapplies the query.
        let search = form.search.as_ref().unwrap();
        assert_eq!(search.query, "needle");
        assert!(!search.pending());
        assert_eq!(search.results.len(), 1);
        assert_eq!(Path::new(&search.results[0]), new);
        assert_eq!(form.address, address);
        assert!(form.tree.find_path(&old.to_string_lossy()).is_none());
        assert!(form.tree.find_path(&new.to_string_lossy()).is_some());
        assert_eq!(form.partial.is_none(), complete);
        if !complete {
            assert!(
                form.tree
                    .find_path(&drive.join("b/unseen").to_string_lossy())
                    .is_none()
            );
        }
        // A no-op F5 leaves the committed model and search rows intact.
        let ptr = form.tree.items.storage_id();
        let results = search.results.clone();
        paint(&mut form, vec![key(egui::Key::F5, true)]);
        assert!(form.scan.as_ref().is_some_and(|s| s.incremental_refresh));
        paint(&mut form, vec![key(egui::Key::F5, false)]);
        let deadline = Instant::now() + Duration::from_secs(15);
        while form.scan.is_some() {
            assert!(Instant::now() < deadline, "no-op refresh timeout");
            paint(&mut form, vec![]);
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(form.tree.items.storage_id(), ptr);
        assert_eq!(form.search.as_ref().unwrap().results, results);
        assert_eq!(form.search.as_ref().unwrap().query, "needle");
        assert!(form.manual_refresh.is_some_and(|r| {
            r.kind == ManualRefreshKind::Tree
                && r.finished
                    .is_some_and(|(outcome, _)| outcome == ManualRefreshOutcome::Done)
        }));
        let branch = form.tree.find_path(&a.to_string_lossy()).unwrap();
        form.focus(Some(branch), 1);
        let added = a.join("second-needle");
        fs::create_dir_all(&added).unwrap();
        paint(&mut form, vec![key(egui::Key::F6, true)]);
        assert!(form.scan.as_ref().is_some_and(|s| s.incremental_refresh));
        assert!(
            form.manual_refresh
                .is_some_and(|r| r.kind == ManualRefreshKind::Branch && r.finished.is_none())
        );
        paint(&mut form, vec![key(egui::Key::F6, false)]);
        let deadline = Instant::now() + Duration::from_secs(15);
        while form.scan.is_some() {
            assert!(Instant::now() < deadline, "F6 refresh timeout");
            paint(&mut form, vec![]);
            thread::sleep(Duration::from_millis(1));
        }
        let search = form.search.as_ref().unwrap();
        assert_eq!(search.query, "needle");
        assert!(search.results.iter().any(|p| Path::new(p) == added));
        assert!(form.manual_refresh.is_some_and(|r| {
            r.finished
                .is_some_and(|(outcome, _)| outcome == ManualRefreshOutcome::Done)
        }));
        drop(form);
        fs::remove_dir_all(owned).unwrap();
    }
}

#[test]
fn f10_live_search_large_tree_is_budgeted_and_refinement_matches_reference() {
    let mut lines = vec![(true, 0, "D:\\".into())];
    for i in 0..100_000 {
        lines.push((
            false,
            1,
            if i % 101 == 0 {
                format!("needle-{i:06}")
            } else {
                format!("folder-{i:06}")
            },
        ));
    }
    let tree = Tree::from_owned_lines(lines).unwrap();
    let now = Instant::now();
    let mut search = SearchFolder::with_query("needle".into());
    search.schedule(&tree, now, true);
    let start = Instant::now();
    let mut visits = 0;
    let mut frames = 0;
    let mut max = Duration::ZERO;
    while search.pending() {
        let at = Instant::now();
        let n = search.advance(&tree, at, SEARCH_FRAME_NODES, SEARCH_FRAME_BUDGET);
        max = max.max(at.elapsed());
        visits += n;
        frames += 1;
        assert!(n <= SEARCH_FRAME_NODES);
    }
    let elapsed = start.elapsed();
    assert_eq!(visits, 100_001);
    let expected = (0..100_000)
        .filter(|i| i % 101 == 0)
        .map(|i| format!("D:\\needle-{i:06}"))
        .collect::<Vec<_>>();
    assert_eq!(search.results, expected);
    assert!(frames > 1);
    search.query = "needle-000".into();
    search.schedule(&tree, Instant::now(), true);
    let start = Instant::now();
    let mut narrow_visits = 0;
    while search.pending() {
        narrow_visits += search.advance(
            &tree,
            Instant::now(),
            SEARCH_FRAME_NODES,
            SEARCH_FRAME_BUDGET,
        );
    }
    assert_eq!(narrow_visits, expected.len());
    assert_eq!(
        search.results,
        expected
            .iter()
            .filter(|p| p.contains("needle-000"))
            .cloned()
            .collect::<Vec<_>>()
    );
    println!(
        "F10_SEARCH nodes={visits} frames={frames} elapsed_ms={:.3} max_slice_ms={:.3} refined_nodes={narrow_visits} refine_ms={:.3}",
        elapsed.as_secs_f64() * 1000.,
        max.as_secs_f64() * 1000.,
        start.elapsed().as_secs_f64() * 1000.
    );
}

#[test]
fn f10_auto_superseded_results_and_failed_branch_retry_keep_live_tree() {
    let owned = owned_root("auto-retry-newer-notification");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    let branch = drive.join("branch");
    fs::create_dir_all(branch.join("old")).unwrap();
    let mut form = new_form(&drive, &profile);
    form.tree =
        folder_tree::build_checked(&drive, &form.options, &AtomicBool::new(false), &mut |_| {})
            .unwrap();
    let now = Instant::now();
    form.auto.queue_dirty(drive.clone());
    let obsolete = BranchObservation {
        path: branch.clone(),
        names: vec!["obsolete".into()],
        stamp: None,
        at: now,
    };
    assert!(!form.finish_auto_read(vec![branch.clone()], vec![obsolete], now));
    assert!(
        form.tree
            .find_path(&branch.join("old").to_string_lossy())
            .is_some()
    );
    assert!(
        form.tree
            .find_path(&branch.join("obsolete").to_string_lossy())
            .is_none()
    );
    assert!(form.auto.dirty.contains(&branch));
    form.auto.dirty.clear();
    assert!(!form.finish_auto_read(vec![branch.clone()], Vec::new(), now));
    assert!(
        form.tree
            .find_path(&branch.join("old").to_string_lossy())
            .is_some()
    );
    assert!(form.auto.due_retries(now).is_empty());
    assert_eq!(
        form.auto.due_retries(now + Duration::from_secs(1)),
        vec![branch.clone()]
    );
    assert!(form.auto.dirty.contains(&drive));
    form.auto.dirty.clear();
    assert!(!form.finish_auto_read(
        vec![branch.clone()],
        Vec::new(),
        now + Duration::from_secs(1)
    ));
    assert!(
        form.auto
            .due_retries(now + Duration::from_secs(2))
            .is_empty()
    );
    assert_eq!(
        form.auto.due_retries(now + Duration::from_secs(3)),
        vec![branch.clone()]
    );
    let current = BranchObservation {
        path: branch.clone(),
        names: vec!["new".into()],
        stamp: None,
        at: now + Duration::from_secs(3),
    };
    assert!(form.finish_auto_read(
        vec![branch.clone()],
        vec![current],
        now + Duration::from_secs(3)
    ));
    assert!(!form.auto.retry.contains_key(&branch));
    assert!(
        form.tree
            .find_path(&branch.join("new").to_string_lossy())
            .is_some()
    );
    assert!(
        form.tree
            .find_path(&branch.join("old").to_string_lossy())
            .is_none()
    );
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_auto_queue_overflow_revalidates_view_without_full_scan() {
    let mut auto = AutoRefresh::default();
    auto.demand = vec![PathBuf::from("visible")];
    for i in 0..=AUTO_DIRTY_LIMIT {
        auto.queue_dirty(PathBuf::from(format!("branch-{i}")));
    }
    assert!(auto.dirty.len() <= AUTO_DIRTY_LIMIT);
    assert_eq!(
        auto.dirty.front(),
        Some(&PathBuf::from("branch-0")),
        "overflow must not discard earlier work"
    );
    assert_eq!(auto.visible.front(), Some(&PathBuf::from("visible")));
    let mut inbox = ChangeInbox::default();
    for i in 0..=AUTO_DIRTY_LIMIT {
        inbox.add(ndr::listing_cache::TreeChanges::Parents(
            [PathBuf::from(format!("p{i}"))].into_iter().collect(),
        ));
    }
    assert!(inbox.resync && inbox.parents.is_empty());
}

#[test]
#[ignore = "explicit F10 optimization A/B benchmark; synthetic in-memory tree"]
fn f10_expansion_and_path_search_ab_benchmark() {
    // Exact pre-optimization path construction and expansion, isolated
    // from disk speed and from changes to the rest of the application.
    fn old_path(tree: &Tree, i: usize) -> String {
        let item = &tree.items[i];
        if item.level == 0 && item.parent.is_none() {
            return tree.full_path(i);
        }
        let mut parts = vec![item.name.as_ref()];
        let mut at = item.parent;
        let mut root = None;
        while let Some(p) = at {
            let parent = &tree.items[p];
            if parent.parent.is_none() {
                root = Some(p);
                break;
            }
            parts.push(parent.name.as_ref());
            at = parent.parent;
        }
        let mut path = root
            .map(|i| PathBuf::from(tree.full_path(i)))
            .unwrap_or_default();
        path.reserve(parts.iter().map(|part| part.len() + 1).sum::<usize>());
        for part in parts.into_iter().rev() {
            path.push(part);
        }
        path.to_string_lossy().into_owned()
    }
    fn old_expand(tree: &mut Tree) {
        let root = tree.root.unwrap();
        tree.items[root].expanded = true;
        let mut stack: Vec<_> = tree.children(root).collect();
        while let Some(i) = stack.pop() {
            tree.items[i].expanded = true;
            stack.extend(tree.children(i));
        }
        tree.assign_rows();
    }
    let mut lines = vec![(true, 0, "D:\\".into())];
    for n in 0..1000 {
        lines.push((false, 1, format!("project-{n:04}")));
        lines.push((false, 2, "Assets".into()));
        for m in 0..98 {
            lines.push((
                false,
                3,
                format!("{}-{m:03}", if m == 17 { "needle" } else { "folder" }),
            ));
        }
    }
    let tree = Tree::from_owned_lines(lines).unwrap();
    let nodes = tree.count();
    let mut expanded = tree.clone();
    expanded.expand_all();
    let mut old_expand_ms = vec![];
    let mut new_expand_ms = vec![];
    let mut old_repeat_ms = vec![];
    let mut new_repeat_ms = vec![];
    let mut old_search_ms = vec![];
    let mut new_search_ms = vec![];
    for _ in 0..5 {
        let mut old = tree.clone();
        let mut new = tree.clone();
        let at = Instant::now();
        old_expand(&mut old);
        old_expand_ms.push(at.elapsed().as_secs_f64() * 1000.);
        let at = Instant::now();
        assert!(new.expand_all());
        new_expand_ms.push(at.elapsed().as_secs_f64() * 1000.);
        assert_eq!(old.row_starts, new.row_starts);
        assert_eq!(old.items, new.items);
        let at = Instant::now();
        old_expand(&mut old);
        old_repeat_ms.push(at.elapsed().as_secs_f64() * 1000.);
        let at = Instant::now();
        assert!(!new.expand_all());
        new_repeat_ms.push(at.elapsed().as_secs_f64() * 1000.);
        let at = Instant::now();
        let mut expected = vec![];
        let mut ids = vec![];
        let mut item = expanded.root;
        while let Some(i) = item {
            let full = old_path(&expanded, i);
            let lower = full.to_lowercase();
            if lower.contains("assets") && lower.contains("needle") {
                expected.push(full);
                ids.push(i);
            }
            item = expanded.next_any(i);
        }
        old_search_ms.push(at.elapsed().as_secs_f64() * 1000.);
        let at = Instant::now();
        let mut search = SearchFolder::with_query("assets needle".into());
        search.run(&expanded);
        new_search_ms.push(at.elapsed().as_secs_f64() * 1000.);
        assert_eq!(search.results, expected);
        assert_eq!(search.matches, ids);
        assert_eq!(expected.len(), 1000);
    }
    let median = |mut v: Vec<f64>| {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    };
    println!(
        "F10_AB nodes={nodes} expand_old_ms={:.3} expand_new_ms={:.3} repeat_old_ms={:.3} repeat_new_ms={:.3} path_old_ms={:.3} path_new_ms={:.3}",
        median(old_expand_ms),
        median(new_expand_ms),
        median(old_repeat_ms),
        median(new_repeat_ms),
        median(old_search_ms),
        median(new_search_ms)
    );
}

#[test]
#[ignore = "explicit 10k/100k/1m in-memory F10 search scaling and cancellation audit; no physical million-folder fixture"]
fn f10_search_million_node_scaling_and_cancellation() {
    for count in [10_000usize, 100_000, 1_000_000] {
        let build = Instant::now();
        let mut lines = Vec::with_capacity(count + 1);
        lines.push((true, 0, "D:\\".into()));
        for i in 0..count {
            lines.push((
                false,
                1,
                format!("{}-{i:07}", if i % 1009 == 0 { "needle" } else { "folder" }),
            ));
        }
        let tree = Tree::from_owned_lines(lines).unwrap();
        let build_ms = build.elapsed().as_secs_f64() * 1000.;
        let mut search = SearchFolder::with_query("needle-".into());
        search.schedule(&tree, Instant::now(), true);
        let begin = Instant::now();
        let mut visited = 0;
        let mut frames = 0;
        let mut worst = Duration::ZERO;
        while search.pending() {
            let at = Instant::now();
            let n = search.advance(&tree, at, SEARCH_FRAME_NODES, SEARCH_FRAME_BUDGET);
            assert!(n <= SEARCH_FRAME_NODES);
            assert!(n > 0);
            visited += n;
            frames += 1;
            worst = worst.max(at.elapsed());
        }
        let scan_ms = begin.elapsed().as_secs_f64() * 1000.;
        assert_eq!(visited, count + 1);
        let expected = (0..count)
            .filter(|i| i % 1009 == 0)
            .map(|i| format!("D:\\needle-{i:07}"))
            .collect::<Vec<_>>();
        assert_eq!(search.results, expected);
        search.query = "needle-000".into();
        search.schedule(&tree, Instant::now(), true);
        let mut refined = 0;
        while search.pending() {
            refined += search.advance(
                &tree,
                Instant::now(),
                SEARCH_FRAME_NODES,
                SEARCH_FRAME_BUDGET,
            );
        }
        assert_eq!(refined, expected.len());
        assert_eq!(
            search.results,
            expected
                .iter()
                .filter(|p| p.contains("needle-000"))
                .cloned()
                .collect::<Vec<_>>()
        );
        // A ready name index may prove that a name has no candidates
        // immediately. Check its exact result, then exercise cancellation
        // using a path-mode query that necessarily scans the tree.
        search.query = "no-match-after-edit".into();
        search.schedule(&tree, Instant::now(), true);
        while search.pending() {
            assert!(
                search.advance(
                    &tree,
                    Instant::now(),
                    SEARCH_FRAME_NODES,
                    SEARCH_FRAME_BUDGET
                ) <= SEARCH_FRAME_NODES
            );
        }
        assert!(search.results.is_empty());
        search.query = r"D:\no-match-after-edit".into();
        search.schedule(&tree, Instant::now(), true);
        assert_eq!(
            search.advance(&tree, Instant::now(), 512, Duration::MAX),
            512
        );
        assert!(search.pending());
        search.query.clear();
        search.schedule(&tree, Instant::now(), false);
        assert!(
            !search.pending()
                && search.results.is_empty()
                && search.matches.is_empty()
                && search.selected.is_none()
        );
        println!(
            "F10_SCALE nodes={visited} build_ms={build_ms:.3} search_ms={scan_ms:.3} frames={frames} max_slice_ms={:.3} matches={} refinement_visits={refined} cancelled_after=512",
            worst.as_secs_f64() * 1000.,
            expected.len()
        );
    }
}

#[test]
fn batch12881_f10_multi_root_cache_budget_and_provenance() {
    let root = owned_root("pool");
    let mut pool = WarmTrees::default();
    let mut keys = Vec::new();
    for i in 0..10 {
        let drive = root.join(format!("drive-{i}"));
        let mut form = new_form(&drive, &root);
        form.cache_file = Some(folder_tree::cache_file(
            &form.tree_folder,
            &drive,
            Some(i),
            &form.options,
        ));
        form.tree = Tree::with_root(&form.drive);
        form.tree.assign_rows();
        let mut snapshot = form.take_warm().unwrap();
        keys.push(snapshot.key.clone());
        snapshot.bytes = 8 * 1024 * 1024;
        pool.insert(snapshot);
    }
    assert_eq!(pool.entries.len(), 8);
    assert!(pool.take(&keys[0]).is_none() && pool.take(&keys[1]).is_none());
    let last = pool.take(&keys[9]).unwrap();
    assert!(last.file.starts_with(root.join("cache/folder_tree")));
    pool.insert(last);
    assert_eq!(pool.entries.len(), 8);
    let first = pool.entries.first_mut().unwrap();
    first.at = Instant::now() - Duration::from_secs(301);
    pool.prune();
    assert_eq!(pool.entries.len(), 7);
    let mut changed = new_form(&root.join("drive-9"), &root);
    changed.options.show_hidden = true;
    assert!(pool.take(&changed.warm_key()).is_none());
    changed.options.show_hidden = false;
    changed.options.max_level = Some(9);
    assert!(pool.take(&changed.warm_key()).is_none());
    assert!(!root.join("treeinfo.xcd").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch13181_f10_warm_open_is_available_before_revalidation_and_reuses_observations() {
    let root = owned_root("warm");
    let drive = root.join("drive");
    let profile = root.join("profile");
    let target = drive.join("a/b");
    fs::create_dir_all(target.join("old")).unwrap();
    fs::create_dir_all(drive.join("unrelated/deep")).unwrap();
    let mut form = new_form(&drive, &profile);
    form.start_scan_cached(None, Some(target.to_string_lossy().into_owned()), true);
    wait_scan(&mut form);
    wait_validation(&mut form);
    let key = form.warm_key();
    let mut pool = form.finish_cache();
    fs::create_dir(target.join("new")).unwrap();
    let mut reopened = new_form(&drive, &profile);
    reopened.warm = pool;
    let started = Instant::now();
    reopened.start_scan_cached(None, Some(target.to_string_lossy().into_owned()), true);
    wait_scan(&mut reopened);
    let display = started.elapsed();
    assert!(reopened.scan.is_none());
    assert!(
        reopened
            .tree
            .find_path(&target.join("old").to_string_lossy())
            .is_some()
    );
    assert!(
        reopened
            .tree
            .find_path(&target.join("new").to_string_lossy())
            .is_none(),
        "cached tree published without waiting for filesystem validation"
    );
    assert!(reopened.validation.is_some() || reopened.retry_validation.is_some());
    wait_validation(&mut reopened);
    assert!(
        reopened
            .tree
            .find_path(&target.join("new").to_string_lossy())
            .is_some()
    );
    let baseline = path_queries(&drive, &target, &Observations::new()).len();
    let after = path_queries(&drive, &target, &reopened.observed).len();
    assert_eq!(baseline, 3);
    assert_eq!(after, 0);
    pool = reopened.finish_cache();
    let snapshot = pool.take(&key).unwrap();
    assert_eq!(snapshot.observed.len(), 3);
    pool.insert(snapshot);
    let mut again = new_form(&drive, &profile);
    again.warm = pool;
    again.start_scan_cached(None, Some(target.to_string_lossy().into_owned()), true);
    wait_scan(&mut again);
    assert!(again.validation.is_none() && again.retry_validation.is_none());
    assert!(
        again
            .tree
            .find_path(&drive.join("unrelated/deep").to_string_lossy())
            .is_some()
    );
    println!(
        "warm display={display:?}; ancestor branch reads on immediate repeat: {baseline} -> {after}"
    );
    drop(again);
    drop(reopened);
    drop(form);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch13182_f10_cold_path_preview_then_full_scan_preserves_selection() {
    let root = owned_root("preview");
    let drive = root.join("drive");
    let profile = root.join("profile");
    let target = drive.join("a/deep");
    fs::create_dir_all(target.join("child")).unwrap();
    fs::create_dir_all(drive.join("b/hidden-from-preview/leaf")).unwrap();
    let mut form = new_form(&drive, &profile);
    form.start_scan_cached(None, Some(target.to_string_lossy().into_owned()), true);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !form.poll_scan() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert!(form.scan.as_ref().is_some_and(|s| s.preview_ready));
    assert!(form.cache_file.is_none());
    assert_eq!(Path::new(&form.address), target);
    assert!(
        form.tree
            .find_path(&drive.join("b/hidden-from-preview").to_string_lossy())
            .is_none()
    );
    let b = form
        .tree
        .find_path(&drive.join("b").to_string_lossy())
        .unwrap();
    form.focus(Some(b), 1);
    form.expand(b, false, false);
    wait_scan(&mut form);
    wait_validation(&mut form);
    assert_eq!(Path::new(&form.address), drive.join("b"));
    let b = form
        .tree
        .find_path(&drive.join("b").to_string_lossy())
        .unwrap();
    assert!(!form.tree.items[b].expanded);
    assert!(
        form.tree
            .find_path(&drive.join("b/hidden-from-preview/leaf").to_string_lossy())
            .is_some()
    );
    assert!(form.cache_file.is_some());
    drop(form.finish_cache());
    let mut cancel = new_form(&drive, &root.join("cancel-profile"));
    cancel.start_scan_cached(None, Some(target.to_string_lossy().into_owned()), true);
    while !cancel.poll_scan() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    let flag = cancel.scan.as_ref().unwrap().cancel.clone();
    assert!(cancel.finish_cache().is_empty());
    assert!(flag.load(Ordering::Relaxed));
    assert!(
        !root.join("cancel-profile/cache/folder_tree").exists(),
        "partial tree not persisted"
    );
    drop(cancel);
    drop(form);
    // The cancelled worker owns no user files and only reads this
    // fixture. Give it a chance to observe its cancel flag.
    thread::sleep(Duration::from_millis(30));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch13183_f10_cold_preview_accepts_keyboard_without_waiting_for_scan() {
    let root = owned_root("preview-key");
    let mut form = new_form(&root, &root);
    form.tree = Tree::with_root(&form.drive);
    let item = form
        .tree
        .add_child(form.tree.root.unwrap(), "chosen")
        .unwrap();
    form.tree.assign_rows();
    form.focus(Some(item), 1);
    let (tx, rx) = mpsc::channel();
    let flag = Arc::new(AtomicBool::new(false));
    form.scan = Some(TreeScan {
        cancel: flag.clone(),
        count: Arc::new(AtomicUsize::new(1)),
        current: Arc::new(Mutex::new(String::new())),
        receiver: rx,
        part: None,
        then_path: Some(form.address.clone()),
        preview_ready: true,
        incremental_refresh: false,
        initial_load: false,
        work: None,
    });
    let ctx = egui::Context::default();
    let mut fonts = egui::FontDefinitions::default();
    let proportional = fonts.families[&egui::FontFamily::Proportional].clone();
    fonts.families.insert(
        egui::FontFamily::Name(crate::ui::TREE_FONT_FAMILY.into()),
        proportional,
    );
    ctx.set_fonts(fonts);
    let language = compat::Language::load(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("Resources/Languages"),
        "ko",
    );
    let settings = ndr::settings::Settings::default();
    let colors = TreeColors::read(&settings);
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(960.0, 720.0),
        )),
        events: vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        ..Default::default()
    };
    let mut action = None;
    let _ = ctx.run(input, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            action = folder_tree_ui(
                ui,
                &mut form,
                &language,
                &colors,
                egui::vec2(850.0, 620.0),
                true,
                &[],
            );
        });
    });
    assert!(
        matches!(action,Some(FolderTreeAction::Accept(path))if Path::new(&path)==root.join("chosen"))
    );
    assert!(form.scan.is_some());
    drop(form.finish_cache());
    assert!(flag.load(Ordering::Relaxed));
    drop(tx);
    drop(form);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch13481_f10_cancelled_observations_do_not_replace_user_selection() {
    let root = owned_root("generation");
    let drive = root.join("drive");
    fs::create_dir_all(drive.join("a")).unwrap();
    fs::create_dir_all(drive.join("b")).unwrap();
    let mut form = new_form(&drive, &root);
    form.tree =
        folder_tree::build_checked(&drive, &form.options, &AtomicBool::new(false), &mut |_| {})
            .unwrap();
    let a = form
        .tree
        .find_path(&drive.join("a").to_string_lossy())
        .unwrap();
    let b = form
        .tree
        .find_path(&drive.join("b").to_string_lossy())
        .unwrap();
    form.focus(Some(a), 1);
    let (tx, rx) = mpsc::channel();
    let flag = Arc::new(AtomicBool::new(false));
    form.validation = Some(PathValidation {
        cancel: flag.clone(),
        receiver: rx,
        target: form.address.clone(),
        shown: form.address.clone(),
        priority: false,
    });
    tx.send(vec![BranchObservation {
        path: drive.clone(),
        names: vec!["a".into()],
        at: Instant::now(),
        stamp: None,
    }])
    .unwrap();
    form.focus(Some(b), 1);
    assert!(flag.load(Ordering::Relaxed));
    assert!(!form.poll_validation());
    assert_eq!(form.focused, Some(b));
    assert!(form.tree.is_live(b));
    // A new folder below a previously verified branch is discoverable
    // without invalidating unrelated branches or recursively scanning.
    let fresh_path = drive.join("a");
    observe(&mut form.observed, fresh_path.clone(), Instant::now());
    fs::create_dir_all(fresh_path.join("new/sub")).unwrap();
    form.start_validation(fresh_path.join("new").to_string_lossy().into_owned());
    wait_validation(&mut form);
    assert_eq!(Path::new(&form.address), fresh_path.join("new"));
    assert!(
        form.tree
            .find_path(&fresh_path.join("new/sub").to_string_lossy())
            .is_some()
    );
    assert!(form.tree.is_live(b));
    let before = form.tree.to_lines();
    form.start_scan(
        Some(drive.join("missing").to_string_lossy().into_owned()),
        None,
    );
    wait_scan(&mut form);
    assert_eq!(
        form.tree.to_lines(),
        before,
        "failed explicit partial refresh must preserve tree"
    );
    drop(form);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch13781_f10_network_freshness_and_bounded_observations() {
    assert_eq!(
        observation_ttl(Path::new(r"\\wsl.localhost\Ubuntu\tmp")),
        Duration::from_secs(30)
    );
    assert_eq!(
        observation_ttl(Path::new(r"\\wsl$\Ubuntu\tmp")),
        Duration::from_secs(30)
    );
    assert_eq!(
        observation_ttl(Path::new(r"\\server\share")),
        Duration::from_secs(60)
    );
    let root = Path::new(r"\\server\share");
    let path = root.join("a/b");
    let mut observed = Observations::new();
    let old = Instant::now() - Duration::from_secs(61);
    for p in path_queries(root, &path, &observed) {
        observe(&mut observed, p, Instant::now());
    }
    assert!(path_queries(root, &path, &observed).is_empty());
    observe(&mut observed, path.clone(), old);
    assert_eq!(path_queries(root, &path, &observed), [path]);
    for i in 0..1000 {
        observe(&mut observed, root.join(i.to_string()), Instant::now());
    }
    assert_eq!(observed.len(), OBSERVATION_COUNT);
    assert!(path_queries(root, Path::new(r"\\other\share\dir"), &observed).is_empty());
}

#[test]
fn batch14081_f10_wsl_cached_ancestor_is_component_scoped() {
    let root = owned_root("unc-key");
    let unc = Path::new(r"\\wsl.localhost\Ubuntu\tmp\owned-branch");
    let mut form = new_form(unc, &root);
    form.tree = Tree::with_root(&form.drive);
    form.tree.assign_rows();
    form.cache_file = Some(folder_tree::cache_file(
        &form.tree_folder,
        unc,
        None,
        &form.options,
    ));
    let mut pool = form.finish_cache();
    assert_eq!(
        pool.matching_ancestor(&unc.join("child"), &form.tree_folder, &form.options)
            .as_deref(),
        unc.to_str()
    );
    assert!(
        pool.matching_ancestor(
            Path::new(r"\\wsl.localhost\Ubuntu\tmp\owned-branch2"),
            &form.tree_folder,
            &form.options
        )
        .is_none()
    );
    assert!(
        pool.matching_ancestor(
            Path::new(r"\\wsl.localhost\Other\tmp\owned-branch\child"),
            &form.tree_folder,
            &form.options
        )
        .is_none()
    );
    form.options.show_hidden = true;
    assert!(
        pool.matching_ancestor(&unc.join("child"), &form.tree_folder, &form.options)
            .is_none()
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "owned WSL fixture specified by NDR_F10_QA_ROOT"]
fn f10_lazy_wsl_cold_and_demand_scan() {
    let root = PathBuf::from(std::env::var_os("NDR_F10_QA_ROOT").expect("owned WSL fixture"));
    assert!(
        root.to_string_lossy()
            .starts_with(r"\\wsl.localhost\Ubuntu\tmp\ndr-f10-qa-")
    );
    assert_eq!(
        fs::read_to_string(root.join(".ndr-fixture-owner")).unwrap(),
        "ndr-f10-owned"
    );
    let drive = root.join("lazy");
    let selected = drive.join("a").join("selected");
    let other = drive.join("b");
    fs::create_dir_all(&selected).unwrap();
    fs::create_dir_all(other.join("sub").join("needle")).unwrap();
    for i in 0..30 {
        fs::create_dir_all(
            drive
                .join("unrelated")
                .join(format!("branch-{i}"))
                .join("deep"),
        )
        .unwrap();
    }
    let profile = owned_root("wsl-lazy-profile");
    let ctx = egui::Context::default();
    let mut form = lazy_form(&drive, &profile);
    form.wake = Some(ctx.clone());
    let start = Instant::now();
    form.start_scan_cached(None, Some(selected.to_string_lossy().into_owned()), true);
    wait_scan(&mut form);
    let cold = start.elapsed();
    let initial = form.tree.count();
    assert!(form.partial.is_some() && form.scan.is_none());
    assert!(
        form.tree
            .find_path(&other.join("sub").to_string_lossy())
            .is_none()
    );
    assert_eq!(Path::new(&form.address), selected);
    let b = form.tree.find_path(&other.to_string_lossy()).unwrap();
    form.focus(Some(b), 1);
    form.arrow_key(egui::Key::ArrowRight, true, false);
    let start = Instant::now();
    pump_auto(&mut form, &ctx, |f| auto_idle(f) && !f.unknown_children(b));
    let expand = start.elapsed();
    assert!(form.tree.items[b].expanded);
    assert!(
        form.tree
            .find_path(&other.join("sub").to_string_lossy())
            .is_some()
    );
    assert!(
        form.tree
            .find_path(&other.join("sub").join("needle").to_string_lossy())
            .is_none()
    );
    let start = Instant::now();
    form.open_search();
    assert!(form.scan.is_none());
    form.request_full(AfterFullScan::CompleteCoverage);
    wait_scan(&mut form);
    let full = start.elapsed();
    assert!(form.partial.is_none() && form.scan.is_none());
    let mut search = form.search.take().expect("full search after demand");
    search.query = "needle".into();
    search.run(&form.tree);
    assert_eq!(search.results.len(), 1);
    assert_eq!(
        Path::new(&search.results[0]),
        other.join("sub").join("needle")
    );
    println!(
        "F10_LAZY_WSL initial_nodes={initial} full_nodes={} cold_ms={:.3} expand_ms={:.3} demand_full_ms={:.3}",
        form.tree.count(),
        cold.as_secs_f64() * 1000.,
        expand.as_secs_f64() * 1000.,
        full.as_secs_f64() * 1000.
    );
    drop(form.finish_cache());
    drop(form);
    fs::remove_dir_all(drive).unwrap();
    fs::remove_dir_all(profile).unwrap();
}

#[test]
#[ignore = "owned WSL fixture specified by NDR_F10_QA_ROOT"]
fn f10_auto_wsl_visible_branch_refresh_without_f5() {
    let root = PathBuf::from(std::env::var_os("NDR_F10_QA_ROOT").expect("owned WSL fixture"));
    assert!(
        root.to_string_lossy()
            .starts_with(r"\\wsl.localhost\Ubuntu\tmp\ndr-f10-qa-")
    );
    assert_eq!(
        fs::read_to_string(root.join(".ndr-fixture-owner")).unwrap(),
        "ndr-f10-owned"
    );
    let drive = root.join("auto-view");
    let target = drive.join("a/selected");
    let other = drive.join("b");
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(other.join("old")).unwrap();
    let profile = owned_root("wsl-auto-profile");
    let ctx = egui::Context::default();
    let mut form = new_form(&drive, &profile);
    form.tree =
        folder_tree::build_checked(&drive, &form.options, &AtomicBool::new(false), &mut |_| {})
            .unwrap();
    let selected = form.tree.find_path(&target.to_string_lossy()).unwrap();
    form.focus(Some(selected), 1);
    form.rows_visible = 30;
    form.wake = Some(ctx.clone());
    pump_auto(&mut form, &ctx, auto_idle);
    assert!(
        form.auto.monitor.is_none(),
        "UNC uses bounded demand polling"
    );
    assert!(form.auto.demand.contains(&other));
    fs::rename(other.join("old"), other.join("new")).unwrap();
    // Advance the production audit deadline rather than wait 30s in
    // the test. Real enumeration and reconciliation remain unchanged.
    form.auto.next_audit = Some(Instant::now());
    let start = Instant::now();
    pump_auto(&mut form, &ctx, |f| {
        f.tree
            .find_path(&other.join("new").to_string_lossy())
            .is_some()
            && f.tree
                .find_path(&other.join("old").to_string_lossy())
                .is_none()
            && auto_idle(f)
    });
    println!(
        "F10_AUTO WSL visible audit_ms={:.3}",
        start.elapsed().as_secs_f64() * 1000.
    );
    assert_eq!(form.focused, Some(selected));
    assert!(form.scan.is_none());
    drop(form);
    fs::remove_dir_all(drive).unwrap();
    fs::remove_dir_all(profile).unwrap();
}

#[test]
#[ignore = "owned WSL fixture specified by NDR_F10_QA_ROOT"]
fn batch13782_f10_owned_wsl_tree_cache_reopen() {
    let root = PathBuf::from(std::env::var_os("NDR_F10_QA_ROOT").expect("owned WSL fixture"));
    assert!(
        root.to_string_lossy()
            .starts_with(r"\\wsl.localhost\Ubuntu\tmp\ndr-f10-qa-")
    );
    assert_eq!(
        fs::read_to_string(root.join(".ndr-fixture-owner")).unwrap(),
        "ndr-f10-owned"
    );
    let profile = owned_root("wsl-profile");
    let drive = root.join("drive");
    let target = drive.join("one/two");
    fs::create_dir_all(target.join("child")).unwrap();
    fs::create_dir_all(drive.join("other/nested")).unwrap();
    let mut form = new_form(&drive, &profile);
    let time = Instant::now();
    form.start_scan_cached(None, Some(target.to_string_lossy().into_owned()), true);
    let until = Instant::now() + Duration::from_secs(30);
    while !form.poll_scan() {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
    assert!(form.scan.as_ref().is_some_and(|s| s.preview_ready));
    let preview = time.elapsed();
    wait_scan(&mut form);
    assert_eq!(Path::new(&form.address), target);
    let complete = time.elapsed();
    let pool = form.finish_cache();
    fs::create_dir(target.join("added")).unwrap();
    let mut reopened = new_form(&drive, &profile);
    reopened.warm = pool;
    let time = Instant::now();
    reopened.start_scan_cached(None, Some(target.to_string_lossy().into_owned()), true);
    wait_scan(&mut reopened);
    let warm = time.elapsed();
    wait_validation(&mut reopened);
    assert!(
        reopened
            .tree
            .find_path(&target.join("added").to_string_lossy())
            .is_some()
    );
    assert!(
        reopened
            .tree
            .find_path(&drive.join("other/nested").to_string_lossy())
            .is_some()
    );
    assert!(path_queries(&drive, &target, &reopened.observed).is_empty());
    let file = reopened.cache_file.clone().unwrap();
    drop(reopened.finish_cache());
    assert!(file.is_file() && file.starts_with(profile.join("cache/folder_tree")));
    assert!(!drive.join("treeinfo.xcd").exists());
    println!(
        "F10_WSL preview_ms={:.3} full_ms={:.3} warm_ms={:.3} immediate_chain_reads=0",
        preview.as_secs_f64() * 1000.0,
        complete.as_secs_f64() * 1000.0,
        warm.as_secs_f64() * 1000.0
    );
    drop(form);
    drop(reopened);
    fs::remove_dir_all(profile).unwrap();
}

#[test]
#[ignore = "owned 2400-directory F10 first-use and repeat-open benchmark"]
fn batch14381_f10_owned_directory_benchmark() {
    let root = owned_root("benchmark");
    let drive = root.join("drive");
    let profile = root.join("profile");
    for i in 0..80 {
        for j in 0..30 {
            fs::create_dir_all(drive.join(format!("branch-{i:02}/folder-{j:02}"))).unwrap();
        }
    }
    let target = drive.join("branch-00/folder-00");
    let mut form = new_form(&drive, &profile);
    let begin = Instant::now();
    form.start_scan_cached(None, Some(target.to_string_lossy().into_owned()), true);
    while !form.poll_scan() {
        assert!(begin.elapsed() < Duration::from_secs(30));
        thread::sleep(Duration::from_millis(1));
    }
    let preview = begin.elapsed();
    assert!(form.scan.as_ref().is_some_and(|s| s.preview_ready));
    let preview_items = form.tree.count();
    wait_scan(&mut form);
    let complete = begin.elapsed();
    let full_items = form.tree.count();
    assert_eq!(full_items, 2481);
    let mut baseline = form.tree.clone();
    let cancel = AtomicBool::new(false);
    let t = Instant::now();
    for _ in 0..20 {
        baseline.refresh_path(&drive, &target, &form.options, &cancel);
    }
    let old = t.elapsed();
    let mut pool = form.finish_cache();
    let mut warmed = new_form(&drive, &profile);
    warmed.warm = pool;
    warmed.start_scan_cached(None, Some(target.to_string_lossy().into_owned()), true);
    wait_scan(&mut warmed);
    wait_validation(&mut warmed);
    let t = Instant::now();
    for _ in 0..20 {
        assert!(path_queries(&drive, &target, &warmed.observed).is_empty());
    }
    let new = t.elapsed();
    println!(
        "F10_BENCH preview_ms={:.3} full_ms={:.3} preview_items={preview_items} full_items={full_items} old20_branch_check_ms={:.3} new20_fresh_check_ms={:.3} branch_reads=60->0",
        preview.as_secs_f64() * 1000.0,
        complete.as_secs_f64() * 1000.0,
        old.as_secs_f64() * 1000.0,
        new.as_secs_f64() * 1000.0
    );
    pool = warmed.finish_cache();
    drop(pool);
    drop(form);
    drop(warmed);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn show_hidden_folders_toggle_follows_setshowhiddenfolder() {
    let root = std::env::temp_dir().join(format!("ndr-tree-hidden-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    for dir in ["a/a1", "h/h1", "b"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    ndr::native::set_attributes(&root.join("h"), false, true).unwrap();
    let settings = ndr::settings::Settings::default();
    let mut form = FolderTreeForm::new(&settings, &root, vec![], vec![]);
    form.options.show_hidden = true;
    let text = root.to_string_lossy().into_owned();
    form.tree = folder_tree::build(&root, &form.options, &AtomicBool::new(false), &mut |_| {});
    let names = |form: &FolderTreeForm| {
        let root = form.tree.root.unwrap();
        let mut names: Vec<String> = form
            .tree
            .children(root)
            .map(|c| form.tree.items[c].name.to_string())
            .collect();
        names.sort();
        names
    };
    assert_eq!(names(&form), ["a", "b", "h"]);
    form.focus(
        form.tree
            .find_path(&root.join("h").join("h1").to_string_lossy()),
        1,
    );
    // When turned off, remove hidden folders and their descendants, moving any focus inside them to the parent.
    form.set_show_hidden(false);
    assert_eq!(names(&form), ["a", "b"]);
    assert_eq!(form.focused, form.tree.root);
    assert!(form.dirty);
    // When turned on, RefreshFirstLevel: reread the level just under the root to add hidden folders.
    form.set_show_hidden(true);
    assert_eq!(names(&form), ["a", "b", "h"]);
    assert_eq!(
        form.tree
            .full_path(form.tree.root.unwrap())
            .trim_end_matches('\\'),
        text.trim_end_matches('\\')
    );
    let _ = ndr::native::set_attributes(&root.join("h"), false, false);
    fs::remove_dir_all(&root).unwrap();
}
#[test]
fn f10_persistent_partial_restart_refreshes_only_changed_known_parent() {
    let owned = owned_root("persistent-restart");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    fs::create_dir_all(drive.join("a/old")).unwrap();
    fs::create_dir_all(drive.join("b/unvisited/deep")).unwrap();
    let mut first = lazy_form(&drive, &profile);
    first.start_scan_cached(
        None,
        Some(drive.join("a").to_string_lossy().into_owned()),
        true,
    );
    wait_scan(&mut first);
    wait_validation(&mut first);
    assert!(first.partial.is_some());
    assert!(
        first
            .tree
            .find_path(&drive.join("a/old").to_string_lossy())
            .is_some()
    );
    assert!(
        first
            .tree
            .find_path(&drive.join("b/unvisited").to_string_lossy())
            .is_none()
    );
    // Exercise the standard-user fallback even on an elevated test host.
    first.persistent.cursor = None;
    first.dirty = true;
    first.save();
    let file = first.cache_file.clone().unwrap();
    assert!(folder_snapshot::has_file(&file));
    assert!(
        !file.exists(),
        "partial data must not masquerade as legacy complete data"
    );
    drop(first);
    fs::create_dir(drive.join("a/new")).unwrap();
    let started = Instant::now();
    let mut reopened = lazy_form(&drive, &profile);
    reopened.start_scan_cached(
        None,
        Some(drive.join("a").to_string_lossy().into_owned()),
        true,
    );
    wait_scan(&mut reopened);
    let elapsed = started.elapsed();
    let stats = reopened.persistent.stats;
    assert!(reopened.partial.is_some());
    assert_eq!(stats.checked, 2);
    assert_eq!(stats.enumerated, 1);
    assert_eq!(stats.changed, 1);
    assert!(!stats.journal);
    assert!(
        reopened
            .tree
            .find_path(&drive.join("a/new").to_string_lossy())
            .is_some()
    );
    assert!(
        reopened
            .tree
            .find_path(&drive.join("b/unvisited").to_string_lossy())
            .is_none()
    );
    println!(
        "F10_RESTART fallback checked={} enumerated={} changed={} reopen_ms={:.3}",
        stats.checked,
        stats.enumerated,
        stats.changed,
        elapsed.as_secs_f64() * 1000.0
    );
    wait_validation(&mut reopened);
    drop(reopened);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_recursive_expand_is_scoped_and_full_search_reuses_coverage() {
    let owned = owned_root("scoped-index");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    fs::create_dir_all(drive.join("a/one/deep")).unwrap();
    fs::create_dir_all(drive.join("a/two")).unwrap();
    for i in 0..64 {
        fs::create_dir_all(drive.join(format!("b/node-{i:03}/leaf"))).unwrap();
    }
    let mut form = lazy_form(&drive, &profile);
    form.start_scan_cached(None, None, true);
    wait_scan(&mut form);
    let a = form
        .tree
        .find_path(&drive.join("a").to_string_lossy())
        .unwrap();
    let started = Instant::now();
    form.expand(a, true, true);
    let branch_count = form.scan.as_ref().unwrap().count.clone();
    wait_scan(&mut form);
    let branch_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(branch_count.load(Ordering::Relaxed), 4);
    assert!(form.partial.is_some());
    assert!(
        form.tree
            .find_path(&drive.join("a/one/deep").to_string_lossy())
            .is_some()
    );
    assert!(
        form.tree
            .find_path(&drive.join("b/node-000").to_string_lossy())
            .is_none()
    );
    let started = Instant::now();
    form.open_search();
    assert!(form.scan.is_none());
    form.request_full(AfterFullScan::CompleteCoverage);
    let search_count = form.scan.as_ref().unwrap().count.clone();
    wait_scan(&mut form);
    assert!(form.partial.is_none());
    assert!(form.search.is_some());
    assert!(
        form.tree
            .find_path(&drive.join("b/node-063/leaf").to_string_lossy())
            .is_some()
    );
    assert_eq!(
        search_count.load(Ordering::Relaxed),
        129,
        "only the previously unvisited b branch is enumerated"
    );
    println!(
        "F10_SCOPE branch_reads={} branch_ms={:.3} remaining_reads={} full_ms={:.3} nodes={}",
        branch_count.load(Ordering::Relaxed),
        branch_ms,
        search_count.load(Ordering::Relaxed),
        started.elapsed().as_secs_f64() * 1000.0,
        form.tree.count()
    );
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_two_live_parents_finish_coverage_and_failed_child_stays_partial() {
    let owned = owned_root("complete-two-parents");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    for branch in ["a", "b"] {
        fs::create_dir_all(drive.join(branch).join("old")).unwrap();
    }
    let mut form = lazy_form(&drive, &profile);
    form.start_scan(None, None);
    wait_scan(&mut form);
    assert!(form.partial.is_none());
    for branch in ["a", "b"] {
        fs::create_dir_all(drive.join(branch).join("new/deep")).unwrap();
    }
    fn read(path: PathBuf, options: &ScanOptions) -> Option<BranchObservation> {
        folder_snapshot::read_branch(&path, options, &AtomicBool::new(false), true).map(
            |(names, stamp)| BranchObservation {
                path,
                names,
                at: Instant::now(),
                stamp,
            },
        )
    }
    // Both observations belong to one worker batch. The first one
    // revokes complete coverage before the second one is applied.
    let observations = ["a", "b"]
        .into_iter()
        .map(|branch| read(drive.join(branch), &form.options).unwrap())
        .collect();
    assert!(form.apply_auto_observations(observations));
    assert!(form.partial.is_some() && form.auto.finishing_complete);
    for branch in ["a", "b"] {
        let path = drive.join(branch).join("new");
        assert!(
            form.auto.recursive.contains(&path),
            "both changed parents must continue recursively: {branch}"
        );
        assert!(form.auto.dirty.contains(&path));
    }
    let paths: Vec<_> = form.auto.dirty.drain(..).collect();
    assert_eq!(paths.len(), 2);
    let observations = paths
        .into_iter()
        .map(|path| read(path, &form.options).unwrap())
        .collect();
    assert!(form.apply_auto_observations(observations));
    assert!(form.partial.is_some());
    // An automatic worker omits a failed branch. It must not consume
    // that branch's recursive intent or certify a complete snapshot.
    let failed = drive.join("b/new/deep");
    fs::remove_dir(&failed).unwrap();
    let paths: Vec<_> = form.auto.dirty.drain(..).collect();
    assert_eq!(paths.len(), 2);
    let observations: Vec<_> = paths
        .into_iter()
        .filter_map(|path| read(path, &form.options))
        .collect();
    assert_eq!(observations.len(), 1);
    form.apply_auto_observations(observations);
    assert!(form.partial.is_some() && form.auto.finishing_complete);
    assert!(form.auto.recursive.contains(&failed));
    let failed_id = form.tree.find_path(&failed.to_string_lossy()).unwrap();
    assert!(!form.partial.as_ref().unwrap().contains(&failed_id));
    // A later explicit retry can finish the pending branch and return
    // the formerly complete tree to complete coverage.
    fs::create_dir(&failed).unwrap();
    form.auto.queue_dirty(failed.clone());
    let paths: Vec<_> = form.auto.dirty.drain(..).collect();
    assert_eq!(paths, vec![failed]);
    let observations = paths
        .into_iter()
        .map(|path| read(path, &form.options).unwrap())
        .collect();
    form.apply_auto_observations(observations);
    assert!(form.partial.is_none());
    assert!(
        form.auto.recursive.is_empty()
            && form.auto.dirty.is_empty()
            && !form.auto.finishing_complete
    );
    for branch in ["a", "b"] {
        assert!(
            form.tree
                .find_path(&drive.join(branch).join("new/deep").to_string_lossy())
                .is_some()
        );
    }
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_new_live_subtree_revokes_complete_coverage_before_search() {
    let owned = owned_root("complete-change");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    fs::create_dir_all(drive.join("old/leaf")).unwrap();
    let mut form = lazy_form(&drive, &profile);
    form.start_scan(None, None);
    wait_scan(&mut form);
    assert!(form.partial.is_none());
    fs::create_dir_all(drive.join("moved/nested/target")).unwrap();
    assert!(form.apply_auto_observations(vec![BranchObservation {
        path: drive.clone(),
        names: vec!["moved".into(), "old".into()],
        at: Instant::now(),
        stamp: None
    }]));
    assert!(
        form.partial.is_some(),
        "new descendants are unvisited until indexed"
    );
    assert!(
        form.tree
            .find_path(&drive.join("moved/nested").to_string_lossy())
            .is_none()
    );
    form.open_search();
    assert!(form.scan.is_none());
    form.request_full(AfterFullScan::CompleteCoverage);
    wait_scan(&mut form);
    assert!(form.partial.is_none());
    assert!(form.search.is_some());
    assert!(
        form.tree
            .find_path(&drive.join("moved/nested/target").to_string_lossy())
            .is_some()
    );
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_rejected_new_coverage_does_not_resurrect_legacy_tree() {
    let owned = owned_root("reject-stale-legacy");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    fs::create_dir_all(drive.join("old/leaf")).unwrap();
    let mut first = lazy_form(&drive, &profile);
    first.start_scan(None, None);
    wait_scan(&mut first);
    first.save();
    let file = first.cache_file.clone().unwrap();
    assert!(file.exists());
    drop(first);
    fs::write(folder_snapshot::file(&file), b"{\"version\":3}").unwrap();
    fs::remove_dir_all(drive.join("old")).unwrap();
    fs::create_dir(drive.join("new")).unwrap();
    let mut reopened = lazy_form(&drive, &profile);
    reopened.start_scan_cached(None, None, true);
    wait_scan(&mut reopened);
    assert!(reopened.partial.is_some());
    assert!(
        reopened
            .tree
            .find_path(&drive.join("old").to_string_lossy())
            .is_none()
    );
    assert!(
        reopened
            .tree
            .find_path(&drive.join("new").to_string_lossy())
            .is_some()
    );
    drop(reopened);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_cancel_resumed_index_preserves_persistent_partial_and_selection() {
    let owned = owned_root("persistent-cancel");
    let drive = owned.join("drive");
    let profile = owned.join("profile");
    fs::create_dir_all(drive.join("a/deep/leaf")).unwrap();
    let mut form = lazy_form(&drive, &profile);
    form.start_scan_cached(None, None, true);
    wait_scan(&mut form);
    form.save();
    let path = folder_snapshot::file(form.cache_file.as_ref().unwrap());
    let bytes = fs::read(&path).unwrap();
    let before = form.tree.to_lines();
    let selected = form.focused;
    let partial = form.partial.clone();
    form.open_search();
    assert!(form.scan.is_none());
    form.request_full(AfterFullScan::CompleteCoverage);
    form.scan
        .as_ref()
        .unwrap()
        .cancel
        .store(true, Ordering::Relaxed);
    wait_scan(&mut form);
    assert_eq!(form.tree.to_lines(), before);
    assert_eq!(form.focused, selected);
    assert_eq!(form.partial, partial);
    assert_eq!(fs::read(path).unwrap(), bytes);
    assert!(form.search.is_some());
    drop(form);
    fs::remove_dir_all(owned).unwrap();
}

#[test]
fn f10_deferred_levels_preserve_new_selection_and_typed_address() {
    for (tag, select_leaf, typed) in [
        ("levels-sibling", false, true),
        ("levels-descendant", true, false),
        ("levels-typed", true, true),
    ] {
        let owned = owned_root(tag);
        let mut form = new_form(&owned, &owned);
        form.tree = Tree::with_root(&owned.to_string_lossy());
        let root = form.tree.root.unwrap();
        let a = form.tree.add_child(root, "a").unwrap();
        let deep = form.tree.add_child(a, "deep").unwrap();
        let leaf = form.tree.add_child(deep, "leaf").unwrap();
        let b = form.tree.add_child(root, "b").unwrap();
        form.tree.assign_rows();
        form.rows_visible = 30;
        form.partial = Some([root].into_iter().collect());
        form.focus(Some(a), 1);
        let result = form.tree.clone();
        let target = form.tree.full_path(a);
        let (tx, rx) = mpsc::channel();
        form.scan = Some(TreeScan {
            cancel: Arc::new(AtomicBool::new(false)),
            count: Arc::new(AtomicUsize::new(0)),
            current: Arc::new(Mutex::new(String::new())),
            receiver: rx,
            part: None,
            then_path: Some(target.clone()),
            preview_ready: true,
            incremental_refresh: false,
            initial_load: false,
            work: None,
        });
        form.after_full = Some(AfterFullScan::Levels(target, 1));
        // The user moves while a previously requested level expansion
        // is in flight; completion must not take the selection back.
        form.focus(Some(if select_leaf { leaf } else { b }), 1);
        form.scroll_x = 17.0;
        let typed_path = owned
            .join("typed-but-not-yet-opened")
            .to_string_lossy()
            .into_owned();
        if typed {
            form.address = typed_path.clone();
        }
        tx.send(TreeLoad {
            tree: result,
            refresh_unchanged: false,
            file: None,
            dirty: false,
            cached: false,
            preview: false,
            observed: Observations::new(),
            view: None,
            parked: None,
            partial: form.partial.clone(),
            persistent: PersistentState::default(),
        })
        .unwrap();
        assert!(form.poll_scan());
        assert!(form.scan.is_none());
        let expected = if select_leaf { deep } else { b };
        assert_eq!(
            form.focused,
            Some(expected),
            "{tag}: preserve current selection or its closest visible ancestor"
        );
        assert!(form.tree.is_visible(expected));
        assert_eq!(form.scroll_x, 17.0);
        assert_eq!(
            form.address,
            if typed {
                typed_path
            } else {
                form.tree.full_path(expected)
            },
            "{tag}: preserve an edited address"
        );
        assert!(form.tree.items[a].expanded);
        assert!(!form.tree.items[deep].expanded);
        drop(form);
        fs::remove_dir_all(owned).unwrap();
    }
}
