mod context_2d;
mod image_bitmap;
mod image_data;
mod offscreen_canvas;
mod path;
mod text_metrics;
pub(crate) mod timers;
mod timeline;
mod timer_handle;
mod widget_canvas;
mod widget_event;

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use log::{debug, error, info, trace, warn};
use rquickjs::{
    Class, Context, Ctx, Exception, Function, JsLifetime, Object, Persistent, Value, class::Trace,
    function::{Opt, Rest},
};

const RUNTIME_JS: &str = include_str!("runtime.js");

pub use context_2d::CanvasRenderingContext2D;
pub use image_bitmap::ImageBitmap;
pub use image_data::ImageData;
pub use offscreen_canvas::OffscreenCanvas;
pub use text_metrics::TextMetrics;
pub(crate) use timers::TimerRegistry;
pub use timeline::WidgetTimeline;
pub(crate) use timeline::GLOBAL_TIMELINE_ID;
pub use timer_handle::TimerHandle;
pub use widget_canvas::WidgetCanvas;
pub use widget_event::WidgetEvent;

use crate::{
    canvas::{CanvasStore, WidgetStore},
    platform::HostCommand,
};

/// Values exposed to native JS classes. The shared stores contain only data;
/// no platform host, native handle, or command queue is reachable from JS.
#[derive(JsLifetime)]
pub struct JsRuntimeData {
    pub canvases: Rc<RefCell<CanvasStore>>,
    pub widgets: Rc<RefCell<WidgetStore>>,
    pub timers: Rc<RefCell<TimerRegistry>>,
    /// Set by `process.exit()`.
    pub exit: Rc<Cell<Option<i32>>>,
    /// Native operations requested by the script.
    pub commands: Rc<RefCell<Vec<HostCommand>>>,
}

impl<'js> Trace<'js> for JsRuntimeData {
    fn trace<'a>(&self, _tracer: rquickjs::class::Tracer<'a, 'js>) {}
}

/// Install the Widjet classes and host functions into ScriptThread's context.
/// Runtime, Context and TimerRegistry remain owned directly by ScriptThread.
pub(crate) fn install(
    context: &Context,
    timers: Rc<RefCell<TimerRegistry>>,
    canvases: Rc<RefCell<CanvasStore>>,
    widgets: Rc<RefCell<WidgetStore>>,
    exit: Rc<Cell<Option<i32>>>,
    commands: Rc<RefCell<Vec<HostCommand>>>,
    args: Vec<String>,
) {
    context.with(|ctx| {
        install_runtime(
            ctx.clone(),
            timers.clone(),
            canvases.clone(),
            widgets.clone(),
            exit.clone(),
            commands.clone(),
            args.clone(),
        );
    });
}

/// Install everything the script can reach.
///
/// The lifetime of the context is named here so that the host functions can
/// hold JavaScript values for as long as the context lives.
fn install_runtime<'js>(
    ctx: Ctx<'js>,
    timers: Rc<RefCell<TimerRegistry>>,
    canvases: Rc<RefCell<CanvasStore>>,
    widgets: Rc<RefCell<WidgetStore>>,
    exit: Rc<Cell<Option<i32>>>,
    commands: Rc<RefCell<Vec<HostCommand>>>,
    args: Vec<String>,
) {
    ctx.store_userdata(JsRuntimeData {
        canvases,
        widgets: widgets.clone(),
        timers: timers.clone(),
        exit: exit.clone(),
        commands,
    })
    .expect("failed to store JS runtime data");
    let global = ctx.globals();
    Class::<WidgetCanvas>::define(&global).expect("failed to define WidgetCanvas");
    Class::<WidgetTimeline>::define(&global).expect("failed to define WidgetTimeline");
    Class::<WidgetEvent>::define(&global).expect("failed to define WidgetEvent");
    Class::<TimerHandle>::define(&global).expect("failed to define TimerHandle");
    Class::<OffscreenCanvas>::define(&global).expect("failed to define OffscreenCanvas");
    Class::<CanvasRenderingContext2D>::define(&global)
        .expect("failed to define CanvasRenderingContext2D");
    Class::<ImageBitmap>::define(&global).expect("failed to define ImageBitmap");
    Class::<ImageData>::define(&global).expect("failed to define ImageData");
    Class::<TextMetrics>::define(&global).expect("failed to define TextMetrics");

    // The script writes into the same log as the host, so a single file
    // tells the whole story of a run. The level comes from the console
    // method the script called.
    let log = Function::new(
        ctx.clone(),
        |level: String, message: String| {
            match level.as_str() {
                "error" => error!("[script] {message}"),
                "warn" => warn!("[script] {message}"),
                "debug" => debug!("[script] {message}"),
                "trace" => trace!("[script] {message}"),
                _ => info!("[script] {message}"),
            }
        },
    )
    .expect("failed to create console host function");
    global
        .set("__widjet_log", log)
        .expect("failed to install console host function");

    install_timers(&ctx, &global, timers.clone());
    install_process(&ctx, &global, exit, args);
    install_animation_frames(&ctx, &global, widgets);

    let performance = Object::new(ctx.clone()).expect("failed to create the performance object");
    let now = Function::new(ctx.clone(), move || -> f64 { timers.borrow().now_ms() })
        .expect("failed to create performance.now host function");
    performance
        .set("now", now)
        .expect("failed to set performance.now");
    global
        .set("performance", performance)
        .expect("failed to install the performance global");

    ctx.eval::<Value, _>(RUNTIME_JS.as_bytes())
        .expect("failed to initialize JS runtime");
}

