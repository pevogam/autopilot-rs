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
use image::ImageResult;
use std::{io, sync::Mutex};

struct Desktop {
    remote: RemoteDesktop,
    session: Session<RemoteDesktop>,
    _cast: Screencast,
    stream: Stream,
    devices: DeviceType,
    last_position: Option<Point>,
}

impl Desktop {
    async fn open() -> io::Result<Self> {
        let remote = RemoteDesktop::new().await.map_err(portal_error)?;
        let cast = Screencast::new().await.map_err(portal_error)?;
        let session = remote
            .create_session(Default::default())
            .await
            .map_err(portal_error)?;
        let result = async {
            remote
                .select_devices(
                    &session,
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
                &session,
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
                .start(&session, None, Default::default())
                .await
                .map_err(portal_error)?
                .response()
                .map_err(portal_error)?;
            let stream =
                selected.streams().first().cloned().ok_or_else(|| {
                    io::Error::other("The portal did not grant access to a monitor")
                })?;
            Ok::<_, io::Error>((stream, selected.devices()))
        }
        .await;
        match result {
            Ok((stream, devices)) => Ok(Self {
                remote,
                session,
                _cast: cast,
                stream,
                devices,
                last_position: None,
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
    if desktop.is_none() {
        *desktop = Some(pollster::block_on(Desktop::open())?);
    }
    let result = operation(desktop.as_mut().unwrap());
    if result
        .as_ref()
        .is_err_and(|error| error.kind() == io::ErrorKind::Other)
    {
        // Do not retry input events: a failed call may already have reached the
        // compositor. Recreate a revoked/disconnected session on the next call.
        *desktop = None;
    }
    result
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
    expect(with_desktop(|desktop| {
        desktop.require(DeviceType::POINTER)?;
        pollster::block_on(desktop.remote.notify_pointer_motion_absolute(
            &desktop.session,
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
    expect(with_desktop(|desktop| {
        desktop.require(DeviceType::POINTER)?;
        pollster::block_on(desktop.remote.notify_pointer_button(
            &desktop.session,
            button,
            key_state(down),
            Default::default(),
        ))
        .map_err(portal_error)
    }));
}

pub(crate) fn toggle_key(keysym: u64, down: bool) {
    expect(with_desktop(|desktop| {
        desktop.require(DeviceType::KEYBOARD)?;
        let keysym = i32::try_from(keysym)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Invalid keyboard symbol"))?;
        pollster::block_on(desktop.remote.notify_keyboard_keysym(
            &desktop.session,
            keysym,
            key_state(down),
            Default::default(),
        ))
        .map_err(portal_error)
    }));
}

pub(crate) fn scroll(direction: ScrollDirection, clicks: u32) {
    expect(with_desktop(|desktop| {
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
                &desktop.session,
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
