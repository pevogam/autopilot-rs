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
use image::ImageResult;
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, Mutex},
};

struct Desktop {
    remote: RemoteDesktop,
    session: Arc<Session<RemoteDesktop>>,
    _cast: Screencast,
    stream: Stream,
    devices: DeviceType,
    last_position: Option<Point>,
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
            Ok::<_, io::Error>((stream, selected.devices(), closed))
        }
        .await;
        match result {
            Ok((stream, devices, closed)) => Ok(Self {
                remote,
                session,
                _cast: cast,
                stream,
                devices,
                last_position: None,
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

    fn size(&self) -> io::Result<Size> {
        match self.stream.size() {
            Some((width, height)) if width > 0 && height > 0 => {
                Ok(Size::new(f64::from(width), f64::from(height)))
            }
            _ => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "The portal did not provide the monitor's logical size",
            )),
        }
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
    1.0
}

pub(crate) fn location() -> Point {
    expect(with_desktop(|desktop| {
        desktop.last_position.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "The cursor position is unavailable until a mouse move has been sent",
            )
        })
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
        desktop.last_position = Some(point);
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

pub(crate) fn capture_screen_portion(_rect: Rect) -> ImageResult<Bitmap> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Wayland screen capture requires a PipeWire stream",
    )
    .into())
}
