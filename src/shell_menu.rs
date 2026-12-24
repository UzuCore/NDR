//! Native Explorer menus for explicitly selected filesystem items.
use std::{
    os::windows::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
    ptr,
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{FreeLibrary, HMODULE, HWND, LPARAM, LRESULT, POINT, WPARAM},
        System::{
            Com::{
                COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree,
                CoUninitialize,
            },
            LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
            Threading::GetCurrentThreadId,
        },
        UI::{
            Shell::{
                CMIC_MASK_PTINVOKE, CMINVOKECOMMANDINFOEX, Common::ITEMIDLIST, IContextMenu,
                IContextMenu2, IContextMenu3, ILClone, ILIsEqual, ILRemoveLastID, IShellFolder,
                SHBindToParent, SHParseDisplayName, SUBCLASSPROC,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{Interface, PCSTR, PCWSTR},
};

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}
fn prepare_paths(paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    if paths.is_empty() {
        return Err("Select at least one item for the Explorer menu".into());
    }
    if paths.len() > u32::MAX as usize {
        return Err("Too many selected items".into());
    }
    let mut result = Vec::with_capacity(paths.len());
    let mut parent: Option<PathBuf> = None;
    for path in paths {
        crate::native::validate_shell_path(path)?;
        let absolute = std::path::absolute(path).map_err(|e| e.to_string())?;
        let mut path = PathBuf::new();
        for component in absolute.components() {
            match component {
                Component::ParentDir => {
                    path.pop();
                }
                Component::CurDir => {}
                other => path.push(other.as_os_str()),
            }
        }
        if path.file_name().is_none() {
            // A drive root is a shell child of This PC, not a child of a
            // filesystem directory. Accept exactly one drive, never mix a
            // root PIDL with ordinary sibling items or an arbitrary UNC root.
            let mut parts = path.components();
            let drive_root = matches!(parts.next(), Some(Component::Prefix(p)) if
                matches!(p.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)))
                && matches!(parts.next(), Some(Component::RootDir))
                && parts.next().is_none();
            if paths.len() == 1 && drive_root {
                return Ok(vec![path]);
            }
            return Err("Select an item inside a filesystem folder or one drive".into());
        }
        std::fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let folder = path
            .parent()
            .ok_or("The selected item has no containing folder")?;
        if let Some(parent) = &parent {
            // Case-folding can merge two distinct directories in a
            // case-sensitive NTFS folder. For alternate spellings only,
            // require the filesystem to resolve both to the same path.
            if parent != folder && !same_resolved_parent(parent, folder) {
                return Err("Explorer menu items must share one containing folder".into());
            }
        } else {
            parent = Some(folder.to_path_buf());
        }
        result.push(path);
    }
    Ok(result)
}
fn same_resolved_parent(left: &Path, right: &Path) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}
fn validate_owner_identity(
    owner_pid: u32,
    owner_thread: u32,
    current_pid: u32,
    current_thread: u32,
) -> Result<(), String> {
    if owner_pid == 0 || owner_pid != current_pid {
        return Err("The foreground window does not belong to this NDR process".into());
    }
    if owner_thread == 0 || owner_thread != current_thread {
        return Err("The Explorer menu must run on the foreground window's UI thread".into());
    }
    Ok(())
}
pub(crate) fn owned_foreground() -> Result<HWND, String> {
    let owner = unsafe { GetForegroundWindow() };
    if owner.is_invalid() {
        return Err("There is no foreground owner window".into());
    }
    validate_owner(owner)?;
    Ok(owner)
}
fn validate_owner(owner: HWND) -> Result<(), String> {
    let mut pid = 0;
    let thread = unsafe { GetWindowThreadProcessId(owner, Some(&mut pid)) };
    validate_owner_identity(pid, thread, std::process::id(), unsafe {
        GetCurrentThreadId()
    })
}
struct Apartment;
impl Apartment {
    fn enter() -> Result<Self, String> {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }
            .ok()
            .map_err(|e| format!("Shell COM initialization: {e}"))?;
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}
struct Pidl(*mut ITEMIDLIST);
impl Pidl {
    fn parse(path: &Path) -> Result<Self, String> {
        let name = wide(path);
        let mut pidl = Self(ptr::null_mut());
        unsafe { SHParseDisplayName(PCWSTR(name.as_ptr()), None, &mut pidl.0, 0, None) }
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if pidl.0.is_null() {
            return Err("The shell returned an empty item identifier".into());
        }
        Ok(pidl)
    }
    fn parent(&self) -> Result<Self, String> {
        let parent = Self(unsafe { ILClone(self.0) });
        if parent.0.is_null() || !unsafe { ILRemoveLastID(Some(parent.0)) }.as_bool() {
            return Err("The shell item has no valid parent identifier".into());
        }
        Ok(parent)
    }
}
impl Drop for Pidl {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CoTaskMemFree(Some(self.0.cast()));
            }
        }
    }
}
struct Popup(HMENU);
impl Popup {
    fn create() -> Result<Self, String> {
        unsafe { CreatePopupMenu() }
            .map(Self)
            .map_err(|e| e.to_string())
    }
}
impl Drop for Popup {
    fn drop(&mut self) {
        let _ = unsafe { DestroyMenu(self.0) };
    }
}
struct HookState {
    api: Rc<SubclassApi>,
    menu3: Option<IContextMenu3>,
    menu2: Option<IContextMenu2>,
    #[cfg(test)]
    forwarded: std::cell::Cell<u32>,
}
type SetSubclass =
    unsafe extern "system" fn(HWND, SUBCLASSPROC, usize, usize) -> windows::core::BOOL;
