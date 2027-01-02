//! # RustKit ViewHost (Linux)
//!
//! Linux-specific window hosting layer for the RustKit browser engine.
//! Provides platform-native windowing without external frameworks like tao/wry.
//!
//! ## Platform Support
//!
//! - **Linux**: X11 (initial), Wayland (planned)
//!
//! ## Design Goals
//!
//! 1. **Multi-view support**: Each view has isolated state, no global singletons
//! 2. **Resize correctness**: Platform resize events trigger surface resize immediately
//! 3. **DPI awareness**: Per-monitor DPI scaling
//! 4. **Focus management**: Proper focus chain for keyboard events
//! 5. **Input handling**: Platform messages translated to cross-platform events

// Allow Arc with non-Send/Sync types - intentional for native handle handling
#![allow(clippy::arc_with_non_send_sync)]

// Platform-specific modules
pub mod linux;

pub mod accessibility;
pub mod chord_wait;
#[cfg(any(target_os = "macos", test))]
mod dead_key;
pub mod input_queue;
pub mod x11_input;
#[cfg(all(unix, not(target_os = "macos")))]
pub use linux::shape_supported as x11_shape_supported;
pub mod region;
pub mod cursor;
pub use cursor::x11_cursor_shape;

// Platform-agnostic trait seam (ported from the reference tree in the wave-4
// engine adoption; this is the one-engine Phase-2 shape). On this platform
// WindowHandle is `()` — the native path drives the CONCRETE X11 API
// (create_view(parent: u64, ..)), and the trait exists so the shared engine
// compiles and the non-view operations delegate.
mod traits;
pub use traits::{ViewHostTrait, WindowHandle};

#[cfg(target_os = "macos")]
pub use macos::MacOSViewHost;
#[cfg(target_os = "macos")]
pub use macos::{
    begin_key_equivalent, claim_key_equivalent, drain_pending_clicks, drain_pending_keys, drain_pending_scrolls, finish_key_equivalent, is_reserved_chord,
    set_view_cursor,
    set_view_tooltip,
};
/// No view holds Cmd chords for a menu here: a chord's default is the
/// page's (see the macOS `claim_key_equivalent`).
#[cfg(not(target_os = "macos"))]
pub fn claim_key_equivalent(_token: u64) -> bool {
    true
}
/// No view holds Cmd chords for a menu here: the page hears every chord
/// (see the macOS `begin_key_equivalent`).
#[cfg(not(target_os = "macos"))]
pub fn begin_key_equivalent(_token: u64) -> bool {
    true
}
#[cfg(target_os = "macos")]
pub use macos::{raise_raw_view_above, raw_view_backing_scale, raw_view_refresh_hz, raise_raw_view_to_front, set_raw_view_hidden, set_raw_view_region, set_raw_view_transparent};
pub use input_queue::{
    drain_input, drain_input_view, instant_of_native_event, retire_view_input, set_text_input_state,
    text_input_state, EditAction,
    ImeInput, InputEvent, InputKind, PendingClick, PendingKey, PendingScroll, PointerInput, TextInputMirror,
};
pub use accessibility::{
    accessibility_enabled, accessibility_tree, accessibility_wanted, enable_accessibility, push_accessibility_action,
    accessibility_tree_now, retire_accessibility, set_accessibility_source, set_accessibility_tree,
    set_accessibility_window, AccessibilitySource, ANSWER_WAIT,
};
/// The snapshot types the view answers from (CH3.A8), for the app.
pub use rustkit_a11y::{AxAction, AxChecked, AxNode, AxRect, AxSnapshot, Role as AxRole};
pub use chord_wait::CHORD_ANSWER_TIMEOUT;
pub use region::{compose_region, region_contains, FrameRegion, RegionRect};

// Screenshot capture
pub mod screenshot;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use thiserror::Error;
use tracing::{debug, error, info, trace};

#[cfg(windows)]
use rustkit_core::{
    FocusEvent, FocusEventType, InputEvent as CoreInputEvent, KeyCode, KeyEvent, KeyEventType, KeyboardState,
    Modifiers, MouseButton, MouseEvent, MouseEventType, MouseState, Point,
};

#[cfg(windows)]
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            BeginPaint, EndPaint, InvalidateRect, ScreenToClient, UpdateWindow, HBRUSH,
            PAINTSTRUCT,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{
                GetDpiForWindow, SetProcessDpiAwarenessContext,
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            },
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
                VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
            },
            WindowsAndMessaging::*,
        },
    },
};

/// Win32 message constants.
#[cfg(windows)]
const WM_MOUSELEAVE_MSG: u32 = 0x02A3;

/// Unique identifier for a view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ViewId(u64);

impl ViewId {
    /// Create a new unique ViewId.
    pub fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        Self(COUNTER.fetch_add(1, Ordering::Relaxed))
    }

    /// Get the raw ID value.
    pub fn raw(&self) -> u64 {
        self.0
    }

    /// The id a view carries in its native object (the macOS content view's
    /// ivar), read back when the view records an input.
    #[cfg(target_os = "macos")]
    pub(crate) fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

impl Default for ViewId {
    fn default() -> Self {
        Self::new()
    }
}

/// Rectangle representing view bounds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Bounds {
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn zero() -> Self {
        Self {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        }
    }
}

/// Errors that can occur in the ViewHost.
#[derive(Error, Debug)]
pub enum ViewHostError {
    #[error("Failed to create window: {0}")]
    WindowCreation(String),

    #[error("View not found: {0:?}")]
    ViewNotFound(ViewId),

    #[error("Invalid parent window")]
    InvalidParent,

    #[error("Windows API error: {0}")]
    WindowsApi(String),
}

/// Events emitted by the ViewHost.
#[derive(Debug, Clone)]
pub enum ViewEvent {
    /// View bounds changed (includes DPI-aware dimensions).
    Resized {
        view_id: ViewId,
        bounds: Bounds,
        dpi: u32,
    },
    /// View received focus.
    Focused { view_id: ViewId },
    /// View lost focus.
    Blurred { view_id: ViewId },
    /// View visibility changed.
    VisibilityChanged { view_id: ViewId, visible: bool },
    /// DPI changed for the view.
    DpiChanged { view_id: ViewId, dpi: u32 },
    /// View is being destroyed.
    Destroyed { view_id: ViewId },
    /// Input event from the view (Windows only).
    #[cfg(windows)]
    Input { view_id: ViewId, event: CoreInputEvent },
}

/// Callback for view events.
pub type EventCallback = Arc<dyn Fn(ViewEvent) + Send + Sync>;

/// Per-view state. Stores HWND as isize for thread safety.
#[allow(dead_code)]
struct ViewState {
    id: ViewId,
    /// HWND stored as isize for Send + Sync safety.
    hwnd_raw: isize,
    bounds: Bounds,
    dpi: u32,
    visible: bool,
    focused: bool,
    #[cfg(windows)]
    keyboard_state: KeyboardState,
    #[cfg(windows)]
    mouse_state: MouseState,
    #[cfg(windows)]
    last_click_time: u64,
    #[cfg(windows)]
    last_click_pos: Point,
    #[cfg(windows)]
    click_count: u32,
    #[cfg(windows)]
    tracking_mouse: bool,
}

