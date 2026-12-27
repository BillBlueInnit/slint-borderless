#![cfg(windows)]

use std::{cell::Cell, rc::Rc, time::Duration};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::{ComponentHandle, Timer, TimerMode, platform::WindowEvent};
use slint_borderless::{FrameController, FrameError, FrameOptions, LogicalSize};
use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::ClientToScreen,
    UI::Input::KeyboardAndMouse::{GetActiveWindow, SetActiveWindow},
    UI::WindowsAndMessaging::{
        GWL_STYLE, GetClientRect, GetWindowLongPtrW, HTCLOSE, HTMAXBUTTON, MINMAXINFO,
        SendMessageW, SetWindowLongPtrW, WM_GETMINMAXINFO, WM_NCHITTEST, WS_CLIPCHILDREN,
    },
};

slint::slint! {
    #[edition = "1.19"]
    export component TestWindow inherits Window {
        preferred-width: 480px;
        preferred-height: 320px;
        max-width: 700px;
        max-height: 500px;
    }
}

fn window_handle(app: &TestWindow) -> HWND {
    let handle = app.window().window_handle();
    let RawWindowHandle::Win32(handle) = handle.window_handle().unwrap().as_raw() else {
        panic!("expected a Win32 window");
    };
    handle.hwnd.get() as HWND
}

fn track_limits(hwnd: HWND) -> MINMAXINFO {
    let mut info = MINMAXINFO::default();
    unsafe { SendMessageW(hwnd, WM_GETMINMAXINFO, 0, (&raw mut info) as isize) };
    info
}

fn hit_at(hwnd: HWND, from_right: i32, y: i32) -> u32 {
    let mut client = RECT::default();
    unsafe { GetClientRect(hwnd, &mut client) };
    let mut point = POINT {
        x: client.right - from_right,
        y,
    };
    unsafe { ClientToScreen(hwnd, &mut point) };
    let coords = (point.x as u16 as u32) | ((point.y as u16 as u32) << 16);
    unsafe { SendMessageW(hwnd, WM_NCHITTEST, 0, coords as isize) as u32 }
}

#[test]
fn software_window_respects_frame_lifecycle_scale_and_constraints() {
    slint::BackendSelector::new()
        .backend_name(std::env::var("SLINT_BACKEND").unwrap_or_else(|_| "winit-software".into()))
        .select()
        .unwrap();
    let app = TestWindow::new().unwrap();
    let other = TestWindow::new().unwrap();
    let cancelled = FrameController::attach(&app, FrameOptions::default()).unwrap();
    assert!(matches!(
        FrameController::attach(&app, FrameOptions::default()),
        Err(FrameError::AlreadyAttached)
    ));
    cancelled.detach().unwrap();

    let options = FrameOptions {
        minimum_size: Some(LogicalSize {
            width: 160.0,
            height: 100.0,
        }),
        ..Default::default()
    };
    let frame = FrameController::attach(&app, options.clone()).unwrap();
    assert!(matches!(
        FrameController::attach(&app, options.clone()),
        Err(FrameError::AlreadyAttached)
    ));
    let installed = Rc::new(Cell::new(0));
    frame.on_event({
        let installed = installed.clone();
        move |event| {
            if event == slint_borderless::FrameEvent::Installed {
                installed.set(installed.get() + 1);
            }
        }
    });
    // Assertions run outside the event loop, after a real software-rendered HWND exists.
    let expected_installs = Rc::new(Cell::new(1));
    let poll = Timer::default();
    poll.start(TimerMode::Repeated, Duration::from_millis(10), {
        let frame = frame.clone();
        let installed = installed.clone();
        let expected_installs = expected_installs.clone();
        move || {
            if installed.get() >= expected_installs.get() || frame.last_error().is_some() {
                slint::quit_event_loop().unwrap();
            }
        }
    });
    let timeout = Timer::default();
    timeout.start(TimerMode::SingleShot, Duration::from_secs(5), || {
        slint::quit_event_loop().unwrap()
    });
    app.show().unwrap();
    other.show().unwrap();
    slint::run_event_loop_until_quit().unwrap();
    assert!(
        frame.is_attached(),
        "installation error: {:?}",
        frame.last_error()
    );
    assert!(!cancelled.is_attached());
    assert_eq!(installed.get(), 1);
    assert!(matches!(
        FrameController::attach_window(app.window(), options.clone()),
        Err(FrameError::AlreadyAttached)
    ));

    // Both windows have the same Slint constraints. The unframed one gives
    // the backend's real maximum, including the native decoration adjustment.
    let unframed = track_limits(window_handle(&other));
    let framed = track_limits(window_handle(&app));
    assert!(unframed.ptMaxTrackSize.x > 0 && unframed.ptMaxTrackSize.y > 0);
    assert_eq!(
        (framed.ptMaxTrackSize.x, framed.ptMaxTrackSize.y),
        (unframed.ptMaxTrackSize.x, unframed.ptMaxTrackSize.y)
    );
    app.hide().unwrap();
    if app.window().window_handle().window_handle().is_err() {
        expected_installs.set(2);
    }
    app.show().unwrap();
    timeout.restart();
    slint::run_event_loop_until_quit().unwrap();
    assert!(frame.is_attached());
    assert_eq!(
        installed.get(),
        expected_installs.get(),
        "installation error after showing the window again: {:?}",
        frame.last_error()
    );

    let hwnd = window_handle(&app);
    app.window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    assert_eq!(hit_at(hwnd, 69, 24), HTMAXBUTTON);
    app.window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 2.0 });
    assert_eq!(hit_at(hwnd, 69, 24), HTCLOSE);
    let framed = track_limits(hwnd);
    assert_eq!(
        (framed.ptMinTrackSize.x, framed.ptMinTrackSize.y),
        (320, 200)
    );
    let changed_style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 } ^ WS_CLIPCHILDREN;
    unsafe { SetWindowLongPtrW(hwnd, GWL_STYLE, changed_style as _) };
    let active = window_handle(&other);
    unsafe { SetActiveWindow(active) };
    assert_eq!(unsafe { GetActiveWindow() }, active);
    frame.detach().unwrap();
    assert_eq!(unsafe { GetActiveWindow() }, active);
    let restored = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 };
    assert_eq!(restored & WS_CLIPCHILDREN, changed_style & WS_CLIPCHILDREN);
    let immediate = FrameController::attach_window(app.window(), options).unwrap();
    assert_eq!(unsafe { GetActiveWindow() }, active);
    immediate.detach().unwrap();
    app.hide().unwrap();
    other.hide().unwrap();
}