type RemoveSubclass = unsafe extern "system" fn(HWND, SUBCLASSPROC, usize) -> windows::core::BOOL;
type GetSubclass =
    unsafe extern "system" fn(HWND, SUBCLASSPROC, usize, *mut usize) -> windows::core::BOOL;
type DefaultSubclass = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;
struct Library(HMODULE);
impl Drop for Library {
    fn drop(&mut self) {
        let _ = unsafe { FreeLibrary(self.0) };
    }
}
struct SubclassApi {
    _library: Library,
    set: SetSubclass,
    remove: RemoveSubclass,
    get: GetSubclass,
    default: DefaultSubclass,
}
impl SubclassApi {
    fn load() -> Result<Self, String> {
        let library = Library(
            unsafe {
                LoadLibraryExW(
                    windows::core::w!("comctl32.dll"),
                    None,
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            }
            .map_err(|e| e.to_string())?,
        );
        let resolve = |name: &'static [u8], ordinal: usize| {
            unsafe { GetProcAddress(library.0, PCSTR(name.as_ptr())) }
                .or_else(|| unsafe { GetProcAddress(library.0, PCSTR(ordinal as *const u8)) })
                .ok_or_else(|| {
                    format!(
                        "Required Explorer menu subclass API unavailable: {}",
                        String::from_utf8_lossy(&name[..name.len() - 1])
                    )
                })
        };
        // Old common-controls versions expose GetWindowSubclass by ordinal only.
        let set = unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, SetSubclass>(resolve(
                b"SetWindowSubclass\0",
                410,
            )?)
        };
        let get = unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, GetSubclass>(resolve(
                b"GetWindowSubclass\0",
                411,
            )?)
        };
        let remove = unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, RemoveSubclass>(resolve(
                b"RemoveWindowSubclass\0",
                412,
            )?)
        };
        let default = unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, DefaultSubclass>(resolve(
                b"DefSubclassProc\0",
                413,
            )?)
        };
        Ok(Self {
            _library: library,
            set,
            remove,
            get,
            default,
        })
    }
}
struct MenuHook {
    owner: HWND,
    id: usize,
    state: Option<Box<HookState>>,
}
impl MenuHook {
    fn install(owner: HWND, menu: &IContextMenu) -> Result<Self, String> {
        let state = Box::new(HookState {
            api: Rc::new(SubclassApi::load()?),
            menu3: menu.cast().ok(),
            menu2: menu.cast().ok(),
            #[cfg(test)]
            forwarded: std::cell::Cell::new(0),
        });
        let id = (&*state as *const HookState) as usize;
        if !unsafe { (state.api.set)(owner, Some(menu_window_proc), id, id) }.as_bool() {
            return Err("Could not install shell-extension menu message handling".into());
        }
        Ok(Self {
            owner,
            id,
            state: Some(state),
        })
    }
}
impl Drop for MenuHook {
    fn drop(&mut self) {
        if validate_owner(self.owner).is_err() {
            return;
        }
        let Some(state) = self.state.as_ref() else {
            return;
        };
        let _ = unsafe { (state.api.remove)(self.owner, Some(menu_window_proc), self.id) };
        let mut remaining = 0;
        // Avoid freeing callback data if a shell extension prevented subclass removal.
        if unsafe { (state.api.get)(self.owner, Some(menu_window_proc), self.id, &mut remaining) }
            .as_bool()
            && remaining == self.id
            && let Some(state) = self.state.take()
        {
            let _ = Box::leak(state);
        }
    }
}
unsafe extern "system" fn menu_window_proc(
    owner: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    let state = unsafe { &*(data as *const HookState) };
    if message == WM_NCDESTROY {
        let _ = unsafe { (state.api.remove)(owner, Some(menu_window_proc), id) };
    } else if matches!(
        message,
        WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR
    ) && (!matches!(message, WM_DRAWITEM | WM_MEASUREITEM) || wparam.0 == 0)
    {
        if let Some(menu) = &state.menu3 {
            let mut result = LRESULT(0);
            #[cfg(test)]
            state.forwarded.set(state.forwarded.get() + 1);
            if unsafe { menu.HandleMenuMsg2(message, wparam, lparam, Some(&mut result)) }.is_ok() {
                return result;
            }
        } else if let Some(menu) = &state.menu2 {
            #[cfg(test)]
            state.forwarded.set(state.forwarded.get() + 1);
            if unsafe { menu.HandleMenuMsg(message, wparam, lparam) }.is_ok() {
                return LRESULT(isize::from(matches!(message, WM_DRAWITEM | WM_MEASUREITEM)));
            }
        }
    }
    unsafe { (state.api.default)(owner, message, wparam, lparam) }
}
struct ShellSelection {
    menu: IContextMenu,
    _folder: IShellFolder,
    _pidls: Vec<Pidl>,
}
impl ShellSelection {
    fn bind(owner: HWND, paths: &[PathBuf]) -> Result<Self, String> {
        let mut pidls = Vec::with_capacity(paths.len());
        let mut folder = None;
        let mut parent_id: Option<Pidl> = None;
        let mut children = Vec::with_capacity(paths.len());
        for path in paths {
            let pidl = Pidl::parse(path)?;
            let actual_parent = pidl.parent()?;
            if let Some(first) = &parent_id {
                if !unsafe { ILIsEqual(first.0, actual_parent.0) }.as_bool() {
                    return Err("Explorer menu items resolved to different shell parents".into());
                }
            } else {
                parent_id = Some(actual_parent);
            }
            let mut child = ptr::null_mut();
            let parent: IShellFolder =
                unsafe { SHBindToParent(pidl.0, Some(&mut child)) }.map_err(|e| e.to_string())?;
            if child.is_null() {
                return Err("The selected item has no child shell identifier".into());
            }
            if folder.is_none() {
                folder = Some(parent);
            }
            children.push(child.cast_const());
            pidls.push(pidl);
        }
        let folder = folder.ok_or("Select at least one shell item")?;
        let menu = unsafe { folder.GetUIObjectOf::<IContextMenu>(owner, &children, None) }
            .map_err(|e| e.to_string())?;
        Ok(Self {
            _pidls: pidls,
            _folder: folder,
            menu,
        })
    }
    fn popup(&self) -> Result<Popup, String> {
        let popup = Popup::create()?;
        unsafe { self.menu.QueryContextMenu(popup.0, 0, 1, 0x7fff, 0) }
            .ok()
            .map_err(|e| e.to_string())?;
        Ok(popup)
    }
}

