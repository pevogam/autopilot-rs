#![cfg(any(not(target_os = "linux"), feature = "x11"))]

#[path = "support/desktop_contract.rs"]
mod desktop_contract;

/// Run the test under Xvfb, returning false in the child that runs its assertions.
#[cfg(target_os = "linux")]
fn run_x11_test(test: &str) -> bool {
    if std::env::var("AUTOPILOT_XVFB_TEST").as_deref() == Ok(test) {
        return false;
    }
    // Run one Xvfb test at a time so each can claim a free display number.
    static XVFB: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = XVFB.lock().unwrap_or_else(|error| error.into_inner());
    let output = std::process::Command::new("xvfb-run")
        .arg("-a")
        .arg(std::env::current_exe().expect("Could not find the test executable"))
        .args(["--exact", test, "--include-ignored", "--nocapture"])
        .env("AUTOPILOT_XVFB_TEST", test)
        .env("AUTOPILOT_BACKEND", "x11")
        .output()
        .expect("Linux desktop tests require xvfb-run; install Xvfb and xauth");
    assert!(
        output.status.success(),
        "Xvfb test {test} failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    true
}

#[test]
#[cfg_attr(
    all(target_os = "linux", not(has_xvfb)),
    ignore = "requires Xvfb, xvfb-run, and xauth at build time"
)]
fn test_move_to() {
    #[cfg(target_os = "linux")]
    if run_x11_test("test_move_to") {
        return;
    }
    desktop_contract::move_to();
}

#[test]
#[cfg_attr(
    all(target_os = "linux", not(has_xvfb)),
    ignore = "requires Xvfb, xvfb-run, and xauth at build time"
)]
fn test_capture_screen_portion() {
    #[cfg(target_os = "linux")]
    if run_x11_test("test_capture_screen_portion") {
        return;
    }
    desktop_contract::capture();
}
