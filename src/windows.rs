#![allow(unsafe_op_in_unsafe_fn)]

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    rc::{Rc, Weak},
    time::Duration,
};

use i_slint_core::window::WindowInner;
use raw_window_handle::{HandleError, HasWindowHandle, RawWindowHandle};
use slint::{ComponentHandle, Timer, TimerMode, platform::WindowAdapter};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
    Graphics::{
        Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DwmSetWindowAttribute},
        Gdi::ScreenToClient,
    },
    System::Threading::{GetCurrentProcessId, GetCurrentThreadId},
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        HiDpi::{EnableNonClientDpiScaling, GetDpiForWindow, GetSystemMetricsForDpi},
        Input::KeyboardAndMouse::{TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent},
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            EVENT_OBJECT_CREATE, EVENT_OBJECT_DESTROY, EVENT_OBJECT_SHOW, GWL_STYLE, GetClientRect,
            GetPropW, GetWindowLongPtrW, GetWindowRect, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT,
            HTCAPTION, HTCLIENT, HTCLOSE, HTLEFT, HTMAXBUTTON, HTMINBUTTON, HTNOWHERE, HTRIGHT,
            HTTOP, HTTOPLEFT, HTTOPRIGHT, IsZoomed, MINMAXINFO, NCCALCSIZE_PARAMS, OBJID_WINDOW,
            RemovePropW, SC_CLOSE, SC_MAXIMIZE, SC_MINIMIZE, SC_RESTORE, SM_CXPADDEDBORDER,
            SM_CXSIZEFRAME, SM_CYSIZEFRAME, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE, SWP_NOZORDER, SetPropW, SetWindowLongPtrW, SetWindowPos,
            WINEVENT_OUTOFCONTEXT, WM_GETMINMAXINFO, WM_NCCALCSIZE, WM_NCDESTROY, WM_NCHITTEST,
            WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSELEAVE, WM_NCMOUSEMOVE, WM_SYSCOMMAND,
            WS_CAPTION, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_SYSMENU, WS_THICKFRAME,
        },
    },
};

use crate::{
    CaptionButton, ClientArea, EventHandler, FrameError, FrameEvent, FrameOptions, HorizontalAnchor,
};

const SUBCLASS_ID: usize = 0x534C_4652; // "SLFR"
const DWMWCP_ROUND: u32 = 2;
const FRAME_STYLES: u32 = WS_CAPTION | WS_THICKFRAME | WS_SYSMENU | WS_MINIMIZEBOX | WS_MAXIMIZEBOX;
const FRAME_PROPERTY: &[u16] = &[
    's' as u16, 'l' as u16, 'i' as u16, 'n' as u16, 't' as u16, '-' as u16, 'b' as u16, 'o' as u16,
    'r' as u16, 'd' as u16, 'e' as u16, 'r' as u16, 'l' as u16, 'e' as u16, 's' as u16, 's' as u16,
    0,
];

#[derive(Default)]
struct Frames {
    entries: HashMap<usize, Rc<FrameInner>>,
    hook: HWINEVENTHOOK,
}

impl Drop for Frames {
    fn drop(&mut self) {
        if !self.hook.is_null() {
            unsafe { UnhookWinEvent(self.hook) };
        }
    }
}

thread_local! {
    static FRAMES: RefCell<Frames> = RefCell::default();
}

// Backends can restore their original WNDPROC before destroying an HWND. The
// thread's WinEvent hook still sees destruction when the subclass misses it.
unsafe extern "system" fn window_event(
    _: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    if object != OBJID_WINDOW || child != 0 || hwnd.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let _ = FRAMES.try_with(|frames| {
            for frame in frames.borrow().entries.values() {
                if (event == EVENT_OBJECT_DESTROY && frame.hwnd.get() == hwnd)
                    || !frame.is_attached()
                {
                    frame.schedule_check();
                }
            }
        });
    }));
}

pub struct FrameInner {
    window: Weak<dyn WindowAdapter>,
    automatic: Cell<bool>,
    pending: Cell<Option<Timer>>,
    check_scheduled: Cell<bool>,
    hwnd: Cell<HWND>,
    added_styles: Cell<u32>,
    options: FrameOptions,
    client_areas: RefCell<Vec<ClientArea>>,
    hover: Cell<Option<CaptionButton>>,
    pressed: Cell<Option<CaptionButton>>,
    handler: RefCell<Option<EventHandler>>,
    last_error: RefCell<Option<FrameError>>,
}

