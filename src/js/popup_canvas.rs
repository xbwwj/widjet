//! The script-drawn popup surface.
//!
//! A popup is a surface of its own that lives outside the widget it belongs
//! to, so it can be larger than the widget surface. The runtime only provides
//! the surface and maps the pointer events onto it; everything the user sees
//! is drawn by the script, which is what makes hover highlighting and custom
//! layouts possible.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

use log::{debug, error, trace, warn};
use rquickjs::{Class, Ctx, Exception, Function, JsLifetime, Value, class::Trace, function::Opt};

use crate::{
    canvas::{CanvasId, CanvasOwner, CanvasStore, Size, WidgetId},
    platform::{HostCommand, PopupId},
};

use super::{
    Listener, context_2d::CanvasRenderingContext2D, dispatch_event_to, widget_event::WidgetEvent,
};

/// A popup surface the script paints itself.
#[derive(JsLifetime)]
#[rquickjs::class(rename_all = "camelCase")]
pub struct PopupCanvas<'js> {
    popup_id: PopupId,
    widget_id: WidgetId,
    /// The popup size is fixed at creation time: the host sizes the native
    /// surface once, so a script cannot ask for a different size later.
    width: u32,
    height: u32,
    canvases: Rc<RefCell<CanvasStore>>,
    commands: Rc<RefCell<Vec<HostCommand>>>,
    canvas_id: Cell<Option<CanvasId>>,
    context: RefCell<Option<Class<'js, CanvasRenderingContext2D>>>,
    listeners: RefCell<Vec<Listener<'js>>>,
    handlers: RefCell<HashMap<String, Value<'js>>>,
    closed: Cell<bool>,
}

impl<'js> PopupCanvas<'js> {
    /// Build a popup that is not attached to a native surface yet.
    pub(crate) fn new(
        popup_id: PopupId,
        widget_id: WidgetId,
        width: u32,
        height: u32,
        canvases: Rc<RefCell<CanvasStore>>,
        commands: Rc<RefCell<Vec<HostCommand>>>,
    ) -> Self {
        Self {
            popup_id,
            widget_id,
            width,
            height,
            canvases,
            commands,
            canvas_id: Cell::new(None),
            context: RefCell::new(None),
            listeners: RefCell::new(Vec::new()),
            handlers: RefCell::new(HashMap::new()),
            closed: Cell::new(false),
        }
    }

    /// Create the backing canvas of the popup on first use.
    fn ensure_canvas(&self) -> CanvasId {
        if let Some(canvas_id) = self.canvas_id.get() {
            return canvas_id;
        }
        let canvas_id = self.canvases.borrow_mut().create(
            Size::new(self.width, self.height),
            CanvasOwner::Popup {
                popup: self.popup_id,
            },
        );
        self.canvas_id.set(Some(canvas_id));
        canvas_id
    }

    /// Drop the backing canvas. The drawing commands that arrive afterwards
    /// refer to an unknown canvas and are ignored by the store.
    fn destroy_canvas(&self) {
        if let Some(canvas_id) = self.canvas_id.take() {
            self.canvases.borrow_mut().destroy(canvas_id);
        }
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

    /// Deliver an event to the `on<kind>` handler and the listener list.
    fn dispatch(&self, event: &Class<'js, WidgetEvent>) -> bool {
        let kind = event.borrow().kind.clone();
        trace!("popup {} dispatches a {kind} event", self.popup_id);
        dispatch_event_to(&self.listeners, &self.handlers, event)
    }

    /// Deliver the `close` event to the `onclose` handler and to the
    /// listeners registered for it.
    fn dispatch_close(&self, ctx: &Ctx<'js>) {
        let event = match Class::instance(
            ctx.clone(),
            WidgetEvent::native(
            "close",
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            0,
            0,
            self.width,
            self.height,
            0.0,
            0.0,
        ),
        ) {
            Ok(event) => event,
            Err(error) => {
                error!("failed to create the close event: {error}");
                return;
            }
        };
        self.dispatch(&event);
    }
}

#[rquickjs::methods(rename_all = "camelCase")]
impl<'js> PopupCanvas<'js> {
    /// A popup only exists through `WidgetCanvas.showPopup()`, so the
    /// constructor is not a way to create one.
    #[qjs(constructor)]
    fn js_new(ctx: Ctx<'js>) -> rquickjs::Result<Self> {
        Err(Exception::throw_type(
            &ctx,
            "PopupCanvas cannot be constructed directly, use WidgetCanvas.showPopup()",
        ))
    }

    #[qjs(get, rename = "popupId")]
    fn js_popup_id(&self) -> PopupId {
        self.popup_id
    }

    #[qjs(get, rename = "widgetId")]
    fn js_widget_id(&self) -> WidgetId {
        self.widget_id
    }

    #[qjs(get, rename = "width")]
    fn width(&self) -> u32 {
        self.width
    }

    #[qjs(get, rename = "height")]
    fn height(&self) -> u32 {
        self.height
    }

    /// `true` once the popup has been closed.
    #[qjs(get, rename = "closed")]
    fn closed(&self) -> bool {
        self.closed.get()
    }

    /// `getContext("2d")`
    ///
    /// A closed popup keeps the context it already handed out, but the
    /// canvas behind it is gone, so every drawing command is ignored.
    fn get_context(
        &self,
        ctx: Ctx<'js>,
        ty: String,
    ) -> rquickjs::Result<Option<Class<'js, CanvasRenderingContext2D>>> {
        if ty != "2d" {
            return Ok(None);
        }
        if let Some(context) = self.context.borrow().as_ref() {
            return Ok(Some(context.clone()));
        }
        // A closed popup never gets a new surface.
        if self.closed.get() {
            return Ok(None);
        }

