//! Internal Linux desktop backend selection.
use crate::bitmap::Bitmap;
use crate::geometry::{Point, Rect, Size};
use crate::mouse::{Button, ScrollDirection};
use image::ImageResult;
use std::sync::OnceLock;

#[cfg(feature = "wayland")]
mod wayland;
#[cfg(feature = "x11")]
mod x11;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Backend {
    X11,
    Wayland,
    Disabled,
}

fn select_backend(
    requested: Option<&str>,
    wayland_session: bool,
    x11: bool,
    wayland: bool,
) -> Result<Backend, &'static str> {
    match requested {
        Some("x11") if x11 => Ok(Backend::X11),
        Some("wayland") if wayland => Ok(Backend::Wayland),
        Some("x11") => Err("The x11 Cargo feature is disabled"),
        Some("wayland") => Err("The wayland Cargo feature is disabled"),
        Some(_) => Err("AUTOPILOT_BACKEND must be x11 or wayland"),
        None if wayland && (wayland_session || !x11) => Ok(Backend::Wayland),
        None if x11 => Ok(Backend::X11),
        None => Ok(Backend::Disabled),
    }
}

fn backend() -> Backend {
    static BACKEND: OnceLock<Backend> = OnceLock::new();
    *BACKEND.get_or_init(|| {
        let requested = std::env::var("AUTOPILOT_BACKEND").ok();
        let wayland_session = std::env::var_os("WAYLAND_DISPLAY")
            .is_some_and(|value| !value.is_empty())
            || std::env::var("XDG_SESSION_TYPE").is_ok_and(|value| value == "wayland");
        select_backend(
            requested.as_deref(),
            wayland_session,
            cfg!(feature = "x11"),
            cfg!(feature = "wayland"),
        )
        .unwrap_or_else(|error| panic!("{error}"))
    })
}

macro_rules! dispatch {
    ($name:ident $(, $arg:ident)*) => {{
        let _ = ($(&$arg,)*);
        match backend() {
            #[cfg(feature = "x11")]
            Backend::X11 => x11::$name($($arg),*),
            #[cfg(feature = "wayland")]
            Backend::Wayland => wayland::$name($($arg),*),
            _ => panic!("No Linux desktop backend enabled; enable the x11 or wayland Cargo feature"),
        }
    }};
}

pub(crate) fn size() -> Size {
    dispatch!(size)
}
pub(crate) fn scale() -> f64 {
    dispatch!(scale)
}
pub(crate) fn location() -> Point {
    dispatch!(location)
}
pub(crate) fn move_to(point: Point) {
    dispatch!(move_to, point)
}
pub(crate) fn toggle_button(button: Button, down: bool) {
    dispatch!(toggle_button, button, down)
}
pub(crate) fn toggle_key(keysym: u64, down: bool) {
    dispatch!(toggle_key, keysym, down)
}
pub(crate) fn scroll(direction: ScrollDirection, clicks: u32) {
    dispatch!(scroll, direction, clicks)
}
pub(crate) fn capture_screen() -> ImageResult<Bitmap> {
    if backend() == Backend::Disabled {
        return Err(std::io::Error::other("No Linux desktop backend enabled").into());
    }
    dispatch!(capture_screen)
}

pub(crate) fn capture_screen_portion(rect: Rect) -> ImageResult<Bitmap> {
    if backend() == Backend::Disabled {
        return Err(std::io::Error::other("No Linux desktop backend enabled").into());
    }
    dispatch!(capture_screen_portion, rect)
}

#[cfg(feature = "wayland")]
pub(crate) fn wayland_alert(
    title: &str,
    msg: &str,
    default_button: &str,
    cancel_button: Option<&str>,
) -> Option<crate::alert::Response> {
    if backend() == Backend::Wayland {
        wayland::alert(title, msg, default_button, cancel_button)
    } else {
        None
    }
}

#[cfg(all(test, feature = "x11"))]
pub(crate) fn x11_test_available() -> bool {
    use ::x11::xlib;

    if backend() != Backend::X11 {
        eprintln!("Skipping X11 desktop test: the selected backend is not X11.");
        return false;
    }
    unsafe {
        let display = xlib::XOpenDisplay(std::ptr::null());
        if display.is_null() {
            eprintln!("Skipping X11 desktop test: no X display is available.");
            return false;
        }
        let (mut opcode, mut event, mut error) = (0, 0, 0);
        let xwayland = xlib::XQueryExtension(
            display,
            c"XWAYLAND".as_ptr(),
            &mut opcode,
            &mut event,
            &mut error,
        ) != 0;
        xlib::XCloseDisplay(display);
        if xwayland {
            eprintln!("Skipping X11 desktop test: XWayland display; use Xvfb for these tests.");
        }
        !xwayland
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_session_backend_and_honors_override() {
        assert_eq!(select_backend(None, true, true, true), Ok(Backend::Wayland));
        assert_eq!(select_backend(None, false, true, true), Ok(Backend::X11));
        assert_eq!(
            select_backend(Some("x11"), true, true, true),
            Ok(Backend::X11)
        );
        assert_eq!(
            select_backend(Some("wayland"), false, true, true),
            Ok(Backend::Wayland)
        );
        assert_eq!(select_backend(None, true, true, false), Ok(Backend::X11));
        assert_eq!(
            select_backend(None, false, false, true),
            Ok(Backend::Wayland)
        );
        assert_eq!(
            select_backend(None, false, false, false),
            Ok(Backend::Disabled)
        );
        assert!(select_backend(Some("wayland"), true, true, false).is_err());
        assert!(select_backend(Some("x11"), false, false, true).is_err());
        assert!(select_backend(Some("invalid"), false, true, true).is_err());
    }
}
