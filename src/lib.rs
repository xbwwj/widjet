//! Widjet: a lightweight widget runtime for Wayland.
//!
//! The crate exposes the runtime pieces so that they can be tested without a
//! compositor: see `platform::mock` for a headless backend.

pub mod canvas;
pub mod js;
pub mod logging;
pub mod platform;
pub mod script_thread;
pub mod task;
pub mod wayland;
