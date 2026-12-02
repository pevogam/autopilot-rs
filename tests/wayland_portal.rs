#![cfg(all(target_os = "linux", feature = "wayland"))]

// Run only on a private bus: see the Linux backend job in build.yaml.
use ashpd::zbus::{
    self, Connection, interface,
    message::Header,
    wire::{ObjectPath, OwnedObjectPath, OwnedVariant, Variant},
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use autopilot::{bitmap, geometry, mouse, screen};
#[path = "support/wayland_display.rs"]
mod wayland_display;

type Options = HashMap<String, OwnedVariant>;
const PORTAL: &str = "/org/freedesktop/portal/desktop";

#[derive(Default)]
struct State {
    sessions: usize,
    closed: usize,
    deny: bool,
    events: Vec<String>,
    last_session: String,
    fail_input: bool,
    metadata: bool,
}

struct Remote(Arc<Mutex<State>>);
struct Cast(Arc<Mutex<State>>);
struct Session(Arc<Mutex<State>>);

fn option(options: &Options, key: &str) -> String {
    <&str>::try_from(&options[key]).unwrap().to_string()
}

fn object_path(kind: &str, header: &Header<'_>, token: &str) -> OwnedObjectPath {
    let sender = header
        .sender()
        .unwrap()
        .trim_start_matches(':')
        .replace('.', "_");
    OwnedObjectPath::try_from(format!("{PORTAL}/{kind}/{sender}/{token}")).unwrap()
}

async fn respond(
    connection: &Connection,
    header: &Header<'_>,
    options: &Options,
    code: u32,
    result: Options,
) -> OwnedObjectPath {
    let path = object_path("request", header, &option(options, "handle_token"));
    connection
        .emit_signal(
            header.sender(),
            path.as_str(),
            "org.freedesktop.portal.Request",
            "Response",
            &(code, result),
        )
        .await
        .unwrap();
    path
}

#[interface(crate = "ashpd::zbus", interface = "org.freedesktop.portal.Session")]
impl Session {
    fn close(&self) {
        self.0.lock().unwrap().closed += 1;
    }
}

#[interface(
    crate = "ashpd::zbus",
    interface = "org.freedesktop.portal.RemoteDesktop"
)]
impl Remote {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }

    async fn create_session(
        &self,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> OwnedObjectPath {
        let path = object_path(
            "session",
            &header,
            &option(&options, "session_handle_token"),
        );
        connection
            .object_server()
            .at(path.as_str(), Session(self.0.clone()))
            .await
            .unwrap();
        {
            let mut state = self.0.lock().unwrap();
            state.sessions += 1;
            state.last_session = path.to_string();
        }
        respond(
            connection,
            &header,
            &options,
            0,
            HashMap::from([(
                "session_handle".into(),
                Variant::new(path.as_str().to_string()).try_into().unwrap(),
            )]),
        )
        .await
    }

    async fn select_devices(
        &self,
        _session: ObjectPath<'_>,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> OwnedObjectPath {
        assert_eq!(u32::try_from(&options["types"]).unwrap(), 3);
        respond(connection, &header, &options, 0, Options::new()).await
    }

    async fn start(
        &self,
        _session: ObjectPath<'_>,
        _parent: &str,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> OwnedObjectPath {
        if self.0.lock().unwrap().deny {
            return respond(connection, &header, &options, 1, Options::new()).await;
        }
        let properties = HashMap::<String, OwnedVariant>::from([
            (
                "size".into(),
                Variant::new((320_i32, 240_i32)).try_into().unwrap(),
            ),
            ("source_type".into(), 1_u32.into()),
            (
                "position".into(),
                Variant::new((0_i32, 0_i32)).try_into().unwrap(),
            ),
        ]);
        let node = 42_u32;
        let streams = Variant::new(vec![(node, properties)]).try_into().unwrap();
        respond(
            connection,
            &header,
            &options,
            0,
            HashMap::from([
                ("devices".into(), 3_u32.into()),
                ("streams".into(), streams),
            ]),
        )
        .await
    }

    fn notify_keyboard_keysym(
        &self,
        _session: ObjectPath<'_>,
        _options: Options,
        keysym: i32,
        state: u32,
    ) {
        self.0
            .lock()
            .unwrap()
            .events
            .push(format!("key {keysym} {state}"));
    }
    fn notify_pointer_motion_absolute(
        &self,
        _session: ObjectPath<'_>,
        _options: Options,
        stream: u32,
        x: f64,
        y: f64,
    ) {
        let mut state = self.0.lock().unwrap();
        state.events.push(format!("move {stream} {x} {y}"));
    }
    fn notify_pointer_button(
        &self,
        _session: ObjectPath<'_>,
        _options: Options,
        button: i32,
        state: u32,
    ) -> zbus::fdo::Result<()> {
        let mut shared = self.0.lock().unwrap();
        shared.events.push(format!("button {button} {state}"));
        if shared.fail_input {
            Err(zbus::fdo::Error::Failed(
                "Input session disconnected".into(),
            ))
        } else {
            Ok(())
        }
    }
    fn notify_pointer_axis_discrete(
        &self,
        _session: ObjectPath<'_>,
        _options: Options,
        axis: u32,
        steps: i32,
    ) {
        self.0
            .lock()
            .unwrap()
            .events
            .push(format!("scroll {axis} {steps}"));
    }
}

#[interface(crate = "ashpd::zbus", interface = "org.freedesktop.portal.ScreenCast")]
impl Cast {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        4
    }
    #[zbus(property)]
    fn available_cursor_modes(&self) -> u32 {
        if self.0.lock().unwrap().metadata {
            5
        } else {
            1
        }
    }

    async fn select_sources(
        &self,
        _session: ObjectPath<'_>,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> OwnedObjectPath {
        assert_eq!(u32::try_from(&options["types"]).unwrap(), 1);
        assert!(!bool::try_from(&options["multiple"]).unwrap());
        assert_eq!(
            u32::try_from(&options["cursor_mode"]).unwrap(),
            if self.0.lock().unwrap().metadata {
                4
            } else {
                1
            }
        );
        respond(connection, &header, &options, 0, Options::new()).await
    }

    fn open_pipe_wire_remote(
        &self,
        _session: ObjectPath<'_>,
        _options: Options,
    ) -> zbus::fdo::Result<zbus::wire::OwnedFd> {
        Err(zbus::fdo::Error::Failed("Mock capture unavailable".into()))
    }
}

