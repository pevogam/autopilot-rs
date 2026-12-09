//! Permission-scoped Wayland input through XDG desktop portals.
//!
//! A process-wide session is created lazily and serialized internally. The
//! synchronous public API does not expose D-Bus handles or require an executor.
use crate::bitmap::Bitmap;
use crate::geometry::{Point, Rect, Size};
use crate::mouse::{Button, ScrollDirection};
use ashpd::desktop::{
    Session,
    remote_desktop::{Axis, DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions},
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType, Stream},
};
use futures_util::{FutureExt, StreamExt};
use image::{DynamicImage, ImageError, ImageResult, RgbaImage};
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, Mutex},
};

mod capture;
mod output;
use capture::Capture;
use output::{Geometry, Outputs};

struct Desktop {
    remote: RemoteDesktop,
    session: Arc<Session<RemoteDesktop>>,
    cast: Screencast,
    stream: Stream,
    devices: DeviceType,
    cursor_metadata: bool,
    outputs: Option<Outputs>,
    input_failed: bool,
    closed: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl Desktop {
    async fn open() -> io::Result<Self> {
        let connection = ashpd::zbus::Connection::session()
            .await
            .map_err(|error| io::Error::other(format!("Wayland session bus: {error}")))?;
        let remote = RemoteDesktop::with_connection(connection.clone())
            .await
            .map_err(portal_error)?;
        let cast = Screencast::with_connection(connection)
            .await
            .map_err(portal_error)?;
        let session = Arc::new(
            remote
                .create_session(Default::default())
                .await
                .map_err(portal_error)?,
        );
        let result = async {
            // Poll the watcher through subscription before Start. It owns an
            // Arc so the signal stream cannot borrow the enclosing Desktop.
            let watched = session.clone();
            let subscribed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let ready = subscribed.clone();
            let mut closed: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(async move {
                if let Ok(closed_stream) = watched.receive_closed().await {
                    ready.store(true, std::sync::atomic::Ordering::Relaxed);
                    futures_util::pin_mut!(closed_stream);
                    let _ = closed_stream.next().await;
                }
            });
            futures_util::future::poll_fn(|cx| {
                use std::task::Poll;
                match closed.as_mut().poll(cx) {
                    Poll::Ready(()) => Poll::Ready(Err(io::Error::other(
                        "The Wayland session closed before initialization",
                    ))),
                    Poll::Pending if subscribed.load(std::sync::atomic::Ordering::Relaxed) => {
                        Poll::Ready(Ok(()))
                    }
                    Poll::Pending => Poll::Pending,
                }
            })
            .await?;
            remote
                .select_devices(
                    session.as_ref(),
                    SelectDevicesOptions::default()
                        .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER),
                )
                .await
                .map_err(portal_error)?
                .response()
                .map_err(portal_error)?;
            let modes = cast.available_cursor_modes().await.map_err(portal_error)?;
            let cursor_mode = if modes.contains(CursorMode::METADATA) {
                CursorMode::METADATA
            } else {
                CursorMode::HIDDEN
            };
            cast.select_sources(
                session.as_ref(),
                SelectSourcesOptions::default()
                    .set_sources(SourceType::MONITOR)
                    .set_multiple(false)
                    .set_cursor_mode(cursor_mode),
            )
            .await
            .map_err(portal_error)?
            .response()
            .map_err(portal_error)?;
            let selected = remote
                .start(session.as_ref(), None, Default::default())
                .await
                .map_err(portal_error)?
                .response()
                .map_err(portal_error)?;
            let stream =
                selected.streams().first().cloned().ok_or_else(|| {
                    io::Error::other("The portal did not grant access to a monitor")
                })?;
            Ok::<_, io::Error>((
                stream,
                selected.devices(),
                cursor_mode == CursorMode::METADATA,
                closed,
            ))
        }
        .await;
        match result {
            Ok((stream, devices, cursor_metadata, closed)) => Ok(Self {
                remote,
                session,
                cast,
                stream,
                devices,
                cursor_metadata,
                outputs: None,
                input_failed: false,
                closed,
            }),
            Err(error) => {
                let _ = session.close().await;
                Err(error)
            }
        }
    }

