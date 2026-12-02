//! Opt-in diagnostics: distinguish retained Rust allocations from native heap
//! reservations and Windows/graphics/accessibility allocations. Only isolated
//! test profiles with NDR_ALLOCATION_AUDIT=1 produce a log; no content is logged.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    io::Write,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

struct Accounting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static BLOCKS: AtomicUsize = AtomicUsize::new(0);
static CALLS: AtomicUsize = AtomicUsize::new(0);
static GRACEFUL: AtomicUsize = AtomicUsize::new(0);
static FORCED: AtomicUsize = AtomicUsize::new(0);
static RETIRE_FAILED: AtomicUsize = AtomicUsize::new(0);
static PAINTED: AtomicUsize = AtomicUsize::new(0);
static GL_FINISHED: AtomicUsize = AtomicUsize::new(0);

/// Optional renderer control. Run inside the real Glow paint callback,
/// when the correct GL context is current. No production frame changes,
/// no graphics configuration changes, and no global OS tracing.
pub(crate) fn renderer_probe(profile: Option<&Path>, ctx: &eframe::egui::Context) {
    use eframe::{
        egui,
        egui_glow::CallbackFn,
        glow::{self, HasContext},
    };
    use std::sync::{Arc, OnceLock};
    static CALLBACK: OnceLock<Option<Arc<CallbackFn>>> = OnceLock::new();
    let Some(profile) = profile else { return };
    let callback=CALLBACK.get_or_init(||{
        if std::env::var_os("NDR_ALLOCATION_AUDIT").as_deref()!=Some(std::ffi::OsStr::new("1"))
            ||std::env::var_os("NDR_ALLOCATION_AUDIT_RENDERER").as_deref()!=Some(std::ffi::OsStr::new("1")){return None;}
        let finish=std::env::var_os("NDR_ALLOCATION_AUDIT_GL_FINISH").as_deref()==Some(std::ffi::OsStr::new("1"));
        let report=profile.join("allocation-renderer.json");
        Some(Arc::new(CallbackFn::new(move|_,painter|{
            let gl=painter.gl();
            let first=PAINTED.fetch_add(1,Relaxed)==0;
            // SAFETY: egui_glow invokes this callback with its current
            // renderer context. Only query GL strings and optionally wait
            // for preceding commands; no persistent GL state is changed.
            unsafe{
                if first{
                    let data=serde_json::json!({"vendor":gl.get_parameter_string(glow::VENDOR),"renderer":gl.get_parameter_string(glow::RENDERER),"version":gl.get_parameter_string(glow::VERSION),"finish":finish});
                    let _=std::fs::write(&report,data.to_string());
                }
                if finish{gl.finish();GL_FINISHED.fetch_add(1,Relaxed);}
            }
        })))
    });
    if let Some(callback) = callback {
        ctx.layer_painter(egui::LayerId::new(
            egui::Order::Debug,
            egui::Id::new("ndr-allocation-renderer-probe"),
        ))
        .add(egui::PaintCallback {
            rect: ctx.content_rect(),
            callback: callback.clone(),
        });
    }
}
static SETTINGS_START: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
static SETTINGS_PAINTED: AtomicUsize = AtomicUsize::new(0);
static SETTINGS_ESCAPE_INJECTED: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn settings_begin(profile: Option<&Path>) {
    if profile.is_some()
        && std::env::var_os("NDR_ALLOCATION_AUDIT").as_deref() == Some(std::ffi::OsStr::new("1"))
        && let Ok(mut start) = SETTINGS_START.lock()
    {
        *start = Some(std::time::Instant::now());
    }
}

