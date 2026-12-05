//! The single-threaded JS runtime and event loop.
//!
//! The loop follows the browser model: native events are normalized into
//! tasks, one task is executed per iteration, a microtask checkpoint runs
//! after every task, and the rendering step runs the animation frame
//! callbacks before the canvases are presented.
//!
//! The scheduling truth lives in the host: `WidgetState` records whether a
//! surface waits for a frame, so the loop never has to call into JavaScript
//! to find out what the script wants.

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
    time::Duration,
};

use log::{debug, error, info, trace, warn};
use rquickjs::{Context, Function, Runtime};
use thiserror::Error;

use crate::{
    canvas::{widget::WidgetState, CanvasId, CanvasOwner, CanvasStore, Size, WidgetId, WidgetStore},
    js::{self, TimerRegistry, GLOBAL_TIMELINE_ID},
    platform::{HostCommand, Platform, PlatformError, PlatformEvent, PopupId},
    task::{Message, MessageQueue, PointerKind, TaskSource},
};

#[derive(Debug, Error)]
pub enum ScriptThreadError {
    #[error("platform event loop failed: {0}")]
    Platform(PlatformError),
    #[error("user script failed: {0}")]
    UserScript(String),
}

impl From<PlatformError> for ScriptThreadError {
    fn from(value: PlatformError) -> Self {
        ScriptThreadError::Platform(value)
    }
}

/// One open popup.
///
/// The host keeps the registry, because the backend only knows the popup
/// surfaces and the script only knows the JavaScript object.
struct PopupEntry {
    /// The widget that opened the popup.
    owner: WidgetId,
    /// The size of the popup surface.
    size: Size,
    /// The canvas that holds the pixels of the popup.
    ///
    /// The script creates it lazily, when it asks for a 2d context, so it
    /// may be missing for a while.
    canvas_id: Option<CanvasId>,
}

pub struct ScriptThread<P: Platform> {
    // NOTE: drop order of these three matters
    timers: Rc<RefCell<TimerRegistry>>,
    context: Context,
    runtime: Runtime,

    canvases: Rc<RefCell<CanvasStore>>,
    widgets: Rc<RefCell<WidgetStore>>,
    commands: Rc<RefCell<Vec<HostCommand>>>,
    exit: Rc<Cell<Option<i32>>>,
    /// The open popups, keyed by their popup id.
    popups: HashMap<PopupId, PopupEntry>,

    platform: P,
    messages: MessageQueue,
    running: bool,
    exit_code: Option<i32>,
    global_last_animation_frame_ms: f64,
}

impl<P: Platform> Drop for ScriptThread<P> {
    fn drop(&mut self) {
        // The timer registry keeps persistent JavaScript callbacks. Release
        // them while the context is still alive, otherwise the runtime would
        // be freed with objects still referenced from Rust.
        self.timers.borrow_mut().clear_all();
    }
}

impl<P: Platform> ScriptThread<P> {
    pub fn new(platform: P) -> Self {
        let canvases = Rc::new(RefCell::new(CanvasStore::new()));
        let widgets = Rc::new(RefCell::new(WidgetStore::new()));

        let runtime = Runtime::new().expect("failed to create JS runtime");
        let context = Context::full(&runtime).expect("failed to create JS context");
        let timers = Rc::new(RefCell::new(TimerRegistry::new()));
        let global_last_animation_frame_ms = timers.borrow().now_ms();

        Self {
            timers,
            context,
            runtime,
            canvases,
            widgets,
            commands: Rc::new(RefCell::new(Vec::new())),
            exit: Rc::new(Cell::new(None)),
            popups: HashMap::new(),
            platform,
            messages: MessageQueue::default(),
            running: true,
            exit_code: None,
            global_last_animation_frame_ms,
        }
    }