impl FrameInner {
    fn reserve(
        window: &slint::Window,
        options: FrameOptions,
        automatic: bool,
    ) -> Result<Rc<Self>, FrameError> {
        validate_options(&options)?;
        let window = Rc::downgrade(&WindowInner::from_pub(window).window_adapter());
        let inner = Rc::new(Self {
            window,
            automatic: Cell::new(automatic),
            pending: Cell::default(),
            check_scheduled: Cell::new(false),
            hwnd: Cell::new(std::ptr::null_mut()),
            added_styles: Cell::new(0),
            client_areas: RefCell::new(options.client_areas.clone()),
            options,
            hover: Cell::new(None),
            pressed: Cell::new(None),
            handler: RefCell::new(None),
            last_error: RefCell::new(None),
        });
        FRAMES.with_borrow_mut(|frames| {
            if frames
                .entries
                .values()
                .any(|frame| frame.window.ptr_eq(&inner.window))
            {
                return Err(FrameError::AlreadyAttached);
            }
            if frames.hook.is_null() {
                frames.hook = unsafe {
                    SetWinEventHook(
                        EVENT_OBJECT_CREATE,
                        EVENT_OBJECT_SHOW,
                        std::ptr::null_mut(),
                        Some(window_event),
                        GetCurrentProcessId(),
                        GetCurrentThreadId(),
                        WINEVENT_OUTOFCONTEXT,
                    )
                };
                if frames.hook.is_null() {
                    return Err(FrameError::WindowHandleUnavailable(
                        std::io::Error::last_os_error().to_string(),
                    ));
                }
            }
            frames
                .entries
                .insert(Rc::as_ptr(&inner) as usize, inner.clone());
            Ok(inner)
        })
    }

    fn release(&self) {
        self.automatic.set(false);
        drop(self.pending.take());
        FRAMES.with_borrow_mut(|frames| {
            frames.entries.remove(&(self as *const Self as usize));
            if frames.entries.is_empty() {
                *frames = Frames::default();
            }
        });
    }

    fn await_window(self: &Rc<Self>) {
        self.schedule_check();
        // An adapter may be dropped without creating a native window, or expose
        // its handle after the creation event. Only pending frames need a retry.
        let weak = Rc::downgrade(self);
        let timer = Timer::default();
        timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            if let Some(frame) = weak.upgrade() {
                frame.check_window();
            }
        });
        self.pending.set(Some(timer));
    }

    fn schedule_check(self: &Rc<Self>) {
        if !self.check_scheduled.replace(true) {
            let weak = Rc::downgrade(self);
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(frame) = weak.upgrade() {
                    frame.check_scheduled.set(false);
                    frame.check_window();
                }
            });
        }
    }

    fn check_window(self: &Rc<Self>) {
        if !self.hwnd.get().is_null() {
            if !self.is_attached() {
                self.destroyed();
            }
            return;
        }
        if !self.automatic.get() {
            return;
        }
        let Some(adapter) = self.window.upgrade() else {
            self.release();
            return;
        };
        if let Err(error) = try_install_window(adapter.window(), self) {
            self.release();
            self.fail(error);
        }
    }

    fn destroyed(self: &Rc<Self>) {
        self.hwnd.set(std::ptr::null_mut());
        if self.automatic.get() {
            self.await_window();
        } else {
            self.release();
        }
        self.pressed.set(None);
        self.set_hover(None);
        self.emit(FrameEvent::Detached);
    }

    fn scale_factor(&self, hwnd: HWND) -> f32 {
        self.window.upgrade().map_or_else(
            || unsafe { GetDpiForWindow(hwnd).max(96) as f32 / 96.0 },
            |adapter| adapter.window().scale_factor(),
        )
    }

    pub fn set_event_handler(&self, handler: Option<EventHandler>) {
        *self.handler.borrow_mut() = handler;
    }

    pub fn set_client_areas(&self, areas: Vec<ClientArea>) {
        *self.client_areas.borrow_mut() = areas;
    }

    pub fn caption_hover(&self) -> Option<CaptionButton> {
        self.hover.get()
    }

    pub fn is_attached(&self) -> bool {
        let hwnd = self.hwnd.get();
        !hwnd.is_null()
            && unsafe { GetPropW(hwnd, FRAME_PROPERTY.as_ptr()) }
                == std::ptr::from_ref(self) as *mut _
    }

    pub fn last_error(&self) -> Option<FrameError> {
        self.last_error.borrow().clone()
    }

    pub fn detach(self: &Rc<Self>) -> Result<(), FrameError> {
        let hwnd = self.hwnd.get();
        if hwnd.is_null() {
            self.release();
            return Ok(());
        }

        unsafe {
            if !self.is_attached() {
                self.automatic.set(false);
                self.destroyed();
                return Ok(());
            }
            if RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID) == 0 {
                return Err(FrameError::NativeDetachFailed);
            }
            RemovePropW(hwnd, FRAME_PROPERTY.as_ptr());

            self.release();
            self.hwnd.set(std::ptr::null_mut());
            if self.added_styles.get() != 0 {
                let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
                SetWindowLongPtrW(hwnd, GWL_STYLE, (style & !self.added_styles.get()) as _);
            }
            self.pressed.set(None);
            refresh_frame(hwnd);
            self.set_hover(None);
            self.emit(FrameEvent::Detached);
        }
        Ok(())
    }

    fn set_hover(&self, hover: Option<CaptionButton>) {
        if self.hover.replace(hover) != hover {
            self.emit(FrameEvent::CaptionHoverChanged(hover));
        }
    }

    fn emit(&self, event: FrameEvent) {
        let handler = self.handler.borrow().clone();
        if let Some(handler) = handler {
            // Never unwind through a Win32 callback boundary.
            let _ = catch_unwind(AssertUnwindSafe(|| handler(event)));
        }
    }

    fn fail(&self, error: FrameError) {
        *self.last_error.borrow_mut() = Some(error.clone());
        self.emit(FrameEvent::Failed(error));
    }

    fn contains_client_area(&self, x: f32, y: f32, client_width: f32) -> bool {
        self.client_areas.borrow().iter().any(|area| {
            let left = match area.anchor {
                HorizontalAnchor::Left => area.origin.x,
                HorizontalAnchor::Right => client_width - area.origin.x - area.size.width,
            };
            x >= left
                && x < left + area.size.width
                && y >= area.origin.y
                && y < area.origin.y + area.size.height
        })
    }
}