fn assert_backend_panic<T: std::fmt::Debug>(
    operation: impl FnOnce() -> T + std::panic::UnwindSafe,
    reason: &str,
) {
    let error = std::panic::catch_unwind(operation).unwrap_err();
    let message = error.downcast_ref::<String>().unwrap();
    assert!(
        message.starts_with("Autopilot Wayland backend: ") && message.contains(reason),
        "Expected a Wayland panic containing {reason:?}, got {message:?}"
    );
}

#[test]
#[ignore = "requires AUTOPILOT_TEST_PORTAL=1 on a private dbus-run-session bus"]
fn preserves_api_and_manages_permission_sessions_internally() {
    assert_eq!(std::env::var("AUTOPILOT_TEST_PORTAL").as_deref(), Ok("1"));
    assert_eq!(std::env::var("AUTOPILOT_BACKEND").as_deref(), Ok("wayland"));
    let runtime = std::path::PathBuf::from(
        std::env::var("AUTOPILOT_TEST_RUNTIME").expect("use tests/run_wayland_tests.sh"),
    );
    let geometry = Arc::new(Mutex::new(wayland_display::Geometry {
        logical: (320, 240),
        pixels: (400, 300),
        rotated: false,
    }));
    let _outputs =
        wayland_display::Server::start(&runtime.join("wayland-test"), geometry.clone()).unwrap();
    let state = Arc::new(Mutex::new(State {
        deny: true,
        ..Default::default()
    }));
    let server = pollster::block_on(
        zbus::connection::Builder::session()
            .name("org.freedesktop.portal.Desktop")
            .serve_at(PORTAL, Remote(state.clone()))
            .serve_at(PORTAL, Cast(state.clone()))
            .build(),
    )
    .unwrap();
    // A denied request closes its session before the panic so a later call can retry.
    assert_backend_panic(bitmap::capture_screen, "Wayland desktop portal");
    assert_eq!(state.lock().unwrap().closed, 1);
    state.lock().unwrap().deny = false;
    assert_eq!(
        autopilot::screen::size(),
        autopilot::geometry::Size::new(320.0, 240.0)
    );
    assert_eq!(
        autopilot::screen::size(),
        autopilot::geometry::Size::new(320.0, 240.0)
    );
    assert_eq!(state.lock().unwrap().sessions, 2);
    let outside = autopilot::geometry::Rect::new(
        autopilot::geometry::Point::new(319.0, 239.0),
        autopilot::geometry::Size::new(2.0, 2.0),
    );
    assert!(matches!(
        autopilot::bitmap::capture_screen_portion(outside),
        Err(image::ImageError::Limits(_))
    ));
    autopilot::mouse::move_to(autopilot::geometry::Point::new(25.0, 30.0)).unwrap();
    autopilot::mouse::toggle(autopilot::mouse::Button::Left, true);
    autopilot::mouse::toggle(autopilot::mouse::Button::Left, false);
    autopilot::mouse::scroll(autopilot::mouse::ScrollDirection::Down, 3);
    autopilot::key::tap(
        &autopilot::key::Character('a'),
        &[autopilot::key::Flag::Control],
        0,
        0,
    );
    assert_eq!(
        state.lock().unwrap().events,
        [
            "move 42 25 30",
            "button 272 1",
            "button 272 0",
            "scroll 0 3",
            "key 65507 1",
            "key 97 1",
            "key 65507 0",
            "key 97 0",
        ]
    );
    // The session remains usable after an unsupported cursor query.
    assert_backend_panic(mouse::location, "does not support cursor metadata");
    assert_eq!(autopilot::screen::size().width, 320.0);
    assert_backend_panic(
        || screen::get_color(geometry::Point::ZERO),
        "Mock capture unavailable",
    );
    // A failed capture must not release a held input device or reopen permission.
    assert_eq!(state.lock().unwrap().closed, 1);
    assert_eq!(autopilot::screen::size().width, 320.0);
    assert_eq!(state.lock().unwrap().sessions, 2);
    let path = state.lock().unwrap().last_session.clone();
    pollster::block_on(server.emit_signal(
        None::<&str>,
        path.as_str(),
        "org.freedesktop.portal.Session",
        "Closed",
        &Options::new(),
    ))
    .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        if std::panic::catch_unwind(autopilot::screen::size).is_err() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Session revocation was not detected"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    state.lock().unwrap().metadata = true;
    assert_eq!(autopilot::screen::size().width, 320.0);
    assert_eq!(state.lock().unwrap().sessions, 3);
    // A capture-side D-Bus failure must not interrupt held input.
    let sessions = state.lock().unwrap().sessions;
    let closed = state.lock().unwrap().closed;
    mouse::toggle(mouse::Button::Left, true);
    assert_backend_panic(bitmap::capture_screen, "Mock capture unavailable");
    mouse::toggle(mouse::Button::Left, false);
    assert_eq!(state.lock().unwrap().sessions, sessions);
    assert_eq!(state.lock().unwrap().closed, closed);

    // Input-session errors still recover, without replaying an uncertain event.
    let events = state.lock().unwrap().events.len();
    state.lock().unwrap().fail_input = true;
    assert_backend_panic(
        || mouse::toggle(mouse::Button::Right, true),
        "Input session disconnected",
    );
    assert_eq!(&state.lock().unwrap().events[events..], ["button 273 1"]);
    assert_eq!(state.lock().unwrap().closed, closed + 1);
    state.lock().unwrap().fail_input = false;
    assert_eq!(screen::size(), geometry::Size::new(320.0, 240.0));
    assert_eq!(state.lock().unwrap().sessions, sessions + 1);
}
