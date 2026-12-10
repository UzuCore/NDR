#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(feature = "allocation-audit")]
mod allocation_audit;
mod ui;

use std::path::PathBuf;

/// Copies a whole folder (moving an old settings folder over). Existing files are not touched.
fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if !target.exists() {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

#[derive(Default, Clone)]
pub struct Options {
    profile: Option<PathBuf>,
    left: Option<PathBuf>,
    right: Option<PathBuf>,
    /// Original /dir2: (an existing path). The original opens the right pane there only in dual-pane view.
    dir2: Option<PathBuf>,
    /// Original /pane:single (false) / /pane:dual (true). Otherwise the setting (DualPaneMode).
    dual: Option<bool>,
    language: Option<String>,
    smoke_seconds: Option<u64>,
    /// One launch after a successfully installed update.
    updated: bool,
    /// Optional client size in logical points for isolated smoke checks only.
    smoke_size: Option<[f32; 2]>,
    /// Opt-in taskbar visibility for isolated real Windows shell diagnostics.
    smoke_taskbar: bool,
    report: Option<PathBuf>,
    /// For tests: during the (off-screen) startup check, opens a sample of this kind of original window and saves that screen as PNG (`--shot kind file`).
    shot: Option<(String, PathBuf)>,
    /// Saved restore bounds and the fallback maximize phase. StartupApp
    /// normally applies this while the compositor still hides the window.
    maximize_restore: Option<((f32, f32, f32, f32), bool)>,
}
/// Settings file name. This is the only settings file.
const SETTINGS_FILE: &str = "settings.json";
/// Items moved from an old settings folder to the executable folder (the settings file moves last, so an interrupted move is redone on the next start).
const PROFILE_ITEMS: [&str; 4] = ["toolbar.xml", "advrename.save", "treedata", SETTINGS_FILE];

/// Whether files can be created in that folder (creates one and deletes it at once).
fn writable(directory: &std::path::Path) -> bool {
    let probe = directory.join(format!(".ndr-write-probe-{}", std::process::id()));
    let made = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .is_ok();
    made && std::fs::remove_file(&probe).is_ok()
}

/// Moves one file or folder (copy then delete the original across drives). Leaves it alone when the destination already exists.
fn move_item(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    if to.exists() || std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    if from.is_dir() {
        copy_tree(from, to)?;
        std::fs::remove_dir_all(from)
    } else {
        std::fs::copy(from, to)?;
        if std::fs::metadata(to)?.len() != std::fs::metadata(from)?.len() {
            return Err(std::io::Error::other(format!(
                "copy of {} is incomplete",
                from.display()
            )));
        }
        std::fs::remove_file(from)
    }
}

/// Settings folder = the executable folder (`beside`). The only settings file is settings.json in that folder.
/// When it does not exist yet, the settings (PROFILE_ITEMS) of the first old settings folder (`old` order, %LOCALAPPDATA%\NDR -> NDIR-Rust) that has a settings file
/// move to the executable folder. The old ones are deleted so settings do not remain in two places, and an empty old folder is removed too.
/// When the executable folder is not writable (e.g. Program Files), nothing moves and the old folder is used as is.
fn beside_profile(beside: &std::path::Path, old: &[PathBuf]) -> PathBuf {
    if beside.join(SETTINGS_FILE).is_file() {
        return beside.to_path_buf();
    }
    let source = old
        .iter()
        .find(|folder| folder.join(SETTINGS_FILE).is_file());
    if !writable(beside) {
        return source
            .or(old.first())
            .cloned()
            .unwrap_or_else(|| beside.to_path_buf());
    }
    if let Some(source) = source {
        for name in PROFILE_ITEMS {
            let from = source.join(name);
            if from.exists()
                && move_item(&from, &beside.join(name)).is_err()
                && name == SETTINGS_FILE
            {
                // If the settings file could not be moved, use the old folder (so settings are not lost).
                return source.clone();
            }
        }
        let _ = std::fs::remove_dir(source);
    }
    beside.to_path_buf()
}

impl Options {
    fn profile_directory(&self) -> PathBuf {
        if let Some(profile) = &self.profile {
            return profile.clone();
        }
        let local = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_else(|| ".".into()));
        // Before the program was renamed from NDIR to NDR, the settings folder was NDIR-Rust.
        let old = [local.join("NDR"), local.join("NDIR-Rust")];
        match std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf))
        {
            Some(beside) => beside_profile(&beside, &old),
            None => old[0].clone(),
        }
    }
    fn parse() -> Result<Self, String> {
        Self::parse_from(std::env::args().skip(1))
    }
    fn parse_from(arguments: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut result = Self::default();
        let mut args = arguments;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--profile" => {
                    result.profile = Some(PathBuf::from(
                        args.next().ok_or("--profile needs a directory")?,
                    ))
                }
                "--left" => {
                    result.left = Some(PathBuf::from(args.next().ok_or("--left needs a path")?))
                }
                "--right" => {
                    result.right = Some(PathBuf::from(args.next().ok_or("--right needs a path")?))
                }
                "--language" => {
                    result.language = Some(args.next().ok_or("--language needs a code")?)
                }
                "--smoke-seconds" => {
                    result.smoke_seconds = Some(
                        args.next()
                            .ok_or("--smoke-seconds needs a number")?
                            .parse()
                            .map_err(|_| "Invalid smoke duration")?,
                    )
                }
                "--report" => {
                    result.report = Some(PathBuf::from(args.next().ok_or("--report needs a file")?))
                }
                "--smoke-size" => {
                    let mut dimension = || -> Result<f32, String> {
                        let n: f32 = args
                            .next()
                            .ok_or("--smoke-size needs width and height")?
                            .parse()
                            .map_err(|_| "Invalid smoke size")?;
                        if !(250.0..=3000.0).contains(&n) {
                            return Err(
                                "Smoke size must be between 250 and 3000 logical points".into()
                            );
                        }
                        Ok(n)
                    };
                    result.smoke_size = Some([dimension()?, dimension()?]);
                }
                "--smoke-taskbar" => result.smoke_taskbar = true,
                "--updated" => result.updated = true,
                "--shot" => {
                    let kind = args.next().ok_or("--shot needs a dialog kind")?;
                    let path = PathBuf::from(args.next().ok_or("--shot needs a PNG path")?);
                    result.shot = Some((kind, path));
                }
                _ => {
                    // Original FUN_004295b0: the part before each argument's first ':' is the key (case-insensitive). Quotes around values are removed,
                    // /dir: and /dir1: = left pane, /dir2: = right pane (only existing paths), /userdir: = user folder,
                    // /pane:single and dual = one or two panes. Unknown arguments are ignored.
                    let Some((key, value)) = arg.split_once(':') else {
                        continue;
                    };
                    let value = value.strip_prefix('"').unwrap_or(value);
                    let value = value.strip_suffix('"').unwrap_or(value);
                    let exists = std::path::Path::new(value).exists();
                    match key.to_ascii_lowercase().as_str() {
                        "/dir" | "/dir1" if exists => result.left = Some(value.into()),
                        "/dir2" if exists => result.dir2 = Some(value.into()),
                        "/userdir" => result.profile = Some(user_directory(value)?),
                        "/pane" if value.eq_ignore_ascii_case("single") => {
                            result.dual = Some(false)
                        }
                        "/pane" if value.eq_ignore_ascii_case("dual") => result.dual = Some(true),
                        _ => {}
                    }
                }
            }
        }
        if result.smoke_seconds.is_some() && result.profile.is_none() {
            return Err("Smoke checks require --profile (isolated directory)".into());
        }
        if result.shot.is_some() && result.smoke_seconds.is_none() {
            return Err("--shot requires --smoke-seconds".into());
        }
        if (result.smoke_size.is_some() || result.smoke_taskbar) && result.smoke_seconds.is_none() {
            return Err("--smoke-size and --smoke-taskbar require --smoke-seconds".into());
        }
        Ok(result)
    }
}