/// Observe the actual visible settings layer during Glow painting, rather
/// than counting a layout pass or claiming a DWM presentation measurement.
pub(crate) fn settings_paint(profile: Option<&Path>, ui: &eframe::egui::Ui) {
    let Some(profile) = profile else { return };
    if !ui.is_visible() || !SETTINGS_START.lock().is_ok_and(|s| s.is_some()) {
        return;
    }
    let path = profile.join("allocation-settings-paint.jsonl");
    let callback = eframe::egui_glow::CallbackFn::new(move |_, _| {
        let Ok(mut start) = SETTINGS_START.lock() else {
            return;
        };
        let Some(start) = start.take() else { return };
        let seq = SETTINGS_PAINTED.fetch_add(1, Relaxed) + 1;
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = writeln!(f, "{{\"cycle\":{seq},\"paintMs\":{elapsed}}}");
        }
    });
    ui.painter().add(eframe::egui::PaintCallback {
        rect: ui.clip_rect(),
        callback: std::sync::Arc::new(callback),
    });
}

/// Isolated audit control only: explicitly request Cancel after the first
/// visible paint. Does not synthesize input or interfere with live windows.
pub(crate) fn settings_cancel_requested(profile: Option<&Path>) -> bool {
    take_settings_command(profile, "allocation-settings-cancel")
}
fn take_settings_command(profile: Option<&Path>, file: &str) -> bool {
    if std::env::var_os("NDR_ALLOCATION_AUDIT").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return false;
    }
    let Some(profile) = profile else { return false };
    let seq = SETTINGS_PAINTED.load(Relaxed);
    let path = profile.join(file);
    if seq == 0
        || std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            != Some(seq)
    {
        return false;
    }
    std::fs::remove_file(path).is_ok()
}
/// Test-only input injection into this isolated app's own RawInput. This
/// exercises the same keyboard and modal route as input delivered by winit,
/// but is NOT a physical keyboard/Windows message translation test.
pub(crate) fn inject_settings_escape(profile: Option<&Path>, raw: &mut eframe::egui::RawInput) {
    if !take_settings_command(profile, "allocation-settings-escape") {
        return;
    }
    use eframe::egui::{Event, Key, Modifiers};
    raw.focused = true;
    raw.events.extend([true, false].map(|pressed| Event::Key {
        key: Key::Escape,
        physical_key: Some(Key::Escape),
        pressed,
        repeat: false,
        modifiers: Modifiers::NONE,
    }));
    SETTINGS_ESCAPE_INJECTED.fetch_add(1, Relaxed);
}
#[global_allocator]
static ALLOCATOR: Accounting = Accounting;

// SAFETY: all allocation operations and their layouts are forwarded unchanged
// to System. Counters describe successful requests, not reserved heap pages.
unsafe impl GlobalAlloc for Accounting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            LIVE.fetch_add(layout.size(), Relaxed);
            BLOCKS.fetch_add(1, Relaxed);
            CALLS.fetch_add(1, Relaxed);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            LIVE.fetch_add(layout.size(), Relaxed);
            BLOCKS.fetch_add(1, Relaxed);
            CALLS.fetch_add(1, Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        BLOCKS.fetch_sub(1, Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, size) };
        if !p.is_null() {
            LIVE.fetch_add(size, Relaxed);
            LIVE.fetch_sub(layout.size(), Relaxed);
            CALLS.fetch_add(1, Relaxed);
        }
        p
    }
}

