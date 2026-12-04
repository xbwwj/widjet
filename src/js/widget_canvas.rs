use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

use log::{debug, error, trace};
use rquickjs::{Class, Ctx, Exception, JsLifetime, Object, Value, class::Trace, function::Opt};
use vello_cpu::{kurbo::{Affine, Rect}, peniko::Color};

use crate::{
    canvas::{
        CanvasCommand, CanvasId, CanvasOwner, CanvasStore, Size, TextAlign, TextBaseline, WidgetId,
        WidgetSpec, WidgetStore,
    },
    platform::{HostCommand, PopupRequest, PopupRow},
};

use super::{
    JsRuntimeData, context_2d::CanvasRenderingContext2D, offscreen_canvas::OffscreenCanvas,
    timeline::FrameCallback, widget_event::WidgetEvent,
};

/// The default font size of a context menu.
const MENU_FONT_SIZE: f64 = 18.0;
/// The horizontal padding around the menu labels.
const MENU_PADDING: f64 = 14.0;
/// The height of a menu row, relative to the font size.
const MENU_LINE_HEIGHT: f64 = 1.9;

/// One registered event listener.
struct Listener<'js> {
    kind: String,
    callback: Value<'js>,
    once: bool,
}

// SAFETY: the only JavaScript value is the listener callback, and its
// lifetime is the context lifetime.
unsafe impl<'js> JsLifetime<'js> for Listener<'js> {
    type Changed<'to> = Listener<'to>;
}

impl<'js> Trace<'js> for Listener<'js> {
    fn trace<'a>(&self, tracer: rquickjs::class::Tracer<'a, 'js>) {
        tracer.mark(&self.callback);
    }
}

/// JS facade for one widget surface.
///
/// The widget owns its event model: the listener list, the `on<kind>` handler
/// slots and the animation frame queue all live in Rust. JavaScript only
/// reaches the object through the class methods below, so there is no
/// prototype patching and no `EventTarget` hierarchy.
#[derive(JsLifetime)]
#[rquickjs::class(rename_all = "camelCase")]
pub struct WidgetCanvas<'js> {
    widget_id: WidgetId,
    canvases: Rc<RefCell<CanvasStore>>,
    widgets: Rc<RefCell<WidgetStore>>,
    canvas_id: Cell<Option<CanvasId>>,
    placeholder: Cell<Option<CanvasId>>,
    context: RefCell<Option<Class<'js, CanvasRenderingContext2D>>>,
    listeners: RefCell<Vec<Listener<'js>>>,
    handlers: RefCell<HashMap<String, Value<'js>>>,
    frame_callbacks: RefCell<Vec<FrameCallback<'js>>>,
    next_frame_id: Cell<u32>,
}

impl<'js> WidgetCanvas<'js> {
    fn size(&self) -> Size {
        self.widgets
            .borrow()
            .get(self.widget_id)
            .map(|state| state.size)
            .unwrap_or_default()
    }

    fn spec(&self) -> WidgetSpec {
        self.widgets
            .borrow()
            .get(self.widget_id)
            .map(|state| state.spec)
            .unwrap_or_default()
    }

    fn update_spec(&self, update: impl FnOnce(&mut WidgetSpec)) {
        self.widgets.borrow_mut().update_spec(self.widget_id, update);
    }

    /// Mark the model entry as requiring a native surface. ScriptThread will
    /// materialize it on the next model-reconciliation step.
    fn ensure_widget(&self) {
        self.widgets.borrow_mut().mark_materialized(self.widget_id);
    }

    fn set_size(&self, size: Size) {
        self.widgets.borrow_mut().set_size(self.widget_id, size);
        if let Some(canvas_id) = self.canvas_id.get() {
            self.canvases.borrow_mut().recreate(canvas_id, size);
        }
    }

    fn ensure_canvas(&mut self) -> CanvasId {
        if let Some(canvas_id) = self.canvas_id.get() {
            return canvas_id;
        }
        self.ensure_widget();
        let size = self.size();
        let canvas_id = self.canvases.borrow_mut().create(
            size,
            CanvasOwner::Onscreen {
                widget: self.widget_id,
            },
        );
        self.canvas_id.set(Some(canvas_id));
        canvas_id
    }

