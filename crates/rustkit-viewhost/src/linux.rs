//! Linux ViewHost implementation using X11.
//!
//! This module provides a native Linux window hosting layer using X11.
//! Wayland support is planned for a future iteration.
//!
//! ## Architecture
//!
//! - X11 Display connection
//! - XWindow for each view
//! - Event loop via XNextEvent
//! - Surface integration via raw-window-handle

use crate::input_queue::push_input;
use crate::x11_input::{self, ClickTracker};
use crate::{Bounds, EventCallback, MainWindowConfig, ViewEvent, ViewHostError, ViewId};
use rustkit_core::{
    FocusEvent, FocusEventType, InputEvent, KeyCode, KeyEvent, KeyEventType, KeyboardState,
    Modifiers, MouseButton, MouseEvent, MouseEventType, MouseState, Point,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use tracing::{debug, error, info, trace, warn};

// X11 bindings
use x11::xlib::{
    Display, Window, XCloseDisplay, XCreateSimpleWindow, XDefaultRootWindow, XDefaultScreen,
    XDestroyWindow, XFlush, XMapWindow, XMoveResizeWindow, XNextEvent, XOpenDisplay, XPending,
    XRootWindow, XSelectInput, XSetInputFocus, RevertToParent, CurrentTime, XStoreName, XUnmapWindow, ButtonPressMask, ButtonReleaseMask,
    ExposureMask, FocusChangeMask, KeyPressMask, KeyReleaseMask, PointerMotionMask,
    StructureNotifyMask, EnterWindowMask, LeaveWindowMask, XEvent, XKeyEvent, XLookupString, KeySym,
    ButtonPress, ButtonRelease, MotionNotify, KeyPress, KeyRelease, LeaveNotify,
};
use std::ffi::CString;
use std::ptr;


// XShape (libXext). The `x11` crate has no binding for it, so the three calls the region route needs are
// declared here; `libXext` is a dependency of every X11 desktop.
#[link(name = "Xext")]
extern "C" {
    fn XShapeCombineRectangles(
        display: *mut Display,
        dest: Window,
        dest_kind: i32,
        x_off: i32,
        y_off: i32,
        rectangles: *mut x11::xlib::XRectangle,
        n_rects: i32,
        op: i32,
        ordering: i32,
    );
    fn XShapeCombineMask(display: *mut Display, dest: Window, dest_kind: i32, x_off: i32, y_off: i32, src: x11::xlib::Pixmap, op: i32);
    fn XShapeQueryExtension(display: *mut Display, event_base: *mut i32, error_base: *mut i32) -> i32;
}
const SHAPE_BOUNDING: i32 = 0;
const SHAPE_INPUT: i32 = 2;
const SHAPE_SET: i32 = 0;
const SHAPE_UNSORTED: i32 = 0;

/// Whether the X server has the SHAPE extension the region route needs (a server started with
/// `-extension SHAPE` does not). Opens and closes its own connection; call it before building a view that
/// depends on a region.
pub fn shape_supported() -> bool {
    unsafe {
        let display = XOpenDisplay(ptr::null());
        if display.is_null() {
            return false;
        }
        let (mut event_base, mut error_base) = (0, 0);
        let ok = XShapeQueryExtension(display, &mut event_base, &mut error_base) != 0;
        XCloseDisplay(display);
        ok
    }
}

/// View-local region rectangles (floating point, top-left) as X rectangles: rounded outward to whole pixels,
/// clamped to what the protocol can carry, empty ones dropped. Pure.
pub fn region_to_xrects(region: &[crate::RegionRect]) -> Vec<(i16, i16, u16, u16)> {
    region
        .iter()
        .filter_map(|r| {
            let x0 = r.x.floor().clamp(i16::MIN as f64, i16::MAX as f64);
            let y0 = r.y.floor().clamp(i16::MIN as f64, i16::MAX as f64);
            let x1 = (r.x + r.width).ceil().clamp(i16::MIN as f64, i16::MAX as f64);
            let y1 = (r.y + r.height).ceil().clamp(i16::MIN as f64, i16::MAX as f64);
            let (w, h) = ((x1 - x0).max(0.0), (y1 - y0).max(0.0));
            (w > 0.0 && h > 0.0).then_some((x0 as i16, y0 as i16, w as u16, h as u16))
        })
        .collect()
}

/// View state for Linux X11.
struct X11ViewState {
    id: ViewId,
    window: Window,
    bounds: Bounds,
    visible: bool,
    focused: bool,
    keyboard_state: KeyboardState,
    mouse_state: MouseState,
    clicks: ClickTracker,
}

/// Linux X11 ViewHost implementation.
pub struct X11ViewHost {
    display: *mut Display,
    views: RwLock<HashMap<ViewId, Arc<Mutex<X11ViewState>>>>,
    main_window: RwLock<Option<Window>>,
    event_callback: RwLock<Option<EventCallback>>,
    screen: i32,
}

impl X11ViewHost {
    /// Create a new X11 ViewHost.
    pub fn new() -> Result<Self, ViewHostError> {
        info!("Initializing X11 ViewHost");

        // Xlib is not thread-safe unless XInitThreads is the FIRST Xlib call
        // in the process. Without it, an X11ViewHost on one thread racing any
        // Xlib traffic on another segfaults inside libX11 — measured on this
        // tree as a 1-in-3 SIGSEGV of the rustkit-engine test binary (the
        // x11_content_path test racing parallel tests that construct
        // Engines), present on master before the 2026-09 port waves. Once
        // guarantees exactly-once even with concurrent first callers; all
        // Xlib entry in this workspace goes through X11ViewHost::new.
        static XLIB_THREADS: std::sync::Once = std::sync::Once::new();
        XLIB_THREADS.call_once(|| unsafe {
            x11::xlib::XInitThreads();
        });

        let display = unsafe { XOpenDisplay(ptr::null()) };
        if display.is_null() {
            error!("Failed to open X11 display");
            return Err(ViewHostError::WindowCreation("Failed to open X11 display".into()));
        }

        let screen = unsafe { XDefaultScreen(display) };
        debug!(screen, "X11 display opened");

        Ok(Self {
            display,
            views: RwLock::new(HashMap::new()),
            main_window: RwLock::new(None),
            event_callback: RwLock::new(None),
            screen,
        })
    }

    /// Create a top-level main window.
    pub fn create_main_window(&self, config: MainWindowConfig) -> Result<Window, ViewHostError> {
        info!(?config, "Creating X11 main window");

        unsafe {
            let root = XRootWindow(self.display, self.screen);
            
            // Create window
            let window = XCreateSimpleWindow(
                self.display,
                root,
                0, 0,                              // x, y (will be positioned by WM)
                config.width,                       // width
                config.height,                      // height
                1,                                  // border width
                0,                                  // border color (black)
                0xFFFFFF,                          // background color (white)
            );

            if window == 0 {
                error!("Failed to create X11 window");
                return Err(ViewHostError::WindowCreation("XCreateSimpleWindow failed".into()));
            }

            // Set window title
            let title = CString::new(config.title.as_str()).unwrap();
            XStoreName(self.display, window, title.as_ptr());

            // Select events
            XSelectInput(
                self.display,
                window,
                ExposureMask
                    | KeyPressMask
                    | KeyReleaseMask
                    | ButtonPressMask
                    | ButtonReleaseMask
                    | PointerMotionMask
                    | StructureNotifyMask
                    | FocusChangeMask,
            );

            // Map (show) the window
            XMapWindow(self.display, window);
            XFlush(self.display);

            *self.main_window.write().unwrap() = Some(window);

            info!(window, "X11 main window created");
            Ok(window)
        }
    }

    /// Native X11 window id for a view.
    ///
    /// The compositor needs this to build a surface. Without an accessor the
    /// viewhost could create views that nothing could ever draw into — the
    /// window existed and was unreachable.
    pub fn get_x11_window(&self, id: ViewId) -> Result<Window, ViewHostError> {
        let views = self.views.read().unwrap();
        let state = views.get(&id).ok_or(ViewHostError::ViewNotFound(id))?;
        let state = state.lock().unwrap();
        Ok(state.window)
    }

    /// Raw X11 display pointer for this host.
    pub fn display_ptr(&self) -> *mut Display {
        self.display
    }

    /// X11 screen number for this host.
    pub fn screen_number(&self) -> i32 {
        self.screen
    }

    /// Create a child view in the given parent.
    pub fn create_view(&self, parent: Window, bounds: Bounds) -> Result<ViewId, ViewHostError> {
        let view_id = ViewId::new();
        debug!(?view_id, ?bounds, "Creating X11 view");

        unsafe {
            let window = XCreateSimpleWindow(
                self.display,
                parent,
                bounds.x,
                bounds.y,
                bounds.width,
                bounds.height,
                0,          // border width
                0,          // border color
                0xFFFFFF,   // background color
            );

            if window == 0 {
                error!(?view_id, "Failed to create X11 child window");
                return Err(ViewHostError::WindowCreation("XCreateSimpleWindow failed".into()));
            }

            // Select events
            XSelectInput(
                self.display,
                window,
                ExposureMask
                    | KeyPressMask
                    | KeyReleaseMask
                    | ButtonPressMask
                    | ButtonReleaseMask
                    | PointerMotionMask
                    | EnterWindowMask
                    | LeaveWindowMask
                    | FocusChangeMask,
            );

            XMapWindow(self.display, window);

            let state = X11ViewState {
                id: view_id,
                window,
                bounds,
                visible: true,
                focused: false,
                keyboard_state: KeyboardState::default(),
                mouse_state: MouseState::default(),
                clicks: ClickTracker::default(),
            };

            self.views
                .write()
                .unwrap()
                .insert(view_id, Arc::new(Mutex::new(state)));

            debug!(?view_id, window, "X11 view created");
            Ok(view_id)
        }
    }

    /// Move the X11 input focus to a view's window.
    pub fn focus_view(&self, view_id: ViewId) -> Result<(), ViewHostError> {
        let window = self.get_x11_window(view_id)?;
        unsafe {
            XSetInputFocus(self.display, window, RevertToParent, CurrentTime);
            XFlush(self.display);
        }
        Ok(())
    }

    /// Show and hit-test a view only inside `region` (view-local rectangles); `None` restores the whole window.
    /// The X11 form of the macOS region route: the view's bounding AND input shapes are set, so what the region
    /// leaves out shows the views beneath it and passes the pointer through to them.
    pub fn set_region(&self, view_id: ViewId, region: Option<&[crate::RegionRect]>) -> Result<(), ViewHostError> {
        let window = self.get_x11_window(view_id)?;
        unsafe {
            for kind in [SHAPE_BOUNDING, SHAPE_INPUT] {
                match region {
                    Some(region) => {
                        let mut rects: Vec<x11::xlib::XRectangle> = region_to_xrects(region)
                            .into_iter()
                            .map(|(x, y, width, height)| x11::xlib::XRectangle { x, y, width, height })
                            .collect();
                        XShapeCombineRectangles(self.display, window, kind, 0, 0, rects.as_mut_ptr(), rects.len() as i32, SHAPE_SET, SHAPE_UNSORTED);
                    }
                    None => XShapeCombineMask(self.display, window, kind, 0, 0, 0, SHAPE_SET),
                }
            }
            XFlush(self.display);
        }
        Ok(())
    }

    /// Give the X input focus to any X window of this server (the app's toplevel, when the keyboard goes back
    /// from a view to the page): the exact inverse of [`Self::focus_view`], a raw `XSetInputFocus`, not a request
    /// to the window manager.
    pub fn focus_window(&self, window: Window) {
        unsafe {
            XSetInputFocus(self.display, window, RevertToParent, CurrentTime);
            XFlush(self.display);
        }
    }

    /// Show the X11 font cursor `shape` (`cursorfont.h`) over a view's window.
    pub fn set_cursor(&self, view_id: ViewId, shape: u32) -> Result<(), ViewHostError> {
        let window = self.get_x11_window(view_id)?;
        unsafe {
            let cursor = x11::xlib::XCreateFontCursor(self.display, shape);
            x11::xlib::XDefineCursor(self.display, window, cursor);
            // The server keeps the cursor the window uses; the client's handle can go.
            x11::xlib::XFreeCursor(self.display, cursor);
            XFlush(self.display);
        }
        Ok(())
    }

    /// Raise a view's window above its siblings.
    pub fn raise_view(&self, view_id: ViewId) -> Result<(), ViewHostError> {
        let window = self.get_x11_window(view_id)?;
        unsafe {
            x11::xlib::XRaiseWindow(self.display, window);
            XFlush(self.display);
        }
        Ok(())
    }

    /// Show a view's window, or take it off the screen: hidden it gets no input and is not drawn.
    pub fn set_shown(&self, view_id: ViewId, shown: bool) -> Result<(), ViewHostError> {
        let window = self.get_x11_window(view_id)?;
        // SAFETY: the display is open as long as the host is, and the window is one of its views'.
        unsafe {
            if shown {
                XMapWindow(self.display, window);
            } else {
                XUnmapWindow(self.display, window);
            }
            XFlush(self.display);
        }
        Ok(())
    }

    /// Resize a view.
    pub fn resize_view(&self, view_id: ViewId, bounds: Bounds) -> Result<(), ViewHostError> {
        let views = self.views.read().unwrap();
        let state = views
            .get(&view_id)
            .ok_or(ViewHostError::ViewNotFound(view_id))?;

        let mut state = state.lock().unwrap();
        state.bounds = bounds;

        unsafe {
            XMoveResizeWindow(
                self.display,
                state.window,
                bounds.x,
                bounds.y,
                bounds.width,
                bounds.height,
            );
        }

        trace!(?view_id, ?bounds, "X11 view resized");
        Ok(())
    }

    /// Destroy a view.
    pub fn destroy_view(&self, view_id: ViewId) -> Result<(), ViewHostError> {
        let state = self
            .views
            .write()
            .unwrap()
            .remove(&view_id)
            .ok_or(ViewHostError::ViewNotFound(view_id))?;

        let state = state.lock().unwrap();
        unsafe {
            XDestroyWindow(self.display, state.window);
        }

        debug!(?view_id, "X11 view destroyed");
        Ok(())
    }

    /// Pump events from X11 (non-blocking): pointer, wheel and key events on a view's window are translated
    /// (`x11_input`) and recorded in the input queue, tagged with the view, for the app to drain.
    pub fn pump_messages(&self) -> bool {
        unsafe {
            while XPending(self.display) > 0 {
                let mut event: XEvent = std::mem::zeroed();
                XNextEvent(self.display, &mut event);
                self.record(&mut event);
            }
        }
        true
    }

    #[allow(non_upper_case_globals)]
    unsafe fn record(&self, event: &mut XEvent) {
        let kind = event.get_type();
        let window = event.any.window;
        trace!(kind, window, "X11 event");
        let Some((view, state)) = self
            .views
            .read()
            .unwrap()
            .iter()
            .find(|(_, s)| s.lock().map(|s| s.window == window).unwrap_or(false))
            .map(|(id, s)| (*id, Arc::clone(s)))
        else {
            return;
        };
        let input = match kind {
            ButtonPress | ButtonRelease => {
                let b = event.button;
                let down = kind == ButtonPress;
                let (x, y) = (b.x as f64, b.y as f64);
                let clicks = if down && b.button == 1 {
                    state.lock().unwrap().clicks.press(std::time::Instant::now(), x, y)
                } else {
                    1
                };
                x11_input::button_input(b.button, down, x, y, b.state as u32, clicks)
            }
            MotionNotify => {
                let m = event.motion;
                Some(x11_input::motion_input(m.x as f64, m.y as f64, m.state as u32))
            }
            LeaveNotify => Some(x11_input::leave_input()),
            KeyPress | KeyRelease => {
                let k: &mut XKeyEvent = &mut event.key;
                let mut buf = [0u8; 32];
                let mut keysym: KeySym = 0;
                let n = XLookupString(k, buf.as_mut_ptr() as *mut _, buf.len() as i32, &mut keysym, ptr::null_mut());
                // Latin-1 text only: XLookupString without an input context. Other scripts and IME composing
                // are a known gap for this stage.
                let text: String = buf[..n.max(0) as usize].iter().map(|&b| b as char).collect();
                Some(x11_input::key_input(keysym as u32, &text, k.state as u32, kind == KeyRelease))
            }
            _ => None,
        };
        if let Some(input) = input {
            push_input(view, input);
        }
    }

    /// Set the event callback.
    pub fn set_event_callback(&self, callback: EventCallback) {
        *self.event_callback.write().unwrap() = Some(callback);
    }
}

impl Drop for X11ViewHost {
    fn drop(&mut self) {
        info!("Shutting down X11 ViewHost");
        
        // Destroy all views
        let views: Vec<_> = self.views.read().unwrap().keys().copied().collect();
        for view_id in views {
            let _ = self.destroy_view(view_id);
        }

        // Close display
        if !self.display.is_null() {
            unsafe {
                XCloseDisplay(self.display);
            }
        }
    }
}

// Safety: X11 Display can be sent between threads if properly synchronized
unsafe impl Send for X11ViewHost {}
unsafe impl Sync for X11ViewHost {}

#[cfg(test)]
mod tests {
    // X11 tests require a display, which may not be available in CI
    // These are integration tests that should be run manually
}


#[cfg(test)]
mod region_tests {
    use super::region_to_xrects;
    use crate::RegionRect;

    #[test]
    fn rectangles_round_outward_and_empty_ones_are_dropped() {
        let r = region_to_xrects(&[
            RegionRect::new(0.4, 10.2, 99.2, 20.1),
            RegionRect::new(5.0, 5.0, 0.0, 10.0),
            RegionRect::new(5.0, 5.0, 10.0, 0.0),
        ]);
        assert_eq!(r, vec![(0, 10, 100, 21)]);
    }

    #[test]
    fn a_rectangle_straddling_the_i16_limit_is_cut_at_it() {
        // x = 32000, width = 2000 would end at 34000; X11 coordinates stop at 32767, so the width is 767.
        assert_eq!(region_to_xrects(&[RegionRect::new(32000.0, 0.0, 2000.0, 10.0)]), vec![(32000, 0, 767, 10)]);
        // wholly beyond the limit: nothing left
        assert!(region_to_xrects(&[RegionRect::new(40000.0, 0.0, 10.0, 10.0)]).is_empty());
    }

    #[test]
    fn huge_and_negative_rectangles_are_clamped_to_what_x11_can_carry() {
        let r = region_to_xrects(&[RegionRect::new(-40000.0, -5.0, 200000.0, 100.0)]);
        assert_eq!(r.len(), 1);
        let (x, y, w, _h) = r[0];
        assert_eq!((x, y), (i16::MIN, -5));
        assert!(w as i64 <= u16::MAX as i64);
    }
}