    fn require(&self, device: DeviceType) -> io::Result<()> {
        if self.devices.contains(device) {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "The portal did not grant access to this input device",
            ))
        }
    }

    fn geometry(&mut self) -> io::Result<Geometry> {
        if self.outputs.is_none() {
            self.outputs = Some(Outputs::connect(
                self.stream.position(),
                self.stream.size(),
            )?);
        }
        self.outputs.as_mut().unwrap().geometry()
    }

    fn snapshot(
        &mut self,
        cursor_required: bool,
    ) -> io::Result<(Arc<RgbaImage>, Option<Point>, Size)> {
        // A new consumer stream guarantees this read cannot return our old cache.
        // Capture errors never close the portal session or release held input.
        for _ in 0..2 {
            let before = self.geometry()?;
            let fd = pollster::block_on(
                self.cast
                    .open_pipe_wire_remote(self.session.as_ref(), Default::default()),
            )
            .map_err(portal_error)?;
            let capture = Capture::start(
                fd,
                self.stream.pipe_wire_node_id(),
                self.stream.pipewire_serial(),
                cursor_required,
            )?;
            let (image, cursor) = capture.snapshot()?;
            let after = self.geometry()?;
            if before == after && image.dimensions() == after.pixels {
                return Ok((image, cursor, after.size));
            }
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "Screen stream does not match the live monitor geometry; retry the read",
        ))
    }

    fn size(&mut self) -> io::Result<Size> {
        Ok(self.geometry()?.size)
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        let _ = pollster::block_on(self.session.close());
    }
}

fn portal_error(error: ashpd::Error) -> io::Error {
    io::Error::other(format!("Wayland desktop portal: {error}"))
}

fn with_desktop<T>(operation: impl FnOnce(&mut Desktop) -> io::Result<T>) -> io::Result<T> {
    static DESKTOP: Mutex<Option<Desktop>> = Mutex::new(None);
    let mut desktop = DESKTOP
        .lock()
        .map_err(|_| io::Error::other("Wayland session lock poisoned"))?;
    if desktop
        .as_mut()
        .is_some_and(|desktop| desktop.closed.as_mut().now_or_never().is_some())
    {
        *desktop = None;
        return Err(io::Error::other(
            "The Wayland permission session was closed; retry to request a new session",
        ));
    }
    if desktop.is_none() {
        *desktop = Some(pollster::block_on(Desktop::open())?);
    }
    let result = operation(desktop.as_mut().unwrap());
    if desktop.as_ref().is_some_and(|desktop| desktop.input_failed) {
        *desktop = None;
    }
    result
}

fn with_input<T>(operation: impl FnOnce(&mut Desktop) -> io::Result<T>) -> io::Result<T> {
    with_desktop(|desktop| {
        let result = operation(desktop);
        // A failed notification can mean the input session is disconnected.
        // Never replay it; only a later operation may open a new session.
        desktop.input_failed = result
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::Other);
        result
    })
}

fn expect<T>(result: io::Result<T>) -> T {
    result.unwrap_or_else(|error| panic!("Autopilot Wayland backend: {error}"))
}

fn key_state(down: bool) -> KeyState {
    if down {
        KeyState::Pressed
    } else {
        KeyState::Released
    }
}

pub(crate) fn size() -> Size {
    expect(with_desktop(|desktop| desktop.size()))
}
pub(crate) fn scale() -> f64 {
    expect(with_desktop(|desktop| {
        let geometry = desktop.geometry()?;
        pixel_scale(geometry.pixels, geometry.size)
    }))
}

pub(crate) fn location() -> Point {
    expect(with_desktop(|desktop| {
        if !desktop.cursor_metadata {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "The compositor does not support cursor metadata; mouse::location and smooth_move are unavailable",
            ));
        }
        let (image, cursor, logical) = desktop.snapshot(true)?;
        let scale = pixel_scale(image.dimensions(), logical)?;
        cursor.map(|point| point.scaled(1.0 / scale)).ok_or_else(|| io::Error::new(
            io::ErrorKind::Unsupported, "The compositor has not supplied a visible cursor position for the selected monitor"))
    }))
}

