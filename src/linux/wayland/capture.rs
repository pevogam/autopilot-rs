//! One fresh PipeWire read per synchronous query. Reusing the permission session
//! does not mean reusing an image captured before the caller's latest input.
//! All PipeWire objects stay on their own thread.
use crate::geometry::Point;
use image::RgbaImage;
use pipewire::{self as pw, spa};
use spa::{param::video::VideoFormat, pod::Pod};
use std::{
    io,
    os::fd::OwnedFd,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Default)]
struct State {
    image: Option<Arc<RgbaImage>>,
    cursor: Option<Point>,
    error: Option<String>,
    cursor_required: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    ready: Condvar,
    stop: AtomicBool,
}

impl Shared {
    fn fail(&self, error: impl std::fmt::Display) {
        let mut state = self.state.lock().unwrap();
        state.error = Some(error.to_string());
        self.ready.notify_all();
    }
}

pub(super) struct Capture {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    pub(super) fn start(
        fd: OwnedFd,
        node: u32,
        serial: Option<u64>,
        cursor_required: bool,
    ) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                cursor_required,
                ..Default::default()
            }),
            ..Default::default()
        });
        let worker = shared.clone();
        let thread = thread::Builder::new()
            .name("autopilot-pipewire".into())
            .spawn(move || {
                if let Err(error) = run(fd, node, serial, worker.clone()) {
                    worker.fail(error);
                }
            })?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    pub(super) fn snapshot(&self) -> io::Result<(Arc<RgbaImage>, Option<Point>)> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| io::Error::other("PipeWire frame lock poisoned"))?;
        loop {
            if let Some(error) = &state.error {
                return Err(io::Error::other(format!("PipeWire capture: {error}")));
            }
            if let Some(image) = &state.image
                && (!state.cursor_required || state.cursor.is_some())
            {
                return Ok((image.clone(), state.cursor));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    if state.image.is_some() {
                        "A PipeWire screen frame arrived, but no visible cursor position was received within 5 seconds for the selected monitor"
                    } else {
                        "No PipeWire screen frame received within 5 seconds"
                    },
                ));
            }
            (state, _) = self
                .shared
                .ready
                .wait_timeout(state, remaining)
                .map_err(|_| io::Error::other("PipeWire frame lock poisoned"))?;
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct StreamData {
    format: spa::param::video::VideoInfoRaw,
    shared: Arc<Shared>,
}

fn pod_bytes(object: spa::pod::Object) -> io::Result<Vec<u8>> {
    spa::pod::serialize::PodSerializer::serialize(
        io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    )
    .map(|value| value.0.into_inner())
    .map_err(|error| io::Error::other(format!("PipeWire parameter: {error:?}")))
}

fn buffer_parameters() -> io::Result<Vec<Vec<u8>>> {
    use spa::pod::{Property, Value};
    use spa::utils::{Id, SpaTypes};
    // Request mapped system memory, avoiding GPU-specific DMA-BUF imports.
    let buffers = spa::pod::object!(
        SpaTypes::ObjectParamBuffers,
        spa::param::ParamType::Buffers,
        Property::new(
            spa::sys::SPA_PARAM_BUFFERS_dataType,
            Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Flags {
                    default: (1 << spa::sys::SPA_DATA_MemPtr) | (1 << spa::sys::SPA_DATA_MemFd),
                    flags: vec![],
                },
            )))
        )
    );
    let cursor_header = (std::mem::size_of::<spa::sys::spa_meta_cursor>()
        + std::mem::size_of::<spa::sys::spa_meta_bitmap>()) as i32;
    let cursor = spa::pod::object!(
        SpaTypes::ObjectParamMeta,
        spa::param::ParamType::Meta,
        Property::new(
            spa::sys::SPA_PARAM_META_type,
            Value::Id(Id(spa::sys::SPA_META_Cursor))
        ),
        // Producers choose their cursor bitmap size; a fixed size can omit metadata.
        Property::new(
            spa::sys::SPA_PARAM_META_size,
            Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Range {
                    default: cursor_header + 64 * 64 * 4,
                    min: cursor_header + 4,
                    max: cursor_header + 1024 * 1024 * 4,
                },
            )))
        )
    );
    Ok(vec![pod_bytes(buffers)?, pod_bytes(cursor)?])
}