    /// The canvas behind this widget for use as a `drawImage` source.
    /// After `transferControlToOffscreen`, this is the offscreen placeholder.
    pub fn canvas_id(&self) -> Option<CanvasId> {
        self.canvas_id.get().or(self.placeholder.get())
    }

    pub fn widget_id(&self) -> WidgetId {
        self.widget_id
    }

    fn set_handler(&self, kind: &str, value: Option<Value<'js>>) {
        let mut handlers = self.handlers.borrow_mut();
        match value {
            Some(value) => {
                handlers.insert(kind.to_string(), value);
            }
            None => {
                handlers.remove(kind);
            }
        }
    }

    fn handler(&self, kind: &str) -> Option<Value<'js>> {
        self.handlers.borrow().get(kind).cloned()
    }

    /// Call a listener with the event object.
    fn call_listener(
        callback: &Value<'js>,
        event: &Class<'js, WidgetEvent>,
    ) -> rquickjs::Result<()> {
        if let Some(function) = callback.as_function() {
            function.call::<_, ()>((event.clone(),))?;
            return Ok(());
        }
        if let Some(object) = callback.as_object() {
            let handler = object.get::<_, rquickjs::Function>("handleEvent")?;
            handler.call::<_, ()>((event.clone(),))?;
        }
        Ok(())
    }

    /// Queue a frame callback and tell the host that this surface wants a
    /// frame.
    pub fn request_frame(&self, callback: Value<'js>) -> u32 {
        let id = self.next_frame_id.get();
        trace!("widget {} queued the animation frame {id}", self.widget_id);
        self.next_frame_id.set(id.wrapping_add(1));
        self.frame_callbacks
            .borrow_mut()
            .push(FrameCallback { id, callback });
        self.widgets
            .borrow_mut()
            .set_wants_animation_frame(self.widget_id, true);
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
                .set_wants_animation_frame(self.widget_id, false);
        }
    }

    pub fn run_frame_callbacks(&self, timestamp: f64) -> u32 {
        debug!("widget {} is running its frame callbacks", self.widget_id);
        self.widgets
            .borrow_mut()
            .set_wants_animation_frame(self.widget_id, false);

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
                error!("the animation frame callback failed: {error}");
            }
        }
        count
    }

    /// Deliver an event to the `on<kind>` handler and the listener list.
    fn dispatch(&self, event: &Class<'js, WidgetEvent>) -> bool {
        let kind = event.borrow().kind.clone();
        trace!("widget {} dispatches a {kind} event", self.widget_id);

        if let Some(handler) = self.handler(&kind) {
            if let Err(error) = Self::call_listener(&handler, event) {
                error!("the {kind} handler failed: {error}");
            }
        }

        // Collect the matching listeners first: a listener may add or remove
        // listeners while it runs, and the borrow must not be held across the
        // JavaScript call.
        let pending: Vec<(Value<'js>, bool)> = {
            let listeners = self.listeners.borrow();
            listeners
                .iter()
                .filter(|listener| listener.kind == kind)
                .map(|listener| (listener.callback.clone(), listener.once))
                .collect()
        };

        for (callback, once) in pending {
            if let Err(error) = Self::call_listener(&callback, event) {
                error!("the {kind} listener failed: {error}");
            }
            if once {
                self.listeners
                    .borrow_mut()
                    .retain(|listener| !(listener.kind == kind && listener.callback == callback));
            }
            if event.borrow().immediate_propagation_stopped.get() {
                break;
            }
        }

        !event.borrow().default_prevented.get()
    }
}

