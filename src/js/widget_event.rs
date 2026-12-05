//! The event object delivered to widget listeners.
//!
//! Widjet widgets are flat, independent surfaces: there is no target tree, so
//! events never bubble and `stopPropagation` is a no-op. The event model is
//! implemented here in Rust so that it lives next to the widget class instead
//! of being patched onto the prototype from JavaScript.

use std::cell::Cell;

use rquickjs::{Ctx, JsLifetime, Object, class::Trace, function::Opt};

/// A flat event delivered to a widget.
#[derive(JsLifetime)]
#[rquickjs::class(rename_all = "camelCase")]
pub struct WidgetEvent {
    pub kind: String,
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
    width: u32,
    height: u32,
    time_stamp: f64,
    /// Extra information about the event, such as the selected menu row.
    pub detail: f64,
    #[qjs(skip_trace)]
    pub default_prevented: Cell<bool>,
    #[qjs(skip_trace)]
    pub immediate_propagation_stopped: Cell<bool>,
}

impl WidgetEvent {
    /// Build an event for a native delivery.
    #[allow(clippy::too_many_arguments)]
    pub fn native(
        kind: &str,
        x: f64,
        y: f64,
        absolute_x: f64,
        absolute_y: f64,
        movement_x: f64,
        movement_y: f64,
        button: u32,
        buttons: u32,
        width: u32,
        height: u32,
        time_stamp: f64,
        detail: f64,
    ) -> Self {
        Self {
            kind: kind.to_string(),
            x,
            y,
            absolute_x,
            absolute_y,
            movement_x,
            movement_y,
            button,
            buttons,
            width,
            height,
            time_stamp,
            detail,
            default_prevented: Cell::new(false),
            immediate_propagation_stopped: Cell::new(false),
        }
    }
}

impl<'js> Trace<'js> for WidgetEvent {
    fn trace<'a>(&self, _tracer: rquickjs::class::Tracer<'a, 'js>) {}
}

#[rquickjs::methods(rename_all = "camelCase")]
impl WidgetEvent {
    /// `new WidgetEvent(type, init?)`
    #[qjs(constructor)]
    fn js_new(ctx: Ctx<'_>, kind: String, init: Opt<Object<'_>>) -> rquickjs::Result<Self> {
        let mut event = Self::native(&kind, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0, 0, 0, 0, 0.0, 0.0);
        if let Some(init) = init.0 {
            event.x = init.get::<_, Option<f64>>("x")?.unwrap_or(0.0);
            event.y = init.get::<_, Option<f64>>("y")?.unwrap_or(0.0);
            event.absolute_x = init.get::<_, Option<f64>>("absoluteX")?.unwrap_or(event.x);
            event.absolute_y = init.get::<_, Option<f64>>("absoluteY")?.unwrap_or(event.y);
            event.movement_x = init.get::<_, Option<f64>>("movementX")?.unwrap_or(0.0);
            event.movement_y = init.get::<_, Option<f64>>("movementY")?.unwrap_or(0.0);
            event.button = init.get::<_, Option<u32>>("button")?.unwrap_or(0);
            event.buttons = init.get::<_, Option<u32>>("buttons")?.unwrap_or(0);
            event.width = init.get::<_, Option<u32>>("width")?.unwrap_or(0);
            event.height = init.get::<_, Option<u32>>("height")?.unwrap_or(0);
            event.time_stamp = init.get::<_, Option<f64>>("timeStamp")?.unwrap_or(0.0);
        }
        let _ = ctx;
        Ok(event)
    }

    #[qjs(get, rename = "type")]
    fn event_type(&self) -> String {
        self.kind.clone()
    }

    #[qjs(get)]
    fn x(&self) -> f64 {
        self.x
    }

    #[qjs(get, rename = "clientX")]
    fn client_x(&self) -> f64 {
        self.x
    }

    #[qjs(get)]
    fn y(&self) -> f64 {
        self.y
    }

    #[qjs(get, rename = "clientY")]
    fn client_y(&self) -> f64 {
        self.y
    }

    /// The position of the pointer in the frame of the output.
    ///
    /// The origin is the top left corner of the output the surface lives on,
    /// so the position does not change when the surface moves.
    #[qjs(get, rename = "absoluteX")]
    fn absolute_x(&self) -> f64 {
        self.absolute_x
    }

    /// The position of the pointer in the frame of the output.
    #[qjs(get, rename = "absoluteY")]
    fn absolute_y(&self) -> f64 {
        self.absolute_y
    }

    /// How far the pointer moved since the last pointer event.
    ///
    /// The movement comes from the relative pointer, so it does not depend
    /// on where the surface is. A script that drags a surface adds this to
    /// the place of the surface: the local coordinates move with the
    /// surface, so a place built from them drifts.
    #[qjs(get, rename = "movementX")]
    fn movement_x(&self) -> f64 {
        self.movement_x
    }

    /// How far the pointer moved since the last pointer event.
    #[qjs(get, rename = "movementY")]
    fn movement_y(&self) -> f64 {
        self.movement_y
    }

    #[qjs(get)]
    fn button(&self) -> u32 {
        self.button
    }

    #[qjs(get)]
    fn buttons(&self) -> u32 {
        self.buttons
    }

    #[qjs(get)]
    fn width(&self) -> u32 {
        self.width
    }

    #[qjs(get)]
    fn height(&self) -> u32 {
        self.height
    }

    #[qjs(get, rename = "timeStamp")]
    fn time_stamp(&self) -> f64 {
        self.time_stamp
    }

    #[qjs(get)]
    fn detail(&self) -> f64 {
        self.detail
    }

    #[qjs(get, rename = "defaultPrevented")]
    fn default_prevented(&self) -> bool {
        self.default_prevented.get()
    }

    fn prevent_default(&self) {
        self.default_prevented.set(true);
    }

    /// No-op: widget events are flat and never bubble.
    fn stop_propagation(&self) {}

    fn stop_immediate_propagation(&self) {
        self.immediate_propagation_stopped.set(true);
    }
}