fn run(fd: OwnedFd, node: u32, serial: Option<u64>, shared: Arc<Shared>) -> io::Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(io::Error::other)?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(io::Error::other)?;
    let core = context.connect_fd_rc(fd, None).map_err(io::Error::other)?;
    let errors = shared.clone();
    let _core_listener = core
        .add_listener_local()
        .error(move |_, _, _, message| errors.fail(message))
        .register();
    let mut properties = pw::properties::properties! {
        *pw::keys::NODE_NAME => "autopilot-screen",
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
        *pw::keys::NODE_DONT_RECONNECT => "true",
    };
    if let Some(serial) = serial {
        properties.insert(*pw::keys::TARGET_OBJECT, serial.to_string());
    }
    let stream = pw::stream::StreamBox::new(&core, "autopilot-screen", properties)
        .map_err(io::Error::other)?;
    let data = StreamData {
        format: Default::default(),
        shared: shared.clone(),
    };
    let _listener = stream
        .add_local_listener_with_user_data(data)
        .state_changed(|_, data, old, new| match new {
            pw::stream::StreamState::Error(error) => data.shared.fail(error),
            pw::stream::StreamState::Unconnected if old != pw::stream::StreamState::Unconnected => {
                data.shared.fail("Screen stream disconnected")
            }
            _ => {}
        })
        .param_changed(|stream, data, id, param| {
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Some(param) = param else {
                return;
            };
            if data.format.parse(param).is_err() {
                data.shared.fail("Unsupported screen stream format");
                return;
            }
            let result = buffer_parameters().and_then(|bytes| {
                let mut pods: Vec<&Pod> = bytes
                    .iter()
                    .map(|bytes| Pod::from_bytes(bytes).unwrap())
                    .collect();
                stream.update_params(&mut pods).map_err(io::Error::other)
            });
            if let Err(error) = result {
                data.shared.fail(error);
            }
        })
        .process(|stream, data| {
            while let Some(mut buffer) = stream.dequeue_buffer() {
                let cursor = buffer
                    .find_meta::<spa::buffer::meta::MetaCursor>()
                    .filter(|cursor| cursor.is_valid())
                    .map(|cursor| cursor.position())
                    .filter(|position| position.x >= 0 && position.y >= 0)
                    .map(|position| Point::new(f64::from(position.x), f64::from(position.y)));
                if let Some(cursor) = cursor {
                    data.shared.state.lock().unwrap().cursor = Some(cursor);
                    data.shared.ready.notify_all();
                }
                let Some(plane) = buffer.datas_mut().first_mut() else {
                    continue;
                };
                // Cursor-only updates can contain an empty pixel chunk.
                if plane.chunk().size() == 0 {
                    if completed(&data.shared) {
                        return;
                    }
                    continue;
                }
                if plane
                    .chunk()
                    .flags()
                    .contains(spa::buffer::ChunkFlags::CORRUPTED)
                {
                    continue;
                }
                let offset = plane.chunk().offset();
                let size = plane.chunk().size();
                let stride = plane.chunk().stride();
                let dimensions = data.format.size();
                let Some(bytes) = plane.data() else {
                    data.shared.fail("Screen buffer is not CPU-readable");
                    return;
                };
                match decode_frame(
                    bytes,
                    offset,
                    size,
                    stride,
                    dimensions.width,
                    dimensions.height,
                    data.format.format(),
                ) {
                    Ok(image) => {
                        data.shared.state.lock().unwrap().image = Some(Arc::new(image));
                        data.shared.ready.notify_all();
                        if completed(&data.shared) {
                            return;
                        }
                    }
                    Err(error) => data.shared.fail(error),
                }
            }
        })
        .register()
        .map_err(io::Error::other)?;
    let format = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaType,
            Id,
            spa::param::format::MediaType::Video
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaSubtype,
            Id,
            spa::param::format::MediaSubtype::Raw
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::RGBx,
            VideoFormat::BGRA,
            VideoFormat::RGBA,
            VideoFormat::RGB,
            VideoFormat::BGR
        )
    );
    let bytes = pod_bytes(format)?;
    stream
        .connect(
            spa::utils::Direction::Input,
            if serial.is_some() { None } else { Some(node) },
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut [Pod::from_bytes(&bytes).unwrap()],
        )
        .map_err(io::Error::other)?;
    while !shared.stop.load(Ordering::Relaxed) {
        if mainloop
            .loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(25)))
            < 0
        {
            return Err(io::Error::other("PipeWire event loop failed"));
        }
        if shared.state.lock().unwrap().error.is_some() {
            break;
        }
    }
    Ok(())
}

