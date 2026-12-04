//! The handle returned by `setTimeout` / `setInterval`.
//!
//! The handle follows Node.js: `unref()` detaches the timer from the event
//! loop's lifetime, so the process may exit while the timer is still pending.
//! `ref()` attaches it again. The host owns the timer registry, so the
//! handle is a thin view over a timer id.

use std::cell::Cell;

use rquickjs::{Ctx, JsLifetime, class::Trace};

use super::JsRuntimeData;

#[derive(JsLifetime)]
#[rquickjs::class(rename_all = "camelCase")]
pub struct TimerHandle {
    pub id: u32,
    pub cleared: Cell<bool>,
}

impl TimerHandle {
    pub fn new(id: u32) -> Self {
        Self {
            id,
            cleared: Cell::new(false),
        }
    }
}

impl<'js> Trace<'js> for TimerHandle {
    fn trace<'a>(&self, _tracer: rquickjs::class::Tracer<'a, 'js>) {}
}

#[rquickjs::methods(rename_all = "camelCase")]
impl TimerHandle {
    #[qjs(get, rename = "id")]
    fn timer_id(&self) -> u32 {
        self.id
    }

    /// Keep the event loop alive while this timer is pending.
    fn r#ref(&self, ctx: Ctx<'_>) -> rquickjs::Result<bool> {
        let Some(data) = ctx.userdata::<JsRuntimeData>() else {
            return Ok(false);
        };
        Ok(data.timers.borrow_mut().set_referenced(self.id, true))
    }

    /// Detach this timer from the event loop lifetime.
    fn unref(&self, ctx: Ctx<'_>) -> rquickjs::Result<bool> {
        let Some(data) = ctx.userdata::<JsRuntimeData>() else {
            return Ok(false);
        };
        Ok(data.timers.borrow_mut().set_referenced(self.id, false))
    }

    /// Cancel the timer.
    fn clear(&self, ctx: Ctx<'_>) -> rquickjs::Result<bool> {
        let Some(data) = ctx.userdata::<JsRuntimeData>() else {
            return Ok(false);
        };
        let cleared = data.timers.borrow_mut().clear(self.id);
        self.cleared.set(true);
        Ok(cleared)
    }
}