/// Original /userdir: (FUN_004295b0): a relative path is based on the executable folder. A missing folder shows MessageBoxW("\"%s\"\n%s", the path and
/// FormatMessage(3 = ERROR_PATH_NOT_FOUND), MB_ICONHAND) and exits.
fn user_directory(value: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(value);
    let path = if path.is_relative() {
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join(&path)))
            .unwrap_or(path)
    } else {
        path
    };
    if path.exists() {
        return Ok(path);
    }
    let message = format!(
        "\"{}\"\n{}",
        path.display(),
        ndr::names::system_message(3).unwrap_or_default().trim_end()
    );
    let wide = |text: &str| {
        text.encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    };
    let (text, caption) = (wide(&message), wide("NDR"));
    // SAFETY: both strings are NUL-terminated UTF-16 and outlive the call; no owner window.
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONHAND,
        );
    }
    Err(message)
}

/// The persisted size is outer bounds; the native viewport API expects
/// client dimensions. Count the frame only once at the current scale.
fn main_window_inner_size(outer: [f32; 2], frame: (f32, f32)) -> [f32; 2] {
    use ndr::settings::{MAIN_WINDOW_MIN_HEIGHT, MAIN_WINDOW_MIN_WIDTH};
    [
        (outer[0].max(MAIN_WINDOW_MIN_WIDTH as f32) - frame.0).max(1.0),
        (outer[1].max(MAIN_WINDOW_MIN_HEIGHT as f32) - frame.1).max(1.0),
    ]
}
#[test]
fn main_window_minimum_client_bounds_include_frame_once() {
    for frame in [(16.0, 39.0), (0.0, 0.0), (12.8, 31.2)] {
        let minimum = main_window_inner_size([250.0, 250.0], frame);
        assert!((minimum[0] + frame.0 - 960.0).abs() < 0.01);
        assert!((minimum[1] + frame.1 - 720.0).abs() < 0.01);
        assert_eq!(main_window_inner_size([960.0, 720.0], frame), minimum);
        let restored = main_window_inner_size([1400.0, 850.0], frame);
        assert!((restored[0] + frame.0 - 1400.0).abs() < 0.01);
        assert!((restored[1] + frame.1 - 850.0).abs() < 0.01);
    }
}
fn main() {
    let result = (|| -> Result<(), String> {
        let mut options = Options::parse()?;
        // Register before eframe or the shell creates any window.
        if (options.smoke_seconds.is_none() || options.smoke_taskbar)
            && let Ok(executable) = std::env::current_exe()
        {
            match ndr::native::register_ndr_taskbar_identity(&executable) {
                Ok(id) if options.smoke_taskbar => eprintln!("NDR taskbar identity: {id}"),
                Ok(_) => {}
                Err(error) => log::warn!("Could not register NDR taskbar identity: {error}"),
            }
        }
        let profile = options.profile_directory();
        let loaded = ndr::settings::Settings::load(&profile.join("settings.json"));
        let defaults;
        let settings = match loaded.as_ref() {
            Ok(settings) => settings,
            Err(_) => {
                defaults = ndr::settings::Settings::default();
                &defaults
            }
        };
        let (mut instance_guard, mut navigation) = (None::<ndr::lifecycle::InstanceGuard>, None);
        if settings.flag("UseSingleInstance", false) && options.smoke_seconds.is_none() {
            match ndr::lifecycle::InstanceGuard::acquire(
                &profile,
                ndr::lifecycle::NavigationRequest {
                    left: options.left.clone(),
                    right: options.right.clone().or_else(|| options.dir2.clone()),
                },
            )? {
                ndr::lifecycle::InstanceOutcome::Primary { guard, requests } => {
                    instance_guard = Some(guard);
                    navigation = Some(requests);
                }
                ndr::lifecycle::InstanceOutcome::Forwarded => return Ok(()),
            }
        }
        // The portable profile owns all NDR disk caches. Cache creation is
        // nonfatal for ordinary file management (e.g. a read-only install).
        if let Err(error) = ndr::cache::configure(&profile) {
            log::warn!("Could not initialize NDR cache: {error}");
        }
        let mut viewport = eframe::egui::ViewportBuilder::default()
            .with_title("NDR")
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!("../assets/ndr-icon.png"))
                    .map_err(|e| format!("Invalid embedded NDR icon: {e}"))?,
            )
            .with_inner_size([1400.0, 850.0]);
        // Preserve saved normal/restore bounds, enforcing the new minimum
        // for normal use only. Explicit small-screen smoke sizes remain testable.
        if options.smoke_seconds.is_none() {
            use ndr::settings::{MAIN_WINDOW_MIN_HEIGHT, MAIN_WINDOW_MIN_WIDTH};
            let frame = ndr::native::window_frame_points().unwrap_or((16.0, 39.0));
            viewport = viewport.with_min_inner_size(main_window_inner_size(
                [MAIN_WINDOW_MIN_WIDTH as f32, MAIN_WINDOW_MIN_HEIGHT as f32],
                frame,
            ));
            let saved = settings.flag("HasWindowBounds", false);
            let number = |key: &str, default: f64| {
                if saved {
                    settings
                        .values
                        .get(key)
                        .and_then(|v| v.as_f64())
                        .unwrap_or(default) as f32
                } else {
                    default as f32
                }
            };
            let (width, height) = (
                number("WindowWidth", MAIN_WINDOW_MIN_WIDTH).max(MAIN_WINDOW_MIN_WIDTH as f32),
                number("WindowHeight", MAIN_WINDOW_MIN_HEIGHT).max(MAIN_WINDOW_MIN_HEIGHT as f32),
            );
            let (mut left, mut top) = (number("WindowLeft", 10.0), number("WindowTop", 10.0));
            if let Some(screen) = ndr::native::virtual_screen_points() {
                (left, top) = ndr::native::clamp_window_position(left, top, width, height, screen);
            }
            // Saved values are outer sizes including the frame like the original and C# version, so the frame and title bar are subtracted to open with the inner size.
            let (frame_width, frame_height) = frame;
            let maximized = saved && settings.flag("WindowMaximized", false);
            let work = maximized
                .then(|| ndr::native::work_area_points(left + width / 2.0, top + height / 2.0))
                .flatten();
            if let Some((work_left, work_top, work_width, work_height)) = work {
                // Start maximized: winit with_maximized showed the window before the first frame and flickered. Draw into a hidden window of work area size, then maximize.
                viewport = viewport
                    .with_inner_size([
                        (work_width - frame_width).max(250.0),
                        (work_height - frame_height).max(250.0),
                    ])
                    .with_position([work_left, work_top]);
                options.maximize_restore = Some(((left, top, width, height), false));
            } else {
                viewport = viewport
                    .with_inner_size(main_window_inner_size([width, height], frame))
                    .with_position([left, top]);
                if maximized {
                    // Even if the work-area query failed, do not let winit
                    // show an unpainted maximized window during creation.
                    options.maximize_restore = Some(((left, top, width, height), false));
                }
            }
        }
        if options.smoke_seconds.is_some() {
            // The startup check opens off screen, without taking focus and without a taskbar entry (it does not cover the user's screen).
            viewport = viewport
                .with_min_inner_size([250.0, 250.0])
                .with_inner_size(options.smoke_size.unwrap_or([1400.0, 850.0]))
                .with_position([-30000.0, -30000.0])
                .with_active(false)
                .with_taskbar(options.smoke_taskbar);
        } else {
            ndr::cache::schedule_maintenance();
        }
        let native = eframe::NativeOptions {
            viewport,
            renderer: eframe::Renderer::Glow,
            ..Default::default()
        };
        #[cfg(feature = "allocation-audit")]
        if allocation_audit::minimal_renderer_requested(options.profile.as_deref()) {
            std::fs::write(
                profile.join("allocation-minimal-marker"),
                b"minimal-glow-control",
            )
            .map_err(|e| e.to_string())?;
            return eframe::run_native(
                "NDR renderer control",
                native,
                Box::new(move |_| Ok(Box::new(allocation_audit::MinimalRenderer { profile }))),
            )
            .map_err(|e| e.to_string());
        }
        eframe::run_native(
            "NDR",
            native,
            Box::new(move |cc| {
                Ok(Box::new(ui::StartupApp::new(
                    cc,
                    options,
                    profile,
                    loaded,
                    navigation,
                    instance_guard,
                )))
            }),
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })();
    if let Err(message) = result {
        eprintln!("{message}");
        let _ = std::fs::write(
            std::env::temp_dir().join("ndr-rust-startup-error.txt"),
            message,
        );
        std::process::exit(1);
    }
}