    /// Run a user script and its event loop.
    ///
    /// `args` is the command line tail, exposed to the script as
    /// `process.args`.
    pub fn run(mut self, user_code: &str, args: Vec<String>) -> Result<i32, ScriptThreadError> {
        debug!("installing the JavaScript runtime");
        js::install(
            &self.context,
            self.timers.clone(),
            self.canvases.clone(),
            self.widgets.clone(),
            self.exit.clone(),
            self.commands.clone(),
            args,
        );

        // initial eval
        self.eval_script(user_code)
            .map_err(ScriptThreadError::UserScript)?;
        info!("the user script was evaluated");
        self.microtask_checkpoint();
        self.reconcile_platform_widgets();

        while self.running {
            // `process.exit()` asks the loop to stop.
            if self.take_exit_request().is_some() {
                break;
            }

            self.schedule_due_timer();

            if let Some(message) = self.messages.pop() {
                self.handle_message(message);
                self.microtask_checkpoint();
                self.reconcile_platform_widgets();
                self.schedule_due_timer();
            }

            self.drain_host_commands();
            self.update_rendering();

            // The script may have asked to exit while it ran.
            if self.take_exit_request().is_some() {
                break;
            }

            // The loop stays alive while something references it. A live
            // widget or a referenced timer keeps the process running; an
            // unreferenced timer does not. Without this check the loop would
            // block forever in `dispatch` once the script is done.
            if !self.keeps_running() {
                break;
            }

            // TODO: timer should be changed to poll till next deadline,
            // rather than expire check
            let timeout = match self.messages.is_empty() {
                true => self.next_timeout(),
                false => Default::default(),
            };
            let events = self.platform.dispatch(timeout)?;
            self.queue_platform_events(events);

            // TODO: watchdog should be removed, we use platform vsync event
            self.check_frame_watchdog();
        }

        // The global timeline has no surface, so it is not a widget.
        let widgets = self
            .widgets
            .borrow()
            .snapshots()
            .iter()
            .filter(|(widget_id, state)| {
                *widget_id != GLOBAL_TIMELINE_ID && !state.removed && state.materialized
            })
            .count();
        let timers = self.timers.borrow().len();
        info!("stopped with {widgets} live widgets and {timers} pending timers");
        Ok(self.exit_code.unwrap_or(0))
    }

    /// Take the exit request of `process.exit()`, if there is one.
    fn take_exit_request(&mut self) -> Option<i32> {
        let code = self.exit.get()?;
        info!("process.exit({code}) was requested");
        self.exit_code = Some(code);
        self.running = false;
        Some(code)
    }

    /// Whether the event loop still has work that keeps the process alive.
    ///
    /// This is the Node.js distinction between a referenced and an
    /// unreferenced resource. A script without a widget is a perfectly
    /// normal state: it simply exits when nothing keeps it alive.
    fn keeps_running(&self) -> bool {
        trace!("checking whether the event loop still has work");
        if self.timers.borrow().has_referenced_timer() {
            return true;
        }
        self.widgets.borrow().snapshots().iter().any(|(widget_id, state)| {
            *widget_id != GLOBAL_TIMELINE_ID && !state.removed && state.materialized
        })
    }

    /// Evaluate a script and report the exception with its message and stack.
    pub(crate) fn eval_script(&self, code: &str) -> Result<(), String> {
        debug!("evaluating {} bytes of JavaScript", code.len());
        self.context.with(|ctx| match ctx.eval::<rquickjs::Value, _>(code.as_bytes()) {
            Ok(_) => Ok(()),
            Err(error) => {
                let exception = ctx.catch();
                let message = exception
                    .as_object()
                    .and_then(|object| object.get::<_, String>("message").ok())
                    .unwrap_or_default();
                let stack = exception
                    .as_object()
                    .and_then(|object| object.get::<_, String>("stack").ok())
                    .unwrap_or_default();
                if message.is_empty() && stack.is_empty() {
                    return Err(error.to_string());
                }
                Err(format!("{message}\n{stack}").trim().to_string())
            }
        })
    }

    pub(crate) fn now_ms(&self) -> f64 {
        self.timers.borrow().now_ms()
    }

    pub(crate) fn next_timer_deadline_ms(&self) -> Option<f64> {
        self.timers.borrow().next_deadline_ms()
    }

    pub(crate) fn run_next_due_timer(&self) -> bool {
        let now = self.now_ms();
        let Some(timer) = self.timers.borrow_mut().take_due(now) else {
            return false;
        };

        let timer_id = timer.id;
        let late_by = now - timer.due_ms;
        debug!("running timer {timer_id} (due {late_by:.3}ms ago)");
        let result = self.context.with(|ctx| {
            let callback = timer.callback.restore(&ctx)?;
            callback.call::<_, ()>(())
        });
        if let Err(error) = result {
            error!("timer {timer_id} callback failed: {error}");
        }
        true
    }

    pub(crate) fn microtask_checkpoint(&self) {
        loop {
            match self.runtime.execute_pending_job() {
                // if there is no more micro task, break
                Ok(false) => break,
                // print error message
                Err(exception) => {
                    let message = exception.0.with(|ctx| {
                        let value = ctx.catch();
                        if let Some(object) = value.as_object() {
                            if let Ok(stack) = object.get::<_, String>("stack") {
                                return stack;
                            }
                            if let Ok(message) = object.get::<_, String>("message") {
                                return message;
                            }
                        }
                        value
                            .get::<String>()
                            .unwrap_or_else(|_| "unhandled exception".to_string())
                    });
                    error!("unhandled exception in a microtask: {message}");
                }
                _ => {}
            }
        }
    }