pub(crate) fn move_to(point: Point) {
    expect(with_input(|desktop| {
        desktop.require(DeviceType::POINTER)?;
        pollster::block_on(desktop.remote.notify_pointer_motion_absolute(
            desktop.session.as_ref(),
            desktop.stream.pipe_wire_node_id(),
            point.x,
            point.y,
            Default::default(),
        ))
        .map_err(portal_error)?;
        Ok(())
    }));
}

pub(crate) fn toggle_button(button: Button, down: bool) {
    let button = match button {
        Button::Left => 0x110,
        Button::Right => 0x111,
        Button::Middle => 0x112,
    };
    expect(with_input(|desktop| {
        desktop.require(DeviceType::POINTER)?;
        pollster::block_on(desktop.remote.notify_pointer_button(
            desktop.session.as_ref(),
            button,
            key_state(down),
            Default::default(),
        ))
        .map_err(portal_error)
    }));
}

pub(crate) fn toggle_key(keysym: u64, down: bool) {
    expect(with_input(|desktop| {
        desktop.require(DeviceType::KEYBOARD)?;
        let keysym = i32::try_from(keysym)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Invalid keyboard symbol"))?;
        pollster::block_on(desktop.remote.notify_keyboard_keysym(
            desktop.session.as_ref(),
            keysym,
            key_state(down),
            Default::default(),
        ))
        .map_err(portal_error)
    }));
}

pub(crate) fn scroll(direction: ScrollDirection, clicks: u32) {
    expect(with_input(|desktop| {
        desktop.require(DeviceType::POINTER)?;
        // Chunk very large requests to fit the signed portal argument.
        let mut remaining = clicks;
        while remaining > 0 {
            let count = remaining.min(i32::MAX as u32);
            let steps = match direction {
                ScrollDirection::Up => -(count as i32),
                ScrollDirection::Down => count as i32,
            };
            pollster::block_on(desktop.remote.notify_pointer_axis_discrete(
                desktop.session.as_ref(),
                Axis::Vertical,
                steps,
                Default::default(),
            ))
            .map_err(portal_error)?;
            remaining -= count;
        }
        Ok(())
    }));
}

pub(crate) fn capture_screen() -> ImageResult<Bitmap> {
    capture(None)
}

pub(crate) fn capture_screen_portion(rect: Rect) -> ImageResult<Bitmap> {
    capture(Some(rect))
}

fn capture(rect: Option<Rect>) -> ImageResult<Bitmap> {
    let result = with_desktop(|desktop| {
        let logical = desktop.size()?;
        if let Some(rect) = rect {
            validate_capture_rect(rect, logical)?;
        }
        let (image, _, logical) = desktop.snapshot(false)?;
        bitmap_from_frame(&image, logical, rect)
    });
    // Report backend failures after releasing the shared session lock.
    match result {
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => Err(ImageError::Limits(
            image::error::LimitError::from_kind(image::error::LimitErrorKind::DimensionError),
        )),
        result => Ok(expect(result)),
    }
}

fn pixel_scale(pixels: (u32, u32), logical: Size) -> io::Result<f64> {
    if logical.width <= 0.0 || logical.height <= 0.0 || pixels.0 == 0 || pixels.1 == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid monitor dimensions",
        ));
    }
    let scale = f64::from(pixels.0) / logical.width;
    // xdg-output rounds each logical dimension by up to half a unit. Width's
    // rounding error also affects the expected height through the aspect ratio.
    let aspect_ratio = f64::from(pixels.1) / f64::from(pixels.0);
    let rounding_error = 0.5 * (1.0 + aspect_ratio);
    if (logical.height - logical.width * aspect_ratio).abs() > rounding_error {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "The screen stream has nonuniform scaling",
        ));
    }
    Ok(scale)
}

