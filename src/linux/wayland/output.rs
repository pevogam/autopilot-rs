//! Live monitor geometry; PipeWire frame size alone cannot distinguish
//! a resolution change from a desktop scale change.
use crate::geometry::Size;
use std::{collections::BTreeMap, io};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum,
    protocol::{wl_output, wl_registry},
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Geometry {
    pub size: Size,
    pub pixels: (u32, u32),
    pub position: (i32, i32),
    pub revision: u64,
    transform: wl_output::Transform,
}

#[derive(Default)]
struct Output {
    proxy: Option<wl_output::WlOutput>,
    xdg: Option<zxdg_output_v1::ZxdgOutputV1>,
    position: Option<(i32, i32)>,
    size: Option<Size>,
    mode: Option<(u32, u32)>,
    transform: Option<wl_output::Transform>,
    current: Option<Geometry>,
}

impl Output {
    fn done(&mut self) {
        if let (Some(position), Some(size), Some(mut pixels), Some(transform)) =
            (self.position, self.size, self.mode, self.transform)
            && size.width > 0.0
            && size.height > 0.0
        {
            if matches!(
                transform,
                wl_output::Transform::_90
                    | wl_output::Transform::_270
                    | wl_output::Transform::Flipped90
                    | wl_output::Transform::Flipped270
            ) {
                pixels = (pixels.1, pixels.0);
            }
            let revision = self.current.map_or(0, |old| {
                old.revision
                    + u64::from(
                        old.position != position
                            || old.size != size
                            || old.pixels != pixels
                            || old.transform != transform,
                    )
            });
            self.current = Some(Geometry {
                size,
                pixels,
                position,
                revision,
                transform,
            });
        }
    }
}

#[derive(Default)]
struct State {
    outputs: BTreeMap<u32, Output>,
    manager: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
}

impl State {
    fn attach(&mut self, qh: &QueueHandle<Self>) {
        if let Some(manager) = &self.manager {
            for (&id, output) in &mut self.outputs {
                if output.xdg.is_none() {
                    output.xdg =
                        Some(manager.get_xdg_output(output.proxy.as_ref().unwrap(), qh, id));
                }
            }
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_output" => {
                let proxy =
                    registry.bind::<wl_output::WlOutput, _, _>(name, version.min(4), qh, name);
                state.outputs.insert(
                    name,
                    Output {
                        proxy: Some(proxy),
                        ..Default::default()
                    },
                );
            }
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "zxdg_output_manager_v1" => {
                state.manager = Some(registry.bind(name, version.min(3), qh, ()));
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.outputs.remove(&name);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(id) else {
            return;
        };
        match event {
            wl_output::Event::Geometry { transform, .. } => {
                output.transform = match transform {
                    WEnum::Value(transform) => Some(transform),
                    WEnum::Unknown(_) => None,
                };
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) && width > 0 && height > 0 => {
                output.mode = Some((width as u32, height as u32));
            }
            wl_output::Event::Done => output.done(),
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(id) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => output.position = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                output.size = Some(Size::new(f64::from(width), f64::from(height)))
            }
            zxdg_output_v1::Event::Done => output.done(),
            _ => {}
        }
    }
}
wayland_client::delegate_noop!(State: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);

pub(super) struct Outputs {
    queue: EventQueue<State>,
    state: State,
    selected: u32,
}

impl Outputs {
    pub(super) fn connect(
        position: Option<(i32, i32)>,
        size: Option<(i32, i32)>,
    ) -> io::Result<Self> {
        let connection = Connection::connect_to_env().map_err(io::Error::other)?;
        let queue = connection.new_event_queue();
        connection.display().get_registry(&queue.handle(), ());
        let mut outputs = Self {
            queue,
            state: State::default(),
            selected: 0,
        };
        outputs.dispatch()?;
        let candidates: Vec<_> = outputs
            .state
            .outputs
            .iter()
            .filter(|(_, output)| {
                output.current.is_some_and(|geometry| {
                    position.map_or_else(
                        || {
                            size.is_none_or(|(w, h)| {
                                geometry.size == Size::new(f64::from(w), f64::from(h))
                            })
                        },
                        |position| geometry.position == position,
                    )
                })
            })
            .map(|(&id, _)| id)
            .collect();
        outputs.selected = match candidates.as_slice() {
            [id] => *id,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "Cannot uniquely match the shared monitor to a live xdg-output",
                ));
            }
        };
        Ok(outputs)
    }

    fn dispatch(&mut self) -> io::Result<()> {
        self.queue
            .roundtrip(&mut self.state)
            .map_err(io::Error::other)?;
        self.state.attach(&self.queue.handle());
        self.queue
            .roundtrip(&mut self.state)
            .map_err(io::Error::other)?;
        Ok(())
    }

    pub(super) fn geometry(&mut self) -> io::Result<Geometry> {
        self.dispatch()?;
        self.state
            .outputs
            .get(&self.selected)
            .and_then(|output| output.current)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "The shared monitor was removed")
            })
    }
}