/// Show an Explorer menu on the current NDR foreground/UI thread; cancellation is success.
/// A selected shell command is invoked only after the native menu returns its command identifier.
pub fn show(paths: &[PathBuf]) -> Result<(), String> {
    let paths = prepare_paths(paths)?;
    let owner = owned_foreground()?;
    let _apartment = Apartment::enter()?;
    let selection = ShellSelection::bind(owner, &paths)?;
    let popup = selection.popup()?;
    let hook = MenuHook::install(owner, &selection.menu)?;
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }.map_err(|e| e.to_string())?;
    if owned_foreground()? != owner {
        return Err("The foreground owner changed while preparing the shell menu".into());
    }
    let command = unsafe {
        TrackPopupMenuEx(
            popup.0,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
            point.x,
            point.y,
            owner,
            None,
        )
    }
    .0 as u32;
    if validate_owner(owner).is_ok() {
        let _ = unsafe { PostMessageW(Some(owner), WM_NULL, WPARAM(0), LPARAM(0)) };
    }
    drop(hook);
    if command == 0 {
        return Ok(());
    }
    if !(1..=0x7fff).contains(&command) {
        return Err("The shell returned an invalid menu command".into());
    }
    validate_owner(owner)?;
    let ordinal = (command - 1) as usize;
    let invoke = CMINVOKECOMMANDINFOEX {
        cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
        fMask: 0x4000 | CMIC_MASK_PTINVOKE,
        hwnd: owner,
        lpVerb: PCSTR(ordinal as *const u8),
        lpVerbW: PCWSTR(ordinal as *const u16),
        nShow: SW_SHOWNORMAL.0,
        ptInvoke: point,
        ..Default::default()
    };
    unsafe {
        selection
            .menu
            .InvokeCommand((&invoke as *const CMINVOKECOMMANDINFOEX).cast())
    }
    .map_err(|e| e.to_string())
}