// Stop only after a frame (and a current cursor, for location queries) has
// arrived on this newly connected stream. Cursor-only buffers may arrive later.
fn completed(shared: &Shared) -> bool {
    let state = shared.state.lock().unwrap();
    let complete = state.image.is_some() && (!state.cursor_required || state.cursor.is_some());
    if complete {
        shared.stop.store(true, Ordering::Relaxed);
    }
    complete
}

// Respect both the valid chunk and row stride: padding is not image data.
fn decode_frame(
    bytes: &[u8],
    offset: u32,
    chunk_size: u32,
    stride: i32,
    width: u32,
    height: u32,
    format: VideoFormat,
) -> io::Result<RgbaImage> {
    let (channels, bgr, alpha) = match format {
        VideoFormat::BGRx => (4, true, false),
        VideoFormat::RGBx => (4, false, false),
        VideoFormat::BGRA => (4, true, true),
        VideoFormat::RGBA => (4, false, true),
        VideoFormat::BGR => (3, true, false),
        VideoFormat::RGB => (3, false, false),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Unsupported PipeWire pixel format",
            ));
        }
    };
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid PipeWire frame dimensions, offset, or stride",
        )
    };
    let row_bytes = (width as usize).checked_mul(channels).ok_or_else(invalid)?;
    let stride = usize::try_from(stride).map_err(|_| invalid())?;
    if width == 0 || height == 0 || stride < row_bytes {
        return Err(invalid());
    }
    let required = (height as usize - 1)
        .checked_mul(stride)
        .and_then(|size| size.checked_add(row_bytes))
        .ok_or_else(invalid)?;
    let start = offset as usize;
    let end = start.checked_add(required).ok_or_else(invalid)?;
    if required > chunk_size as usize || end > bytes.len() {
        return Err(invalid());
    }
    let output_size = (width as usize)
        .checked_mul(height as usize)
        .and_then(|size| size.checked_mul(4))
        .ok_or_else(invalid)?;
    let mut output = Vec::new();
    output
        .try_reserve_exact(output_size)
        .map_err(io::Error::other)?;
    for y in 0..height as usize {
        let row_start = start + y * stride;
        for pixel in bytes[row_start..row_start + row_bytes].chunks_exact(channels) {
            let (r, g, b) = if bgr {
                (pixel[2], pixel[1], pixel[0])
            } else {
                (pixel[0], pixel[1], pixel[2])
            };
            output.extend_from_slice(&[r, g, b, if alpha { pixel[3] } else { 255 }]);
        }
    }
    RgbaImage::from_raw(width, height, output).ok_or_else(invalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_padded_rows_and_chunk_offsets() {
        let bytes = [
            99, 99, 3, 2, 1, 0, 6, 5, 4, 0, 88, 88, 9, 8, 7, 0, 12, 11, 10, 0,
        ];
        let image = decode_frame(&bytes, 2, 18, 10, 2, 2, VideoFormat::BGRx).unwrap();
        assert_eq!(
            image.into_raw(),
            [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]
        );
    }

    #[test]
    fn preserves_alpha_and_handles_three_channels() {
        assert_eq!(
            decode_frame(&[3, 2, 1, 4], 0, 4, 4, 1, 1, VideoFormat::BGRA)
                .unwrap()
                .into_raw(),
            [1, 2, 3, 4]
        );
        assert_eq!(
            decode_frame(&[1, 2, 3], 0, 3, 3, 1, 1, VideoFormat::RGB)
                .unwrap()
                .into_raw(),
            [1, 2, 3, 255]
        );
    }

    #[test]
    fn rejects_truncated_or_invalid_frames() {
        for (offset, size, stride, width, height) in [
            (0, 4, 4, 2, 1),
            (1, 4, 4, 1, 1),
            (0, 3, 4, 1, 1),
            (0, 4, -4, 1, 1),
            (0, 4, 4, 0, 1),
            (0, 4, 4, 1, 0),
            (0, u32::MAX, i32::MAX, u32::MAX, u32::MAX),
        ] {
            assert!(
                decode_frame(
                    &[0; 4],
                    offset,
                    size,
                    stride,
                    width,
                    height,
                    VideoFormat::RGBA
                )
                .is_err()
            );
        }
    }
}