/// Install `setTimeout`, `setInterval` and their clear functions.
///
/// The returned handle follows Node.js: it carries `ref()` / `unref()` so a
/// script can decide whether a pending timer keeps the event loop alive.
fn install_timers<'js>(
    ctx: &Ctx<'js>,
    global: &Object<'js>,
    timers: Rc<RefCell<TimerRegistry>>,
) {
    for (name, repeat) in [("setTimeout", false), ("setInterval", true)] {
        let timers = timers.clone();
        let function = Function::new(
            ctx.clone(),
            move |callback: Value<'js>,
                  delay_ms: f64,
                  args: Rest<Value<'js>>|
                  -> rquickjs::Result<Value<'js>> {
                let Some(function) = callback.as_function().cloned() else {
                    return Err(Exception::throw_type(
                        callback.ctx(),
                        "timer callback must be a function",
                    ));
                };
                let callback_ctx = callback.ctx().clone();
                let arguments = args.0;

                // Forward the extra arguments the way Node.js does.
                let wrapper = if arguments.is_empty() {
                    function.clone()
                } else {
                    Function::new(callback_ctx.clone(), move || {
                        if let Err(error) = function.call::<_, ()>((arguments.clone(),)) {
                            error!("the timer callback failed: {error}");
                        }
                    })?
                };

                let persistent = Persistent::save(&callback_ctx, wrapper);
                let id = timers.borrow_mut().set(persistent, delay_ms, repeat);
                let handle = Class::instance(callback_ctx, TimerHandle::new(id))?;
                Ok(handle.into_value())
            },
        )
        .expect("failed to create timer host function");
        global
            .set(name, function)
            .expect("failed to install timer host function");
    }

    for name in ["clearTimeout", "clearInterval"] {
        let timers = timers.clone();
        let function = Function::new(ctx.clone(), move |handle: Value<'js>| -> bool {
            let Some(id) = timer_id(&handle) else {
                return false;
            };
            timers.borrow_mut().clear(id)
        })
        .expect("failed to create clearTimer host function");
        global
            .set(name, function)
            .expect("failed to install clearTimer host function");
    }
}

/// Read a timer id from either a number or a `TimerHandle` object.
fn timer_id(handle: &Value<'_>) -> Option<u32> {
    if let Some(number) = handle.as_number() {
        return Some(number as u32);
    }
    let object = handle.as_object()?;
    if !object.instance_of::<TimerHandle>() {
        return None;
    }
    let handle = Class::<TimerHandle>::from_object(object)?;
    Some(handle.borrow().id)
}

/// Install the `process` global: command line arguments and `exit`.
fn install_process<'js>(
    ctx: &Ctx<'js>,
    global: &Object<'js>,
    exit: Rc<Cell<Option<i32>>>,
    args: Vec<String>,
) {
    let process = Object::new(ctx.clone()).expect("failed to create the process object");
    let argv = std::iter::once(args.first().cloned().unwrap_or_default())
        .chain(args.iter().skip(1).cloned())
        .collect::<Vec<_>>();
    process
        .set("argv", argv)
        .expect("failed to set process.argv");
    process.set("args", args).expect("failed to set process.args");
    process
        .set("pid", std::process::id())
        .expect("failed to set process.pid");

    let exit_function = Function::new(ctx.clone(), move |code: Opt<i32>| {
        exit.set(Some(code.0.unwrap_or(0)));
    })
    .expect("failed to create process.exit");
    process
        .set("exit", exit_function)
        .expect("failed to set process.exit");

    global
        .set("process", process)
        .expect("failed to install the process global");
}

/// Install the global animation frame timeline.
///
/// The timeline is a Rust class: the host reads the `wants_animation_frame`
/// flag from the shared widget state, so it never has to ask JavaScript
/// whether a frame is pending.
fn install_animation_frames<'js>(
    ctx: &Ctx<'js>,
    global: &Object<'js>,
    widgets: Rc<RefCell<WidgetStore>>,
) {
    let timeline = Class::instance(ctx.clone(), WidgetTimeline::new(widgets))
        .expect("failed to create the global animation timeline");
    global
        .set("__widjet_timeline", timeline.clone())
        .expect("failed to install the global animation timeline");

    // The global frame functions are thin JavaScript delegations to the
    // timeline above: a Rust closure would have to keep a JavaScript class
    // alive across the context lifetime, which the collector cannot see.
}