#[rquickjs::methods(rename_all = "camelCase")]
impl<'js> WidgetCanvas<'js> {
    #[qjs(constructor)]
    fn new(ctx: Ctx<'js>) -> rquickjs::Result<Self> {
        let Some(data) = ctx.userdata::<JsRuntimeData>() else {
            return Err(Exception::throw_message(
                &ctx,
                "WidgetCanvas used outside a widjet runtime",
            ));
        };
        let canvases = data.canvases.clone();
        let widgets = data.widgets.clone();
        let widget_id = {
            let mut store = widgets.borrow_mut();
            let id = store.allocate_id();
            // Register immediately so the WidgetStore is the only authoritative
            // WidgetId registry. `materialized=false` keeps surface creation lazy.
            store.register(id, WidgetSpec::default());
            id
        };
        debug!("a WidgetCanvas was created as widget {widget_id}");

        Ok(Self {
            widget_id,
            canvases,
            widgets,
            canvas_id: Cell::new(None),
            placeholder: Cell::new(None),
            context: RefCell::new(None),
            listeners: RefCell::new(Vec::new()),
            handlers: RefCell::new(HashMap::new()),
            frame_callbacks: RefCell::new(Vec::new()),
            next_frame_id: Cell::new(1),
        })
    }

    #[qjs(get, rename = "widgetId")]
    fn js_widget_id(&self) -> WidgetId {
        self.widget_id
    }

    /// Synchronize the JS-visible size after the compositor configure event.
    /// The requested WidgetSpec is intentionally left unchanged here.
    #[qjs(rename = "__setSize")]
    fn set_platform_size(&self, width: u32, height: u32) {
        let size = Size::new(width, height);
        self.widgets
            .borrow_mut()
            .update_runtime(self.widget_id, |state| state.size = size);
    }

    #[qjs(get, rename = "width")]
    fn width(&self) -> u32 {
        self.size().width
    }

    #[qjs(set, rename = "width")]
    fn set_width(&self, width: u32) {
        if self.placeholder.get().is_some() {
            return;
        }
        let mut size = self.size();
        size.width = width;
        self.set_size(size);
    }

    #[qjs(get, rename = "height")]
    fn height(&self) -> u32 {
        self.size().height
    }

    #[qjs(set, rename = "height")]
    fn set_height(&self, height: u32) {
        if self.placeholder.get().is_some() {
            return;
        }
        let mut size = self.size();
        size.height = height;
        self.set_size(size);
    }

    #[qjs(get, rename = "anchor")]
    fn anchor(&self) -> u32 {
        self.spec().anchor
    }

    #[qjs(set, rename = "anchor")]
    fn set_anchor(&self, value: u32) {
        self.update_spec(|spec| spec.anchor = value);
    }

    #[qjs(get, rename = "exclusiveZone")]
    fn exclusive_zone(&self) -> i32 {
        self.spec().exclusive_zone
    }

    #[qjs(set, rename = "exclusiveZone")]
    fn set_exclusive_zone(&self, value: i32) {
        self.update_spec(|spec| spec.exclusive_zone = value);
    }

    #[qjs(get, rename = "marginTop")]
    fn margin_top(&self) -> i32 {
        self.spec().margin_top
    }

    #[qjs(set, rename = "marginTop")]
    fn set_margin_top(&self, value: i32) {
        self.update_spec(|spec| spec.margin_top = value);
    }

    #[qjs(get, rename = "marginRight")]
    fn margin_right(&self) -> i32 {
        self.spec().margin_right
    }

    #[qjs(set, rename = "marginRight")]
    fn set_margin_right(&self, value: i32) {
        self.update_spec(|spec| spec.margin_right = value);
    }

    #[qjs(get, rename = "marginBottom")]
    fn margin_bottom(&self) -> i32 {
        self.spec().margin_bottom
    }

    #[qjs(set, rename = "marginBottom")]
    fn set_margin_bottom(&self, value: i32) {
        self.update_spec(|spec| spec.margin_bottom = value);
    }

    #[qjs(get, rename = "marginLeft")]
    fn margin_left(&self) -> i32 {
        self.spec().margin_left
    }

    #[qjs(set, rename = "marginLeft")]
    fn set_margin_left(&self, value: i32) {
        self.update_spec(|spec| spec.margin_left = value);
    }

    fn get_context(
        &mut self,
        ctx: Ctx<'js>,
        ty: String,
    ) -> rquickjs::Result<Option<Class<'js, CanvasRenderingContext2D>>> {
        if ty != "2d" || self.placeholder.get().is_some() {
            return Ok(None);
        }
        if let Some(context) = self.context.borrow().as_ref() {
            return Ok(Some(context.clone()));
        }

