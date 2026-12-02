//! A private Wayland output server for the portal integration test.
use std::{
    io,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use wayland_protocols::xdg::xdg_output::zv1::server::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_server::{
    Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, ListeningSocket, New,
    Resource, protocol::wl_output,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Geometry {
    pub logical: (i32, i32),
    pub pixels: (u32, u32),
    pub rotated: bool,
}

pub struct Server {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}
impl Server {
    pub fn start(path: &Path, geometry: Arc<Mutex<Geometry>>) -> io::Result<Self> {
        let socket =
            ListeningSocket::bind_absolute(path.to_path_buf()).map_err(io::Error::other)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = thread::spawn(move || {
            let mut display = Display::<Compositor>::new().unwrap();
            let mut handle = display.handle();
            handle.create_global::<Compositor, wl_output::WlOutput, _>(4, ());
            handle
                .create_global::<Compositor, zxdg_output_manager_v1::ZxdgOutputManagerV1, _>(3, ());
            let mut state = Compositor {
                geometry,
                outputs: vec![],
                xdg: vec![],
                last: None,
            };
            while !stopped.load(Ordering::Relaxed) {
                while let Some(stream) = socket.accept().unwrap() {
                    handle.insert_client(stream, Arc::new(())).unwrap();
                }
                state.update();
                display.dispatch_clients(&mut state).unwrap();
                state.update();
                display.flush_clients().unwrap();
                thread::sleep(Duration::from_millis(1));
            }
        });
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.take().unwrap().join();
    }
}
struct Compositor {
    geometry: Arc<Mutex<Geometry>>,
    outputs: Vec<wl_output::WlOutput>,
    xdg: Vec<(zxdg_output_v1::ZxdgOutputV1, wl_output::WlOutput)>,
    last: Option<Geometry>,
}
impl Compositor {
    fn output(output: &wl_output::WlOutput, geometry: Geometry) {
        output.geometry(
            0,
            0,
            320,
            240,
            wl_output::Subpixel::Unknown,
            "Autopilot".into(),
            "Private test output".into(),
            if geometry.rotated {
                wl_output::Transform::_90
            } else {
                wl_output::Transform::Normal
            },
        );
        let mode = if geometry.rotated {
            (geometry.pixels.1, geometry.pixels.0)
        } else {
            geometry.pixels
        };
        output.mode(
            wl_output::Mode::Current | wl_output::Mode::Preferred,
            mode.0 as i32,
            mode.1 as i32,
            60000,
        );
        output.scale(1);
        if output.version() >= 4 {
            output.name("autopilot-test".into());
        }
        output.done();
    }
    fn xdg(xdg: &zxdg_output_v1::ZxdgOutputV1, output: &wl_output::WlOutput, geometry: Geometry) {
        xdg.logical_position(0, 0);
        xdg.logical_size(geometry.logical.0, geometry.logical.1);
        if xdg.version() < 3 {
            xdg.done();
        } else {
            output.done();
        }
    }
    fn update(&mut self) {
        let geometry = *self.geometry.lock().unwrap();
        if self.last == Some(geometry) {
            return;
        }
        self.last = Some(geometry);
        self.outputs.retain(Resource::is_alive);
        self.xdg.retain(|(xdg, _)| xdg.is_alive());
        for output in &self.outputs {
            Self::output(output, geometry);
        }
        for (xdg, output) in &self.xdg {
            Self::xdg(xdg, output, geometry);
        }
    }
}
impl GlobalDispatch<wl_output::WlOutput, ()> for Compositor {
    fn bind(
        state: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        output: New<wl_output::WlOutput>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        let output = init.init(output, ());
        Self::output(&output, *state.geometry.lock().unwrap());
        state.outputs.push(output);
    }
}
impl Dispatch<wl_output::WlOutput, ()> for Compositor {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &wl_output::WlOutput,
        _: wl_output::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}
impl GlobalDispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for Compositor {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        object: New<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(object, ());
    }
}
impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for Compositor {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &zxdg_output_manager_v1::ZxdgOutputManagerV1,
        request: zxdg_output_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let zxdg_output_manager_v1::Request::GetXdgOutput { id, output } = request {
            let xdg = init.init(id, ());
            Self::xdg(&xdg, &output, *state.geometry.lock().unwrap());
            state.xdg.push((xdg, output));
        }
    }
}
impl Dispatch<zxdg_output_v1::ZxdgOutputV1, ()> for Compositor {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &zxdg_output_v1::ZxdgOutputV1,
        _: zxdg_output_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}
