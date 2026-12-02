[![Docs](https://docs.rs/autopilot/badge.svg)](https://docs.rs/autopilot)
[![Crates.io](https://img.shields.io/crates/v/autopilot.svg)](https://crates.io/crates/autopilot)
[![Appveyor Build Status](https://ci.appveyor.com/api/projects/status/ilcq8ev8ht49eqbx?svg=true)](https://ci.appveyor.com/project/msanders/autopilot-rs)
[![Github Build Status](https://github.com/autopilot-rs/autopilot-rs/actions/workflows/build.yaml/badge.svg)](https://github.com/autopilot-rs/autopilot-rs/actions/workflows/build.yaml)

# AutoPilot

AutoPilot is a Rust port of the Python C extension
[AutoPy](http://autopy.org), a simple, cross-platform GUI automation library for
Python. For more information, see the
[README](https://github.com/autopilot-rs/autopy#autopy-introduction-and-tutorial)
on that repo.

Currently supported on macOS, Windows, X11 with the XTest extension, and
Wayland desktops providing RemoteDesktop and ScreenCast portals.

Builds use Rust 1.98.1, selected by `rust-toolchain.toml`.

## Linux backends

The default `x11` Cargo feature enables X11/XTest input and screen capture.
Disable default features to build without X11 or its development libraries:

```toml
autopilot = { version = "0.4.1", default-features = false }
```

Without a desktop backend, bitmap processing is available, while desktop input,
screen queries, and screen capture panic with an explanatory message. No public
API changes are needed to select a backend.

On Linux, `cargo test` automatically runs the live X11 screenshot and mouse
tests in private Xvfb processes. Install Xvfb, its `xvfb-run` wrapper, and
`xauth` to run them. No desktop session or special test arguments are needed,
including on a Wayland desktop. These tests exercise the X11 backend.
If any of these tools is missing at build time, revelant tests are marked
`ignored`; changes to `PATH` or the tools trigger a new availability check.

The optional `wayland` feature enables portal-based keyboard/mouse input and
PipeWire screen capture:

```toml
autopilot = { version = "0.4.1", default-features = false, features = ["wayland"] }
```

With both features enabled, Wayland sessions select the Wayland backend and X11
sessions select X11. Set `AUTOPILOT_BACKEND=x11` or `AUTOPILOT_BACKEND=wayland` to
override detection. Selection is fixed on the first desktop operation.

Wayland builds need PipeWire 0.3.44 or newer, its development headers, libclang,
and pkg-config. On Debian/Ubuntu install `libpipewire-0.3-dev`, `libclang-dev`, and
`pkg-config`; on Fedora install `pipewire-devel`, `clang`, and `pkgconf-pkg-config`.
To support both desktops, keep default features and add `features = ["wayland"]`.

The first Wayland desktop operation opens a desktop-portal permission dialog to
share one monitor and allow keyboard/mouse control. The library keeps that
session internally; existing callers do not need initialization or session APIs.
The selected monitor acts as the main display and coordinates start at its top
left. The desktop must provide RemoteDesktop and ScreenCast portal backends.
Desktop operations panic with an explanatory message if access is denied or
the backend fails. Out-of-bounds mouse moves and captures still return
`MouseError::OutOfBounds` and `ImageError::Limits`, respectively.

Wayland alerts prefer `zenity` when installed, with the existing Linux dialog
programs as fallbacks. Alerts do not need a portal permission session.

The public API and its synchronous function signatures are unchanged. Input uses
the RemoteDesktop portal's D-Bus notification methods; screen capture consumes
CPU-readable RGB/BGR frames from PipeWire. Each synchronous screenshot or cursor
query opens a new consumer stream and waits for a frame, so a previous read's
cached pixels or cursor cannot satisfy it. This adds stream setup cost per read;
the portal permission session stays open. Captures exclude the cursor.

Logical dimensions come from live Wayland xdg-output events; physical dimensions
come from the current wl_output mode, accounting for monitor rotation. The
selected portal monitor must match a unique output by position, or by its initial
size if no position is available. Resolution and scale changes update screen
bounds and capture scaling internally. Capture requires frames at the monitor's
native pixel dimensions. Reads that race a geometry change or receive an old
stream format retry once and then fail explicitly instead of returning mismatched
coordinates.

`mouse::location()` reads PipeWire cursor metadata, so it also sees movement from
physical input devices. Compositors that omit cursor metadata cannot support
`mouse::location()` or `smooth_move()`; these functions panic with an explanation
instead of returning a guessed position. The compositor must provide xdg-output
logical monitor geometry. A failed capture preserves the input session and
held keys and buttons.

If permission is revoked, the failed operation is not replayed; a later call can
request a new session. Input notification failures invalidate the permission
session without replaying the uncertain event.

To run the integration test without affecting your desktop, install the
`pipewire` daemon as well as the build dependencies, then run:

```sh
sh tests/run_wayland_tests.sh --no-default-features --features wayland
```

The script starts a private bus and uses a test Wayland output server and a real
PipeWire producer/consumer. It runs the same mouse and capture contracts as X11,
plus freshness, resolution/scale changes, permission recovery, and corrupt-frame
checks. No real desktop permission dialog or input device is involved.

## Examples

The following will move the mouse across the screen as a sine wave:

```rust
extern crate autopilot;
extern crate rand;
use rand::RngExt;

const TWO_PI: f64 = std::f64::consts::PI * 2.0;
fn sine_mouse_wave() {
    let screen_size = autopilot::screen::size();
    let scoped_height = screen_size.height / 2.0 - 10.0; // Stay in screen bounds.
    let mut rng = rand::rng();
    for x in 0..screen_size.width as u64 {
        let y = (scoped_height * ((TWO_PI * x as f64) / screen_size.width).sin() + 
                 scoped_height).round();
        let duration: u64 = rng.random_range(1..3);
        autopilot::mouse::move_to(autopilot::geometry::Point::new(
            x as f64,
            y as f64
        )).expect("Unable to move mouse");
        std::thread::sleep(std::time::Duration::from_millis(duration));
    }
}
```

This will enter the keys from the string "Hello, world!" and then prompt an
alert with the same text:

```rust
extern crate autopilot;

fn main() {
    autopilot::key::type_string("Hello, world!", &[], 200., 0.);
    let _ = autopilot::alert::alert("Hello, world!", None, None, None);
}
```

## Contributing

If you are interested in this project, please consider contributing. Here are a
few ways you can help:

- [Report issues](https://github.com/autopilot-rs/autopilot-rs/issues).
- Fix bugs and [submit pull requests](https://github.com/autopilot-rs/autopilot-rs/pulls).
- Write, clarify, or fix documentation.
- Suggest or add new features.

## License

This project is licensed under either the [Apache-2.0](LICENSE-APACHE) or
[MIT](LICENSE-MIT) license, at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.
