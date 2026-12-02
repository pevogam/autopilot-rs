#!/bin/sh
# Isolate the portal, output server, and PipeWire daemon from the real desktop.
set -eu
runtime=$(mktemp -d)
trap 'rm -rf "$runtime"' EXIT HUP INT TERM
dbus-run-session -- env -u WAYLAND_SOCKET AUTOPILOT_TEST_PORTAL=1 AUTOPILOT_BACKEND=wayland \
    AUTOPILOT_TEST_RUNTIME="$runtime" WAYLAND_DISPLAY="$runtime/wayland-test" \
    cargo test "$@" --test wayland_portal -- --ignored