/// Original miPropertiesClick -> FUN_00458da8: gets an IContextMenu for items in one folder and invokes the "properties" verb (multi-file properties window).
pub fn properties(paths: &[PathBuf]) -> Result<(), String> {
    let owner = owned_foreground()?;
    let paths = prepare_paths(paths)?;
    let _apartment = Apartment::enter()?;
    let selection = ShellSelection::bind(owner, &paths)?;
    let _popup = selection.popup()?;
    // A shell extension may pump messages while preparing its menu.
    // Do not launch a property sheet for a superseded foreground window.
    if owned_foreground()? != owner {
        return Err("The foreground owner changed while preparing properties".into());
    }
    let invoke = CMINVOKECOMMANDINFOEX {
        cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
        fMask: 0x4000,
        hwnd: owner,
        lpVerb: PCSTR(c"properties".as_ptr().cast()),
        lpVerbW: windows::core::w!("properties"),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        selection
            .menu
            .InvokeCommand((&invoke as *const CMINVOKECOMMANDINFOEX).cast())
    }
    .map_err(|e| e.to_string())
}

/// egui-winit replaces clipboard chords with unmodified Copy/Cut/Paste
/// events and drops paste when clipboard text is empty. Keep the modifier
/// state at WM_KEYDOWN, not the state when the next egui frame is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardKeyKind {
    Copy,
    Cut,
    Paste,
}
#[derive(Clone, Copy, Debug)]
pub struct ClipboardKeyPress {
    pub kind: ClipboardKeyKind,
    pub vk: u16,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}
static CLIPBOARD_KEYS: std::sync::Mutex<Vec<ClipboardKeyPress>> = std::sync::Mutex::new(Vec::new());

/// Only explicit Alt chords on NDR's own window, not a global keyboard
/// hook. Capture the Win32 event before the framework translates it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeAltKey {
    pub vk: u16,
    pub shift: bool,
}
static ALT_KEYS: std::sync::Mutex<Vec<NativeAltKey>> = std::sync::Mutex::new(Vec::new());
static ALT_LAST: std::sync::Mutex<Option<(NativeAltKey, Instant)>> = std::sync::Mutex::new(None);
static ALT_Q_WATCH: AtomicBool = AtomicBool::new(false);

fn remember_alt_key(chord: NativeAltKey) {
    let now = Instant::now();
    let mut last = ALT_LAST.lock().unwrap_or_else(|e| e.into_inner());
    // The Alt-key watcher and the window subclass can both observe the same
    // press when Windows delivers it normally. Deduplicate only observations
    // close in time, so two deliberate rapid presses are both delivered.
    if last.as_ref().is_some_and(|(previous, at)| {
        *previous == chord && now.duration_since(*at) < Duration::from_millis(80)
    }) {
        return;
    }
    *last = Some((chord, now));
    drop(last);
    let mut keys = ALT_KEYS.lock().unwrap_or_else(|e| e.into_inner());
    if keys.len() < 64 {
        keys.push(chord);
    }
}

