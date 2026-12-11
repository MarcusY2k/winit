//! Guard for W51, events held back during a macOS live resize.
//!
//! The test checks that the fix is still in the source and fails if a rebase drops it. When a
//! winit release carries an equivalent fix, drop the patch together with this test.

use std::path::Path;

/// The source with `\n` line endings: a Windows checkout has `\r\n` (`* text=auto`).
fn source(path: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform_impl").join(path);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("{}: {err}", path.display()))
        .replace("\r\n", "\n")
}

#[test]
fn macos_events_queued_during_an_event_run_in_a_live_resize() {
    // An event queued while another is handled ran only in the default run-loop mode, so a live
    // resize, a drag or a modal held it back until it ended. It runs in every common mode now,
    // and goes back to the queue while an event is still being handled.
    let app_state = source("macos/app_state.rs");
    let dispatch = app_state
        .split_once("fn dispatch_queued")
        .map(|(_, rest)| &rest[..rest.len().min(500)])
        .expect("dispatch_queued");
    assert!(
        dispatch.contains("queue_closure_in_common_modes"),
        "queued events run in every common mode"
    );
    assert!(
        dispatch.contains("event_handler.in_use()")
            && dispatch.contains("Self::dispatch_queued(this, handle)"),
        "an event still being handled sends them back to the queue"
    );
    let observer = source("macos/observer.rs");
    assert!(
        observer.contains("kCFRunLoopCommonModes as CFTypeRef"),
        "queue_closure_in_common_modes uses the common modes"
    );
}