/// Global view registry for window procedure lookups.
#[cfg(windows)]
static VIEW_REGISTRY: std::sync::LazyLock<RwLock<ViewRegistry>> =
    std::sync::LazyLock::new(|| RwLock::new(ViewRegistry::new()));

#[cfg(windows)]
struct ViewRegistry {
    hwnd_to_state: HashMap<isize, Arc<Mutex<ViewState>>>,
    event_callback: Option<EventCallback>,
}

#[cfg(windows)]
impl ViewRegistry {
    fn new() -> Self {
        Self {
            hwnd_to_state: HashMap::new(),
            event_callback: None,
        }
    }

    fn register(&mut self, hwnd_raw: isize, state: Arc<Mutex<ViewState>>) {
        self.hwnd_to_state.insert(hwnd_raw, state);
    }

    fn unregister(&mut self, hwnd_raw: isize) {
        self.hwnd_to_state.remove(&hwnd_raw);
    }

    fn get(&self, hwnd_raw: isize) -> Option<Arc<Mutex<ViewState>>> {
        self.hwnd_to_state.get(&hwnd_raw).cloned()
    }

    fn set_callback(&mut self, callback: EventCallback) {
        self.event_callback = Some(callback);
    }

    fn emit(&self, event: ViewEvent) {
        if let Some(ref cb) = self.event_callback {
            cb(event);
        }
    }
}

/// Configuration for creating a main window.
#[derive(Debug, Clone)]
pub struct MainWindowConfig {
    /// Window title.
    pub title: String,
    /// Initial width.
    pub width: u32,
    /// Initial height.
    pub height: u32,
    /// Whether the window is resizable.
    pub resizable: bool,
    /// Whether to center the window on screen.
    pub centered: bool,
}

impl Default for MainWindowConfig {
    fn default() -> Self {
        Self {
            title: "RustKit Window".to_string(),
            width: 1280,
            height: 800,
            resizable: true,
            centered: true,
        }
    }
}

impl MainWindowConfig {
    /// Create a new config with the given title.
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            ..Default::default()
        }
    }

    /// Set the window dimensions.
    pub fn with_size(mut self, width: u32, height: u32) -> Self {
        self.width = width;
        self.height = height;
        self
    }
}

/// Clip the view's layer to its frame. wgpu may replace the layer when it
/// builds the Metal surface, so this is called again after every frame move
/// and after a present.
#[cfg(target_os = "macos")]
fn clip_view_layer(view: id) {
    unsafe {
        let layer: id = msg_send![view, layer];
        if layer != nil {
            let masks: bool = true;
            let _: () = msg_send![layer, setMasksToBounds: masks];
        }
    }
}

/// The macOS virtual keycode of Tab.
const TAB_KEYCODE: u16 = 48;

/// Ctrl+Tab / Ctrl+Shift+Tab, the browser's next/previous tab (M1d).
/// Chromium reserves it from the page. Cmd or Option held, it is not the
/// chord: Ctrl+Option+Tab is the page's. The one predicate both the
/// RustKit view (which claims the chord from the window's key-view loop)
/// and the app (which switches tabs) use, so the two never disagree
/// (#1012 R1 nit 2).
pub fn is_tab_cycle_chord(mac_keycode: u16, ctrl: bool, cmd: bool, alt: bool) -> bool {
    mac_keycode == TAB_KEYCODE && ctrl && !cmd && !alt
}

thread_local! {
    /// A claimed Ctrl+Tab's Tab release is still to come (main thread). One flag for every window.
    static TAB_UP_OWED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// What a RustKit view's `performKeyEquivalent:` does with an event, as
/// far as Ctrl+Tab goes (M1d).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) enum CtrlTabRoute {
    /// Not a Ctrl+Tab keyDown: the view's usual handling.
    NotCtrlTab,
    /// Ctrl+Option+Tab: to the key stream, for the page.
    ToPage,
    /// Ctrl+Tab / Ctrl+Shift+Tab: to the key stream, for the app.
    Cycle,
}

/// Route an event of NSEvent `kind` with `flags`. `keycode` is read only
/// for a keyDown with Ctrl and no Cmd: `-[NSEvent keyCode]` raises on a
/// non-key event, and AppKit offers `performKeyEquivalent:` other events
/// too (#1012 delta R1 nit b).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn ctrl_tab_route(kind: u64, flags: u64, keycode: impl FnOnce() -> u16) -> CtrlTabRoute {
    const KEY_DOWN: u64 = 10;
    let ctrl = flags & (1 << 18) != 0;
    let cmd = flags & (1 << 20) != 0;
    let alt = flags & (1 << 19) != 0;
    if kind != KEY_DOWN || !ctrl || cmd {
        return CtrlTabRoute::NotCtrlTab;
    }
    let keycode = keycode();
    if keycode != TAB_KEYCODE {
        CtrlTabRoute::NotCtrlTab
    } else if is_tab_cycle_chord(keycode, ctrl, cmd, alt) {
        CtrlTabRoute::Cycle
    } else {
        CtrlTabRoute::ToPage
    }
}

/// A view claimed a Ctrl+Tab press: its Tab release is swallowed too,
/// whichever key the user lets go first (#1012 R1 nit 1: with Ctrl
/// released first the release carries no Ctrl and reached the page as a
/// stray Tab keyup).
/// Owed by the window, not the view that claimed the press: with a view per
/// tab the switch hands the keyboard to the tab now shown, whose view hears
/// the release.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn owe_tab_up() {
    TAB_UP_OWED.with(|owed| owed.set(true));
}

/// Whether this key release is the one a claimed Ctrl+Tab owes (and so
/// is swallowed). Consumes the debt.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn take_tab_up(mac_keycode: u16) -> bool {
    mac_keycode == TAB_KEYCODE && TAB_UP_OWED.with(|owed| owed.replace(false))
}

/// A Tab press the page hears: a release still owed was lost (the window
/// lost the keyboard first), so this press's own release is the page's.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn tab_pressed(mac_keycode: u16) {
    if mac_keycode == TAB_KEYCODE {
        TAB_UP_OWED.with(|owed| owed.set(false));
    }
}

thread_local! {
    /// The keys held down, each with the view that heard its press.
    static PRESSED_IN: std::cell::RefCell<Vec<(u16, ViewId)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// `view` heard a key go down.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn key_pressed_in(mac_keycode: u16, view: ViewId) {
    PRESSED_IN.with(|held| {
        let mut held = held.borrow_mut();
        held.retain(|(k, _)| *k != mac_keycode);
        held.push((mac_keycode, view));
    });
}

/// Whether `view` may hear this key's release: not when another view heard its press. Return in the address bar hands
/// the keyboard to the page, and a search field in the page being left would take the release as its own.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn key_released_in(mac_keycode: u16, view: ViewId) -> bool {
    PRESSED_IN.with(|held| {
        let mut held = held.borrow_mut();
        let at = held.iter().position(|(k, _)| *k == mac_keycode);
        at.map(|at| held.swap_remove(at)).is_none_or(|(_, pressed)| pressed == view)
    })
}