/// Windows can swallow Alt+Q in a global hotkey before the window receives
/// WM_SYSKEYDOWN for Q. The Alt press itself still reaches our subclass, so
/// briefly sample the physical key state while NDR is foreground. This also
/// covers IME keys that are delivered as VK_PROCESSKEY or not delivered at
/// all. The existing window subclass remains the normal path.
fn watch_alt_q(hwnd: HWND, q_held_at_alt_press: bool) {
    if ALT_Q_WATCH
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let target = hwnd.0 as isize;
    let spawned = std::thread::Builder::new()
        .name("ndr-alt-q-watch".into())
        .spawn(move || {
            use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
                GetAsyncKeyState, VK_CONTROL, VK_MENU, VK_SHIFT,
            };
            let down = |vk: i32| unsafe { GetAsyncKeyState(vk) } < 0;
            let deadline = Instant::now() + Duration::from_millis(1200);
            // Only a Q press edge after Alt went down counts. If Q was already
            // held when Alt was pressed, it must be released and pressed again.
            let mut q_was_down = q_held_at_alt_press;
            while Instant::now() < deadline {
                if !down(VK_MENU as i32) {
                    break;
                }
                let foreground = unsafe { GetForegroundWindow() };
                if foreground.0 as isize != target {
                    break;
                }
                let q_down = down(b'Q' as i32);
                if q_down && !q_was_down {
                    if !down(VK_CONTROL as i32) && !down(VK_SHIFT as i32) {
                        remember_alt_key(NativeAltKey {
                            vk: b'Q' as u16,
                            shift: false,
                        });
                        unsafe {
                            windows_sys::Win32::Graphics::Gdi::InvalidateRect(
                                foreground.0,
                                std::ptr::null(),
                                0,
                            );
                        }
                    }
                    break;
                }
                q_was_down = q_down;
                std::thread::sleep(Duration::from_millis(8));
            }
            ALT_Q_WATCH.store(false, Ordering::Release);
        });
    if spawned.is_err() {
        ALT_Q_WATCH.store(false, Ordering::Release);
    }
}

fn capture_alt_key(
    message: u32,
    vk: usize,
    lparam: isize,
    ctrl: bool,
    shift: bool,
    alt: bool,
) -> Option<NativeAltKey> {
    // Bit 29 is the documented WM_SYSKEYDOWN Alt-context flag. The
    // framework can report Alt released or an IME Process key later.
    if ctrl || !(alt || (message == WM_SYSKEYDOWN && (lparam as usize) & (1 << 29) != 0)) {
        return None;
    }
    let vk = if vk == 0xe5 {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MAPVK_VSC_TO_VK_EX, MapVirtualKeyW};
        let scan = ((lparam as usize >> 16) & 0xff) as u32;
        if scan == 0 {
            return None;
        }
        (unsafe { MapVirtualKeyW(scan, MAPVK_VSC_TO_VK_EX) }) as usize
    } else {
        vk
    };
    // Leave OS Alt+Tab/F4/Esc, system menu and keypad handling alone.
    if !matches!(vk,0x30..=0x39|0x41..=0x5a|0x70..=0x72|0x74..=0x7b|0x0d|0x21..=0x28|0xba..=0xc0|0xdb..=0xde)
    {
        return None;
    }
    Some(NativeAltKey {
        vk: vk as u16,
        shift,
    })
}

pub fn take_native_alt_keys() -> Vec<NativeAltKey> {
    std::mem::take(&mut *ALT_KEYS.lock().unwrap_or_else(|e| e.into_inner()))
}
static PASTE_DEFAULT: std::sync::OnceLock<DefaultSubclass> = std::sync::OnceLock::new();
/// The "Num *", "Num +", "Num -", "Num /", "Num 0-9" and "Num ." keys of the original shortcut table. egui has no numpad keys (Num * has no event at all,
/// the rest share names with ordinary keys), so the subclass records (virtual key, Ctrl, Shift, Alt) (take_numpad_keys).
static NUMPAD_KEYS: std::sync::Mutex<Vec<(u16, bool, bool, bool)>> =
    std::sync::Mutex::new(Vec::new());
