use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

use log::{debug, error, trace};
use rquickjs::{Class, Ctx, Exception, JsLifetime, Object, Value, class::Trace, function::Opt};

use crate::{
    canvas::{
        CanvasId, CanvasOwner, CanvasStore, Size, WidgetId, WidgetSpec, WidgetStore,
    },
    platform::{HostCommand, PopupSpec},
};

use super::{
    JsRuntimeData, Listener, context_2d::CanvasRenderingContext2D,
    dispatch_event_to, offscreen_canvas::OffscreenCanvas, popup_canvas::{PopupCanvas, register_popup},
    timeline::FrameCallback, widget_event::WidgetEvent,
};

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
        dispatch_event_to(&self.listeners, &self.handlers, event)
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

    /// Open a popup next to this widget.
    ///
    /// The popup is a surface of its own, so it can be larger than the
    /// widget and it outlives the pointer event that opened it. Everything
    /// the user sees is drawn by the script: the runtime only provides the
    /// surface and forwards the pointer events to it.
    fn show_popup(
        &self,
        ctx: Ctx<'js>,
        options: Opt<Object<'js>>,
    ) -> rquickjs::Result<Class<'js, PopupCanvas<'js>>> {
        let Some(options) = options.0 else {
            return Err(Exception::throw_type(
                &ctx,
                "showPopup requires an options object",
            ));
        };
        let Some(data) = ctx.userdata::<JsRuntimeData>() else {
            return Err(Exception::throw_message(
                &ctx,
                "WidgetCanvas used outside a widjet runtime",
            ));
        };

        let read_number = |key: &str| -> rquickjs::Result<Option<f64>> {
            options.get::<_, Option<f64>>(key)
        };

        let x = match read_number("x") {
            Ok(Some(value)) => value.round() as i32,
            Ok(None) => 0,
            Err(_) => {
                return Err(Exception::throw_type(&ctx, "showPopup `x` must be a number"));
            }
        };
        let y = match read_number("y") {
            Ok(Some(value)) => value.round() as i32,
            Ok(None) => 0,
            Err(_) => {
                return Err(Exception::throw_type(&ctx, "showPopup `y` must be a number"));
            }
        };

        // The popup needs a real surface, so its size is mandatory.
        let read_size = |key: &str| -> rquickjs::Result<u32> {
            let value = match read_number(key) {
                Ok(Some(value)) => value,
                Ok(None) => {
                    return Err(Exception::throw_type(
                        &ctx,
                        &format!("showPopup requires a positive `{key}`"),
                    ));
                }
                Err(_) => {
                    return Err(Exception::throw_type(
                        &ctx,
                        &format!("showPopup `{key}` must be a number"),
                    ));
                }
            };
            if !value.is_finite() || value <= 0.0 || value >= f64::from(u32::MAX) {
                return Err(Exception::throw_type(
                    &ctx,
                    &format!("showPopup `{key}` must be a positive number"),
                ));
            }
            Ok(value as u32)
        };
        let width = read_size("width")?;
        let height = read_size("height")?;

        let popup_id = {
            let counter = data.next_popup_id.get();
            data.next_popup_id.set(counter.wrapping_add(1));
            counter
        };
        debug!(
            "widget {} opened popup {popup_id} at {x},{y} ({width}x{height})",
            self.widget_id
        );

        let popup = Class::instance(
            ctx.clone(),
            PopupCanvas::<'js>::new(
                popup_id,
                self.widget_id,
                width,
                height,
                self.canvases.clone(),
                data.commands.clone(),
            ),
        )?;

        // The host cannot hold a `'js` handle across a `Context::with`
        // call, so the registry of live popups lives in JavaScript.
        register_popup(&ctx, popup_id, popup.clone());

        data.commands.borrow_mut().push(HostCommand::ShowPopup {
            widget_id: self.widget_id,
            popup_id,
            spec: PopupSpec { x, y, width, height },
        });

        Ok(popup)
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
    /// `[x, y, button, buttons, width, height, timeStamp, detail, absoluteX, absoluteY, movementX, movementY]`.
    #[qjs(rename = "__dispatchEvent")]
    fn dispatch_native(&self, ctx: Ctx<'js>, kind: String, params: Vec<f64>) -> bool {
        let get = |index: usize| params.get(index).copied().unwrap_or(0.0);
        let event = Class::instance(
            ctx,
            WidgetEvent::native(
                &kind,
                get(0),
                get(1),
                get(8),
                get(9),
                get(10),
                get(11),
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

    #[qjs(get, rename = "onpointerover")]
    fn get_onpointerover(&self) -> Option<Value<'js>> {
        self.handler("pointerover")
    }

    #[qjs(set, rename = "onpointerover")]
    fn set_onpointerover(&self, value: Option<Value<'js>>) {
        self.set_handler("pointerover", value);
    }

    #[qjs(get, rename = "onpointerout")]
    fn get_onpointerout(&self) -> Option<Value<'js>> {
        self.handler("pointerout")
    }

    #[qjs(set, rename = "onpointerout")]
    fn set_onpointerout(&self, value: Option<Value<'js>>) {
        self.set_handler("pointerout", value);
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
