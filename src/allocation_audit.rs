//! Opt-in diagnostics: distinguish retained Rust allocations from native heap
//! reservations and Windows/graphics/accessibility allocations. Only isolated
//! test profiles with NDR_ALLOCATION_AUDIT=1 produce a log; no content is logged.
use std::{alloc::{GlobalAlloc, Layout, System}, io::Write, path::Path, sync::atomic::{AtomicUsize, Ordering::Relaxed}};

struct Accounting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static BLOCKS: AtomicUsize = AtomicUsize::new(0);
static CALLS: AtomicUsize = AtomicUsize::new(0);
#[global_allocator]
static ALLOCATOR: Accounting = Accounting;

// SAFETY: all allocation operations and their layouts are forwarded unchanged
// to System. Counters describe successful requests, not reserved heap pages.
unsafe impl GlobalAlloc for Accounting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() { LIVE.fetch_add(layout.size(), Relaxed); BLOCKS.fetch_add(1, Relaxed); CALLS.fetch_add(1, Relaxed); }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() { LIVE.fetch_add(layout.size(), Relaxed); BLOCKS.fetch_add(1, Relaxed); CALLS.fetch_add(1, Relaxed); }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed); BLOCKS.fetch_sub(1, Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, size) };
        if !p.is_null() { LIVE.fetch_add(size, Relaxed); LIVE.fetch_sub(layout.size(), Relaxed); CALLS.fetch_add(1, Relaxed); }
        p
    }
}

pub(crate) fn sample(profile: Option<&Path>, phase: &str) {
    let Some(profile) = profile else { return };
    if std::env::var_os("NDR_ALLOCATION_AUDIT").as_deref() != Some(std::ffi::OsStr::new("1")) { return; }
    use windows_sys::Win32::System::{ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX}, Threading::GetCurrentProcess};
    let mut memory = PROCESS_MEMORY_COUNTERS_EX::default();
    memory.cb = std::mem::size_of_val(&memory) as u32;
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), (&mut memory as *mut PROCESS_MEMORY_COUNTERS_EX).cast(), memory.cb) != 0 };
    let (live, blocks, calls) = (LIVE.load(Relaxed), BLOCKS.load(Relaxed), CALLS.load(Relaxed));
    if let Ok(mut out) = std::fs::OpenOptions::new().create(true).append(true).open(profile.join("allocation-audit.jsonl")) {
        let _ = writeln!(out, "{{\"phase\":\"{phase}\",\"live\":{live},\"blocks\":{blocks},\"calls\":{calls},\"private\":{},\"working_set\":{},\"memory_valid\":{ok}}}", memory.PrivateUsage, memory.WorkingSetSize);
    }
}

/// Control run: open real native preferences without UIA menu traversal.
/// The external harness closes only its own renderer with WM_CLOSE.
pub(crate) fn direct_open(profile: Option<&Path>, idle: bool, ctx: &eframe::egui::Context) -> bool {
    use std::{sync::{Mutex, OnceLock}, time::{Duration, Instant}};
    struct Cycle { remaining: usize, next: Instant }
    static CYCLE: OnceLock<Mutex<Cycle>> = OnceLock::new();
    if profile.is_none() { return false; }
    let state = CYCLE.get_or_init(|| {
        let enabled = std::env::var_os("NDR_ALLOCATION_AUDIT").as_deref() == Some(std::ffi::OsStr::new("1"));
        let remaining = if enabled { std::env::var("NDR_ALLOCATION_AUDIT_CYCLES").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(0).min(1000) } else { 0 };
        Mutex::new(Cycle { remaining, next: Instant::now()+Duration::from_secs(3) })
    });
    let Ok(mut state) = state.lock() else { return false };
    if state.remaining == 0 { return false; }
    ctx.request_repaint_after(Duration::from_millis(250));
    if !idle { state.next = Instant::now()+Duration::from_millis(750); return false; }
    if Instant::now() < state.next { return false; }
    state.remaining -= 1;
    state.next = Instant::now()+Duration::from_millis(750);
    true
}
