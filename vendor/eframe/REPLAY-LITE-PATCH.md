Based on eframe 0.33.3 (MIT OR Apache-2.0), from the published crates.io source.

Local change in src/native/run.rs: reset ControlFlow to Wait when there are no
pending repaint deadlines. Previously, a request_redraw for a hidden Windows
window could leave the loop in Poll while Windows did not dispatch a redraw,
consuming an entire CPU core. Input events, explicit repaint requests and timers
continue to wake the event loop normally. This patch is included in the source
tree so builds do not depend on changing a developer's global Cargo cache.

In src/native/epi_integration.rs, honor an explicitly hidden initial viewport on the first frame so launching in the Windows tray does not show the main window.