unsafe extern "system" fn paste_key_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if message == WM_KEYDOWN || message == WM_SYSKEYDOWN {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            GetKeyState, VK_CONTROL, VK_DELETE, VK_INSERT, VK_MENU, VK_SHIFT,
        };
        let down = |key: u16| unsafe { GetKeyState(key as i32) } < 0;
        let (ctrl, shift, alt) = (down(VK_CONTROL), down(VK_SHIFT), down(VK_MENU));
        let key = wparam.0;
        if message == WM_SYSKEYDOWN && key == 0x12 {
            let q_held = unsafe {
                windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(b'Q' as i32)
            } < 0;
            watch_alt_q(hwnd, q_held);
        }
        if let Some(chord) = capture_alt_key(message, key, lparam.0, ctrl, shift, alt) {
            remember_alt_key(chord);
            // An IME-consumed key may never wake the egui event loop.
            // Invalidation schedules a regular WM_PAINT/redraw without
            // activating a window or injecting another key.
            unsafe {
                windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd.0, std::ptr::null(), 0);
            }
        }
        // Mirror egui-winit's cut -> copy -> paste classification.
        let kind = if ctrl && key == b'X' as usize || shift && key == VK_DELETE as usize {
            Some(ClipboardKeyKind::Cut)
        } else if ctrl && (key == b'C' as usize || key == VK_INSERT as usize) {
            Some(ClipboardKeyKind::Copy)
        } else if ctrl && key == b'V' as usize || shift && key == VK_INSERT as usize {
            Some(ClipboardKeyKind::Paste)
        } else {
            None
        };
        if let Some(kind) = kind {
            let mut keys = CLIPBOARD_KEYS.lock().unwrap_or_else(|e| e.into_inner());
            if keys.len() < 128 {
                keys.push(ClipboardKeyPress {
                    kind,
                    vk: key as u16,
                    ctrl,
                    shift,
                    alt,
                });
            }
        }
        // The original list also opens the right-click menu with the Apps key (VK_APPS, WM_CONTEXTMENU at -1, -1) (FUN_00484e8c). egui has no such key.
        if message == WM_KEYDOWN && key == 0x5d {
            CONTEXT_KEYS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if (0x60..=0x6f).contains(&key) && key != 0x6c {
            NUMPAD_KEYS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((key as u16, ctrl, shift, alt));
        }
    }
    if message == WM_KILLFOCUS || message == WM_NCDESTROY {
        ALT_KEYS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
    match PASTE_DEFAULT.get() {
        Some(default) => unsafe { default(hwnd, message, wparam, lparam) },
        None => LRESULT(0),
    }
}
/// Installs the paste key subclass on the main window (once). comctl32 keeps it until the program ends.
pub fn install_paste_key_hook(hwnd: isize) -> Result<(), String> {
    let api = SubclassApi::load()?;
    let _ = PASTE_DEFAULT.set(api.default);
    let installed = unsafe {
        (api.set)(
            HWND(hwnd as *mut core::ffi::c_void),
            Some(paste_key_proc),
            0x4E44_4950,
            0,
        )
    };
    // Keep the DLL loaded once the default proc has been stored, even
    // if this HWND failed. Subsequent windows can retry installation.
    std::mem::forget(api);
    if installed.as_bool() {
        Ok(())
    } else {
        Err("SetWindowSubclass failed".into())
    }
}
// Only the isolated, non-taskbar rendering probe uses this subclass.
// winit rewrites the entire extended style on flag changes and calls
// ShowWindow(SW_SHOW) on later transitions, so a one-time NOACTIVATE
// assignment in the creation callback is not sufficient.
const SMOKE_NO_ACTIVATE_ID: usize = 0x4E44_534D;
static SMOKE_DEFAULT: std::sync::OnceLock<DefaultSubclass> = std::sync::OnceLock::new();
static SMOKE_REMOVE: std::sync::OnceLock<RemoveSubclass> = std::sync::OnceLock::new();
static SMOKE_FOREGROUND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

unsafe extern "system" fn smoke_no_activate_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;
    match message {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_STYLECHANGING if wparam.0 as i32 == wm::GWL_EXSTYLE && lparam.0 != 0 => {
            // The system supplies a writable STYLESTRUCT for this synchronous
            // message. Preserve every requested bit except NOACTIVATE.
            unsafe {
                (*(lparam.0 as *mut wm::STYLESTRUCT)).styleNew |= wm::WS_EX_NOACTIVATE;
            }
        }
        WM_WINDOWPOSCHANGING if lparam.0 != 0 => unsafe {
            (*(lparam.0 as *mut wm::WINDOWPOS)).flags |= wm::SWP_NOACTIVATE;
        },
        WM_NCDESTROY => {
            if let Some(remove) = SMOKE_REMOVE.get() {
                let _ = unsafe { remove(hwnd, Some(smoke_no_activate_proc), id) };
            }
        }
        _ => {}
    }
    let result = match SMOKE_DEFAULT.get() {
        Some(default) => unsafe { default(hwnd, message, wparam, lparam) },
        None => LRESULT(0),
    };
    // Latch transient foreground acquisition during startup as well as
    // during frames. Do not steal focus back or hide a failed probe.
    if matches!(message, WM_ACTIVATE | WM_SHOWWINDOW | WM_WINDOWPOSCHANGED)
        && crate::native::is_foreground(hwnd.0 as isize)
    {
        SMOKE_FOREGROUND.store(hwnd.0 as isize, std::sync::atomic::Ordering::Relaxed);
    }
    result
}

