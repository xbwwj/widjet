# Widjet

A lightweight widget runtime for Wayland. A script creates a canvas, and the
runtime shows it as a desktop layer that draws itself and reacts to the
pointer.

```sh
cargo run --release -- examples/hello.js
cargo run --release -- examples/pomodoro.js title
```

## The model

* A script runs in a single QuickJS runtime with its own event loop. The
  loop follows the browser model: one task per iteration, a microtask
  checkpoint after every task, and a rendering step that runs the animation
  frame callbacks before the canvases are presented.
* The scheduling truth lives in the host. `WidgetState` records whether a
  surface waits for a frame, so the loop never has to ask JavaScript what
  the script wants.
* A script without a widget is a normal state. The loop stays alive while
  something references it: a live widget, or a timer that has not been
  `unref()`ed.

## The API

```js
const canvas = new WidgetCanvas();
canvas.anchor = WidgetAnchor.TOP;
canvas.width = 460;
canvas.height = 44;

const ctx = canvas.getContext("2d");
ctx.font = "900 26px sans-serif";
ctx.fillStyle = "#ffffff";
ctx.fillText("hello", 0, 20);

canvas.addEventListener("pointerdown", (event) => {
  console.log(`clicked at ${event.x}, ${event.y}`);
});

canvas.requestAnimationFrame(function frame(timestamp) {
  canvas.requestAnimationFrame(frame);
});
```

The full type definitions are in [`widjet.d.ts`](widjet.d.ts).

## Examples

* [`examples/hello.js`](examples/hello.js) - two layers, one with a label
  and one with a moving shape.
* [`examples/game.js`](examples/game.js) - a small bullet hell game.
* [`examples/pomodoro.js`](examples/pomodoro.js) - a pomodoro timer: the
  break shows a huge block in the middle of the screen, a work round shrinks
  into a docked line. The surface is only as large as the text it draws, so
  it never covers the rest of the screen. The right mouse button opens a
  native menu.

## Logging

The runtime logs through a logger of its own, so a run can be inspected
afterwards:

```sh
widjet --log-level debug examples/hello.js
widjet --log-level debug --log-file /tmp/widjet.log examples/hello.js
WIDJET_LOG='info,wayland=trace' widjet examples/hello.js
```

Every line carries the time since the process started, the level, the
module, and the message. The script's own `console.log` output goes into
the same log, marked with `[script]`.

See [Logging](docs/logging.md) for the levels, the module filters, and the
format.

## Documentation

* [Logging](docs/logging.md) - the levels, the module filters, and the log
  file.
* [Platform backends](docs/platform-backends.md) - what a Windows or macOS
  backend would have to provide.