/// Move an existing `NSView` and clip its layer. Does not touch the engine,
/// so a content load can inset the page while the engine is borrowed.
#[cfg(target_os = "macos")]
pub fn place_raw_view(view: isize, bounds: Bounds) {
    if view == 0 {
        return;
    }
    let view = view as id;
    unsafe {
        let superview: id = msg_send![view, superview];
        if superview != nil {
            let parent: cocoa::foundation::NSRect = msg_send![superview, frame];
            let frame = cocoa::foundation::NSRect::new(
                cocoa::foundation::NSPoint::new(
                    bounds.x as f64,
                    parent.size.height - bounds.y as f64 - bounds.height as f64,
                ),
                cocoa::foundation::NSSize::new(bounds.width as f64, bounds.height as f64),
            );
            let _: () = msg_send![view, setFrame: frame];
        }
        clip_view_layer(view);
    }
}

/// The host view's frame size in pixels, after [`place_raw_view`] or
/// `set_bounds`. `None` when there is no view. This is the frame on screen,
/// which can move while the engine's stored bounds have not.
#[cfg(target_os = "macos")]
pub fn raw_view_content_size(view: isize) -> Option<(u32, u32)> {
    if view == 0 {
        return None;
    }
    let view = view as id;
    unsafe {
        let frame: cocoa::foundation::NSRect = msg_send![view, frame];
        let width = frame.size.width.round();
        let height = frame.size.height.round();
        if width < 1.0 || height < 1.0 {
            return None;
        }
        Some((width as u32, height as u32))
    }
}

/// Clip an existing `NSView`'s layer. No-op when the view has no layer yet.
#[cfg(target_os = "macos")]
pub fn clip_raw_view(view: isize) {
    if view == 0 {
        return;
    }
    clip_view_layer(view as id);
}

#[cfg(not(target_os = "macos"))]
pub fn clip_raw_view(_view: isize) {}

/// The main ViewHost that manages all views.
pub struct ViewHost {
    views: RwLock<HashMap<ViewId, Arc<Mutex<ViewState>>>>,
    /// Main window HWND (if created via create_main_window).
    #[cfg(windows)]
    main_hwnd: RwLock<Option<isize>>,
    /// X11 backend.
    ///
    /// `None` when no X server is reachable (headless CI, no DISPLAY). Held as
    /// an Option rather than constructed eagerly so that merely creating a
    /// ViewHost cannot fail on a machine with no display — the failure surfaces
    /// at create_view, where it is actionable, instead of at startup.
    ///
    /// Before this field existed, `linux::X11ViewHost` was 278 lines of working
    /// X11 code with ZERO callers outside a comment: the backend existed and
    /// was unreachable.
    #[cfg(all(unix, not(target_os = "macos")))]
    x11: Option<crate::linux::X11ViewHost>,
}

impl ViewHost {
    /// The platform pointer stored for `view_id` (an `NSView` on macOS). 0
    /// when the view is unknown.
    pub fn raw_view(&self, view_id: ViewId) -> isize {
        let Ok(views) = self.views.read() else {
            return 0;
        };
        let Some(state) = views.get(&view_id) else {
            return 0;
        };
        state.lock().map(|guard| guard.hwnd_raw).unwrap_or(0)
    }

    /// Create a new ViewHost.
    pub fn new() -> Self {
        #[cfg(windows)]
        {
            // Enable per-monitor DPI awareness
            unsafe {
                let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        let x11 = match crate::linux::X11ViewHost::new() {
            Ok(host) => Some(host),
            Err(e) => {
                tracing::warn!(error = %e, "No X11 display available; views cannot be created");
                None
            }
        };

        Self {
            views: RwLock::new(HashMap::new()),
            #[cfg(windows)]
            main_hwnd: RwLock::new(None),
            #[cfg(all(unix, not(target_os = "macos")))]
            x11,
        }
    }

    /// X11 backend accessor, erroring when no display is available.
    #[cfg(all(unix, not(target_os = "macos")))]
    fn x11(&self) -> Result<&crate::linux::X11ViewHost, ViewHostError> {
        self.x11.as_ref().ok_or_else(|| {
            ViewHostError::WindowCreation("no X11 display available".to_string())
        })
    }

    /// Pump pending X11 events (non-blocking). Returns false when the host is
    /// gone (no display), so a caller's loop terminates instead of spinning on
    /// a dead connection.
    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn pump_messages(&self) -> bool {
        match self.x11.as_ref() {
            Some(h) => h.pump_messages(),
            None => false,
        }
    }

    /// Create a top-level X11 window usable as a parent for views.
    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn create_main_window(&self, config: MainWindowConfig) -> Result<u64, ViewHostError> {
        self.x11()?.create_main_window(config)
    }

    /// Create a child view under an X11 parent window.
    ///
    /// Registers the view in BOTH the X11 backend and `self.views`. The first
    /// attempt at this delegated to X11 only, and every ViewHost method that
    /// reads `self.views` then reported "view not found" for a view that
    /// demonstrably existed — two maps for one thing, one of them maintained.
    /// The X11 id is the single source of truth for the native window; this
    /// mirror exists so the shared, platform-independent accessors keep working.
    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn create_view(&self, parent: u64, bounds: Bounds) -> Result<ViewId, ViewHostError> {
        let id = self.x11()?.create_view(parent, bounds)?;
        let window = self.x11()?.get_x11_window(id)?;

        let state = Arc::new(Mutex::new(ViewState {
            id,
            hwnd_raw: window as isize,
            bounds,
            dpi: 96,
            visible: true,
            focused: false,
        }));
        self.views.write().unwrap().insert(id, state);
        Ok(id)
    }

    /// Native X11 window id for a view.
    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn get_x11_window(&self, id: ViewId) -> Result<u64, ViewHostError> {
        self.x11()?.get_x11_window(id)
    }

    /// Give the keyboard to a view: its X11 window takes the input focus (S1c).
    ///
    /// Before this existed the trait's `focus_view` called itself: `fn focus_view(&self) { self.focus_view() }`
    /// with no inherent method to resolve to, so the first call overflowed the stack (measured: SIGSEGV on the
    /// first mouse press in the RustKit page view).
    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn focus_view(&self, view_id: ViewId) -> Result<(), ViewHostError> {
        self.x11()?.focus_view(view_id)?;
        if let Some(state) = self.views.read().unwrap().get(&view_id) {
            state.lock().unwrap().focused = true;
        }
        Ok(())
    }

    /// Show a view only inside `region` (view-local), or everywhere with `None`: XShape on X11.
    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn set_view_region(&self, view_id: ViewId, region: Option<&[RegionRect]>) -> Result<(), ViewHostError> {
        self.x11()?.set_region(view_id, region)
    }

    /// Show the X11 font cursor `shape` over a view's window.
    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn set_x11_cursor(&self, view_id: ViewId, shape: u32) -> Result<(), ViewHostError> {
        self.x11()?.set_cursor(view_id, shape)
    }

    /// Give the X input focus to window `window` (a raw `XSetInputFocus`).
    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn focus_x11_window(&self, window: u64) {
        match self.x11() {
            Ok(host) => host.focus_window(window),
            Err(_) => tracing::warn!("focus_x11_window: no X11 host (the app window is not an X11 window?)"),
        }
    }

    /// Show a view's window, or take it off the screen.
    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn set_x11_shown(&self, view_id: ViewId, shown: bool) -> Result<(), ViewHostError> {
        self.x11()?.set_shown(view_id, shown)
    }

    /// Raise a view above its siblings.
    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn raise_view(&self, view_id: ViewId) -> Result<(), ViewHostError> {
        self.x11()?.raise_view(view_id)
    }

    /// Raw X11 display pointer.
    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn display_ptr(&self) -> *mut std::ffi::c_void {
        self.x11
            .as_ref()
            .map(|h| h.display_ptr() as *mut std::ffi::c_void)
            .unwrap_or(std::ptr::null_mut())
    }

    /// X11 screen number.
    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn screen_number(&self) -> i32 {
        self.x11.as_ref().map(|h| h.screen_number()).unwrap_or(0)
    }

    /// Create a top-level main window.
    ///
    /// Returns the HWND of the created window. This can be used as a parent
    /// for child views created with `create_view`.
    #[cfg(windows)]
    pub fn create_main_window(&self, config: MainWindowConfig) -> Result<HWND, ViewHostError> {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;

        info!(?config, "Creating main window");

        // Register the main window class
        let class_name = Self::register_main_class()?;

        // Convert title to wide string
        let title_wide: Vec<u16> = OsStr::new(&config.title)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        // Calculate window position
        let (x, y) = if config.centered {
            let screen_width = unsafe { GetSystemMetrics(SM_CXSCREEN) };
            let screen_height = unsafe { GetSystemMetrics(SM_CYSCREEN) };
            (
                (screen_width - config.width as i32) / 2,
                (screen_height - config.height as i32) / 2,
            )
        } else {
            (CW_USEDEFAULT, CW_USEDEFAULT)
        };

        // Window style
        let mut style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
        if !config.resizable {
            style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
        }

        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_name,
                PCWSTR::from_raw(title_wide.as_ptr()),
                style,
                x,
                y,
                config.width as i32,
                config.height as i32,
                None,
                None,
                GetModuleHandleW(None).unwrap_or_default(),
                None,
            )
        };

        let hwnd = hwnd.map_err(|e| ViewHostError::WindowCreation(e.to_string()))?;

        if hwnd.0.is_null() {
            let err = std::io::Error::last_os_error();
            error!(?err, "Failed to create main window");
            return Err(ViewHostError::WindowCreation(err.to_string()));
        }

        // Store the main HWND
        *self.main_hwnd.write().unwrap() = Some(hwnd.0 as isize);

        // Show the window
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = UpdateWindow(hwnd);
        }

