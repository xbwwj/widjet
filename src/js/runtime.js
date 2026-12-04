// Widjet JavaScript runtime.
//
// Everything that carries state lives in Rust: the event model, the animation
// frame queues and the timer registry. What remains here is the glue the host
// cannot avoid: a registry that maps a widget id to its JavaScript object,
// because the host cannot hold `'js` handles across `Context::with` calls,
// plus the console and the microtask helper.
(() => {
  "use strict";

  // The layer shell anchor flags.
  globalThis.WidgetAnchor = Object.freeze({
    TOP: 0x0001,
    BOTTOM: 0x0002,
    LEFT: 0x0004,
    RIGHT: 0x0008,
  });

  /** @type {Map<number, WidgetCanvas>} */
  const widgets = new Map();

  // Popups live in the same registry style: the host knows a popup by its
  // id, and this map maps that id back to the JavaScript object.
  /** @type {Map<number, PopupCanvas>} */
  const popups = new Map();

  const NativeWidgetCanvas = WidgetCanvas;

  // Wrap the native constructor so the host can find a widget by id.
  globalThis.WidgetCanvas = new Proxy(NativeWidgetCanvas, {
    construct(target, args) {
      const widget = Reflect.construct(target, args);
      widgets.set(widget.widgetId, widget);
      return widget;
    },
  });

  globalThis.__widjet_dispatch = (widgetId, type, params) => {
    const widget = widgets.get(widgetId);
    if (!widget) return false;
    return widget.__dispatchEvent(type, params);
  };

  globalThis.__widjet_run_frame = (widgetId, timestamp) => {
    const widget =
      widgetId === 0 ? globalThis.__widjet_timeline : widgets.get(widgetId);
    if (!widget) return 0;
    return widget.__runFrame(timestamp);
  };

  globalThis.__widjet_forget_widget = (widgetId) => {
    widgets.delete(widgetId);
  };

  // Register a popup that the script has just opened.
  globalThis.__widjet_register_popup = (popupId, popup) => {
    popups.set(popupId, popup);
  };

  globalThis.__widjet_dispatch_popup = (popupId, type, params) => {
    const popup = popups.get(popupId);
    if (!popup) return false;
    return popup.__dispatchEvent(type, params);
  };

  globalThis.__widjet_forget_popup = (popupId) => {
    popups.delete(popupId);
  };

  // The global timeline lives in a Rust class; these two functions are thin
  // delegations so that no JavaScript object has to be kept alive by Rust.
  globalThis.requestAnimationFrame = (callback) =>
    globalThis.__widjet_timeline.requestAnimationFrame(callback);
  globalThis.cancelAnimationFrame = (id) =>
    globalThis.__widjet_timeline.cancelAnimationFrame(id);

  function formatValue(value) {
    if (typeof value === "string") return value;
    if (value instanceof Error) return value.stack || String(value);
    if (typeof value === "object" && value !== null) {
      try {
        return JSON.stringify(value);
      } catch {
        return String(value);
      }
    }
    return String(value);
  }

  // Every console method carries its own level into the host log, so a
  // script can leave breadcrumbs that a later run can be filtered by.
  const log = (level) => (...args) =>
    __widjet_log(level, args.map(formatValue).join(" "));
  globalThis.console = {
    log: log("info"),
    info: log("info"),
    debug: log("debug"),
    trace: log("trace"),
    warn: log("warn"),
    error: log("error"),
  };

  globalThis.queueMicrotask = (callback) => {
    if (typeof callback !== "function") {
      throw new TypeError("queueMicrotask expects a function");
    }
    Promise.resolve().then(callback);
  };
})();
