declare class WidgetCanvas {
  constructor();

  readonly widgetId: number;
  width: number;
  height: number;

  anchor: WidgetAnchorFlags;
  exclusiveZone: number;
  marginTop: number;
  marginRight: number;
  marginBottom: number;
  marginLeft: number;

  onclick: ((event: WidgetEvent) => void) | null;
  oncontextmenu: ((event: WidgetEvent) => void) | null;
  onresize: ((event: WidgetEvent) => void) | null;
  onpointerenter: ((event: WidgetEvent) => void) | null;
  onpointerover: ((event: WidgetEvent) => void) | null;
  onpointerleave: ((event: WidgetEvent) => void) | null;
  onpointerout: ((event: WidgetEvent) => void) | null;
  onpointermove: ((event: WidgetEvent) => void) | null;
  onpointerdown: ((event: WidgetEvent) => void) | null;
  onpointerup: ((event: WidgetEvent) => void) | null;

  /** Schedule a callback on this surface's compositor frame clock. */
  requestAnimationFrame(callback: (timestamp: number) => void): number;
  cancelAnimationFrame(handle: number): void;

  addEventListener(
    type: string,
    listener: (event: WidgetEvent) => void,
    options?: boolean | { once?: boolean },
  ): void;
  removeEventListener(
    type: string,
    listener: (event: WidgetEvent) => void,
  ): void;
  dispatchEvent(event: WidgetEvent): boolean;

  getContext(contextType: "2d"): CanvasRenderingContext2D | null;
  transferControlToOffscreen(): OffscreenCanvas;

  /**
   * Open a popup at (x, y) in widget surface coordinates.
   *
   * The popup is a surface of its own, so it can be larger than the widget.
   * The script draws it and receives the pointer events that happen over
   * it; the runtime only provides the surface.
   */
  showPopup(options: {
    x?: number;
    y?: number;
    width: number;
    height: number;
  }): PopupCanvas;

  destroy(): void;
}

/**
 * A popup surface the script draws itself.
 *
 * The popup receives the pointer events that happen over it, and it is
 * closed either by the script or by the host.
 */
declare class PopupCanvas {
  readonly popupId: number;
  /** The widget that opened the popup. */
  readonly widgetId: number;
  readonly width: number;
  readonly height: number;
  /** True once the popup has been closed. */
  readonly closed: boolean;

  getContext(contextType: "2d"): CanvasRenderingContext2D | null;

  addEventListener(
    type: string,
    listener: (event: WidgetEvent) => void,
    options?: boolean | { once?: boolean },
  ): void;
  removeEventListener(
    type: string,
    listener: (event: WidgetEvent) => void,
  ): void;
  dispatchEvent(event: WidgetEvent): boolean;

  /** Close the popup. Calling it twice is not an error. */
  close(): void;

  onclick: ((event: WidgetEvent) => void) | null;
  onpointerenter: ((event: WidgetEvent) => void) | null;
  onpointerover: ((event: WidgetEvent) => void) | null;
  onpointermove: ((event: WidgetEvent) => void) | null;
  onpointerdown: ((event: WidgetEvent) => void) | null;
  onpointerup: ((event: WidgetEvent) => void) | null;
  onpointerleave: ((event: WidgetEvent) => void) | null;
  onpointerout: ((event: WidgetEvent) => void) | null;
  onclose: ((event: WidgetEvent) => void) | null;
}

declare class WidgetEvent {
  constructor(type: string, init?: Partial<WidgetEventInit>);

  readonly type: string;
  readonly defaultPrevented: boolean;
  readonly timeStamp: number;

  /** Extra information about the event, such as a popup's row index. */
  readonly detail: number;

  /** Surface-local pointer coordinates. */
  readonly x: number;
  readonly y: number;
  readonly clientX: number;
  readonly clientY: number;

  /**
   * The pointer position in the frame of the output.
   *
   * The origin is the top left corner of the output the surface lives on,
   * so the position does not change when the surface moves. A script that
   * drags a surface needs this pair: the surface local coordinates move
   * with the surface, so a position that is built from them drifts.
   */
  readonly absoluteX: number;
  readonly absoluteY: number;

  /**
   * How far the pointer moved since the last pointer event.
   *
   * The movement comes from the relative pointer, so it does not depend on
   * where the surface is. This is what a drag is built from: add it to the
   * place of the surface on every `pointermove`.
   */
  readonly movementX: number;
  readonly movementY: number;

  /** DOM-style button index: 0 = left, 1 = middle, 2 = right. */
  readonly button: number;
  /** DOM-style pressed-button bit mask. */
  readonly buttons: number;

  /** Populated for resize events. */
  readonly width: number;
  readonly height: number;

  preventDefault(): void;
  stopPropagation(): void;
  stopImmediatePropagation(): void;
}

interface WidgetEventInit {
  x: number;
  y: number;
  absoluteX: number;
  absoluteY: number;
  movementX: number;
  movementY: number;
  button: number;
  buttons: number;
  width: number;
  height: number;
  timeStamp: number;
  detail: number;
}

/** Timer-driven compatibility timeline; prefer canvas.requestAnimationFrame. */
declare function requestAnimationFrame(
  callback: (timestamp: number) => void,
): number;
declare function cancelAnimationFrame(handle: number): void;

/**
 * The handle of a pending timer.
 *
 * An unreferenced timer still fires, but it does not keep the event loop
 * alive: the process may exit while it is pending.
 */