        info!(?hwnd, "Main window created");
        Ok(hwnd)
    }

    /// Get the main window HWND if one was created.
    #[cfg(windows)]
    pub fn get_main_hwnd(&self) -> Option<HWND> {
        self.main_hwnd
            .read()
            .unwrap()
            .map(|raw| HWND(raw as *mut _))
    }

    /// Register the main window class (Windows only).
    #[cfg(windows)]
    fn register_main_class() -> Result<PCWSTR, ViewHostError> {
        use std::sync::Once;

        static REGISTER: Once = Once::new();
        static MAIN_CLASS_NAME: &[u16] = &[
            b'H' as u16,
            b'i' as u16,
            b'W' as u16,
            b'a' as u16,
            b'v' as u16,
            b'e' as u16,
            b'M' as u16,
            b'a' as u16,
            b'i' as u16,
            b'n' as u16,
            b'W' as u16,
            b'i' as u16,
            b'n' as u16,
            b'd' as u16,
            b'o' as u16,
            b'w' as u16,
            0,
        ];

        REGISTER.call_once(|| unsafe {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(Self::main_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: GetModuleHandleW(None).unwrap_or_default().into(),
                hIcon: HICON::default(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                hbrBackground: HBRUSH::default(),
                lpszMenuName: PCWSTR::null(),
                lpszClassName: PCWSTR::from_raw(MAIN_CLASS_NAME.as_ptr()),
                hIconSm: HICON::default(),
            };

            let _ = RegisterClassExW(&wc);
        });

        Ok(PCWSTR::from_raw(MAIN_CLASS_NAME.as_ptr()))
    }

    /// Main window procedure.
    #[cfg(windows)]
    unsafe extern "system" fn main_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_SIZE => {
                // Emit resize event for the main window
                let width = (lparam.0 & 0xFFFF) as u32;
                let height = ((lparam.0 >> 16) & 0xFFFF) as u32;
                trace!(?hwnd, width, height, "Main window WM_SIZE");

                // Broadcast resize to all child views
                if let Ok(registry) = VIEW_REGISTRY.read() {
                    registry.emit(ViewEvent::Resized {
                        view_id: ViewId(0), // Special ID for main window
                        bounds: Bounds::new(0, 0, width, height),
                        dpi: GetDpiForWindow(hwnd),
                    });
                }
            }

            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                return LRESULT(0);
            }

            WM_DESTROY => {
                PostQuitMessage(0);
                return LRESULT(0);
            }

            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let _hdc = BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
                return LRESULT(0);
            }

            WM_ERASEBKGND => {
                // Prevent flicker - views handle their own backgrounds
                return LRESULT(1);
            }

            _ => {}
        }

        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    /// Run the Win32 message loop until WM_QUIT is received.
    ///
    /// This is a blocking call that processes all Windows messages.
    /// Returns when the window is closed.
    #[cfg(windows)]
    pub fn run_message_loop(&self) {
        info!("Starting Win32 message loop");

        unsafe {
            let mut msg = std::mem::zeroed::<MSG>();

            loop {
                let result = GetMessageW(&mut msg, None, 0, 0);
                if result.0 <= 0 {
                    // 0 = WM_QUIT, -1 = error
                    break;
                }

                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        info!("Message loop ended");
    }

    /// Process pending Win32 messages without blocking.
    ///
    /// Returns true if there are more messages to process, false if the message
    /// loop should exit (WM_QUIT received).
    #[cfg(windows)]
    pub fn pump_messages(&self) -> bool {
        unsafe {
            let mut msg = std::mem::zeroed::<MSG>();

            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return false;
                }

                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            true
        }
    }

    /// Set the event callback for all views.
    #[cfg(windows)]
    pub fn set_event_callback(&self, callback: EventCallback) {
        let mut registry = VIEW_REGISTRY.write().unwrap();
        registry.set_callback(callback);
    }

    /// Set the event callback (non-Windows stub).
    #[cfg(not(windows))]
    pub fn set_event_callback(&self, _callback: EventCallback) {
        // No-op on non-Windows
    }

    /// Create a new child view under the given parent HWND.
    #[cfg(windows)]
    pub fn create_view(
        &self,
        parent: HWND,
        initial_bounds: Bounds,
    ) -> Result<ViewId, ViewHostError> {
        if parent.0.is_null() {
            return Err(ViewHostError::InvalidParent);
        }

        let view_id = ViewId::new();
        debug!(?view_id, ?initial_bounds, "Creating view");

        // Get DPI for the parent window
        let dpi = unsafe { GetDpiForWindow(parent) };
        let dpi = if dpi == 0 { 96 } else { dpi };

        // Create child window
        let hwnd = unsafe {
            let class_name = Self::register_class()?;

            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_name,
                PCWSTR::null(),
                WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                initial_bounds.x,
                initial_bounds.y,
                initial_bounds.width as i32,
                initial_bounds.height as i32,
                parent,
                None,
                GetModuleHandleW(None).unwrap_or_default(),
                None,
            )
        };

        let hwnd = hwnd.map_err(|e| ViewHostError::WindowCreation(e.to_string()))?;

        if hwnd.0.is_null() {
            let err = std::io::Error::last_os_error();
            error!(?err, "Failed to create child window");
            return Err(ViewHostError::WindowCreation(err.to_string()));
        }

        let hwnd_raw = hwnd.0 as isize;

        let state = Arc::new(Mutex::new(ViewState {
            id: view_id,
            hwnd_raw,
            bounds: initial_bounds,
            dpi,
            visible: true,
            focused: false,
            keyboard_state: KeyboardState::new(),
            mouse_state: MouseState::new(),
            last_click_time: 0,
            last_click_pos: Point::zero(),
            click_count: 0,
            tracking_mouse: false,
        }));

        // Store in local views map
        {
            let mut views = self.views.write().unwrap();
            views.insert(view_id, state.clone());
        }

        // Register in global registry for window proc
        {
            let mut registry = VIEW_REGISTRY.write().unwrap();
            registry.register(hwnd_raw, state);
        }

        info!(?view_id, ?hwnd, dpi, "View created");
        Ok(view_id)
    }

    // The non-Windows `create_view` stub that used to live here RETURNED Ok
    // with `hwnd_raw: 0` — a view with no native window, indistinguishable to
    // the caller from a real one. That is worse than an error: it succeeded.
    // Replaced by the real X11 implementation above.

    /// Set the bounds of a view.
    pub fn set_bounds(&self, view_id: ViewId, bounds: Bounds) -> Result<(), ViewHostError> {
        let views = self.views.read().unwrap();
        let state = views
            .get(&view_id)
            .ok_or(ViewHostError::ViewNotFound(view_id))?;

        let mut state = state.lock().unwrap();
        state.bounds = bounds;

        #[cfg(windows)]
        {
            let hwnd = HWND(state.hwnd_raw as *mut _);
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    bounds.x,
                    bounds.y,
                    bounds.width as i32,
                    bounds.height as i32,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );

                // Force repaint
                let _ = InvalidateRect(hwnd, None, false);
            }
        }

        // Until 2026-10-03 this function had no macOS arm: the bounds were
        // recorded, the engine resized its drawable and laid out at the new
        // size, and the NSView kept its first frame. The new drawable was
        // stretched into the old rectangle, so a bigger window drew a
        // smaller page, and clicks landed on the wrong elements. The
        // `setFrame:` lived only in `MacOSViewHost::set_bounds`, the twin
        // with no callers.
        #[cfg(target_os = "macos")]
        if hwnd_raw != 0 {
            let view = hwnd_raw as id;
            unsafe {
                let superview: id = msg_send![view, superview];
                if superview != nil {
                    // Top-left origin (HiWave/Wry) to Cocoa's bottom-left,
                    // as `create_view` does.
                    let parent: cocoa::foundation::NSRect = msg_send![superview, frame];
                    let frame = cocoa::foundation::NSRect::new(
                        cocoa::foundation::NSPoint::new(
                            bounds.x as f64,
                            parent.size.height - bounds.y as f64 - bounds.height as f64,
                        ),
                        cocoa::foundation::NSSize::new(bounds.width as f64, bounds.height as f64),
                    );
                    let _: () = msg_send![view, setFrame: frame];
                    clip_view_layer(view);
                }
            }
        }

        // X11: until now this function only RECORDED the bounds (it had a Windows and a macOS arm and no X11 one), so
        // a RustKit view's window kept its first size and place whatever the app asked: a resized browser window
        // left the chrome and the page at their old size, and a panel could not move or hide.
        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(host) = self.x11.as_ref() {
            let _ = host.resize_view(view_id, bounds);
        }

        trace!(?view_id, ?bounds, "Bounds updated");
        Ok(())
    }

    /// Get the current bounds of a view.
    pub fn get_bounds(&self, view_id: ViewId) -> Result<Bounds, ViewHostError> {
        let views = self.views.read().unwrap();
        let state = views
            .get(&view_id)
            .ok_or(ViewHostError::ViewNotFound(view_id))?;
        let bounds = state.lock().unwrap().bounds;
        Ok(bounds)
    }

    /// Set view visibility.
    pub fn set_visible(&self, view_id: ViewId, visible: bool) -> Result<(), ViewHostError> {
        let views = self.views.read().unwrap();
        let state = views
            .get(&view_id)
            .ok_or(ViewHostError::ViewNotFound(view_id))?;

        let mut state = state.lock().unwrap();
        state.visible = visible;

        #[cfg(windows)]
        {
            let hwnd = HWND(state.hwnd_raw as *mut _);
            unsafe {
                let _ = ShowWindow(hwnd, if visible { SW_SHOW } else { SW_HIDE });
            }
        }

        debug!(?view_id, visible, "Visibility changed");
        Ok(())
    }

    /// Focus a view.
    pub fn focus(&self, view_id: ViewId) -> Result<(), ViewHostError> {
        let views = self.views.read().unwrap();
        let state = views
            .get(&view_id)
            .ok_or(ViewHostError::ViewNotFound(view_id))?;

        let state = state.lock().unwrap();

        #[cfg(windows)]
        {
            let hwnd = HWND(state.hwnd_raw as *mut _);
            unsafe {
                let _ = SetFocus(hwnd);
            }
        }

        debug!(?view_id, "Focus requested");
        Ok(())
    }

    /// Get the HWND for a view.
    #[cfg(windows)]
    pub fn get_hwnd(&self, view_id: ViewId) -> Result<HWND, ViewHostError> {
        let views = self.views.read().unwrap();
        let state = views
            .get(&view_id)
            .ok_or(ViewHostError::ViewNotFound(view_id))?;
        let hwnd_raw = state.lock().unwrap().hwnd_raw;
        Ok(HWND(hwnd_raw as *mut _))
    }

    /// Get the DPI for a view.
    pub fn get_dpi(&self, view_id: ViewId) -> Result<u32, ViewHostError> {
        let views = self.views.read().unwrap();
        let state = views
            .get(&view_id)
            .ok_or(ViewHostError::ViewNotFound(view_id))?;
        let dpi = state.lock().unwrap().dpi;
        Ok(dpi)
    }

    /// Destroy a view.
    pub fn destroy_view(&self, view_id: ViewId) -> Result<(), ViewHostError> {
        let state = {
            let mut views = self.views.write().unwrap();
            views.remove(&view_id)
        };

        if let Some(state) = state {
            let state_lock = state.lock().unwrap();
            let hwnd_raw = state_lock.hwnd_raw;
            drop(state_lock);
            let _ = hwnd_raw;

            // CH2.E35: the NSView leaves its window and is released (it was
            // alloc'd by `create_view`; the superview held the other
            // reference). Before, a destroyed view stayed in the window,
            // still showing its last frame: one per closed view. The GPU
            // surface on its layer is the caller's to release first
            // (`Presenter::destroy_view`).
            #[cfg(target_os = "macos")]
            if hwnd_raw != 0 {
                let view = hwnd_raw as id;
                unsafe {
                    let _: () = msg_send![view, removeFromSuperview];
                    let _: () = msg_send![view, release];
                }
            }

            #[cfg(windows)]
            {
                // Unregister from global registry
                {
                    let mut registry = VIEW_REGISTRY.write().unwrap();
                    registry.unregister(hwnd_raw);
                }

                let hwnd = HWND(hwnd_raw as *mut _);
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }

            // An input recorded for this view must not reach whatever
            // view comes next (threads plan M2).
            input_queue::retire_view_input(view_id);

            info!(?view_id, "View destroyed");
            Ok(())
        } else {
            Err(ViewHostError::ViewNotFound(view_id))
        }
    }

    /// Get the number of active views.
    pub fn view_count(&self) -> usize {
        self.views.read().unwrap().len()
    }

    /// Register the window class (Windows only).
    #[cfg(windows)]
    fn register_class() -> Result<PCWSTR, ViewHostError> {
        use std::sync::Once;

        static REGISTER: Once = Once::new();
        static CLASS_NAME: &[u16] = &[
            b'R' as u16,
            b'u' as u16,
            b's' as u16,
            b't' as u16,
            b'K' as u16,
            b'i' as u16,
            b't' as u16,
            b'V' as u16,
            b'i' as u16,
            b'e' as u16,
            b'w' as u16,
            b'H' as u16,
            b'o' as u16,
            b's' as u16,
            b't' as u16,
            0,
        ];

        REGISTER.call_once(|| unsafe {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
                lpfnWndProc: Some(Self::wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: GetModuleHandleW(None).unwrap_or_default().into(),
                hIcon: HICON::default(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                hbrBackground: HBRUSH::default(),
                lpszMenuName: PCWSTR::null(),
                lpszClassName: PCWSTR::from_raw(CLASS_NAME.as_ptr()),
                hIconSm: HICON::default(),
            };

            let _ = RegisterClassExW(&wc);
        });

        Ok(PCWSTR::from_raw(CLASS_NAME.as_ptr()))
    }

    /// Get current timestamp in milliseconds.
    #[cfg(windows)]
    fn timestamp() -> u64 {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// Get current modifier state.
    #[cfg(windows)]
    fn get_modifiers() -> Modifiers {
        unsafe {
            Modifiers {
                ctrl: GetAsyncKeyState(VK_CONTROL.0 as i32) < 0,
                alt: GetAsyncKeyState(VK_MENU.0 as i32) < 0,
                shift: GetAsyncKeyState(VK_SHIFT.0 as i32) < 0,
                meta: GetAsyncKeyState(VK_LWIN.0 as i32) < 0
                    || GetAsyncKeyState(VK_RWIN.0 as i32) < 0,
            }
        }
    }

    /// Translate Win32 mouse button.
    #[cfg(windows)]
    fn translate_mouse_button(msg: u32) -> MouseButton {
        match msg {
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_LBUTTONDBLCLK => MouseButton::Primary,
            WM_RBUTTONDOWN | WM_RBUTTONUP | WM_RBUTTONDBLCLK => MouseButton::Secondary,
            WM_MBUTTONDOWN | WM_MBUTTONUP | WM_MBUTTONDBLCLK => MouseButton::Auxiliary,
            WM_XBUTTONDOWN | WM_XBUTTONUP | WM_XBUTTONDBLCLK => MouseButton::Back,
            _ => MouseButton::Primary,
        }
    }

    /// Window procedure for view windows.
    #[cfg(windows)]
    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let hwnd_raw = hwnd.0 as isize;

        // Helper to get view state
        let get_state = || -> Option<Arc<Mutex<ViewState>>> {
            let registry = VIEW_REGISTRY.read().ok()?;
            registry.get(hwnd_raw)
        };

        // Helper to emit event
        let emit = |event: ViewEvent| {
            if let Ok(registry) = VIEW_REGISTRY.read() {
                registry.emit(event);
            }
        };

        match msg {
            // === Mouse Events ===
            WM_MOUSEMOVE => {
                if let Some(state) = get_state() {
                    let mut state = state.lock().unwrap();
                    let x = (lparam.0 & 0xFFFF) as i16 as f64;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f64;
                    let pos = Point::new(x, y);

                    state.mouse_state.set_position(pos);

                    // Start mouse tracking for WM_MOUSELEAVE
                    if !state.tracking_mouse {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        let _ = TrackMouseEvent(&mut tme);
                        state.tracking_mouse = true;
                    }

                    let view_id = state.id;
                    let buttons = state.mouse_state.buttons;
                    drop(state);

                    let event = MouseEvent::new(MouseEventType::MouseMove, pos)
                        .with_buttons(buttons)
                        .with_modifiers(Self::get_modifiers())
                        .with_timestamp(Self::timestamp());

                    emit(ViewEvent::Input {
                        view_id,
                        event: CoreInputEvent::Mouse(event),
                    });
                }
            }

            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
                if let Some(state) = get_state() {
                    let mut state = state.lock().unwrap();
                    let x = (lparam.0 & 0xFFFF) as i16 as f64;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f64;
                    let pos = Point::new(x, y);
                    let button = Self::translate_mouse_button(msg);
                    let timestamp = Self::timestamp();

                    state.mouse_state.button_down(button);

                    // Detect double-click (within 500ms and 5 pixels)
                    let double_click_time = 500;
                    let double_click_dist = 5.0;
                    if timestamp - state.last_click_time < double_click_time
                        && (pos.x - state.last_click_pos.x).abs() < double_click_dist
                        && (pos.y - state.last_click_pos.y).abs() < double_click_dist
                    {
                        state.click_count += 1;
                    } else {
                        state.click_count = 1;
                    }
                    state.last_click_time = timestamp;
                    state.last_click_pos = pos;

                    let view_id = state.id;
                    let buttons = state.mouse_state.buttons;
                    let click_count = state.click_count;
                    drop(state);

                    let event = MouseEvent::new(MouseEventType::MouseDown, pos)
                        .with_button(button)
                        .with_buttons(buttons)
                        .with_click_count(click_count)
                        .with_modifiers(Self::get_modifiers())
                        .with_timestamp(timestamp);

                    emit(ViewEvent::Input {
                        view_id,
                        event: CoreInputEvent::Mouse(event),
                    });
                }
            }

            WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
                if let Some(state) = get_state() {
                    let mut state = state.lock().unwrap();
                    let x = (lparam.0 & 0xFFFF) as i16 as f64;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f64;
                    let pos = Point::new(x, y);
                    let button = Self::translate_mouse_button(msg);

                    state.mouse_state.button_up(button);

                    let view_id = state.id;
                    let buttons = state.mouse_state.buttons;
                    let click_count = state.click_count;
                    drop(state);

                    let event = MouseEvent::new(MouseEventType::MouseUp, pos)
                        .with_button(button)
                        .with_buttons(buttons)
                        .with_click_count(click_count)
                        .with_modifiers(Self::get_modifiers())
                        .with_timestamp(Self::timestamp());

                    emit(ViewEvent::Input {
                        view_id,
                        event: CoreInputEvent::Mouse(event),
                    });
                }
            }

            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                if let Some(state) = get_state() {
                    let state = state.lock().unwrap();
                    let view_id = state.id;
                    drop(state);

                    // Convert screen coords to client coords
                    let mut pt = POINT {
                        x: (lparam.0 & 0xFFFF) as i16 as i32,
                        y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                    };
                    let _ = ScreenToClient(hwnd, &mut pt);
                    let pos = Point::new(pt.x as f64, pt.y as f64);

                    let delta_raw = (wparam.0 >> 16) as i16 as f64;
                    let delta = if msg == WM_MOUSEWHEEL {
                        Point::new(0.0, delta_raw / 120.0)
                    } else {
                        Point::new(delta_raw / 120.0, 0.0)
                    };

                    let event = MouseEvent::new(MouseEventType::Wheel, pos)
                        .with_delta(delta)
                        .with_modifiers(Self::get_modifiers())
                        .with_timestamp(Self::timestamp());

                    emit(ViewEvent::Input {
                        view_id,
                        event: CoreInputEvent::Mouse(event),
                    });
                }
            }

            m if m == WM_MOUSELEAVE_MSG => {
                if let Some(state) = get_state() {
                    let mut state = state.lock().unwrap();
                    state.tracking_mouse = false;
                    let view_id = state.id;
                    let pos = state.mouse_state.position;
                    drop(state);

                    let event = MouseEvent::new(MouseEventType::MouseLeave, pos)
                        .with_timestamp(Self::timestamp());

                    emit(ViewEvent::Input {
                        view_id,
                        event: CoreInputEvent::Mouse(event),
                    });
                }
            }

            // === Keyboard Events ===
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                if let Some(state) = get_state() {
                    let mut state = state.lock().unwrap();
                    let vk = wparam.0 as u32;
                    let key_code = KeyCode::from_vk(vk);

                    let repeat = state.keyboard_state.key_down(key_code);
                    let modifiers = state.keyboard_state.modifiers();
                    let view_id = state.id;
                    drop(state);

                    let event = KeyEvent::new(KeyEventType::KeyDown, key_code, modifiers)
                        .with_repeat(repeat)
                        .with_timestamp(Self::timestamp());

                    emit(ViewEvent::Input {
                        view_id,
                        event: CoreInputEvent::Key(event),
                    });
                }
            }

            WM_KEYUP | WM_SYSKEYUP => {
                if let Some(state) = get_state() {
                    let mut state = state.lock().unwrap();
                    let vk = wparam.0 as u32;
                    let key_code = KeyCode::from_vk(vk);

                    state.keyboard_state.key_up(key_code);
                    let modifiers = state.keyboard_state.modifiers();
                    let view_id = state.id;
                    drop(state);

                    let event = KeyEvent::new(KeyEventType::KeyUp, key_code, modifiers)
                        .with_timestamp(Self::timestamp());

                    emit(ViewEvent::Input {
                        view_id,
                        event: CoreInputEvent::Key(event),
                    });
                }
            }

            WM_CHAR => {
                if let Some(state) = get_state() {
                    let state = state.lock().unwrap();
                    let view_id = state.id;
                    drop(state);

                    // wparam contains the UTF-16 code unit
                    let ch = char::from_u32(wparam.0 as u32).unwrap_or('\0');
                    if !ch.is_control() || ch == '\r' || ch == '\t' {
                        let event = KeyEvent::input(ch).with_timestamp(Self::timestamp());

                        emit(ViewEvent::Input {
                            view_id,
                            event: CoreInputEvent::Key(event),
                        });
                    }
                }
            }

            // === Focus Events ===
            WM_SETFOCUS => {
                if let Some(state) = get_state() {
                    let mut state = state.lock().unwrap();
                    state.focused = true;
                    let view_id = state.id;
                    drop(state);

                    let event =
                        FocusEvent::new(FocusEventType::Focus).with_timestamp(Self::timestamp());

                    emit(ViewEvent::Focused { view_id });
                    emit(ViewEvent::Input {
                        view_id,
                        event: CoreInputEvent::Focus(event),
                    });
                }
            }

            WM_KILLFOCUS => {
                if let Some(state) = get_state() {
                    let mut state = state.lock().unwrap();
                    state.focused = false;
                    let view_id = state.id;
                    drop(state);

                    let event =
                        FocusEvent::new(FocusEventType::Blur).with_timestamp(Self::timestamp());

                    emit(ViewEvent::Blurred { view_id });
                    emit(ViewEvent::Input {
                        view_id,
                        event: CoreInputEvent::Focus(event),
                    });
                }
            }

            // === Window Events ===
            WM_SIZE => {
                if let Some(state) = get_state() {
                    let state = state.lock().unwrap();
                    let width = (lparam.0 & 0xFFFF) as u32;
                    let height = ((lparam.0 >> 16) & 0xFFFF) as u32;
                    let view_id = state.id;
                    let bounds = Bounds::new(state.bounds.x, state.bounds.y, width, height);
                    let dpi = state.dpi;
                    drop(state);

                    trace!(?view_id, width, height, "WM_SIZE received");
                    emit(ViewEvent::Resized {
                        view_id,
                        bounds,
                        dpi,
                    });
                }
            }

            WM_DPICHANGED => {
                if let Some(state) = get_state() {
                    let mut state = state.lock().unwrap();
                    let new_dpi = (wparam.0 & 0xFFFF) as u32;
                    state.dpi = new_dpi;
                    let view_id = state.id;
                    drop(state);

                    let suggested_rect = lparam.0 as *const RECT;
                    if !suggested_rect.is_null() {
                        let rect = &*suggested_rect;
                        let _ = SetWindowPos(
                            hwnd,
                            None,
                            rect.left,
                            rect.top,
                            rect.right - rect.left,
                            rect.bottom - rect.top,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }

                    trace!(?view_id, new_dpi, "WM_DPICHANGED");
                    emit(ViewEvent::DpiChanged {
                        view_id,
                        dpi: new_dpi,
                    });
                }
            }

            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let _hdc = BeginPaint(hwnd, &mut ps);
                // Compositor handles actual painting
                let _ = EndPaint(hwnd, &ps);
                return LRESULT(0);
            }

            WM_ERASEBKGND => {
                // Prevent flicker - compositor handles background
                return LRESULT(1);
            }

            WM_DESTROY => {
                if let Some(state) = get_state() {
                    let state = state.lock().unwrap();
                    let view_id = state.id;
                    drop(state);

                    trace!(?view_id, "WM_DESTROY");
                    emit(ViewEvent::Destroyed { view_id });
                }
            }

            _ => {}
        }

        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