        let canvas_id = self.ensure_canvas();
        debug!("popup {} got a 2d context on canvas {canvas_id}", self.popup_id);
        let context = CanvasRenderingContext2D::create(&ctx, self.canvases.clone(), canvas_id)?;
        self.context.replace(Some(context.clone()));
        Ok(Some(context))
    }

    /// Close the popup.
    ///
    /// This takes `&self` on purpose: a script may close its popup from
    /// inside an event listener, and the host already holds a shared borrow
    /// of the instance while it dispatches.
    fn close(&self, ctx: Ctx<'js>) {
        if self.closed.get() {
            return;
        }
        debug!("popup {} was closed by the script", self.popup_id);
        self.closed.set(true);
        self.destroy_canvas();
        self.commands
            .borrow_mut()
            .push(HostCommand::ClosePopup {
                popup_id: self.popup_id,
            });

        // Tell the script that the popup is gone, then drop the registry
        // entry so a late host event cannot reach a closed popup.
        self.dispatch_close(&ctx);
        forget_popup(&ctx, self.popup_id);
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
        // A closed popup no longer receives anything.
        if self.closed.get() {
            return Ok(());
        }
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
            "popup {} registered a {kind} listener (once: {once})",
            self.popup_id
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
        let kind = event.borrow().kind.clone();
        if self.closed.get() && kind != "close" {
            return false;
        }
        self.dispatch(&event)
    }

    /// Native delivery entry point, called by the host through the
    /// `__widjet_dispatch_popup` bridge.
    ///
    /// `params` is
    /// `[x, y, button, buttons, width, height, timeStamp, detail, absoluteX, absoluteY, movementX, movementY]`.
    #[qjs(rename = "__dispatchEvent")]
    fn dispatch_native(&self, ctx: Ctx<'js>, kind: String, params: Vec<f64>) -> bool {
        if self.closed.get() && kind != "close" {
            return false;
        }
        if kind == "close" {
            // The host closed the popup: the surface is gone, but the
            // script still learns about it.
            self.closed.set(true);
            self.destroy_canvas();
        }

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

    #[qjs(get, rename = "onclick")]
    fn get_onclick(&self) -> Option<Value<'js>> {
        self.handler("click")
    }

    #[qjs(set, rename = "onclick")]
    fn set_onclick(&self, value: Option<Value<'js>>) {
        self.set_handler("click", value);
    }

    #[qjs(get, rename = "onpointerenter")]
    fn get_onpointerenter(&self) -> Option<Value<'js>> {
        self.handler("pointerenter")
    }

    #[qjs(set, rename = "onpointerenter")]
    fn set_onpointerenter(&self, value: Option<Value<'js>>) {
        self.set_handler("pointerenter", value);
    }

    #[qjs(get, rename = "onpointerover")]
    fn get_onpointerover(&self) -> Option<Value<'js>> {
        self.handler("pointerover")
    }

    #[qjs(set, rename = "onpointerover")]
    fn set_onpointerover(&self, value: Option<Value<'js>>) {
        self.set_handler("pointerover", value);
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

    #[qjs(get, rename = "onpointerleave")]
    fn get_onpointerleave(&self) -> Option<Value<'js>> {
        self.handler("pointerleave")
    }

    #[qjs(set, rename = "onpointerleave")]
    fn set_onpointerleave(&self, value: Option<Value<'js>>) {
        self.set_handler("pointerleave", value);
    }

    #[qjs(get, rename = "onpointerout")]
    fn get_onpointerout(&self) -> Option<Value<'js>> {
        self.handler("pointerout")
    }

    #[qjs(set, rename = "onpointerout")]
    fn set_onpointerout(&self, value: Option<Value<'js>>) {
        self.set_handler("pointerout", value);
    }

    #[qjs(get, rename = "onclose")]
    fn get_onclose(&self) -> Option<Value<'js>> {
        self.handler("close")
    }

    #[qjs(set, rename = "onclose")]
    fn set_onclose(&self, value: Option<Value<'js>>) {
        self.set_handler("close", value);
    }
}

impl<'js> Trace<'js> for PopupCanvas<'js> {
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
    }
}

/// Register a popup in the runtime registry, so the host can find it by id.
///
/// The host cannot hold a `'js` handle across a `Context::with` call, so
/// the registry lives in JavaScript and Rust hands the instance over once.
pub(crate) fn register_popup<'js>(
    ctx: &Ctx<'js>,
    popup_id: PopupId,
    popup: Class<'js, PopupCanvas<'js>>,
) {
    let function: Function = match ctx.globals().get("__widjet_register_popup") {
        Ok(function) => function,
        Err(error) => {
            warn!("failed to find the popup registry: {error}");
            return;
        }
    };
    if let Err(error) = function.call::<_, ()>((popup_id, popup)) {
        warn!("failed to register popup {popup_id}: {error}");
    }
}

/// Drop a popup from the runtime registry.
pub(crate) fn forget_popup(ctx: &Ctx<'_>, popup_id: PopupId) {
    let function: Function = match ctx.globals().get("__widjet_forget_popup") {
        Ok(function) => function,
        Err(error) => {
            warn!("failed to find the popup registry: {error}");
            return;
        }
    };
    if let Err(error) = function.call::<_, ()>((popup_id,)) {
        warn!("failed to forget popup {popup_id}: {error}");
    }
}