    /// Run the animation frame callbacks of one surface.
    pub(crate) fn run_animation_frame(&self, widget_id: WidgetId, timestamp_ms: f64) {
        debug!("running the animation frame of widget {widget_id}");
        let result = self.context.with(|ctx| {
            let function: Function = ctx.globals().get("__widjet_run_frame")?;
            function.call::<_, u32>((widget_id, timestamp_ms))?;
            Ok::<_, rquickjs::Error>(())
        });
        if let Err(error) = result {
            error!("the animation frame of widget {widget_id} failed: {error}");
        }
    }

    fn forget_widget(&self, widget_id: WidgetId) {
        let result = self.context.with(|ctx| {
            let function: Function = ctx.globals().get("__widjet_forget_widget")?;
            function.call::<_, ()>((widget_id,))?;
            Ok::<_, rquickjs::Error>(())
        });
        if let Err(error) = result {
            error!("failed to forget widget {widget_id}: {error}");
        }
    }

    /// Deliver a pointer event of a widget.
    ///
    /// The event model is flat: a widget has no children, so entering and
    /// leaving it is reported under two names. Both are delivered, so a
    /// script may use either one.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn dispatch_pointer_event(
        &self,
        widget_id: WidgetId,
        kind: PointerKind,
        x: f64,
        y: f64,
        absolute_x: f64,
        absolute_y: f64,
        movement_x: f64,
        movement_y: f64,
        button: u32,
        buttons: u32,
    ) {
        for kind in pointer_event_names(kind) {
            self.dispatch_event(
                widget_id, kind, x, y, absolute_x, absolute_y, movement_x, movement_y, button,
                buttons, 0, 0, 0.0,
            );
        }
    }

    pub(crate) fn dispatch_resize_event(&self, widget_id: WidgetId, width: u32, height: u32) {
        self.dispatch_event(
            widget_id, "resize", 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0, 0, width, height, 0.0,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_event(
        &self,
        widget_id: WidgetId,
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
        detail: f64,
    ) {
        let time_stamp = self.now_ms();
        debug!("dispatching the {kind} event to widget {widget_id}");
        let result = self.context.with(|ctx| {
            let function: Function = ctx.globals().get("__widjet_dispatch")?;
            let params = vec![
                x,
                y,
                f64::from(button),
                f64::from(buttons),
                f64::from(width),
                f64::from(height),
                time_stamp,
                detail,
                absolute_x,
                absolute_y,
                movement_x,
                movement_y,
            ];
            function.call::<_, bool>((widget_id, kind.to_string(), params))?;
            Ok::<_, rquickjs::Error>(())
        });
        if let Err(error) = result {
            error!("dispatching the {kind} event to widget {widget_id} failed: {error}");
        }
    }

    /// Close a popup and tell everyone about it.
    ///
    /// The operation is idempotent: the backend may close a popup on its
    /// own, the script may close it, and the owner may change its
    /// geometry. Only the first call does something.
    fn close_popup(&mut self, popup_id: PopupId) {
        let Some(entry) = self.popups.remove(&popup_id) else {
            // An unknown popup is already gone.
            return;
        };
        debug!("closing the popup {popup_id} of widget {}", entry.owner);
        self.platform.close_popup(popup_id);
        // The canvas of a popup belongs to the popup and not to a widget,
        // so it has to be destroyed explicitly.
        let canvas_id = self.canvases.borrow().find_for_popup(popup_id);
        if let Some(canvas_id) = canvas_id {
            self.canvases.borrow_mut().destroy(canvas_id);
        }
        self.dispatch_popup_close(popup_id);
    }

    /// Close every popup of a widget.
    fn close_popups_of(&mut self, widget_id: WidgetId) {
        let popups: Vec<PopupId> = self
            .popups
            .iter()
            .filter(|(_, entry)| entry.owner == widget_id)
            .map(|(popup_id, _)| *popup_id)
            .collect();
        for popup_id in popups {
            self.close_popup(popup_id);
        }
    }

    /// Tell the script that a popup is gone.
    ///
    /// The popup is dropped from the JavaScript registry afterwards, so a
    /// late event cannot reach a popup that no longer exists.
    fn dispatch_popup_close(&self, popup_id: PopupId) {
        let time_stamp = self.now_ms();
        let result = self.context.with(|ctx| {
            let function: Function = ctx.globals().get("__widjet_dispatch_popup")?;
            let params = vec![0.0, 0.0, 0.0, 0.0, 0.0, 0.0, time_stamp, 0.0];
            function.call::<_, bool>((popup_id, "close".to_string(), params))?;
            Ok::<_, rquickjs::Error>(())
        });
        if let Err(error) = result {
            error!("dispatching the close event to popup {popup_id} failed: {error}");
        }

        let result = self.context.with(|ctx| {
            let function: Function = ctx.globals().get("__widjet_forget_popup")?;
            function.call::<_, ()>((popup_id,))?;
            Ok::<_, rquickjs::Error>(())
        });
        if let Err(error) = result {
            error!("failed to forget popup {popup_id}: {error}");
        }
    }

    /// Deliver a pointer event of a popup to the script.
    ///
    /// The coordinates are local to the popup surface, so the script can
    /// use them without knowing where the popup sits on the screen.
    #[allow(clippy::too_many_arguments)]
    fn dispatch_popup_pointer(
        &self,
        popup_id: PopupId,
        kind: PointerKind,
        x: f64,
        y: f64,
        absolute_x: f64,
        absolute_y: f64,
        movement_x: f64,
        movement_y: f64,
        button: u32,
        buttons: u32,
    ) {
        let Some(entry) = self.popups.get(&popup_id) else {
            // The popup is gone, so nobody listens to it anymore.
            return;
        };
        let size = entry.size;
        for kind in pointer_event_names(kind) {
            self.dispatch_popup_event(
                popup_id, kind, x, y, absolute_x, absolute_y, movement_x, movement_y, button,
                buttons, size,
            );
        }
    }

    /// Deliver one event to a popup.
    #[allow(clippy::too_many_arguments)]
    fn dispatch_popup_event(
        &self,
        popup_id: PopupId,
        kind: &str,
        x: f64,
        y: f64,
        absolute_x: f64,
        absolute_y: f64,
        movement_x: f64,
        movement_y: f64,
        button: u32,
        buttons: u32,
        size: Size,
    ) {
        let time_stamp = self.now_ms();
        let result = self.context.with(|ctx| {
            let function: Function = ctx.globals().get("__widjet_dispatch_popup")?;
            let params = vec![
                x,
                y,
                f64::from(button),
                f64::from(buttons),
                f64::from(size.width),
                f64::from(size.height),
                time_stamp,
                0.0,
                absolute_x,
                absolute_y,
                movement_x,
                movement_y,
            ];
            function.call::<_, bool>((popup_id, kind.to_string(), params))?;
            Ok::<_, rquickjs::Error>(())
        });
        if let Err(error) = result {
            error!("dispatching the {kind} event to popup {popup_id} failed: {error}");
        }
    }

    /// Perform the native operations the script asked for.
    fn drain_host_commands(&mut self) {
        let commands: Vec<HostCommand> = self.commands.borrow_mut().drain(..).collect();
        for command in commands {
            match command {
                HostCommand::ShowPopup {
                    widget_id,
                    popup_id,
                    spec,
                } => {
                    // A widget owns one popup at a time: the old one goes
                    // away before the new one appears.
                    self.close_popups_of(widget_id);
                    debug!("showing the popup {popup_id} for widget {widget_id}");
                    match self.platform.show_popup(widget_id, popup_id, &spec) {
                        Ok(()) => {
                            let canvas_id = self.canvases.borrow().find_for_popup(popup_id);
                            self.popups.insert(
                                popup_id,
                                PopupEntry {
                                    owner: widget_id,
                                    size: Size::new(spec.width, spec.height),
                                    canvas_id,
                                },
                            );
                        }
                        Err(error) => {
                            error!(
                                "failed to show the popup {popup_id} of widget {widget_id}: {error}"
                            );
                            // The script believes it has a popup, so it has
                            // to learn that the surface never existed.
                            self.dispatch_popup_close(popup_id);
                        }
                    }
                }
                HostCommand::ClosePopup { popup_id } => {
                    self.close_popup(popup_id);
                }
            }
        }
    }

    /// Sync the widget store state to platform inner.
    fn reconcile_platform_widgets(&mut self) {
        let entries = self.widgets.borrow().snapshots();
        for (widget_id, state) in entries {
            if state.removed {
                self.remove_widget(widget_id);
                continue;
            }
            if !state.materialized {
                continue;
            }

            match state.applied_revision {
                None => {
                    debug!(
                        "creating the native surface of widget {widget_id} ({}x{})",
                        state.spec.width, state.spec.height
                    );
                    self.platform.create_widget(widget_id, &state.spec);
                    let now = self.now_ms();
                    self.widgets
                        .borrow_mut()
                        .update_runtime(widget_id, |entry| {
                            entry.applied_revision = Some(state.revision);
                            entry.requested_revision = Some(state.revision);
                            entry.last_animation_frame_ms.get_or_insert(now);
                        });
                }
                Some(requested_revision) if requested_revision != state.revision => {
                    debug!(
                        "updating the native surface of widget {widget_id} (revision {requested_revision} -> {})",
                        state.revision
                    );
                    // A popup is anchored to its widget: a new geometry would
                    // leave the popup behind at the old place.
                    self.close_popups_of(widget_id);
                    // The platform records the geometry and sends it together
                    // with the next buffer, so the compositor learns about the
                    // new geometry and the new pixels in one commit.
                    self.platform.update_widget(widget_id, &state.spec);
                    self.widgets
                        .borrow_mut()
                        .update_runtime(widget_id, |entry| {
                            entry.requested_revision = Some(state.revision);
                        });
                }
                Some(_) => {}
            }
        }
    }

    fn remove_widget(&mut self, widget_id: WidgetId) {
        debug!("removing widget {widget_id}");
        // A popup belongs to the widget that opened it: it must not stay
        // behind when the widget goes away.
        self.close_popups_of(widget_id);
        let had_native_surface = self
            .widgets
            .borrow()
            .get(widget_id)
            .is_some_and(|state| state.applied_revision.is_some());
        if had_native_surface {
            // A compositor Closed event may already have destroyed the
            // surface. Backends must make this operation idempotent.
            self.platform.destroy_widget(widget_id);
        }
        self.messages.remove_widget_tasks(widget_id);
        self.forget_widget(widget_id);
        self.widgets.borrow_mut().remove(widget_id);
    }

    /// The rendering step.
    ///
    /// Like the browser, the animation frame callbacks run first and the
    /// canvases are presented afterwards, so a frame is drawn in one go.
    fn update_rendering(&mut self) {
        self.run_ready_frames();
        // A frame callback, a menu action or any other task may have changed
        // the surface geometry. The platform has to learn about it before the
        // pixels are presented, otherwise the new buffer is shown at the old
        // position and the new geometry arrives one frame later.
        self.reconcile_platform_widgets();
        self.present_dirty_canvases();
        self.present_dirty_popup_canvases();
        self.request_missing_frame_callbacks();
    }

    /// Run the animation frame callbacks of every surface the compositor is
    /// ready for.
    fn run_ready_frames(&mut self) {
        let now = self.now_ms();

        // The global timeline has no surface, so it follows the timer clock.
        let global_ready = {
            let widgets = self.widgets.borrow();
            widgets
                .get(GLOBAL_TIMELINE_ID)
                .is_some_and(|state| state.wants_animation_frame)
        };
        if global_ready && now >= self.global_last_animation_frame_ms + 16.0 {
            self.run_animation_frame(GLOBAL_TIMELINE_ID, now);
            self.global_last_animation_frame_ms = now;
        }

        let ready: Vec<WidgetId> = {
            let widgets = self.widgets.borrow();
            widgets
                .snapshots()
                .into_iter()
                .filter(|(widget_id, state)| {
                    *widget_id != GLOBAL_TIMELINE_ID
                        && !state.removed
                        && state.materialized
                        && state.wants_animation_frame
                        && state.frame_ready
                })
                .map(|(widget_id, _)| widget_id)
                .collect()
        };

        for widget_id in ready {
            self.widgets
                .borrow_mut()
                .update_runtime(widget_id, |state| {
                    state.frame_ready = false;
                    state.frame_callback_since_ms = None;
                    state.watchdog_fallback = false;
                });
            let start = self.now_ms();
            self.run_animation_frame(widget_id, start);
            let end = self.now_ms();
            self.widgets
                .borrow_mut()
                .update_runtime(widget_id, |state| {
                    state.last_animation_frame_ms = Some(end);
                });
        }
    }

    /// The widgets whose canvas holds pixels that were never presented.
    fn dirty_widgets(&self) -> HashSet<WidgetId> {
        let canvases = self.canvases.borrow();
        canvases
            .dirty_ids()
            .iter()
            .filter_map(|canvas_id| canvases.owner(*canvas_id))
            .filter_map(|owner| match owner {
                CanvasOwner::Onscreen { widget } => Some(widget),
                CanvasOwner::Offscreen {
                    placeholder: Some(widget),
                } => Some(widget),
                _ => None,
            })
            .collect()
    }

    /// Whether the widget has to be redrawn.
    ///
    /// A widget needs a frame when it holds new pixels, when its geometry did
    /// not reach the compositor yet, or when JavaScript waits for an animation
    /// frame.
    fn needs_a_frame(
        &self,
        widget_id: WidgetId,
        state: &WidgetState,
        dirty: &HashSet<WidgetId>,
    ) -> bool {
        if state.wants_animation_frame || dirty.contains(&widget_id) {
            return true;
        }
        // A geometry change without a canvas has no buffer to travel with, so
        // it must not keep the widget asking for frames forever.
        state.applied_revision != state.requested_revision
            && self.canvases.borrow().find_for_widget(widget_id).is_some()
    }

    /// Present the canvases of the surfaces the compositor is ready for.
    ///
    /// The pixels and the geometry that belongs to them are handed to the
    /// compositor in one commit, so a surface never shows new pixels at the
    /// old geometry.
    fn present_dirty_canvases(&mut self) {
        let dirty = self.dirty_widgets();
        let entries = self.widgets.borrow().snapshots();
        for (widget_id, state) in entries {
            if state.removed || !state.materialized {
                continue;
            }
            let Some(canvas_id) = self.canvases.borrow().find_for_widget(widget_id) else {
                continue;
            };
            let has_pixels = dirty.contains(&widget_id);
            let has_geometry = state.applied_revision != state.requested_revision;
            if !has_pixels && !has_geometry {
                continue;
            }
            // The first frame cannot wait for a callback: the surface has
            // nothing to show yet, and a compositor may not answer a frame
            // request for a surface without content.
            let first_frame = !state.presented && self.platform.is_widget_configured(widget_id);
            if !(state.present_ready || state.watchdog_fallback || first_frame) {
                continue;
            }
            let painted = self
                .canvases
                .borrow_mut()
                .snapshot(canvas_id)
                .is_some_and(|snapshot| !snapshot.size.is_empty());
            if !self.present_canvas(canvas_id) {
                continue;
            }
            self.widgets.borrow_mut().update_runtime(widget_id, |state| {
                state.present_ready = false;
                state.presented = state.presented || painted;
                state.applied_revision = state.requested_revision;
            });
        }
    }

    /// Present the canvases of the open popups.
    ///
    /// A popup has no animation frame callback: the script paints it when
    /// it changes, so the pixels travel as soon as they exist.
    fn present_dirty_popup_canvases(&mut self) {
        let popups: Vec<PopupId> = self.popups.keys().copied().collect();
        for popup_id in popups {
            // The canvas of a popup may appear after the popup was
            // registered, because the script creates it when it asks for a
            // context.
            let canvas_id = self.canvases.borrow().find_for_popup(popup_id);
            let Some(canvas_id) = canvas_id else {
                continue;
            };
            if let Some(entry) = self.popups.get_mut(&popup_id) {
                entry.canvas_id = Some(canvas_id);
            }
            if !self.canvases.borrow().is_dirty(canvas_id) {
                continue;
            }
            let Some(snapshot) = self.canvases.borrow_mut().snapshot(canvas_id) else {
                continue;
            };
            if snapshot.size.is_empty() {
                continue;
            }
            // The backend knows whether its surface can take the commit:
            // it answers false until the surface is ready, and the canvas
            // stays dirty until then.
            if self.platform.present(popup_id, &snapshot, false) {
                self.canvases.borrow_mut().mark_clean(canvas_id);
            }
        }
    }

    /// Ask the compositor for a frame for every surface that needs one.
    fn request_missing_frame_callbacks(&mut self) {
        let dirty = self.dirty_widgets();
        let entries = self.widgets.borrow().snapshots();
        let now = self.now_ms();
        for (widget_id, state) in entries {
            if state.removed || !state.materialized {
                continue;
            }
            if !self.needs_a_frame(widget_id, &state, &dirty) {
                if self.platform.has_pending_frame_callback(widget_id) {
                    self.platform.reset_frame_callback(widget_id);
                }
                self.widgets
                    .borrow_mut()
                    .update_runtime(widget_id, |state| {
                        state.frame_callback_since_ms = None;
                        state.watchdog_fallback = false;
                        state.present_ready = false;
                    });
                continue;
            }

            // The fallback does not stop the request: a compositor that
            // answers late must be able to take the widget back into step,
            // and the pending callback is what the watchdog waits for.
            if !self.platform.is_widget_configured(widget_id) {
                continue;
            }

            if !self.platform.has_pending_frame_callback(widget_id) {
                self.platform.request_frame_callback(widget_id);
            }
            let pending = self.platform.has_pending_frame_callback(widget_id);
            self.widgets
                .borrow_mut()
                .update_runtime(widget_id, |state| {
                    state.frame_callback_since_ms = if pending {
                        Some(state.frame_callback_since_ms.unwrap_or(now))
                    } else {
                        None
                    };
                });
        }
    }

    /// Check if there are timer due.
    fn schedule_due_timer(&mut self) {
        if self.messages.has_timer() {
            return;
        }
        if self
            .next_timer_deadline_ms()
            .is_some_and(|deadline| deadline <= self.now_ms())
        {
            self.messages.push(TaskSource::Timer, Message::Timer);
        }
    }

    /// Handle an external message like platform message or timer message.
    /// For most case, this is equivalent to a macro task.
    fn handle_message(&mut self, task: Message) {
        match task {
            Message::Pointer {
                widget_id,
                kind,
                x,
                y,
                absolute_x,
                absolute_y,
                movement_x,
                movement_y,
                button,
                buttons,
            } => self.dispatch_pointer_event(
                widget_id, kind, x, y, absolute_x, absolute_y, movement_x, movement_y, button,
                buttons,
            ),
            Message::Configure {
                widget_id,
                width,
                height,
            } => self.dispatch_resize_event(widget_id, width, height),
            Message::Close { widget_id } => self.close_widget(widget_id),
            Message::Timer => {
                self.run_next_due_timer();
            }
        }
    }

    fn queue_platform_events(&mut self, events: Vec<PlatformEvent>) {
        for event in events {
            match event {
                PlatformEvent::Pointer {
                    widget_id,
                    kind,
                    x,
                    y,
                    absolute_x,
                    absolute_y,
                    movement_x,
                    movement_y,
                    button,
                    buttons,
                } => self.messages.push(
                    TaskSource::UserInteraction,
                    Message::Pointer {
                        widget_id,
                        kind,
                        x,
                        y,
                        absolute_x,
                        absolute_y,
                        movement_x,
                        movement_y,
                        button,
                        buttons,
                    },
                ),
                PlatformEvent::Resized {
                    widget_id,
                    width,
                    height,
                } => {
                    debug!("the compositor resized widget {widget_id} to {width}x{height}");
                    self.handle_configure(widget_id, width, height);
                }
                PlatformEvent::Closed { widget_id } => {
                    debug!("the compositor closed widget {widget_id}");
                    self
                        .messages
                        .push(TaskSource::UserInteraction, Message::Close { widget_id });
                }
                PlatformEvent::FrameReady { widget_id } => {
                    trace!("widget {widget_id} is ready for a frame");
                    self.widgets.borrow_mut().update_runtime(widget_id, |state| {
                        state.frame_ready = true;
                        state.present_ready = true;
                        // The compositor answered, so the widget is back in
                        // step with it.
                        state.watchdog_fallback = false;
                    });
                }
                PlatformEvent::PopupPointer {
                    popup_id,
                    kind,
                    x,
                    y,
                    absolute_x,
                    absolute_y,
                    movement_x,
                    movement_y,
                    button,
                    buttons,
                } => self.dispatch_popup_pointer(
                    popup_id, kind, x, y, absolute_x, absolute_y, movement_x, movement_y, button,
                    buttons,
                ),
                PlatformEvent::PopupClosed { popup_id } => {
                    debug!("the backend closed the popup {popup_id}");
                    self.close_popup(popup_id);
                }
            }
        }
    }

    fn handle_configure(&mut self, widget_id: WidgetId, width: u32, height: u32) {
        // A popup id is not a widget id: the popup surface has a geometry
        // of its own and must not touch the widget store.
        if self.popups.contains_key(&widget_id) {
            debug!("ignoring the configure of the popup {widget_id}");
            return;
        }
        debug!("configuring widget {widget_id} as {width}x{height}");
        let size = Size::new(width, height);
        let state = { self.widgets.borrow().get(widget_id) };
        let Some(state) = state else {
            return;
        };
        if state.removed {
            return;
        }
        // The compositor answers every geometry request with a configure, so a
        // configure can still describe a geometry the script has already
        // replaced. Adopting it would resize the canvas back and present the
        // old size at the new position. A size the script never asked for is
        // only trusted while the script left a dimension to the compositor.
        let requested = state.spec.width != 0 && state.spec.height != 0;
        if requested && (state.spec.width != width || state.spec.height != height) {
            debug!(
                "ignoring the {width}x{height} configure of widget {widget_id}, the script asked for {}x{}",
                state.spec.width, state.spec.height
            );
            return;
        }
        let changed = state.size != size;
        self.widgets
            .borrow_mut()
            .update_runtime(widget_id, |state| state.size = size);

        let canvas_id = self.canvases.borrow().find_for_widget(widget_id);
        if let Some(canvas_id) = canvas_id {
            let needs_recreate = self.canvases.borrow().size(canvas_id) != Some(size);
            if needs_recreate {
                self.canvases.borrow_mut().recreate(canvas_id, size);
            }
        }

        if changed {
            self.messages.push(
                TaskSource::Rendering,
                Message::Configure {
                    widget_id,
                    width,
                    height,
                },
            );
        }
    }

    fn close_widget(&mut self, widget_id: WidgetId) {
        let canvas_id = self.canvases.borrow().find_for_widget(widget_id);
        if let Some(canvas_id) = canvas_id {
            self.canvases.borrow_mut().destroy(canvas_id);
        }
        self.widgets.borrow_mut().mark_removed(widget_id);
        self.remove_widget(widget_id);
    }

    /// Present the current snapshot of a canvas.
    ///
    /// Returns whether the compositor accepted the commit.
    fn present_canvas(&mut self, canvas_id: CanvasId) -> bool {
        let (owner, snapshot) = {
            let mut canvases = self.canvases.borrow_mut();
            (canvases.owner(canvas_id), canvases.snapshot(canvas_id))
        };
        let Some(snapshot) = snapshot else {
            return false;
        };

        let widget_id = match owner {
            Some(CanvasOwner::Onscreen { widget }) => Some(widget),
            Some(CanvasOwner::Offscreen {
                placeholder: Some(widget),
            }) => Some(widget),
            _ => None,
        };
        trace!("presenting canvas {canvas_id}");
        let presented = match widget_id {
            Some(widget_id) => {
                let wants_frame = self
                    .widgets
                    .borrow()
                    .get(widget_id)
                    .is_some_and(|state| state.wants_animation_frame);
                self.platform.present(widget_id, &snapshot, wants_frame)
            }
            None => true,
        };
        match (presented, widget_id) {
            (true, Some(widget_id)) => {
                debug!("presented canvas {canvas_id} for widget {widget_id}");
                self.canvases.borrow_mut().mark_clean(canvas_id);
            }
            (true, None) => {
                self.canvases.borrow_mut().mark_clean(canvas_id);
            }
            (false, Some(widget_id)) => {
                warn!("the surface of widget {widget_id} is not ready, canvas {canvas_id} stays dirty");
            }
            (false, None) => {
                warn!("canvas {canvas_id} could not be presented");
            }
        }
        presented
    }

    fn next_timeout(&self) -> Option<Duration> {
        let now = self.now_ms();
        let mut deadline = self.next_timer_deadline_ms();

        if self
            .widgets
            .borrow()
            .get(GLOBAL_TIMELINE_ID)
            .is_some_and(|state| state.wants_animation_frame)
        {
            let fallback = self.global_last_animation_frame_ms + 16.0;
            deadline = Some(deadline.map_or(fallback, |value| value.min(fallback)));
        }

        let dirty = self.dirty_widgets();
        for (widget_id, state) in self.widgets.borrow().snapshots() {
            if state.removed || !state.materialized {
                continue;
            }
            if !self.needs_a_frame(widget_id, &state, &dirty) {
                continue;
            }
            let frame_deadline = if self.platform.has_pending_frame_callback(widget_id) {
                state.frame_callback_since_ms.unwrap_or(now) + 250.0
            } else if self.platform.is_widget_configured(widget_id) {
                state.last_animation_frame_ms.unwrap_or(now) + 16.0
            } else {
                continue;
            };
            deadline = Some(deadline.map_or(frame_deadline, |value| value.min(frame_deadline)));
        }

        deadline.map(|deadline| Duration::from_secs_f64(((deadline - now).max(0.0)) / 1000.0))
    }

    /// Give up on a frame callback that the compositor never answered.
    ///
    /// A surface whose callback never arrives must not keep its pixels
    /// forever, so the widget falls back to the timer and presents anyway.
    fn check_frame_watchdog(&mut self) {
        let now = self.now_ms();
        let dirty = self.dirty_widgets();
        let entries = self.widgets.borrow().snapshots();
        for (widget_id, state) in entries {
            if state.removed || !state.materialized {
                continue;
            }
            if !self.needs_a_frame(widget_id, &state, &dirty) {
                continue;
            }
            if !self.platform.has_pending_frame_callback(widget_id) {
                continue;
            }
            let requested_at = state.frame_callback_since_ms.unwrap_or(now);
            if now - requested_at >= 250.0 {
                warn!(
                    "the frame callback of widget {widget_id} timed out after {:.0}ms, falling back to the timer",
                    now - requested_at
                );
                self.platform.reset_frame_callback(widget_id);
                self.widgets
                    .borrow_mut()
                    .update_runtime(widget_id, |state| {
                        state.frame_callback_since_ms = None;
                        state.watchdog_fallback = true;
                        state.frame_ready = true;
                        state.present_ready = true;
                    });
            }
        }
    }
}

/// The event names one pointer kind produces.
///
/// The event model is flat: a surface has no children, so entering and
/// leaving it is reported under two names. Both are delivered, so a script
/// may use either one.
fn pointer_event_names(kind: PointerKind) -> Vec<&'static str> {
    match kind {
        PointerKind::Enter => vec![PointerKind::Enter.as_str(), "pointerover"],
        PointerKind::Leave => vec![PointerKind::Leave.as_str(), "pointerout"],
        _ => vec![kind.as_str()],
    }
}
