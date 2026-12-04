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
    rc::Rc,
    time::Duration,
};

use log::{debug, error, info, trace, warn};
use rquickjs::{Context, Function, Runtime};
use thiserror::Error;

use crate::{
    canvas::{CanvasId, CanvasOwner, CanvasStore, Size, WidgetId, WidgetStore},
    js::{self, TimerRegistry, GLOBAL_TIMELINE_ID},
    platform::{HostCommand, Platform, PlatformError, PlatformEvent, PopupRow},
    task::{Message, MessageQueue, TaskSource},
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

pub struct ScriptThread<P: Platform> {
    // NOTE: drop order of these three matters
    timers: Rc<RefCell<TimerRegistry>>,
    context: Context,
    runtime: Runtime,

    canvases: Rc<RefCell<CanvasStore>>,
    widgets: Rc<RefCell<WidgetStore>>,
    commands: Rc<RefCell<Vec<HostCommand>>>,
    exit: Rc<Cell<Option<i32>>>,
    /// The rows of the popup menu that is currently open.
    popup_rows: Rc<RefCell<Vec<PopupRow>>>,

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
            popup_rows: Rc::new(RefCell::new(Vec::new())),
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

    pub(crate) fn dispatch_pointer_event(
        &self,
        widget_id: WidgetId,
        kind: &str,
        x: f64,
        y: f64,
        button: u32,
        buttons: u32,
    ) {
        self.dispatch_event(widget_id, kind, x, y, button, buttons, 0, 0, 0.0);
    }

    pub(crate) fn dispatch_resize_event(&self, widget_id: WidgetId, width: u32, height: u32) {
        self.dispatch_event(widget_id, "resize", 0.0, 0.0, 0, 0, width, height, 0.0);
    }

    /// Deliver a menu selection to a widget.
    pub(crate) fn dispatch_menu_event(&self, widget_id: WidgetId, index: u32) {
        self.dispatch_event(widget_id, "menuaction", 0.0, 0.0, 0, 0, 0, 0, f64::from(index));
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_event(
        &self,
        widget_id: WidgetId,
        kind: &str,
        x: f64,
        y: f64,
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
            ];
            function.call::<_, bool>((widget_id, kind.to_string(), params))?;
            Ok::<_, rquickjs::Error>(())
        });
        if let Err(error) = result {
            error!("dispatching the {kind} event to widget {widget_id} failed: {error}");
        }
    }

    /// Perform the native operations the script asked for.
    fn drain_host_commands(&mut self) {
        let commands: Vec<HostCommand> = self.commands.borrow_mut().drain(..).collect();
        for command in commands {
            match command {
                HostCommand::ShowPopup { widget_id, request } => {
                    debug!(
                        "showing a popup with {} rows for widget {widget_id}",
                        request.rows.len()
                    );
                    *self.popup_rows.borrow_mut() = request.rows.clone();
                    if let Err(error) = self.platform.show_popup(widget_id, &request) {
                        error!("failed to show the popup of widget {widget_id}: {error}");
                    }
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
                            entry.last_animation_frame_ms.get_or_insert(now);
                        });
                }
                Some(applied_revision) if applied_revision != state.revision => {
                    debug!(
                        "updating the native surface of widget {widget_id} (revision {applied_revision} -> {})",
                        state.revision
                    );
                    self.platform.update_widget(widget_id, &state.spec);
                    self.widgets
                        .borrow_mut()
                        .update_runtime(widget_id, |entry| {
                            entry.applied_revision = Some(state.revision);
                        });
                }
                Some(_) => {}
            }
        }
    }

    fn remove_widget(&mut self, widget_id: WidgetId) {
        debug!("removing widget {widget_id}");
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

    /// Present every canvas that changed since the last frame.
    fn present_dirty_canvases(&mut self) {
        let dirty = self.canvases.borrow().dirty_ids();
        for canvas_id in dirty {
            self.present_canvas(canvas_id);
        }
    }

    /// Ask the compositor for a frame for every surface that wants one.
    fn request_missing_frame_callbacks(&mut self) {
        let entries = self.widgets.borrow().snapshots();
        let now = self.now_ms();
        for (widget_id, state) in entries {
            if state.removed || !state.materialized {
                continue;
            }
            if !state.wants_animation_frame {
                if self.platform.has_pending_frame_callback(widget_id) {
                    self.platform.reset_frame_callback(widget_id);
                }
                self.widgets
                    .borrow_mut()
                    .update_runtime(widget_id, |state| {
                        state.frame_callback_since_ms = None;
                        state.watchdog_fallback = false;
                    });
                continue;
            }

            if state.watchdog_fallback || !self.platform.is_widget_configured(widget_id) {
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
                button,
                buttons,
            } => self.dispatch_pointer_event(widget_id, kind.as_str(), x, y, button, buttons),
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
                    button,
                    buttons,
                } => self.messages.push(
                    TaskSource::UserInteraction,
                    Message::Pointer {
                        widget_id,
                        kind,
                        x,
                        y,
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
                    self.widgets
                        .borrow_mut()
                        .update_runtime(widget_id, |state| state.frame_ready = true);
                }
                PlatformEvent::PopupPointer {
                    widget_id,
                    x,
                    y,
                    button,
                    pressed,
                } => self.handle_popup_pointer(widget_id, x, y, button, pressed),
            }
        }
    }

    /// Map a click inside the native popup to a menu row.
    fn handle_popup_pointer(
        &mut self,
        widget_id: WidgetId,
        _x: f32,
        y: f32,
        button: u32,
        pressed: bool,
    ) {
        if !pressed || button != 0 {
            return;
        }
        let index = self.popup_rows.borrow().iter().position(|row| {
            y >= row.top as f32 && y < (row.top + row.height) as f32
        });

        self.platform.close_popup(widget_id);
        self.popup_rows.borrow_mut().clear();

        if let Some(index) = index {
            self.dispatch_menu_event(widget_id, index as u32);
        }
    }

    fn handle_configure(&mut self, widget_id: WidgetId, width: u32, height: u32) {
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

    fn present_canvas(&mut self, canvas_id: CanvasId) {
        let (owner, snapshot) = {
            let mut canvases = self.canvases.borrow_mut();
            (canvases.owner(canvas_id), canvases.snapshot(canvas_id))
        };
        let Some(snapshot) = snapshot else {
            return;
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

        for (widget_id, state) in self.widgets.borrow().snapshots() {
            if state.removed || !state.materialized || !state.wants_animation_frame {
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

    fn check_frame_watchdog(&mut self) {
        let now = self.now_ms();
        let entries = self.widgets.borrow().snapshots();
        for (widget_id, state) in entries {
            if state.removed
                || !state.materialized
                || !state.wants_animation_frame
                || !self.platform.has_pending_frame_callback(widget_id)
            {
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
                    });
            }
        }
    }
}