pub fn attach<C: ComponentHandle + 'static>(
    component: &C,
    options: FrameOptions,
) -> Result<Rc<FrameInner>, FrameError> {
    let inner = FrameInner::reserve(component.window(), options, true)?;
    inner.await_window();
    Ok(inner)
}

pub fn attach_window(
    window: &slint::Window,
    options: FrameOptions,
) -> Result<Rc<FrameInner>, FrameError> {
    let inner = FrameInner::reserve(window, options, false)?;
    let error = match try_install_window(window, &inner) {
        Ok(true) => return Ok(inner),
        Ok(false) => FrameError::WindowHandleUnavailable(HandleError::Unavailable.to_string()),
        Err(error) => error,
    };
    inner.release();
    Err(error)
}

fn validate_options(options: &FrameOptions) -> Result<(), FrameError> {
    if !options.titlebar_height.is_finite()
        || options.titlebar_height <= 0.0
        || !options.caption_button_width.is_finite()
        || options.caption_button_width <= 0.0
    {
        return Err(FrameError::InvalidOptions);
    }
    Ok(())
}

// Ok(false) means the backend supports native handles but has not created one yet.
fn try_install_window(window: &slint::Window, inner: &Rc<FrameInner>) -> Result<bool, FrameError> {
    if inner.is_attached() {
        return Err(FrameError::AlreadyAttached);
    }

    let persistent = window.window_handle();
    let borrowed = match persistent.window_handle() {
        Ok(handle) => handle,
        Err(HandleError::Unavailable) => return Ok(false),
        Err(error) => {
            // Slint falls back to its borrowed-handle interface when winit's owned
            // handle is still pending. That fallback reports NotSupported.
            if let Some(adapter) = inner.window.upgrade()
                && let Some(native) = adapter.internal(i_slint_core::InternalToken)
                && matches!(native.window_handle_06_rc(), Err(HandleError::Unavailable))
            {
                return Ok(false);
            }
            return Err(FrameError::WindowHandleUnavailable(error.to_string()));
        }
    };
    let RawWindowHandle::Win32(handle) = borrowed.as_raw() else {
        return Err(FrameError::NotAWin32Window);
    };
    let hwnd = handle.hwnd.get() as HWND;

    unsafe {
        if !GetPropW(hwnd, FRAME_PROPERTY.as_ptr()).is_null() {
            return Err(FrameError::AlreadyAttached);
        }

        let raw_inner = Rc::as_ptr(inner);
        if SetPropW(hwnd, FRAME_PROPERTY.as_ptr(), raw_inner as *mut _) == 0
            || SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, raw_inner as usize) == 0
        {
            RemovePropW(hwnd, FRAME_PROPERTY.as_ptr());
            return Err(FrameError::NativeSubclassFailed);
        }

        drop(inner.pending.take());
        let original_style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        inner.added_styles.set(FRAME_STYLES & !original_style);
        inner.hwnd.set(hwnd);
        if inner.added_styles.get() != 0 {
            SetWindowLongPtrW(hwnd, GWL_STYLE, (original_style | FRAME_STYLES) as _);
        }
        let _ = EnableNonClientDpiScaling(hwnd);

        if inner.options.rounded_corners {
            let preference = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                (&preference as *const u32).cast(),
                size_of::<u32>() as u32,
            );
        }

        refresh_frame(hwnd);
        if inner.is_attached() {
            inner.emit(FrameEvent::Installed);
        }
    }
    Ok(true)
}

