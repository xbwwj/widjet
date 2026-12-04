//! The global animation timeline.
//!
//! Browsers expose one document-wide `requestAnimationFrame`. Widjet has
//! many independent surfaces, so each `WidgetCanvas` owns its own frame
//! queue, and this class provides the legacy global timeline for scripts that
//! do not own a surface. The host only reads the `wants_animation_frame`
//! flag on the shared widget state, so scheduling never round-trips into
//! JavaScript.

use std::cell::{Cell, RefCell};

use log::error;
use rquickjs::{JsLifetime, Value, class::Trace};

use crate::canvas::{WidgetId, WidgetStore};

/// One queued animation frame callback.
pub struct FrameCallback<'js> {
    pub id: u32,
    pub callback: Value<'js>,
}

// SAFETY: the only JavaScript value is the callback, and its lifetime is the
// context lifetime.
unsafe impl<'js> JsLifetime<'js> for FrameCallback<'js> {
    type Changed<'to> = FrameCallback<'to>;
}

impl<'js> Trace<'js> for FrameCallback<'js> {
    fn trace<'a>(&self, tracer: rquickjs::class::Tracer<'a, 'js>) {
        tracer.mark(&self.callback);
    }
}

/// The widget id reserved for the global timeline.
pub const GLOBAL_TIMELINE_ID: WidgetId = 0;

#[derive(JsLifetime)]
#[rquickjs::class(rename_all = "camelCase")]
pub struct WidgetTimeline<'js> {
    widgets: std::rc::Rc<std::cell::RefCell<WidgetStore>>,
    frame_callbacks: RefCell<Vec<FrameCallback<'js>>>,
    next_frame_id: Cell<u32>,
}

impl<'js> WidgetTimeline<'js> {
    pub fn new(widgets: std::rc::Rc<std::cell::RefCell<WidgetStore>>) -> Self {
        Self {
            widgets,
            frame_callbacks: RefCell::new(Vec::new()),
            next_frame_id: Cell::new(1),
        }
    }

    /// Queue a frame callback and tell the host that the global timeline
    /// wants a frame.
    pub fn request_frame(&self, callback: Value<'js>) -> u32 {
        let id = self.next_frame_id.get();
        self.next_frame_id.set(id.wrapping_add(1));
        self.frame_callbacks
            .borrow_mut()
            .push(FrameCallback { id, callback });
        self.widgets
            .borrow_mut()
            .set_wants_animation_frame(GLOBAL_TIMELINE_ID, true);
        id
    }

    pub fn cancel_frame(&self, id: u32) {
        let mut callbacks = self.frame_callbacks.borrow_mut();
        callbacks.retain(|queued| queued.id != id);
        let empty = callbacks.is_empty();
        drop(callbacks);
        if empty {
            self.widgets
                .borrow_mut()
                .set_wants_animation_frame(GLOBAL_TIMELINE_ID, false);
        }
    }

    /// Run every queued callback for one frame.
    ///
    /// Callbacks queued by a callback belong to the next frame.
    pub fn run_frame_callbacks(&self, timestamp: f64) -> u32 {
        self.widgets
            .borrow_mut()
            .set_wants_animation_frame(GLOBAL_TIMELINE_ID, false);

        let callbacks: Vec<Value<'js>> = {
            let mut queued = self.frame_callbacks.borrow_mut();
            queued.drain(..).map(|entry| entry.callback).collect()
        };

        let mut count = 0;
        for callback in callbacks {
            count += 1;
            let Some(function) = callback.as_function() else {
                continue;
            };
            if let Err(error) = function.call::<_, ()>((timestamp,)) {
                error!("widjet: animation frame callback failed: {error}");
            }
        }
        count
    }
}

#[rquickjs::methods(rename_all = "camelCase")]
impl<'js> WidgetTimeline<'js> {
    #[qjs(rename = "requestAnimationFrame")]
    fn request_animation_frame(&self, callback: Value<'js>) -> u32 {
        self.request_frame(callback)
    }

    #[qjs(rename = "cancelAnimationFrame")]
    fn cancel_animation_frame(&self, id: u32) {
        self.cancel_frame(id);
    }

    #[qjs(rename = "__runFrame")]
    fn run_frame(&self, timestamp: f64) -> u32 {
        self.run_frame_callbacks(timestamp)
    }
}

impl<'js> Trace<'js> for WidgetTimeline<'js> {
    fn trace<'a>(&self, tracer: rquickjs::class::Tracer<'a, 'js>) {
        for entry in self.frame_callbacks.borrow().iter() {
            tracer.mark(&entry.callback);
        }
    }
}