        let canvas_id = self.ensure_canvas();
        debug!("widget {} got a 2d context on canvas {canvas_id}", self.widget_id);
        let context = CanvasRenderingContext2D::create(&ctx, self.canvases.clone(), canvas_id)?;
        self.context.replace(Some(context.clone()));
        Ok(Some(context))
    }

    fn transfer_control_to_offscreen(
        &mut self,
        ctx: Ctx<'js>,
    ) -> rquickjs::Result<Class<'js, OffscreenCanvas<'js>>> {
        if self.context.borrow().is_some() || self.placeholder.get().is_some() {
            return Err(Exception::throw_message(
                &ctx,
                "WidgetCanvas already has a rendering context",
            ));
        }

        self.ensure_widget();
        let size = self.size();
        let offscreen = OffscreenCanvas::create_with_placeholder(
            &ctx,
            size.width,
            size.height,
            Some(self.widget_id),
        )?;
        self.placeholder.set(Some(offscreen.borrow().canvas_id()));
        Ok(offscreen)
    }

    /// Tear the widget down.
    ///
    /// This takes `&self` on purpose: a script may destroy its widget from
    /// inside an event listener, and the host already holds a shared borrow
    /// of the instance while it dispatches. A `&mut self` method would throw
    /// "class already borrowed" there and abort the listener before the rest
    /// of its body, for example `process.exit()`, ever ran.
    fn destroy(&self) {
        debug!("widget {} was destroyed by the script", self.widget_id);
        if let Some(canvas_id) = self.canvas_id.take() {
            self.canvases.borrow_mut().destroy(canvas_id);
        }
        if let Some(canvas_id) = self.placeholder.take() {
            self.canvases.borrow_mut().destroy(canvas_id);
        }
        self.context.replace(None);
        self.widgets.borrow_mut().mark_removed(self.widget_id);
    }

    /// Show a native context menu.
    ///
    /// The labels are laid out and drawn by the runtime, and the result is
    /// shown as a native popup, so the menu can extend beyond the widget
    /// surface. The selection is delivered as a `menuaction` event whose
    /// `detail` is the index of the chosen row.
    fn show_context_menu(
        &self,
        ctx: Ctx<'js>,
        items: Vec<String>,
        options: Opt<Object<'js>>,
    ) -> rquickjs::Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let Some(data) = ctx.userdata::<JsRuntimeData>() else {
            return Err(Exception::throw_message(
                &ctx,
                "WidgetCanvas used outside a widjet runtime",
            ));
        };

        let read = |key: &str| -> Option<f64> {
            options
                .0
                .as_ref()
                .and_then(|options| options.get::<_, Option<f64>>(key).ok().flatten())
        };
        let read_text = |key: &str| -> Option<String> {
            options
                .0
                .as_ref()
                .and_then(|options| options.get::<_, Option<String>>(key).ok().flatten())
        };

        let font_size = read("fontSize").unwrap_or(MENU_FONT_SIZE) as f32;
        let font_family = read_text("fontFamily").unwrap_or_else(|| "sans-serif".to_string());
        let font_weight = read("fontWeight").unwrap_or(400.0) as f32;
        let padding = read("padding").unwrap_or(MENU_PADDING);
        let x = read("x").unwrap_or(0.0) as i32;
        let y = read("y").unwrap_or(0.0) as i32;

        // Measure the labels first, so the menu is exactly as wide as it needs
        // to be.
        let measure_id = self
            .canvases
            .borrow_mut()
            .create(Size::new(1, 1), CanvasOwner::Detached);
        let mut text_width: f64 = 0.0;
        for item in &items {
            let metrics = self.canvases.borrow_mut().measure_text(
                measure_id,
                item,
                font_size,
                &font_family,
                font_weight,
                None,
            );
            text_width = text_width.max(metrics.width);
        }
        self.canvases.borrow_mut().destroy(measure_id);

        let item_height = (f64::from(font_size) * MENU_LINE_HEIGHT).ceil() as u32;
        let menu_width = (text_width + padding * 2.0).ceil().max(1.0) as u32;
        let menu_height = item_height * items.len() as u32;

        // Draw the menu into a scratch canvas.
        let canvas_id = self.canvases.borrow_mut().create(
            Size::new(menu_width, menu_height),
            CanvasOwner::Detached,
        );
        self.canvases.borrow_mut().execute(
            canvas_id,
            CanvasCommand::FillRect {
                rect: Rect::new(0.0, 0.0, f64::from(menu_width), f64::from(menu_height)),
                style: Color::from_rgba8(22, 22, 26, 242),
                transform: Affine::IDENTITY,
            },
        );
        for (index, item) in items.iter().enumerate() {
            let baseline = f64::from(index as u32 * item_height) + f64::from(item_height) / 2.0;
            self.canvases.borrow_mut().execute(
                canvas_id,
                CanvasCommand::FillText {
                    text: item.clone(),
                    x: padding,
                    y: baseline,
                    max_width: None,
                    font_size,
                    font_family: font_family.clone(),
                    font_weight,
                    text_align: TextAlign::Start,
                    text_baseline: TextBaseline::Middle,
                    style: Color::from_rgba8(245, 245, 250, 255),
                    transform: Affine::IDENTITY,
                },
            );
        }
        let snapshot = self.canvases.borrow_mut().snapshot(canvas_id);
        self.canvases.borrow_mut().destroy(canvas_id);
        let Some(content) = snapshot else {
            return Ok(());
        };

        let rows = items
            .iter()
            .enumerate()
            .map(|(index, _)| PopupRow {
                top: index as i32 * item_height as i32,
                height: item_height as i32,
            })
            .collect();

        data.commands.borrow_mut().push(HostCommand::ShowPopup {
            widget_id: self.widget_id,
            request: PopupRequest {
                x,
                y,
                width: menu_width,
                height: menu_height,
                content,
                rows,
            },
        });
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Events
    // -----------------------------------------------------------------------

    /// `addEventListener(type, listener, options?)`
    fn add_event_listener(
        &self,
        kind: String,
        callback: Value<'js>,
        options: Opt<Value<'js>>,
    ) -> rquickjs::Result<()> {
        if callback.as_function().is_none() && callback.as_object().is_none() {
            return Ok(());
        }

        let once = match options.0 {
            Some(options) => {
                if let Some(once) = options.as_bool() {
                    once
                } else {
                    options
                        .as_object()
                        .and_then(|object| object.get::<_, Option<bool>>("once").ok())
                        .flatten()
                        .unwrap_or(false)
                }
            }
            None => false,
        };

        let mut listeners = self.listeners.borrow_mut();
        // The DOM ignores a duplicate registration of the same callback.
        if listeners
            .iter()
            .any(|listener| listener.kind == kind && listener.callback == callback)
        {
            return Ok(());
        }
        debug!(
            "widget {} registered a {kind} listener (once: {once})",
            self.widget_id
        );
        listeners.push(Listener {
            kind,
            callback,
            once,
        });
        Ok(())
    }

    /// `removeEventListener(type, listener)`
    fn remove_event_listener(&self, kind: String, callback: Value<'js>) {
        self.listeners
            .borrow_mut()
            .retain(|listener| !(listener.kind == kind && listener.callback == callback));
    }

    /// `dispatchEvent(event)`
    fn dispatch_event(&self, event: Class<'js, WidgetEvent>) -> bool {
        self.dispatch(&event)
    }

    /// Native delivery entry point, called by the host through the
    /// `__widjet_dispatch` bridge.
    ///
    /// `params` is
    /// `[x, y, button, buttons, width, height, timeStamp, detail]`.
    #[qjs(rename = "__dispatchEvent")]
    fn dispatch_native(&self, ctx: Ctx<'js>, kind: String, params: Vec<f64>) -> bool {
        let get = |index: usize| params.get(index).copied().unwrap_or(0.0);
        let event = Class::instance(
            ctx,
            WidgetEvent::native(
                &kind,
                get(0),
                get(1),
                get(2) as u32,
                get(3) as u32,
                get(4) as u32,
                get(5) as u32,
                get(6),
                get(7),
            ),
        );
        match event {
            Ok(event) => self.dispatch(&event),
            Err(error) => {
                error!("failed to create the event object: {error}");
                false
            }
        }
    }

    /// Schedule a callback on this surface's compositor frame clock.
    #[qjs(rename = "requestAnimationFrame")]
    fn request_animation_frame(&self, callback: Value<'js>) -> u32 {
        self.request_frame(callback)
    }

    #[qjs(rename = "cancelAnimationFrame")]
    fn cancel_animation_frame(&self, id: u32) {
        self.cancel_frame(id);
    }

    /// Run every queued callback for one frame.
    ///
    /// Callbacks queued by a callback belong to the next frame.
    #[qjs(rename = "__runFrame")]
    fn run_frame(&self, timestamp: f64) -> u32 {
        self.run_frame_callbacks(timestamp)
    }

    #[qjs(get, rename = "onclick")]
    fn get_onclick(&self) -> Option<Value<'js>> {
        self.handler("click")
    }

    #[qjs(set, rename = "onclick")]
    fn set_onclick(&self, value: Option<Value<'js>>) {
        self.set_handler("click", value);
    }

    #[qjs(get, rename = "oncontextmenu")]
    fn get_oncontextmenu(&self) -> Option<Value<'js>> {
        self.handler("contextmenu")
    }

    #[qjs(set, rename = "oncontextmenu")]
    fn set_oncontextmenu(&self, value: Option<Value<'js>>) {
        self.set_handler("contextmenu", value);
    }

    #[qjs(get, rename = "onresize")]
    fn get_onresize(&self) -> Option<Value<'js>> {
        self.handler("resize")
    }

    #[qjs(set, rename = "onresize")]
    fn set_onresize(&self, value: Option<Value<'js>>) {
        self.set_handler("resize", value);
    }

    #[qjs(get, rename = "onpointerenter")]
    fn get_onpointerenter(&self) -> Option<Value<'js>> {
        self.handler("pointerenter")
    }

    #[qjs(set, rename = "onpointerenter")]
    fn set_onpointerenter(&self, value: Option<Value<'js>>) {
        self.set_handler("pointerenter", value);
    }

    #[qjs(get, rename = "onpointerleave")]
    fn get_onpointerleave(&self) -> Option<Value<'js>> {
        self.handler("pointerleave")
    }

    #[qjs(set, rename = "onpointerleave")]
    fn set_onpointerleave(&self, value: Option<Value<'js>>) {
        self.set_handler("pointerleave", value);
    }

    #[qjs(get, rename = "onpointermove")]
    fn get_onpointermove(&self) -> Option<Value<'js>> {
        self.handler("pointermove")
    }

    #[qjs(set, rename = "onpointermove")]
    fn set_onpointermove(&self, value: Option<Value<'js>>) {
        self.set_handler("pointermove", value);
    }

    #[qjs(get, rename = "onpointerdown")]
    fn get_onpointerdown(&self) -> Option<Value<'js>> {
        self.handler("pointerdown")
    }

    #[qjs(set, rename = "onpointerdown")]
    fn set_onpointerdown(&self, value: Option<Value<'js>>) {
        self.set_handler("pointerdown", value);
    }

    #[qjs(get, rename = "onpointerup")]
    fn get_onpointerup(&self) -> Option<Value<'js>> {
        self.handler("pointerup")
    }

    #[qjs(set, rename = "onpointerup")]
    fn set_onpointerup(&self, value: Option<Value<'js>>) {
        self.set_handler("pointerup", value);
    }
}

impl<'js> Trace<'js> for WidgetCanvas<'js> {
    fn trace<'a>(&self, tracer: rquickjs::class::Tracer<'a, 'js>) {
        if let Some(context) = self.context.borrow().as_ref() {
            context.trace(tracer);
        }
        for listener in self.listeners.borrow().iter() {
            tracer.mark(&listener.callback);
        }
        for handler in self.handlers.borrow().values() {
            tracer.mark(handler);
        }
        for entry in self.frame_callbacks.borrow().iter() {
            tracer.mark(&entry.callback);
        }
    }
}