/// Snapshot native heap commitment separately from the Rust live counters.
/// Fixed stack storage avoids adding heap allocations during measurement.
fn native_memory() -> serde_json::Value {
    use windows_sys::Win32::System::Memory::{
        GetProcessHeap, GetProcessHeaps, HEAP_SUMMARY, HeapSummary, MEM_COMMIT, MEM_IMAGE,
        MEM_MAPPED, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, VirtualQuery,
    };
    let mut heaps = [std::ptr::null_mut(); 128];
    let count = unsafe { GetProcessHeaps(heaps.len() as u32, heaps.as_mut_ptr()) } as usize;
    let primary = unsafe { GetProcessHeap() };
    let mut valid = 0usize;
    let (mut allocated, mut committed, mut reserved) = (0u64, 0u64, 0u64);
    let (mut main_allocated, mut main_committed) = (0u64, 0u64);
    if count <= heaps.len() {
        for &heap in &heaps[..count] {
            // Heap handles belong to this process. No content is inspected.
            let mut summary = HEAP_SUMMARY {
                cb: std::mem::size_of::<HEAP_SUMMARY>() as u32,
                ..Default::default()
            };
            if !heap.is_null() && unsafe { HeapSummary(heap, 0, &mut summary) } != 0 {
                valid += 1;
                allocated += summary.cbAllocated as u64;
                committed += summary.cbCommitted as u64;
                reserved += summary.cbReserved as u64;
                if heap == primary {
                    main_allocated = summary.cbAllocated as u64;
                    main_committed = summary.cbCommitted as u64;
                }
            }
        }
    }
    let (mut private, mut mapped, mut image, mut regions) = (0u64, 0u64, 0u64, 0u64);
    let (
        mut read_write,
        mut guard,
        mut executable,
        mut no_access,
        mut other,
        mut large2,
        mut large4,
    ) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let mut address = 0usize;
    loop {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        if unsafe { VirtualQuery(address as _, &mut info, std::mem::size_of_val(&info)) } == 0 {
            break;
        }
        if info.State == MEM_COMMIT {
            let size = info.RegionSize as u64;
            match info.Type {
                MEM_PRIVATE => {
                    private += size;
                    regions += 1;
                    if info.Protect & 0x100 != 0 {
                        guard += size;
                    } else if info.Protect & 0xf0 != 0 {
                        executable += size;
                    } else if info.Protect & 0xff == 0x04 {
                        read_write += size;
                    } else if info.Protect & 0xff == 0x01 {
                        no_access += size;
                    } else {
                        other += size;
                    }
                    if size == 2 * 1024 * 1024 {
                        large2 += 1;
                    }
                    if size == 4 * 1024 * 1024 {
                        large4 += 1;
                    }
                }
                MEM_MAPPED => mapped += size,
                MEM_IMAGE => image += size,
                _ => {}
            }
        }
        let next = (info.BaseAddress as usize).saturating_add(info.RegionSize);
        if next <= address {
            break;
        }
        address = next;
    }
    serde_json::json!({"heaps":count,"validHeaps":valid,"heapAllocated":allocated,"heapCommitted":committed,"heapReserved":reserved,"primaryAllocated":main_allocated,"primaryCommitted":main_committed,"virtualPrivate":private,"privateRegions":regions,"mapped":mapped,"image":image,
        "privateReadWrite":read_write,"privateGuard":guard,"privateExecutable":executable,"privateNoAccess":no_access,"privateOther":other,
        "private2MiBRegions":large2,"private4MiBRegions":large4})
}

pub(crate) fn sample(profile: Option<&Path>, phase: &str) {
    let Some(profile) = profile else { return };
    if std::env::var_os("NDR_ALLOCATION_AUDIT").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return;
    }
    use windows_sys::Win32::System::{
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
        Threading::GetCurrentProcess,
    };
    let mut memory = PROCESS_MEMORY_COUNTERS_EX::default();
    memory.cb = std::mem::size_of_val(&memory) as u32;
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut memory as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
            memory.cb,
        ) != 0
    };
    let (live, blocks, calls) = (
        LIVE.load(Relaxed),
        BLOCKS.load(Relaxed),
        CALLS.load(Relaxed),
    );
    let native = if phase == "after-close"
        && std::env::var_os("NDR_ALLOCATION_AUDIT_NATIVE").as_deref()
            == Some(std::ffi::OsStr::new("1"))
    {
        native_memory()
    } else {
        serde_json::Value::Null
    };
    if let Ok(mut out) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(profile.join("allocation-audit.jsonl"))
    {
        let _ = writeln!(
            out,
            "{{\"phase\":\"{phase}\",\"live\":{live},\"blocks\":{blocks},\"calls\":{calls},\"private\":{},\"working_set\":{},\"memory_valid\":{ok},\"native\":{native},\"graceful\":{},\"forced\":{},\"retireFailed\":{},\"paintedFrames\":{},\"glFinished\":{},\"injectedEscapes\":{}}}",
            memory.PrivateUsage,
            memory.WorkingSetSize,
            GRACEFUL.load(Relaxed),
            FORCED.load(Relaxed),
            RETIRE_FAILED.load(Relaxed),
            PAINTED.load(Relaxed),
            GL_FINISHED.load(Relaxed),
            SETTINGS_ESCAPE_INJECTED.load(Relaxed)
        );
    }
}