#[cfg(test)]
mod options_tests {
    use super::Options;

    /// Original FUN_004295b0 command line: /dir and /dir1 = left, /dir2 (kept separately), existing paths only, quotes removed, /pane, unknown arguments ignored.
    #[test]
    fn original_command_line_switches() {
        let root = std::env::temp_dir().join(format!("ndr-options-{}", std::process::id()));
        let (a, b) = (root.join("a"), root.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let parse = |list: Vec<String>| Options::parse_from(list.into_iter()).unwrap();
        let options = parse(vec![
            format!("/DIR:\"{}\"", a.display()),
            format!("/dir2:{}", b.display()),
            "/pane:Single".into(),
            "C:\\stray".into(),
            "/unknown:x".into(),
        ]);
        assert_eq!(options.left.as_deref(), Some(a.as_path()));
        assert_eq!(options.right, None, "/dir is the left pane only");
        assert_eq!(options.dir2.as_deref(), Some(b.as_path()));
        assert_eq!(options.dual, Some(false));
        let options = parse(vec![
            format!("/dir1:{}", root.join("missing").display()),
            "/pane:dual".into(),
        ]);
        assert_eq!(options.left, None, "paths that do not exist are ignored");
        assert_eq!(options.dual, Some(true));
        let options = parse(vec![format!("/userdir:{}", root.display())]);
        assert_eq!(options.profile.as_deref(), Some(root.as_path()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The only settings file is settings.json next to the executable: when missing, settings of an old settings folder are moved over (the old ones deleted); when present it is used as is.
    #[test]
    fn settings_live_beside_the_executable_and_old_settings_move_there() {
        let root = std::env::temp_dir().join(format!("ndr-beside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (beside, old, older) = (root.join("app"), root.join("NDR"), root.join("NDIR-Rust"));
        for folder in [&beside, &old.join("treedata"), &older] {
            std::fs::create_dir_all(folder).unwrap();
        }
        std::fs::write(old.join("settings.json"), "{\"Theme\":\"Black\"}").unwrap();
        std::fs::write(old.join("toolbar.xml"), "<toolbar/>").unwrap();
        std::fs::write(old.join("treedata").join("1234.xcd"), "tree").unwrap();
        std::fs::write(older.join("settings.json"), "{\"Theme\":\"Dark\"}").unwrap();
        let folders = [old.clone(), older.clone()];
        assert_eq!(super::beside_profile(&beside, &folders), beside);
        assert_eq!(
            std::fs::read_to_string(beside.join("settings.json")).unwrap(),
            "{\"Theme\":\"Black\"}",
            "the first old folder with settings wins"
        );
        assert_eq!(
            std::fs::read_to_string(beside.join("toolbar.xml")).unwrap(),
            "<toolbar/>"
        );
        assert_eq!(
            std::fs::read_to_string(beside.join("treedata").join("1234.xcd")).unwrap(),
            "tree"
        );
        assert!(
            !old.exists(),
            "the old folder is emptied and removed so only one settings file remains"
        );
        assert!(
            older.join("settings.json").is_file(),
            "other old folders are left alone"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&beside)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(
            leftovers.len(),
            3,
            "no write probe is left behind: {leftovers:?}"
        );
        // Settings next to the executable are used as is (old folders are not checked again).
        std::fs::write(beside.join("settings.json"), "{}").unwrap();
        assert_eq!(super::beside_profile(&beside, &folders), beside);
        assert_eq!(
            std::fs::read_to_string(beside.join("settings.json")).unwrap(),
            "{}"
        );
        assert!(older.join("settings.json").is_file());
        // With no settings at all, the executable folder (created on the first save).
        let fresh = root.join("fresh");
        std::fs::create_dir_all(&fresh).unwrap();
        assert_eq!(super::beside_profile(&fresh, &[root.join("none")]), fresh);
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[test]
fn updated_flag_is_explicit_and_not_the_normal_startup_default() {
    assert!(!Options::parse_from(std::iter::empty()).unwrap().updated);
    assert!(
        Options::parse_from(["--updated".to_owned()].into_iter())
            .unwrap()
            .updated
    );
}
