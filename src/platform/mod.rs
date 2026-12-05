//! Platform-neutral contracts for native event delivery and surface hosting.
//!
//! The platform backend does not know about JavaScript, canvas objects, or task
//! queues. It only waits for native events and performs native surface
//! operations requested by `ScriptThread` through these traits.
//!
//! # Backends
//!
//! Only Wayland exists today ([`crate::wayland`]). The traits below are
//! shaped so that a Windows or macOS backend can be added without touching
//! the script thread:
//!
//! * `PlatformEventSource` is already backend neutral: it only reports
//!   native events and never calls JavaScript.
//! * `PlatformHost` describes a surface in terms of a CPU `Snapshot`. A
//!   Windows or macOS backend would keep the same shape and upload the
//!   snapshot through D3D11 / Metal, or extend `present` with an optional
//!   texture handle.
//! * Popups are requested through `PlatformHost::show_popup`. The backend
//!   only provides the surface, the pointer events, and the lifetime of a
//!   popup; the script draws the pixels of a popup itself.
//!
//! See `docs/platform-backends.md` for the detailed sketch.
//!
//! A headless backend for tests lives in [`mock`].

use std::{error::Error, fmt, time::Duration};

use crate::{
    canvas::{Snapshot, WidgetId, WidgetSpec},
    task::PointerKind,
};

#[derive(Debug, Clone)]
pub enum PlatformEvent {
    Pointer {
        widget_id: WidgetId,
        kind: PointerKind,
        x: f64,
        y: f64,
        /// The position of the pointer in the frame of the output.
        ///
        /// The local coordinates move with the surface, so a script that
        /// moves the surface needs a frame that stays put.
        absolute_x: f64,
        absolute_y: f64,
        /// How far the pointer moved since the last pointer event.
        ///
        /// The movement comes from the relative pointer, so it does not
        /// depend on where the surface is: this is what a drag is built
        /// from.
        movement_x: f64,
        movement_y: f64,
        button: u32,
        buttons: u32,
    },
    Resized {
        widget_id: WidgetId,
        width: u32,
        height: u32,
    },
    Closed {
        widget_id: WidgetId,
    },
    FrameReady {
        widget_id: WidgetId,
    },
    /// A pointer event inside a popup surface; the coordinates are local
    /// to the popup.
    PopupPointer {
        popup_id: PopupId,
        kind: PointerKind,
        x: f64,
        y: f64,
        /// The position of the pointer in the frame of the output.
        absolute_x: f64,
        absolute_y: f64,
        /// How far the pointer moved since the last pointer event.
        movement_x: f64,
        movement_y: f64,
        button: u32,
        buttons: u32,
    },
    /// The backend closed the popup on its own (an outside click, or the
    /// owner of the popup went away).
    PopupClosed {
        popup_id: PopupId,
    },
}

#[derive(Debug, Clone)]
pub struct PlatformError {
    message: String,
}

impl PlatformError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for PlatformError {}

/// The id of a popup surface.
pub type PopupId = u32;

/// The first id used for popup surfaces; widget ids never reach it.
pub const POPUP_ID_BASE: PopupId = 1_000_000;

/// A popup surface anchored to a widget, positioned by the click offset.
///
/// A popup carries no pixels of its own: the script draws the popup into a
/// canvas and presents it like the pixels of a widget. The backend only
/// provides the surface, the pointer events, and the lifetime.
#[derive(Debug, Clone, Copy, rquickjs::JsLifetime)]
pub struct PopupSpec {
    /// The offset of the click inside the widget surface.
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Hands out the ids of the popup surfaces.
///
/// The ids start at POPUP_ID_BASE, so they never collide with the ids of the
/// widget surfaces.
#[derive(Debug, Clone, Copy)]
pub struct PopupIdAllocator {
    next: PopupId,
}

impl PopupIdAllocator {
    pub const fn new() -> Self {
        Self {
            next: POPUP_ID_BASE,
        }
    }

    /// The id of the next popup surface.
    pub fn allocate(&mut self) -> PopupId {
        let id = self.next;
        self.next += 1;
        id
    }
}

impl Default for PopupIdAllocator {
    fn default() -> Self {
        Self::new()
    }
}

/// A native operation requested by JavaScript.
///
/// JavaScript never reaches a backend directly: it pushes a command into the
/// shared command queue and the script thread performs it.
#[derive(Debug, Clone, rquickjs::JsLifetime)]
pub enum HostCommand {
    ShowPopup {
        widget_id: WidgetId,
        popup_id: PopupId,
        spec: PopupSpec,
    },
    ClosePopup {
        popup_id: PopupId,
    },
}

/// Wait for native events and return the events observed during one dispatch.
///
/// `None` means wait until a native event arrives. Implementations must never
/// call JS or enqueue application tasks.
pub trait PlatformEventSource {
    fn dispatch(&mut self, timeout: Option<Duration>) -> Result<Vec<PlatformEvent>, PlatformError>;
}

/// Native surface operations used by `ScriptThread`.
///
/// Surface configuration is passed as a complete desired state, not as a
/// stream of commands. The script thread compares revisions in its shared
/// canvas model and invokes `update_widget` only when the state changes.
pub trait PlatformHost {
    fn create_widget(&mut self, widget_id: WidgetId, spec: &WidgetSpec);
    fn update_widget(&mut self, widget_id: WidgetId, spec: &WidgetSpec);
    fn destroy_widget(&mut self, widget_id: WidgetId);

    /// Submit a complete canvas snapshot. `false` means the surface could not
    /// accept it yet; the canvas stays dirty and will be retried.
    fn present(&mut self, widget_id: WidgetId, snapshot: &Snapshot, wants_frame: bool) -> bool;

    fn is_widget_configured(&self, widget_id: WidgetId) -> bool;
    fn has_pending_frame_callback(&self, widget_id: WidgetId) -> bool;
    fn request_frame_callback(&mut self, widget_id: WidgetId);
    fn reset_frame_callback(&mut self, widget_id: WidgetId);

    /// Show a popup surface anchored to a widget.
    ///
    /// A backend that cannot provide a popup surface may ignore the request.
    fn show_popup(
        &mut self,
        widget_id: WidgetId,
        popup_id: PopupId,
        spec: &PopupSpec,
    ) -> Result<(), PlatformError>;

    /// Close the popup with the given id.
    fn close_popup(&mut self, popup_id: PopupId);
}

/// A native backend combines event delivery and surface hosting.
pub trait Platform: PlatformEventSource + PlatformHost {}

impl<T> Platform for T where T: PlatformEventSource + PlatformHost {}

pub mod mock;
