//! A real PipeWire source on a private daemon, with deterministic pixels/cursor.
use super::wayland_display::Geometry;
use pipewire::{self as pw, spa};
use spa::pod::{Pod, Value};
use std::{
    cell::{RefCell, UnsafeCell},
    io,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::Path,
    process::{Child, Command, Stdio},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct Content {
    pub color: u8,
    pub cursor: (f64, f64),
    pub hide_cursor: bool,
    pub corrupt: bool,
    pub freeze_format: bool,
}
pub struct Source {
    daemon: Child,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    pub node: u32,
    socket: std::path::PathBuf,
}
impl Source {
    pub fn start(
        root: &Path,
        geometry: Arc<Mutex<Geometry>>,
        content: Arc<Mutex<Content>>,
    ) -> io::Result<Self> {
        let config = root.join("pipewire.conf");
        std::fs::write(
            &config,
            r#"
context.properties = { core.daemon = true core.name = autopilot-test-pw }
context.spa-libs = { support.* = support/libspa-support }
context.modules = [
 { name = libpipewire-module-protocol-native }
 { name = libpipewire-module-access args = { access.force = unrestricted } }
 { name = libpipewire-module-client-node }
 { name = libpipewire-module-link-factory }
 { name = libpipewire-module-spa-node-factory }
]
context.objects = [ { factory = spa-node-factory args = { factory.name = support.node.driver node.name = Dummy-Driver priority.driver = 20000 } } ]
"#,
        )?;
        let mut daemon = Command::new("pipewire")
            .args(["-c", config.to_str().unwrap()])
            .env("PIPEWIRE_RUNTIME_DIR", root)
            .env("XDG_RUNTIME_DIR", root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let socket = root.join("autopilot-test-pw");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !socket.exists() {
            if Instant::now() > deadline || daemon.try_wait()?.is_some() {
                let _ = daemon.kill();
                let _ = daemon.wait();
                return Err(io::Error::other("Private PipeWire daemon did not start"));
            }
            thread::sleep(Duration::from_millis(5));
        }
        let fd = UnixStream::connect(&socket)?.into();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let (ready, receiver) = mpsc::sync_channel(1);
        let thread = thread::spawn(move || run(fd, geometry, content, stopped, ready));
        match receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(node) => Ok(Self {
                daemon,
                stop,
                thread: Some(thread),
                node,
                socket,
            }),
            Err(error) => {
                stop.store(true, Ordering::Relaxed);
                let _ = thread.join();
                let _ = daemon.kill();
                let _ = daemon.wait();
                Err(io::Error::other(error))
            }
        }
    }
    pub fn connect(&self) -> io::Result<OwnedFd> {
        Ok(UnixStream::connect(&self.socket)?.into())
    }
}
impl Drop for Source {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.take().unwrap().join();
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}
fn bytes(object: spa::pod::Object) -> Vec<u8> {
    spa::pod::serialize::PodSerializer::serialize(
        io::Cursor::new(Vec::new()),
        &Value::Object(object),
    )
    .unwrap()
    .0
    .into_inner()
}
fn format(size: (u32, u32)) -> Vec<u8> {
    bytes(spa::pod::object!(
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
            Id,
            spa::param::video::VideoFormat::RGBA
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoSize,
            Rectangle,
            spa::utils::Rectangle {
                width: size.0,
                height: size.1
            }
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFramerate,
            Fraction,
            spa::utils::Fraction { num: 60, denom: 1 }
        )
    ))
}
// Native producer metadata is writable. UnsafeCell preserves that mutability
// when accessed through pipewire-rs's shared metadata accessor.
#[repr(transparent)]
struct WritableCursor(UnsafeCell<spa::sys::spa_meta_cursor>);
impl spa::buffer::meta::Metadata for WritableCursor {
    const META_TYPE: u32 = spa::sys::SPA_META_Cursor;
}
struct Data {
    format: spa::param::video::VideoInfoRaw,
    content: Arc<Mutex<Content>>,
    geometry: Arc<Mutex<Geometry>>,
}
fn run(
    fd: OwnedFd,
    geometry: Arc<Mutex<Geometry>>,
    content: Arc<Mutex<Content>>,
    stop: Arc<AtomicBool>,
    ready: mpsc::SyncSender<u32>,
) {
    pw::init();
    let loop_ = pw::main_loop::MainLoopRc::new(None).unwrap();
    let context = pw::context::ContextRc::new(&loop_, None).unwrap();
    let core = context.connect_fd_rc(fd, None).unwrap();
    let _error = core
        .add_listener_local()
        .error(|_, _, _, error| eprintln!("test PipeWire: {error}"))
        .register();
    let source = pw::stream::StreamRc::new(core.clone(), "autopilot-test-source", pw::properties::properties! {
        "media.class" => "Video/Source", "node.name" => "autopilot-test-source", "node.always-process" => "true",
    }).unwrap();
    let data = Data {
        format: Default::default(),
        content: content.clone(),
        geometry: geometry.clone(),
    };
    let _listener = source
        .add_local_listener_with_user_data(data)
        .state_changed(|_, _, _, new| {
            if let pw::stream::StreamState::Error(error) = new {
                eprintln!("test source: {error}");
            }
        })
        .param_changed(|stream, data, id, param| {
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Some(param) = param else {
                return;
            };
            data.format.parse(param).unwrap();
            let size = data.format.size();
            let stride = size.width * 4;
            let buffers = bytes(spa::pod::object!(
                spa::utils::SpaTypes::ObjectParamBuffers,
                spa::param::ParamType::Buffers,
                spa::pod::Property::new(spa::sys::SPA_PARAM_BUFFERS_buffers, Value::Int(4)),
                spa::pod::Property::new(spa::sys::SPA_PARAM_BUFFERS_blocks, Value::Int(1)),
                spa::pod::Property::new(
                    spa::sys::SPA_PARAM_BUFFERS_size,
                    Value::Int((stride * size.height) as i32)
                ),
                spa::pod::Property::new(
                    spa::sys::SPA_PARAM_BUFFERS_stride,
                    Value::Int(stride as i32)
                )
            ));
            let cursor = bytes(spa::pod::object!(
                spa::utils::SpaTypes::ObjectParamMeta,
                spa::param::ParamType::Meta,
                spa::pod::Property::new(
                    spa::sys::SPA_PARAM_META_type,
                    Value::Id(spa::utils::Id(spa::sys::SPA_META_Cursor))
                ),
                spa::pod::Property::new(
                    spa::sys::SPA_PARAM_META_size,
                    Value::Int(
                        (std::mem::size_of::<spa::sys::spa_meta_cursor>()
                            + std::mem::size_of::<spa::sys::spa_meta_bitmap>()
                            + 256 * 256 * 4) as i32,
                    )
                )
            ));
            stream
                .update_params(&mut [
                    Pod::from_bytes(&buffers).unwrap(),
                    Pod::from_bytes(&cursor).unwrap(),
                ])
                .unwrap();
        })
        .process(|stream, data| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let content = data.content.lock().unwrap();
            let geometry = *data.geometry.lock().unwrap();
            if let Some(cursor) = buffer.find_meta::<WritableCursor>() {
                // SAFETY: this is producer-owned writable native metadata.
                let cursor = unsafe { &mut *cursor.0.get() };
                cursor.id = if content.hide_cursor { 0 } else { 1 };
                cursor.position.x = (content.cursor.0
                    * (f64::from(geometry.pixels.0) / f64::from(geometry.logical.0)))
                .round() as i32;
                cursor.position.y = (content.cursor.1
                    * (f64::from(geometry.pixels.1) / f64::from(geometry.logical.1)))
                .round() as i32;
                cursor.bitmap_offset = 0;
            }
            let size = data.format.size();
            let stride = size.width * 4;
            if let Some(plane) = buffer.datas_mut().first_mut() {
                let Some(bytes) = plane.data() else {
                    return;
                };
                for y in 0..size.height {
                    for x in 0..size.width {
                        let offset = ((y * size.width + x) * 4) as usize;
                        if offset + 4 <= bytes.len() {
                            bytes[offset..offset + 4].copy_from_slice(&[
                                content.color,
                                x as u8,
                                y as u8,
                                255,
                            ]);
                        }
                    }
                }
                *plane.chunk_mut().offset_mut() = 0;
                *plane.chunk_mut().stride_mut() = stride as i32;
                *plane.chunk_mut().size_mut() = stride * size.height;
                if content.corrupt {
                    *plane.chunk_mut().stride_mut() = 1;
                    *plane.chunk_mut().size_mut() = 1;
                }
            }
        })
        .register()
        .unwrap();
    let mut dimensions = geometry.lock().unwrap().pixels;
    source
        .connect(
            spa::utils::Direction::Output,
            None,
            pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::DRIVER,
            &mut [Pod::from_bytes(&format(dimensions)).unwrap()],
        )
        .unwrap();
    let links = Rc::new(RefCell::new(Vec::<pw::link::Link>::new()));
    let retained = links.clone();
    let src = source.clone();
    let link_core = core.clone();
    let registry = core.get_registry().unwrap();
    let _globals = registry.add_listener_local().global(move |global| {
        if global.type_ != pw::types::ObjectType::Node { return; }
        if global.props.and_then(|props| props.get("node.name")) == Some("autopilot-screen") {
            let properties = pw::properties::properties! { "link.output.node" => src.node_id().to_string(), "link.input.node" => global.id.to_string() };
            match link_core.create_object::<pw::link::Link>("link-factory", &properties) {
                Ok(link) => retained.borrow_mut().push(link), Err(error) => eprintln!("test link: {error}"),
            }
        }
    }).register();
    let driven = source.clone();
    let timer = loop_.loop_().add_timer(move |_| {
        let _ = driven.trigger_process();
    });
    timer
        .update_timer(
            Some(Duration::from_millis(16)),
            Some(Duration::from_millis(16)),
        )
        .into_result()
        .unwrap();
    let mut sent = false;
    while !stop.load(Ordering::Relaxed) {
        loop_
            .loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(5)));
        if !sent && source.node_id() != u32::MAX {
            ready.send(source.node_id()).unwrap();
            sent = true;
        }
        let current = geometry.lock().unwrap().pixels;
        if current != dimensions && !content.lock().unwrap().freeze_format {
            dimensions = current;
            source
                .update_params(&mut [Pod::from_bytes(&format(dimensions)).unwrap()])
                .unwrap();
        }
    }
}