unsafe fn refresh_frame(hwnd: HWND) {
    SetWindowPos(
        hwnd,
        std::ptr::null_mut(),
        0,
        0,
        0,
        0,
        SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
    );
}

unsafe extern "system" fn subclass_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass_id: usize,
    ref_data: usize,
) -> LRESULT {
    let result = catch_unwind(AssertUnwindSafe(|| {
        // Keep the frame alive across reentrant user callbacks and native messages.
        let frame = FRAMES
            .try_with(|frames| frames.borrow().entries.get(&ref_data).cloned())
            .ok()
            .flatten();
        match frame {
            Some(inner) if inner.hwnd.get() == hwnd => {
                handle_message(&inner, hwnd, message, wparam, lparam)
            }
            _ => DefSubclassProc(hwnd, message, wparam, lparam),
        }
    }));
    result.unwrap_or_else(|_| DefSubclassProc(hwnd, message, wparam, lparam))
}

unsafe fn handle_message(
    inner: &Rc<FrameInner>,
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_GETMINMAXINFO => {
            if let Some(minimum) = inner.options.minimum_size {
                let result = DefSubclassProc(hwnd, message, wparam, lparam);
                let scale = inner.scale_factor(hwnd);
                let info = &mut *(lparam as *mut MINMAXINFO);
                info.ptMinTrackSize.x = dip_to_px(minimum.width, scale);
                info.ptMinTrackSize.y = dip_to_px(minimum.height, scale);
                return result;
            }
        }
        WM_NCCALCSIZE if wparam != 0 => {
            if IsZoomed(hwnd) != 0 {
                let params = &mut *(lparam as *mut NCCALCSIZE_PARAMS);
                let dpi = GetDpiForWindow(hwnd).max(96);
                let x = GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi)
                    + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                let y = GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi)
                    + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                params.rgrc[0].left += x;
                params.rgrc[0].right -= x;
                params.rgrc[0].top += y;
                params.rgrc[0].bottom -= y;
            }
            return 0;
        }
        WM_NCHITTEST => {
            let hit = hit_test(inner, hwnd, lparam);
            if hit != HTNOWHERE {
                return hit as LRESULT;
            }
        }
        WM_NCMOUSEMOVE => {
            inner.set_hover(button_from_hit(wparam as u32));
            let mut tracking = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE | TME_NONCLIENT,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            TrackMouseEvent(&mut tracking);
        }
        WM_NCMOUSELEAVE => {
            inner.pressed.set(None);
            inner.set_hover(None);
        }
        WM_NCLBUTTONDOWN => {
            let pressed = button_from_hit(wparam as u32);
            inner.pressed.set(pressed);
            if pressed.is_some() {
                return 0;
            }
        }
        WM_NCLBUTTONUP => {
            // Like native caption buttons, only act when press and release hit the same button.
            if let Some(button) = button_from_hit(wparam as u32)
                && inner.pressed.take() == Some(button)
            {
                let command = match button {
                    CaptionButton::Minimize => SC_MINIMIZE,
                    CaptionButton::Maximize if IsZoomed(hwnd) != 0 => SC_RESTORE,
                    CaptionButton::Maximize => SC_MAXIMIZE,
                    CaptionButton::Close => SC_CLOSE,
                };
                return DefSubclassProc(hwnd, WM_SYSCOMMAND, command as WPARAM, 0);
            }
        }
        WM_NCDESTROY => {
            RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID);
            RemovePropW(hwnd, FRAME_PROPERTY.as_ptr());
            inner.destroyed();
        }
        _ => {}
    }
    DefSubclassProc(hwnd, message, wparam, lparam)
}