declare class TimerHandle {
  readonly id: number;
  /** Keep the event loop alive while this timer is pending. */
  ref(): boolean;
  /** Detach this timer from the event loop lifetime. */
  unref(): boolean;
  /** Cancel the timer. */
  clear(): boolean;
}

declare function setTimeout(
  handler: (...args: unknown[]) => void,
  timeout?: number,
  ...args: unknown[]
): TimerHandle;
declare function setInterval(
  handler: (...args: unknown[]) => void,
  timeout?: number,
  ...args: unknown[]
): TimerHandle;
declare function clearTimeout(handle?: TimerHandle | number): void;
declare function clearInterval(handle?: TimerHandle | number): void;
declare function queueMicrotask(callback: () => void): void;

declare var performance: {
  now(): number;
};

/** The command line and the process lifetime. */
declare var process: {
  /** The script path followed by the arguments. */
  readonly argv: string[];
  /** The arguments that were passed to the script. */
  readonly args: string[];
  readonly pid: number;
  /** Stop the event loop and exit with the given code. */
  exit(code?: number): void;
};

declare class OffscreenCanvas {
  constructor(width: number, height: number);

  width: number;
  height: number;

  getContext(contextType: "2d"): CanvasRenderingContext2D | null;
  transferToImageBitmap(): ImageBitmap;
}

declare class CanvasRenderingContext2D {
  fillStyle: string;
  strokeStyle: string;
  globalAlpha: number;
  shadowColor: string;
  shadowBlur: number;
  shadowOffsetX: number;
  shadowOffsetY: number;
  lineWidth: number;
  lineCap: "butt" | "round" | "square";
  lineJoin: "round" | "bevel" | "miter";
  miterLimit: number;
  lineDashOffset: number;
  font: string;
  textAlign: "start" | "end" | "left" | "right" | "center";
  textBaseline:
    | "top"
    | "hanging"
    | "middle"
    | "alphabetic"
    | "ideographic"
    | "bottom";

  setLineDash(segments: number[]): void;
  getLineDash(): number[];

  save(): void;
  restore(): void;
  reset(): void;

  beginPath(): void;
  closePath(): void;
  moveTo(x: number, y: number): void;
  lineTo(x: number, y: number): void;
  quadraticCurveTo(cpx: number, cpy: number, x: number, y: number): void;
  bezierCurveTo(
    cp1x: number,
    cp1y: number,
    cp2x: number,
    cp2y: number,
    x: number,
    y: number,
  ): void;
  arcTo(x1: number, y1: number, x2: number, y2: number, radius: number): void;
  rect(x: number, y: number, width: number, height: number): void;
  roundRect(
    x: number,
    y: number,
    width: number,
    height: number,
    radii?: number,
  ): void;
  arc(
    x: number,
    y: number,
    radius: number,
    startAngle: number,
    endAngle: number,
    counterclockwise?: boolean,
  ): void;
  ellipse(
    x: number,
    y: number,
    radiusX: number,
    radiusY: number,
    rotation: number,
    startAngle: number,
    endAngle: number,
    counterclockwise?: boolean,
  ): void;
  fill(fillRule?: "nonzero" | "evenodd"): void;
  stroke(): void;
  clip(fillRule?: "nonzero" | "evenodd"): void;

  fillRect(x: number, y: number, width: number, height: number): void;
  clearRect(x: number, y: number, width: number, height: number): void;
  strokeRect(x: number, y: number, width: number, height: number): void;

  translate(x: number, y: number): void;
  scale(x: number, y: number): void;
  rotate(angle: number): void;
  setTransform(a: number, b: number, c: number, d: number, e: number, f: number): void;
  resetTransform(): void;

  drawImage(
    image: CanvasImageSource,
    dx: number,
    dy: number,
    dw?: number,
    dh?: number,
  ): void;

  fillText(text: string, x: number, y: number, maxWidth?: number): void;
  strokeText(text: string, x: number, y: number, maxWidth?: number): void;
  measureText(text: string): TextMetrics;

  getImageData(sx: number, sy: number, sw: number, sh: number): ImageData;
  putImageData(imageData: ImageData, dx: number, dy: number): void;
}

type OffscreenCanvasRenderingContext2D = CanvasRenderingContext2D;

declare class TextMetrics {
  readonly width: number;
  readonly actualBoundingBoxLeft: number;
  readonly actualBoundingBoxRight: number;
  readonly fontBoundingBoxAscent: number;
  readonly fontBoundingBoxDescent: number;
  readonly actualBoundingBoxAscent: number;
  readonly actualBoundingBoxDescent: number;
  readonly emHeightAscent: number;
  readonly emHeightDescent: number;
  readonly hangingBaseline: number;
  readonly alphabeticBaseline: number;
  readonly ideographicBaseline: number;
}

declare class ImageBitmap {
  readonly width: number;
  readonly height: number;
  close(): void;
}

declare class ImageData {
  readonly width: number;
  readonly height: number;
  readonly data: Uint8ClampedArray;
}

type CanvasImageSource = ImageBitmap | WidgetCanvas | OffscreenCanvas;

type WidgetAnchorFlags = number;

declare var WidgetAnchor: {
  readonly TOP: 0x0001;
  readonly BOTTOM: 0x0002;
  readonly LEFT: 0x0004;
  readonly RIGHT: 0x0008;
};

declare var console: {
  log(...data: unknown[]): void;
  info(...data: unknown[]): void;
  debug(...data: unknown[]): void;
  trace(...data: unknown[]): void;
  warn(...data: unknown[]): void;
  error(...data: unknown[]): void;
};