impl Default for ViewHost {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ViewHost {
    fn drop(&mut self) {
        // Destroy all views
        let view_ids: Vec<_> = self.views.read().unwrap().keys().copied().collect();
        for view_id in view_ids {
            let _ = self.destroy_view(view_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_cycle_chord_is_ctrl_tab_without_cmd_or_option() {
        assert!(is_tab_cycle_chord(48, true, false, false));
        assert!(!is_tab_cycle_chord(48, true, false, true), "Ctrl+Option+Tab is the page's");
        assert!(!is_tab_cycle_chord(48, true, true, false), "Cmd+Ctrl+Tab");
        assert!(!is_tab_cycle_chord(48, false, false, false), "plain Tab");
        assert!(!is_tab_cycle_chord(0, true, false, false), "Ctrl+A");
    }

    #[test]
    fn ctrl_tab_route_reads_the_keycode_of_key_downs_only() {
        let ctrl = 1u64 << 18;
        let never = || -> u16 { panic!("keyCode read for an event that is not a Ctrl keyDown") };
        // A mouse-down (1), a flags-changed (12), a key-up (11): keyCode is not read.
        for kind in [1u64, 11, 12, 14] {
            assert_eq!(ctrl_tab_route(kind, ctrl, never), CtrlTabRoute::NotCtrlTab, "kind {kind}");
        }
        // A keyDown without Ctrl, or with Cmd, is not read either.
        assert_eq!(ctrl_tab_route(10, 0, never), CtrlTabRoute::NotCtrlTab);
        assert_eq!(ctrl_tab_route(10, ctrl | (1 << 20), never), CtrlTabRoute::NotCtrlTab);
        assert_eq!(ctrl_tab_route(10, ctrl, || 48), CtrlTabRoute::Cycle);
        assert_eq!(ctrl_tab_route(10, ctrl | (1 << 17), || 48), CtrlTabRoute::Cycle, "Ctrl+Shift+Tab");
        assert_eq!(ctrl_tab_route(10, ctrl | (1 << 19), || 48), CtrlTabRoute::ToPage, "Ctrl+Option+Tab");
        assert_eq!(ctrl_tab_route(10, ctrl, || 0), CtrlTabRoute::NotCtrlTab, "Ctrl+A");
    }

    #[test]
    fn a_claimed_ctrl_tab_swallows_exactly_its_tab_release() {
        assert!(!take_tab_up(48), "nothing owed yet");
        owe_tab_up();
        assert!(!take_tab_up(59), "the Ctrl release is not it");
        assert!(take_tab_up(48), "the Tab release is swallowed, Ctrl down or not");
        assert!(!take_tab_up(48), "once");
        owe_tab_up();
        tab_pressed(0);
        tab_pressed(48);
        assert!(!take_tab_up(48), "a later Tab press owns its own release");
    }

    #[test]
    fn a_release_is_for_the_view_that_heard_the_press() {
        let (bar, page) = (ViewId::new(), ViewId::new());
        assert!(key_released_in(36, page), "a press nobody noted");
        key_pressed_in(36, bar);
        key_pressed_in(0, page);
        assert!(!key_released_in(36, page), "pressed in the bar");
        assert!(key_released_in(36, page), "once");
        assert!(key_released_in(0, page));
        // A release that never came: the next press says whose the key is.
        key_pressed_in(36, bar);
        key_pressed_in(36, page);
        assert!(key_released_in(36, page));
    }

    #[test]
    fn test_view_id_uniqueness() {
        let id1 = ViewId::new();
        let id2 = ViewId::new();
        let id3 = ViewId::new();

        assert_ne!(id1, id2);
        assert_ne!(id2, id3);
        assert_ne!(id1, id3);
    }

    #[test]
    fn test_bounds() {
        let bounds = Bounds::new(10, 20, 800, 600);
        assert_eq!(bounds.x, 10);
        assert_eq!(bounds.y, 20);
        assert_eq!(bounds.width, 800);
        assert_eq!(bounds.height, 600);
    }

    #[test]
    fn test_viewhost_creation() {
        let host = ViewHost::new();
        assert_eq!(host.view_count(), 0);
    }

    /// View lifecycle over a REAL X11 window.
    ///
    /// This replaces `test_view_lifecycle_stub`, which exercised the removed
    /// non-Windows stub — the one that returned Ok with `hwnd_raw: 0`. That
    /// test passed for a view that had no native window at all, so it asserted
    /// the bookkeeping of a fiction. Same lifecycle assertions, real window.
    ///
    /// Skips without a display: no X server is an environment fact, not a
    /// defect, and a suite that goes red for having no monitor gets ignored.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn test_view_lifecycle_on_x11() {
        if std::env::var("DISPLAY").map(|d| d.is_empty()).unwrap_or(true) {
            eprintln!("SKIP: no DISPLAY");
            return;
        }
        let host = ViewHost::new();
        let bounds = Bounds::new(0, 0, 800, 600);

        let parent = host
            .create_main_window(MainWindowConfig {
                title: "viewhost lifecycle".to_string(),
                width: 800,
                height: 600,
                resizable: true,
                centered: false,
            })
            .expect("X11 main window");

        let view_id = host.create_view(parent, bounds).unwrap();
        assert_eq!(host.view_count(), 1);

        assert_eq!(host.get_bounds(view_id).unwrap(), bounds);

        let new_bounds = Bounds::new(10, 10, 1024, 768);
        host.set_bounds(view_id, new_bounds).unwrap();
        assert_eq!(host.get_bounds(view_id).unwrap(), new_bounds);

        host.destroy_view(view_id).unwrap();
        assert_eq!(host.view_count(), 0);
    }

    #[test]
    fn test_bounds_clone() {
        let b1 = Bounds::new(10, 20, 800, 600);
        let b2 = b1;

        assert_eq!(b1, b2);
        assert_eq!(b1.x, b2.x);
        assert_eq!(b1.y, b2.y);
        assert_eq!(b1.width, b2.width);
        assert_eq!(b1.height, b2.height);
    }

    #[test]
    fn test_view_id_clone() {
        let id1 = ViewId::new();
        let id2 = id1;

        // Cloned IDs should be equal
        assert_eq!(id1, id2);
        assert_eq!(id1.raw(), id2.raw());
    }
}

// ============================================================================
// ViewHostTrait for the Linux (X11) ViewHost — ported seam, wave-4.
// create_view through the TRAIT is refused loudly: the trait's WindowHandle
// is `()` on this platform, and an X11 view cannot be created without a real
// parent window. Callers that can supply one use the concrete API; a silent
// stub here would recreate the hwnd_raw:0 phantom-view defect this tree
// removed in #59.
// ============================================================================
impl ViewHostTrait for ViewHost {
    fn create_view(
        &self,
        _parent: WindowHandle,
        _bounds: Bounds,
    ) -> Result<ViewId, ViewHostError> {
        Err(ViewHostError::WindowCreation(
            "trait create_view has no X11 parent; use ViewHost::create_view(parent_window, bounds)"
                .into(),
        ))
    }

    fn resize_view(&self, view_id: ViewId, bounds: Bounds) -> Result<(), ViewHostError> {
        self.set_bounds(view_id, bounds)
    }

    fn destroy_view(&self, view_id: ViewId) -> Result<(), ViewHostError> {
        self.destroy_view(view_id)
    }

    fn set_visible(&self, view_id: ViewId, visible: bool) -> Result<(), ViewHostError> {
        self.set_visible(view_id, visible)
    }

    fn focus_view(&self, view_id: ViewId) -> Result<(), ViewHostError> {
        self.focus_view(view_id)
    }

    fn pump_messages(&self) -> bool {
        self.pump_messages()
    }

    fn get_bounds(&self, view_id: ViewId) -> Result<Bounds, ViewHostError> {
        self.get_bounds(view_id)
    }

    fn get_dpi(&self, view_id: ViewId) -> Result<u32, ViewHostError> {
        self.get_dpi(view_id)
    }
}

/// macOS hands a key equivalent the page did not claim on to the main menu, holding the `NSEvent`
/// by token until the page answers. Other platforms hold nothing, so there is nothing to finish.
/// A no-op so the shared `webview_rustkit.rs` (synced from hiwave-macos, S3) builds off macOS.
#[cfg(not(target_os = "macos"))]
pub fn finish_key_equivalent(_token: u64, _claimed: bool) {}