unsafe fn hit_test(inner: &FrameInner, hwnd: HWND, lparam: LPARAM) -> u32 {
    let screen_x = (lparam as i16) as i32;
    let screen_y = ((lparam >> 16) as i16) as i32;
    let dpi = GetDpiForWindow(hwnd).max(96);

    if IsZoomed(hwnd) == 0 {
        let mut window = std::mem::zeroed();
        GetWindowRect(hwnd, &mut window);
        let border_x = GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi)
            + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
        let border_y = GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi)
            + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
        let left = screen_x < window.left + border_x;
        let right = screen_x >= window.right - border_x;
        let top = screen_y < window.top + border_y;
        let bottom = screen_y >= window.bottom - border_y;
        let resize_hit = match (left, right, top, bottom) {
            (true, _, true, _) => HTTOPLEFT,
            (_, true, true, _) => HTTOPRIGHT,
            (true, _, _, true) => HTBOTTOMLEFT,
            (_, true, _, true) => HTBOTTOMRIGHT,
            (true, _, _, _) => HTLEFT,
            (_, true, _, _) => HTRIGHT,
            (_, _, true, _) => HTTOP,
            (_, _, _, true) => HTBOTTOM,
            _ => HTNOWHERE,
        };
        if resize_hit != HTNOWHERE {
            return resize_hit;
        }
    }

    let mut point = POINT {
        x: screen_x,
        y: screen_y,
    };
    ScreenToClient(hwnd, &mut point);
    let mut client = std::mem::zeroed();
    GetClientRect(hwnd, &mut client);
    let scale = inner.scale_factor(hwnd);
    let x = px_to_dip(point.x, scale);
    let y = px_to_dip(point.y, scale);
    let client_width = px_to_dip(client.right, scale);

    if y < 0.0 || y >= inner.options.titlebar_height {
        return HTNOWHERE;
    }

    if let Some(hit) = caption_button_hit(client_width - x, inner.options.caption_button_width) {
        hit
    } else if inner.contains_client_area(x, y, client_width) {
        HTCLIENT
    } else {
        HTCAPTION
    }
}

/// Hit-test the three caption buttons by distance from the client's right edge.
fn caption_button_hit(from_right: f32, button_width: f32) -> Option<u32> {
    if from_right <= 0.0 {
        None
    } else if from_right <= button_width {
        Some(HTCLOSE)
    } else if from_right <= button_width * 2.0 {
        Some(HTMAXBUTTON)
    } else if from_right <= button_width * 3.0 {
        Some(HTMINBUTTON)
    } else {
        None
    }
}

fn button_from_hit(hit: u32) -> Option<CaptionButton> {
    match hit {
        HTMINBUTTON => Some(CaptionButton::Minimize),
        HTMAXBUTTON => Some(CaptionButton::Maximize),
        HTCLOSE => Some(CaptionButton::Close),
        _ => None,
    }
}

fn dip_to_px(value: f32, scale: f32) -> i32 {
    (value * scale).round() as i32
}

fn px_to_dip(value: i32, scale: f32) -> f32 {
    value as f32 / scale
}

#[cfg(test)]
mod tests {
    use super::{caption_button_hit, dip_to_px, px_to_dip};
    use windows_sys::Win32::UI::WindowsAndMessaging::{HTCLOSE, HTMAXBUTTON, HTMINBUTTON};

    #[test]
    fn caption_buttons_are_laid_out_from_the_right_edge() {
        assert_eq!(caption_button_hit(0.0, 46.0), None);
        assert_eq!(caption_button_hit(1.0, 46.0), Some(HTCLOSE));
        assert_eq!(caption_button_hit(46.0, 46.0), Some(HTCLOSE));
        assert_eq!(caption_button_hit(47.0, 46.0), Some(HTMAXBUTTON));
        assert_eq!(caption_button_hit(138.0, 46.0), Some(HTMINBUTTON));
        assert_eq!(caption_button_hit(139.0, 46.0), None);
    }

    #[test]
    fn dpi_conversion_covers_common_windows_scales() {
        assert_eq!(dip_to_px(46.0, 1.0), 46);
        assert_eq!(dip_to_px(46.0, 1.25), 58);
        assert_eq!(dip_to_px(46.0, 1.5), 69);
        assert_eq!(dip_to_px(46.0, 1.75), 81);
        assert_eq!(dip_to_px(46.0, 2.0), 92);
        assert!((px_to_dip(69, 1.5) - 46.0).abs() < f32::EPSILON);
    }
}