pub fn install_smoke_no_activate(hwnd: isize) -> Result<(), String> {
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;
    let window = HWND(hwnd as *mut core::ffi::c_void);
    if hwnd == 0
        || unsafe { GetWindowThreadProcessId(window, None) } != unsafe { GetCurrentThreadId() }
    {
        return Err("Smoke window must belong to this UI thread".into());
    }
    let api = SubclassApi::load()?;
    let _ = SMOKE_DEFAULT.set(api.default);
    let _ = SMOKE_REMOVE.set(api.remove);
    let installed = unsafe {
        (api.set)(
            window,
            Some(smoke_no_activate_proc),
            SMOKE_NO_ACTIVATE_ID,
            0,
        )
    };
    // As with the keyboard subclass, keep the DLL loaded for callback
    // lifetime. No heap pointer or borrowed application state is retained.
    std::mem::forget(api);
    if !installed.as_bool() {
        return Err("Could not install smoke activation guard".into());
    }
    let _ = SMOKE_FOREGROUND.compare_exchange(
        hwnd,
        0,
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
    );
    unsafe {
        let style = wm::GetWindowLongPtrW(window.0, wm::GWL_EXSTYLE);
        wm::SetWindowLongPtrW(
            window.0,
            wm::GWL_EXSTYLE,
            style | wm::WS_EX_NOACTIVATE as isize,
        );
    }
    if unsafe { wm::GetWindowLongPtrW(window.0, wm::GWL_EXSTYLE) } & wm::WS_EX_NOACTIVATE as isize
        == 0
    {
        return Err("Could not set the smoke window non-activating style".into());
    }
    if crate::native::is_foreground(hwnd) {
        SMOKE_FOREGROUND.store(hwnd, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(())
}

pub fn smoke_foreground_seen(hwnd: isize) -> bool {
    hwnd != 0 && SMOKE_FOREGROUND.load(std::sync::atomic::Ordering::Relaxed) == hwnd
}

/// Apps key (VK_APPS) press count (take_context_keys).
static CONTEXT_KEYS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Apps key presses since the last call.
pub fn take_context_keys() -> u32 {
    CONTEXT_KEYS.swap(0, std::sync::atomic::Ordering::Relaxed)
}

/// Clipboard chords captured for the current frame.
pub fn take_clipboard_keys() -> Vec<ClipboardKeyPress> {
    std::mem::take(&mut *CLIPBOARD_KEYS.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Numpad keys pressed since the last call (virtual key, Ctrl, Shift, Alt).
pub fn take_numpad_keys() -> Vec<(u16, bool, bool, bool)> {
    std::mem::take(&mut *NUMPAD_KEYS.lock().unwrap_or_else(|e| e.into_inner()))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sandbox() -> PathBuf {
        let path = std::env::temp_dir().join(format!("ndr-shell-menu-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }
    #[test]
    fn empty_and_embedded_nul_are_rejected_before_shell_access() {
        assert!(prepare_paths(&[]).is_err());
        assert!(prepare_paths(&[PathBuf::from("C:\\bad\0name")]).is_err());
    }
    #[test]
    fn cross_parent_paths_are_rejected_and_unicode_siblings_work() {
        let root = sandbox();
        let other = root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let first = root.join("문서 one.txt");
        let second = root.join("two.txt");
        let third = other.join("three.txt");
        for path in [&first, &second, &third] {
            std::fs::write(path, "owned fixture").unwrap();
        }
        assert_eq!(prepare_paths(&[first.clone(), second]).unwrap().len(), 2);
        assert!(prepare_paths(&[first, third]).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn batch371_single_drive_root_has_a_shell_namespace_parent() {
        let root = PathBuf::from(r"C:\");
        assert_eq!(
            prepare_paths(std::slice::from_ref(&root)).unwrap(),
            vec![root.clone()]
        );
        assert!(prepare_paths(&[root.clone(), root]).is_err());
        assert!(prepare_paths(&[PathBuf::from(r"\\invalid\share\")]).is_err());
    }
    #[test]
    #[ignore = "Real drive shell menu construction only; does not show or invoke commands"]
    fn batch371_real_drive_context_menu_construction() {
        let _apartment = Apartment::enter().unwrap();
        let owner = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                windows::core::w!("STATIC"),
                windows::core::w!("NDR drive shell-menu fixture"),
                WS_POPUP,
                0,
                0,
                100,
                100,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        let roots = crate::native::ready_drives();
        let targets: Vec<_> = roots
            .into_iter()
            .filter(|p| {
                let name = p.to_string_lossy().to_ascii_uppercase();
                name == "C:\\" || name == "F:\\" || name == "N:\\"
            })
            .collect();
        assert!(!targets.is_empty());
        for root in targets {
            let paths = prepare_paths(std::slice::from_ref(&root)).unwrap();
            let selection = ShellSelection::bind(owner, &paths).unwrap();
            let popup = selection.popup().unwrap();
            let count = unsafe { GetMenuItemCount(Some(popup.0)) };
            assert!(count > 0, "No shell commands for {root:?}");
            println!("DRIVE_MENU {root:?} entries={count}");
        }
        let _ = unsafe { DestroyWindow(owner) };
    }
    #[test]
    fn foreign_process_and_foreign_ui_thread_are_rejected() {
        assert!(validate_owner_identity(7, 9, 7, 9).is_ok());
        assert!(validate_owner_identity(8, 9, 7, 9).is_err());
        assert!(validate_owner_identity(7, 10, 7, 9).is_err());
    }
    #[test]
    fn alt_q_watcher_and_subclass_share_one_press() {
        take_native_alt_keys();
        let chord = NativeAltKey {
            vk: b'Q' as u16,
            shift: false,
        };
        remember_alt_key(chord);
        remember_alt_key(chord);
        assert_eq!(take_native_alt_keys(), vec![chord]);
    }
    #[test]
    #[ignore = "Constructs an Explorer menu for an owned fixture; invokes no commands and shows no popup"]
    fn owned_fixture_native_menu_construction() {
        struct Window(HWND);
        impl Drop for Window {
            fn drop(&mut self) {
                let _ = unsafe { DestroyWindow(self.0) };
            }
        }
        let root = sandbox();
        let path = root.join("owned menu 문서.txt");
        std::fs::write(&path, "owned menu fixture").unwrap();
        let second = root.join("second.txt");
        std::fs::write(&second, "second owned fixture").unwrap();
        let _apartment = Apartment::enter().unwrap();
        let owner = Window(
            unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    windows::core::w!("STATIC"),
                    windows::core::w!("NDR owned shell-menu fixture"),
                    WS_POPUP,
                    0,
                    0,
                    100,
                    100,
                    None,
                    None,
                    None,
                    None,
                )
            }
            .unwrap(),
        );
        let other = root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let third = other.join("different-parent.txt");
        std::fs::write(&third, "owned different parent").unwrap();
        assert!(
            ShellSelection::bind(owner.0, &[path.clone(), third]).is_err(),
            "a child from another shell folder cannot be used with the first parent"
        );
        let paths = prepare_paths(&[path, second]).unwrap();
        let selection = ShellSelection::bind(owner.0, &paths).unwrap();
        let popup = selection.popup().unwrap();
        let hook = MenuHook::install(owner.0, &selection.menu).unwrap();
        let count = unsafe { GetMenuItemCount(Some(popup.0)) };
        assert!(count > 0, "Explorer returned no menu entries");
        let state = hook.state.as_ref().unwrap();
        let supports_forwarding = state.menu3.is_some() || state.menu2.is_some();
        let _ = unsafe {
            SendMessageW(
                owner.0,
                WM_INITMENUPOPUP,
                Some(WPARAM(popup.0.0 as usize)),
                Some(LPARAM(0)),
            )
        };
        if supports_forwarding {
            assert!(
                state.forwarded.get() > 0,
                "Shell extension menu message was not forwarded"
            );
        }
        let api = state.api.clone();
        let subclass_id = hook.id;
        println!(
            "Constructed Explorer menu with {count} root entries for an owned Unicode file; no command invoked"
        );
        drop(hook);
        let mut data = 0;
        assert!(
            !unsafe { (api.get)(owner.0, Some(menu_window_proc), subclass_id, &mut data) }
                .as_bool(),
            "Shell menu subclass was not removed"
        );
        drop(popup);
        drop(selection);
        drop(owner);
        std::fs::remove_dir_all(root).unwrap();
    }
}