/// A minimal real Glow window control for process-local allocation tests.
/// It is never constructed in normal builds or normal invocations.
pub(crate) struct MinimalRenderer {
    pub profile: std::path::PathBuf,
}
impl eframe::App for MinimalRenderer {
    fn update(&mut self, ctx: &eframe::egui::Context, _frame: &mut eframe::Frame) {
        eframe::egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("NDR isolated renderer control");
            for i in 0..24 {
                ui.label(format!("Static row {i:02} - test data"));
            }
        });
        direct_open(Some(&self.profile), true, ctx);
        renderer_probe(Some(&self.profile), ctx);
    }
}
pub(crate) fn minimal_renderer_requested(profile: Option<&Path>) -> bool {
    profile.is_some()
        && [
            "NDR_ALLOCATION_AUDIT",
            "NDR_ALLOCATION_AUDIT_REDRAW_ONLY",
            "NDR_ALLOCATION_AUDIT_MINIMAL",
        ]
        .iter()
        .all(|key| std::env::var_os(key).as_deref() == Some(std::ffi::OsStr::new("1")))
}
/// Control run: open real native preferences without UIA menu traversal.
/// The external harness closes only its own renderer with WM_CLOSE.
pub(crate) fn direct_open(profile: Option<&Path>, idle: bool, ctx: &eframe::egui::Context) -> bool {
    use std::{
        sync::{Mutex, OnceLock},
        time::{Duration, Instant},
    };
    struct Cycle {
        remaining: usize,
        issued: usize,
        next: Instant,
        redraw_only: bool,
        period: Duration,
        ack: bool,
    }
    static CYCLE: OnceLock<Mutex<Cycle>> = OnceLock::new();
    if profile.is_none() {
        return false;
    }
    let state = CYCLE.get_or_init(|| {
        let enabled =
            std::env::var_os("NDR_ALLOCATION_AUDIT").as_deref() == Some(std::ffi::OsStr::new("1"));
        let remaining = if enabled {
            std::env::var("NDR_ALLOCATION_AUDIT_CYCLES")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0)
                .min(1000)
        } else {
            0
        };
        let redraw_only = std::env::var_os("NDR_ALLOCATION_AUDIT_REDRAW_ONLY").as_deref()
            == Some(std::ffi::OsStr::new("1"));
        let period = Duration::from_millis(
            std::env::var("NDR_ALLOCATION_AUDIT_PERIOD_MS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(750)
                .clamp(250, 10_000),
        );
        let ack = std::env::var_os("NDR_ALLOCATION_AUDIT_ACK").as_deref()
            == Some(std::ffi::OsStr::new("1"));
        Mutex::new(Cycle {
            remaining,
            issued: 0,
            next: Instant::now() + Duration::from_secs(3),
            redraw_only,
            period,
            ack,
        })
    });
    let Ok(mut state) = state.lock() else {
        return false;
    };
    if state.remaining == 0 {
        return false;
    }
    ctx.request_repaint_after(Duration::from_millis(250));
    if !idle {
        return false;
    }
    if Instant::now() < state.next {
        return false;
    }
    // In the isolated audit, do not start the next child until the
    // harness has observed the prior child's exit and exact sample.
    // Otherwise a short zero-child interval can be missed by CIM.
    if state.ack && state.issued != 0 {
        let acknowledged = profile
            .and_then(|p| std::fs::read_to_string(p.join("allocation-audit-ack")).ok())
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if acknowledged < state.issued {
            return false;
        }
    }
    state.remaining -= 1;
    state.issued += 1;
    state.next = Instant::now() + state.period;
    if state.redraw_only {
        // Control: exercise the real main-window render path and sampling
        // cadence without creating or disabling a preferences child.
        sample(profile, "after-close");
        return false;
    }
    true
}