fn bitmap_from_frame(image: &RgbaImage, logical: Size, rect: Option<Rect>) -> io::Result<Bitmap> {
    let scale = pixel_scale(image.dimensions(), logical)?;
    let Some(rect) = rect else {
        return Ok(Bitmap::new(
            DynamicImage::ImageRgba8(image.clone()),
            Some(scale),
        ));
    };
    validate_capture_rect(rect, logical)?;
    let pixels = rect.scaled(scale).round();
    let x = pixels.origin.x as u32;
    let y = pixels.origin.y as u32;
    let width = (pixels.size.width as u32).min(image.width().saturating_sub(x));
    let height = (pixels.size.height as u32).min(image.height().saturating_sub(y));
    if x >= image.width() || y >= image.height() || width == 0 || height == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Capture rectangle contains no screen pixels",
        ));
    }
    let portion = image::imageops::crop_imm(image, x, y, width, height).to_image();
    Ok(Bitmap::new(DynamicImage::ImageRgba8(portion), Some(scale)))
}

fn validate_capture_rect(rect: Rect, logical: Size) -> io::Result<()> {
    if !Rect::new(Point::ZERO, logical).is_rect_visible(rect)
        || !rect.size.width.is_finite()
        || !rect.size.height.is_finite()
        || rect.size.width <= 0.0
        || rect.size.height <= 0.0
    {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Capture rectangle lies outside the selected monitor",
        ))
    } else {
        Ok(())
    }
}

// Prefer a native GTK dialog on Wayland. The caller retains the existing Linux
// dialog fallbacks if Zenity is not installed or cannot display the alert.
pub(super) fn alert(
    title: &str,
    msg: &str,
    default_button: &str,
    cancel_button: Option<&str>,
) -> Option<crate::alert::Response> {
    let mut command = std::process::Command::new("zenity");
    command
        .arg(if cancel_button.is_some() {
            "--question"
        } else {
            "--info"
        })
        .args([
            "--title",
            title,
            "--text",
            msg,
            "--ok-label",
            default_button,
            "--no-markup",
        ]);
    if let Some(cancel_button) = cancel_button {
        command.args(["--cancel-label", cancel_button]);
    }
    match command.status().ok()?.code()? {
        0 => Some(crate::alert::Response::Default),
        1 => Some(crate::alert::Response::Cancel),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_fractional_scale_and_clips_last_pixel() {
        let image = RgbaImage::from_fn(125, 125, |x, y| image::Rgba([x as u8, y as u8, 0, 255]));
        let logical = Size::new(100.0, 100.0);
        let full = bitmap_from_frame(&image, logical, None).unwrap();
        assert_eq!(full.scale, 1.25);
        assert_eq!(full.size, logical);
        let portion = bitmap_from_frame(
            &image,
            logical,
            Some(Rect::new(Point::new(10.0, 20.0), Size::new(4.0, 8.0))),
        )
        .unwrap();
        assert_eq!(
            portion.image.to_rgba8(),
            image::imageops::crop_imm(&image, 13, 25, 5, 10).to_image()
        );
        let last = bitmap_from_frame(
            &image,
            logical,
            Some(Rect::new(Point::new(99.0, 99.0), Size::new(1.0, 1.0))),
        )
        .unwrap();
        assert_eq!(last.image.width(), 1);
        assert_eq!(last.image.height(), 1);
        assert!(
            bitmap_from_frame(
                &image,
                logical,
                Some(Rect::new(Point::new(99.0, 99.0), Size::new(2.0, 2.0)))
            )
            .is_err()
        );
    }

    #[test]
    fn accepts_rounding_on_both_logical_dimensions() {
        for (pixels, logical) in [
            ((768, 1366), Size::new(614.0, 1093.0)),
            ((1366, 768), Size::new(1093.0, 614.0)),
            ((1080, 1920), Size::new(393.0, 698.0)),
            ((1920, 1080), Size::new(698.0, 393.0)),
        ] {
            assert_eq!(
                pixel_scale(pixels, logical).unwrap(),
                f64::from(pixels.0) / logical.width
            );
        }
    }

    #[test]
    fn rejects_nonuniform_scaling() {
        for (pixels, logical) in [
            ((200, 100), Size::new(100.0, 100.0)),
            ((100, 200), Size::new(100.0, 100.0)),
            ((768, 1366), Size::new(614.0, 1090.0)),
            ((1366, 768), Size::new(1090.0, 614.0)),
        ] {
            assert!(pixel_scale(pixels, logical).is_err());
        }
    }
}
