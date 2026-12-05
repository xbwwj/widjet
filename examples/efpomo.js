#!/usr/bin/env widjet
/// <reference path="../widjet.d.ts" />

// A pomodoro timer for a Wayland desktop.
//
//   * the break shows a huge topic with a small clock below it, centered
//     on the screen,
//   * a work round starts with the huge text and then shrinks into a small
//     line that is docked to the top edge of the screen,
//   * the docked line can be dragged with the left mouse button to another
//     place on the screen,
//   * the right mouse button opens a menu with the usual commands, drawn
//     by the script itself, so the row under the pointer can be marked.
//
// The surface is always exactly as large as the text it draws: it never
// stretches over the screen, so it neither covers the windows underneath
// nor takes the clicks that belong to them.
//
// The docked line is the only part that moves. The layer shell places a
// surface relative to the edges of an output and knows nothing about a
// place on the screen, so the script places the line itself and asks the
// compositor for the width of the output to center it.
//
// Every number below is a constant, so the timings, sizes and positions can
// be tweaked without touching the logic.
//
// Every command line argument is one task, written as
//
//   task name : work minutes [: break minutes]
//
// For example
//
//   widjet examples/pomodoro.js 写代码:10:2 背单词:5 做题:30
//
// means: write code for 10 minutes, then take a 2 minute break, study
// vocabulary for 5 minutes, then take a 5 minute break, and finally do the
// exercises for 30 minutes. An argument without a colon keeps the default
// durations and is only used as a task name.
//
// The tasks run one after the other, the last task ends the timer. There is
// no repeat: when every task is done the timer shows "完成" and quits.

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/** How long a work round lasts when the task does not say otherwise. */
const WORK_MINUTES = 25;
/** How long a break lasts when the task does not say otherwise. */
const BREAK_MINUTES = 5;
/** How long the huge text stays up when a work round starts. */
const BIG_TEXT_SECONDS = 3;

/** The size of the huge topic text, the task name in front of the clock. */
const BIG_TOPIC_SIZE = 260;
/** The weight of the huge topic text. */
const BIG_TOPIC_WEIGHT = 900;
/** The size of the time below the huge topic. */
const BIG_TIME_SIZE = 40;
/** The weight of the time below the huge topic. */
const BIG_TIME_WEIGHT = 900;
/** The gap between the huge topic and the time below it. */
const BIG_STACK_GAP = 20;
/**
 * A vertical nudge of the big block, a positive value moves it down.
 *
 * The block has no screen to move around in any more, so the nudge is
 * paid for with surface height: it is empty space inside the surface.
 */
const BIG_BLOCK_OFFSET_Y = 0;

/** The size of the topic on the first docked line, the bigger one. */
const SMALL_TOPIC_SIZE = 28;
/** The weight of the topic on the first docked line. */
const SMALL_TOPIC_WEIGHT = 800;
/** The size of the time on the second docked line, the smaller one. */
const SMALL_TIME_SIZE = 16;
/** The weight of the time on the second docked line. */
const SMALL_TIME_WEIGHT = 900;
/** The gap between the two docked lines. */
const SMALL_STACK_GAP = 4;

/** The empty space around the text, so no glyph is ever clipped. */
const CONTENT_PADDING_X = 24;
const CONTENT_PADDING_Y = 12;

/**
 * The halo of every text: a blurred shadow without an offset.
 *
 * It is a soft, symmetric dark edge, so it stays invisible on a dark
 * background and keeps white text readable on a light one. There is no
 * outline: a hard line next to a white glyph is an abrupt change, and it
 * cuts through whatever text lies underneath.
 *
 * The big digits need a tighter and stronger halo than the huge topic,
 * because they are read at a glance.
 */
const HALO = {
  bigTopic: { blur: 16, color: "rgba(0, 0, 0, 0.45)" },
  bigTime: { blur: 12, color: "rgba(0, 0, 0, 0.5)" },
  smallTopic: { blur: 8, color: "rgba(0, 0, 0, 0.42)" },
  smallTime: { blur: 7, color: "rgba(0, 0, 0, 0.45)" },
};
/**
 * Extra empty space around the text so the halo is not clipped.
 *
 * The surface is always exactly as large as what it draws, so this padding
 * is what pays for the halo around the glyphs. A wide halo reaches about
 * three times its blur, so the padding follows it.
 */
const BIG_SHADOW_PADDING = 32;
const SMALL_SHADOW_PADDING = 16;

/** The mark that follows the clock while the timer is paused. */
const PAUSE_MARK = "⏸";
/** The gap between the clock and the pause mark. */
const PAUSE_MARK_GAP = 12;
/** The label below the huge clock while the timer is paused. */
const PAUSED_LABEL = "已暂停";

/** The label that is shown when no argument was given. */
const DEFAULT_LABEL = "番茄钟";
/** The font used for the countdown and the label. */
const FONT_FAMILY = "Noto Sans CJK SC";

/** How often the clock is checked. */
const TICK_MS = 200;

/** The size of the menu text. */
const MENU_FONT_SIZE = 14;
/** The height of one menu row. */
const MENU_ROW_HEIGHT = 28;
/** The empty space left and right of the menu text. */
const MENU_PADDING = 12;
/** The radius of the rounded menu corners. */
const MENU_CORNER_RADIUS = 8;
/** The inset of the hover bar, so it stays inside the rounded corners. */
const MENU_HIGHLIGHT_INSET = 4;
/** The background of the menu. */
const MENU_BACKGROUND = "rgba(22, 22, 26, 0.95)";
/** The color of the menu text. */
const MENU_TEXT_COLOR = "#f5f5fa";
/** The bar that marks the row under the pointer. */
const MENU_HOVER_COLOR = "rgba(255, 255, 255, 0.12)";
/**
 * The background that appears under the pointer in the docked layout.
 *
 * It is only a hint, so it stays faint: the timer has to stay readable. A
 * dark plate also helps the white text on a light background.
 */
const HOVER_BACKGROUND = "rgba(0, 0, 0, 0.14)";

const PHASE_WORK = "work";
const PHASE_BREAK = "break";

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

const canvas = new WidgetCanvas();
const ctx = /** @type {CanvasRenderingContext2D} */ (canvas.getContext("2d"));

// The timer is an overlay: it must not reserve any screen space, otherwise
// panels like waybar push it away with their exclusive zone. A negative
// exclusive zone means: never reserve space.
canvas.exclusiveZone = -1;

/**
 * Parse the command line arguments into the list of tasks.
 *
 * Every argument has the shape "name:minutes[:break minutes]". A missing
 * number falls back to the default duration, and an argument without a colon
 * is a plain task name with the default durations.
 */
function parseTasks(args) {
  const tasks = [];
  for (const arg of args) {
    const parts = arg.split(":");
    const name = parts[0].trim() || DEFAULT_LABEL;
    const work = parseMinutes(parts[1], WORK_MINUTES);
    const rest = parseMinutes(parts[2], BREAK_MINUTES);
    // A break that was written down is always taken, even after the last task.
    const hasRest = parts.length > 2 && parseMinutes(parts[2], 0) > 0;
    tasks.push({ name, work, rest, hasRest });
  }
  return tasks;
}

/** A duration in minutes, falling back to the default when it is missing. */
function parseMinutes(text, fallback) {
  if (text === undefined) {
    return fallback;
  }
  const value = Number.parseFloat(text.trim());
  if (!Number.isFinite(value) || value <= 0) {
    return fallback;
  }
  return value;
}

/** The tasks of the rounds, one per round. */
const tasks = parseTasks(
  process.args.length > 0 ? process.args : [DEFAULT_LABEL],
);

/** The current phase. */
let phase = PHASE_WORK;
/** The seconds left in the current phase. */
let remaining = tasks[0].work * 60;
/** Whether the clock is paused. */
let paused = false;
/** The index of the current task. */
let round = 0;
/** Whether every task is done and the timer is about to quit. */
let finished = false;
/** The timer that quits the widget after the last task. */
let quitTimer = 0;
/** The moment the huge text has to disappear. */
let bigTextUntil = Date.now() + BIG_TEXT_SECONDS * 1000;
/** The layout that is currently on screen. */
let layoutBig = true;
/** The surface size that was asked for, to avoid asking for it twice. */
let appliedWidth = 0;
let appliedHeight = 0;
/** The cached block measurement, so the text is not measured every tick. */
let measuredKey = "";
let measuredSize = { width: 0, height: 0 };
/** The text that is currently on screen, to avoid useless redraws. */
let painted = "";
/** Whether the pointer is over the widget. */
let hovered = false;
/** The menu that is currently open, so there is only ever one. */
let menuPopup = null;
/** The menu row under the pointer, -1 when there is none. */
let menuHoverIndex = -1;

/**
 * The width of the output the widget lives on.
 *
 * The layer shell places a surface relative to the edges of an output and
 * knows nothing about a place on the screen, so the script has to place
 * the docked line itself. The width is needed to center it, and it is
 * asked of the compositor at startup.
 */
let outputWidth = 0;
/** The height of the output the widget lives on. */
let outputHeight = 0;
/** Whether the output size is known and the widget may be drawn. */
let ready = false;
/** The place of the docked line inside the output, in pixels. */
let docked = { x: 0, y: 0 };
/** Whether the pointer has placed the docked line itself. */
let dockedPlaced = false;
/** Whether the pointer is dragging the docked line right now. */
let dragging = false;
/** The point of the docked line the pointer grabbed. */
let grabX = 0;
let grabY = 0;

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

/**
 * Whether the huge layout is on screen.
 *
 * The break is always huge. A work round starts huge and shrinks to the
 * docked line after a few seconds.
 */
function wantsBigLayout() {
  if (phase === PHASE_BREAK) {
    return true;
  }
  return Date.now() < bigTextUntil;
}

/** The font of the topic line in the given layout. */
function topicFont(big) {
  return big
    ? `${BIG_TOPIC_WEIGHT} ${BIG_TOPIC_SIZE}px ${FONT_FAMILY}`
    : `${SMALL_TOPIC_WEIGHT} ${SMALL_TOPIC_SIZE}px ${FONT_FAMILY}`;
}

/** The font of the clock line in the given layout. */
function timeFont(big) {
  return big
    ? `${BIG_TIME_WEIGHT} ${BIG_TIME_SIZE}px ${FONT_FAMILY}`
    : `${SMALL_TIME_WEIGHT} ${SMALL_TIME_SIZE}px ${FONT_FAMILY}`;
}

/** The extra space the halo needs around the text of a layout. */
function shadowPadding(big) {
  return big ? BIG_SHADOW_PADDING : SMALL_SHADOW_PADDING;
}

/**
 * Draw a text with a dark halo around it.
 *
 * The halo is symmetric and soft, so it separates the white glyph from a
 * light background without cutting through the text underneath it.
 */
function drawText(text, x, y, halo, color) {
  ctx.shadowColor = halo.color;
  ctx.shadowBlur = halo.blur;
  ctx.shadowOffsetX = 0;
  ctx.shadowOffsetY = 0;
  ctx.fillStyle = color;
  ctx.fillText(text, x, y);
}

/** The width of a text in the given font. */
function measure(text, font) {
  ctx.font = font;
  return ctx.measureText(text).width;
}

/**
 * The width of the widest clock in the given font.
 *
 * The clock is measured as four of the widest digit and a colon, so the
 * surface keeps one size while the digits change and never resizes on a
 * tick.
 */
function clockWidth(font) {
  ctx.font = font;
  let digit = 0;
  for (const character of "0123456789") {
    digit = Math.max(digit, ctx.measureText(character).width);
  }
  return digit * 4 + ctx.measureText(":").width;
}

/**
 * The size the surface needs for the given layout.
 *
 * Only the text that is really drawn is paid for: the topic, the clock
 * and, while the timer is paused, the pause mark.
 */
function measureBlock(big, label) {
  const clock = clockWidth(timeFont(big));
  let contentWidth = Math.max(measure(label, topicFont(big)), clock);
  let contentHeight;
  let extraHeight = 0;

  if (big) {
    contentHeight = BIG_TOPIC_SIZE + BIG_STACK_GAP + BIG_TIME_SIZE;
    if (paused) {
      contentWidth = Math.max(
        contentWidth,
        measure(PAUSED_LABEL, timeFont(true)),
      );
      contentHeight += BIG_STACK_GAP + BIG_TIME_SIZE;
    }
    extraHeight = Math.abs(BIG_BLOCK_OFFSET_Y);
  } else {
    contentHeight = SMALL_TOPIC_SIZE + SMALL_STACK_GAP + SMALL_TIME_SIZE;
    if (paused) {
      contentWidth = Math.max(
        contentWidth,
        clock + PAUSE_MARK_GAP + measure(PAUSE_MARK, timeFont(false)),
      );
    }
  }

  const padX = CONTENT_PADDING_X + shadowPadding(big);
  const padY = CONTENT_PADDING_Y + shadowPadding(big);
  return {
    width: Math.max(1, Math.ceil(contentWidth + padX * 2)),
    height: Math.max(1, Math.ceil(contentHeight + padY * 2 + extraHeight)),
  };
}

/** The size of the block, measured once per label and pause state. */
function blockSize(big, label) {
  const key = `${big}|${label}|${paused}`;
  if (key !== measuredKey) {
    measuredKey = key;
    measuredSize = measureBlock(big, label);
  }
  return measuredSize;
}

/**
 * Ask the compositor for the size of the output.
 *
 * A surface without a width or a height is stretched over the whole output,
 * so the size the compositor answers with is the size of the output.
 */
function probeOutputSize() {
  canvas.anchor =
    WidgetAnchor.LEFT |
    WidgetAnchor.RIGHT |
    WidgetAnchor.TOP |
    WidgetAnchor.BOTTOM;
  canvas.width = 0;
  canvas.height = 0;
}

/**
 * The place of a line in the middle of the output.
 *
 * The compositor centers a surface that is anchored to the top edge only,
 * but the docked line needs an explicit place to be draggable, so the
 * script centers it by itself. An output of an unknown width leaves the
 * line at the left edge.
 */
function centeredX(width) {
  if (outputWidth <= 0) {
    return 0;
  }
  return Math.round((outputWidth - width) / 2);
}

/**
 * Keep the docked line inside the output.
 *
 * The layer shell places the line relative to the edges of the output, so a
 * line outside of it would be off the screen and out of reach.
 */
function clampDocked(width, height) {
  if (outputWidth > 0) {
    const maxX = Math.max(0, outputWidth - width);
    docked.x = Math.min(Math.max(docked.x, 0), maxX);
  }
  if (outputHeight > 0) {
    const maxY = Math.max(0, outputHeight - height);
    docked.y = Math.min(Math.max(docked.y, 0), maxY);
  }
}

/**
 * Apply the layout to the surface.
 *
 * The surface is never stretched: both dimensions are always given, so the
 * layer shell keeps it at the size of the text. The huge block is centered
 * by the compositor, which needs no anchor at all. The docked line has an
 * explicit place instead, because that is the only way to move it.
 */
function applyLayout(big, width, height) {
  if (big !== layoutBig) {
    // The layout changed, so the huge block took the place of the docked
    // line: a drag is over.
    dragging = false;
  }
  layoutBig = big;
  if (big) {
    canvas.anchor = 0;
    canvas.marginTop = 0;
    canvas.marginBottom = 0;
    canvas.marginLeft = 0;
    canvas.marginRight = 0;
  } else {
    if (!dockedPlaced) {
      // The pointer has not placed the line yet, so it stays in the middle
      // of the output.
      docked.x = centeredX(width);
    }
    canvas.anchor = WidgetAnchor.TOP | WidgetAnchor.LEFT;
    canvas.marginLeft = docked.x;
    canvas.marginTop = docked.y;
    canvas.marginRight = 0;
    canvas.marginBottom = 0;
  }
  if (width !== appliedWidth) {
    canvas.width = width;
    appliedWidth = width;
  }
  if (height !== appliedHeight) {
    canvas.height = height;
    appliedHeight = height;
  }
}

// ---------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------

/** The label of the current work round. */
function currentLabel() {
  return tasks[round % tasks.length].name;
}

/** The remaining time as MM:SS. */
function formatTime(seconds) {
  // The clock keeps a fractional value, so round it up first. Without this
  // the remainder is a float and the time shows up as "24:59.8".
  const total = Math.max(0, Math.ceil(seconds));
  const minutes = Math.floor(total / 60);
  const rest = total % 60;
  return `${String(minutes).padStart(2, "0")}:${String(rest).padStart(2, "0")}`;
}

/** Draw the current state. */
function draw() {
  if (!ready) {
    // The widget waits for the width of the output: the docked line is
    // placed by the script, so it cannot be drawn before that.
    return;
  }
  const big = wantsBigLayout();
  const time = formatTime(remaining);
  const label = finished
    ? "完成"
    : phase === PHASE_BREAK
      ? "休息"
      : currentLabel();
  // Change the surface before painting: resizing clears the canvas.
  const size = blockSize(big, label);
  if (
    big !== layoutBig ||
    size.width !== appliedWidth ||
    size.height !== appliedHeight
  ) {
    applyLayout(big, size.width, size.height);
    painted = "";
  }

  // The hover state is part of the key: the background only shows up
  // while the pointer is over the widget, so the key has to know about it.
  const key = `${big}|${time}|${label}|${paused}|${hovered}`;
  if (key === painted) {
    return;
  }
  painted = key;

  const width = canvas.width;
  const height = canvas.height;
  ctx.clearRect(0, 0, width, height);
  // The shadow belongs to the text only, not to the hover background.
  ctx.shadowColor = "transparent";
  ctx.textAlign = "center";
  ctx.textBaseline = "middle";

  // The docked line is small and sits on the desktop, so a faint
  // background marks it while the pointer is on it. The huge block needs
  // no such hint, it is big enough to be noticed.
  if (!big && hovered) {
    ctx.fillStyle = HOVER_BACKGROUND;
    ctx.fillRect(0, 0, width, height);
  }

  ctx.fillStyle = "#ffffff";

  if (big) {
    // The topic is huge and sits above the clock, the clock is the small
    // line below it. The block starts right below the top padding.
    const top =
      CONTENT_PADDING_Y + shadowPadding(true) + Math.max(0, BIG_BLOCK_OFFSET_Y);
    const topicY = top + BIG_TOPIC_SIZE / 2;
    const timeY =
      topicY + BIG_TOPIC_SIZE / 2 + BIG_STACK_GAP + BIG_TIME_SIZE / 2;

    ctx.font = topicFont(true);
    drawText(label, width / 2, topicY, HALO.bigTopic, "#ffffff");

    ctx.font = timeFont(true);
    drawText(time, width / 2, timeY, HALO.bigTime, "#ffffff");

    if (paused) {
      drawText(
        PAUSED_LABEL,
        width / 2,
        timeY + BIG_TIME_SIZE + BIG_STACK_GAP,
        HALO.bigTime,
        "#ff5f6d",
      );
    }
    return;
  }

  // The docked block: two centered lines at the top edge of the screen.
  // The topic is on the first line, the clock below it.
  const topicY =
    CONTENT_PADDING_Y + shadowPadding(false) + SMALL_TOPIC_SIZE / 2;
  const timeY =
    topicY + SMALL_TOPIC_SIZE / 2 + SMALL_STACK_GAP + SMALL_TIME_SIZE / 2;

  ctx.font = topicFont(false);
  drawText(label, width / 2, topicY, HALO.smallTopic, "#ffffff");

  ctx.font = timeFont(false);
  if (paused) {
    // Keep the clock and the pause mark centered as a whole.
    const timeWidth = ctx.measureText(time).width;
    const pauseWidth = ctx.measureText(PAUSE_MARK).width;
    const groupWidth = timeWidth + PAUSE_MARK_GAP + pauseWidth;
    drawText(
      time,
      width / 2 - groupWidth / 2 + timeWidth / 2,
      timeY,
      HALO.smallTime,
      "#ffffff",
    );
    drawText(
      PAUSE_MARK,
      width / 2 + groupWidth / 2 - pauseWidth / 2,
      timeY,
      HALO.smallTime,
      "#ff5f6d",
    );
  } else {
    drawText(time, width / 2, timeY, HALO.smallTime, "#ffffff");
  }
}

// ---------------------------------------------------------------------------
// The clock
// ---------------------------------------------------------------------------

/** All tasks are done: show the final text and leave. */
function finish() {
  if (finished) {
    return;
  }
  finished = true;
  remaining = 0;
  bigTextUntil = Date.now() + BIG_TEXT_SECONDS * 1000;
  quitTimer = setTimeout(quit, BIG_TEXT_SECONDS * 1000);
}

/** Move to the next phase. */
function nextPhase() {
  if (phase === PHASE_WORK) {
    const task = tasks[round];
    // A break is taken when the task asks for one, or when another task
    // follows. The last task only gets a break if it asks for one.
    if (task.hasRest || round < tasks.length - 1) {
      phase = PHASE_BREAK;
      remaining = task.rest * 60;
    } else {
      finish();
      return;
    }
  } else {
    if (round >= tasks.length - 1) {
      // The last task and its break are done, there is no repeat.
      finish();
      return;
    }
    // The next task starts.
    phase = PHASE_WORK;
    round += 1;
    remaining = tasks[round].work * 60;
  }
  bigTextUntil = Date.now() + BIG_TEXT_SECONDS * 1000;
  painted = "";
}

/** The tick of the clock. */
function tick() {
  if (finished) {
    draw();
    return;
  }
  if (!paused) {
    remaining -= TICK_MS / 1000;
    if (remaining <= 0) {
      remaining = 0;
      nextPhase();
    }
  }
  draw();
}

// ---------------------------------------------------------------------------
// The menu
// ---------------------------------------------------------------------------

/** The rows of the menu, in the order they are shown. */
function menuItems() {
  return [paused ? "继续" : "暂停", "重置本轮", "跳过本轮", "退出"];
}

/** Do what the menu row asks for. */
function runMenuAction(index) {
  switch (index) {
    case 0:
      paused = !paused;
      painted = "";
      draw();
      break;
    case 1:
      resetRound();
      break;
    case 2:
      skipPhase();
      break;
    case 3:
      quit();
      break;
    default:
      break;
  }
}

/**
 * Paint the menu on its own surface.
 *
 * The menu is drawn by the script itself, because the runtime cannot know
 * which row the pointer is on: the hover bar is the whole point of
 * drawing it here.
 */
function drawMenu(popup, pctx, items) {
  // The popup may already be gone when a queued event arrives.
  if (popup.closed) {
    return;
  }
  const width = popup.width;
  const height = popup.height;
  pctx.clearRect(0, 0, width, height);

  pctx.fillStyle = MENU_BACKGROUND;
  pctx.beginPath();
  pctx.roundRect(0, 0, width, height, MENU_CORNER_RADIUS);
  pctx.fill();

  // The bar under the pointer: it stays inside the rounded corners.
  if (menuHoverIndex >= 0 && menuHoverIndex < items.length) {
    const top = menuHoverIndex * MENU_ROW_HEIGHT;
    pctx.fillStyle = MENU_HOVER_COLOR;
    pctx.beginPath();
    pctx.roundRect(
      MENU_HIGHLIGHT_INSET,
      top,
      width - MENU_HIGHLIGHT_INSET * 2,
      MENU_ROW_HEIGHT,
      MENU_CORNER_RADIUS,
    );
    pctx.fill();
  }

  pctx.fillStyle = MENU_TEXT_COLOR;
  pctx.font = `400 ${MENU_FONT_SIZE}px ${FONT_FAMILY}`;
  pctx.textAlign = "center";
  pctx.textBaseline = "middle";
  for (let index = 0; index < items.length; index += 1) {
    const centerY = index * MENU_ROW_HEIGHT + MENU_ROW_HEIGHT / 2;
    pctx.fillText(items[index], width / 2, centerY);
  }
}

/** The menu row that a vertical position belongs to, -1 when there is none. */
function menuRowAt(y) {
  const index = Math.floor(y / MENU_ROW_HEIGHT);
  if (index < 0 || index >= menuItems().length) {
    return -1;
  }
  return index;
}

/** Open the context menu at the pointer. */
function openMenu(x, y) {
  // There is only ever one menu: an old one is closed first.
  if (menuPopup) {
    menuPopup.close();
    menuPopup = null;
  }
  menuHoverIndex = -1;

  const items = menuItems();
  // The menu is measured with the widget context: the same font stack
  // gives the same width in both surfaces.
  const font = `400 ${MENU_FONT_SIZE}px ${FONT_FAMILY}`;
  let textWidth = 0;
  for (const item of items) {
    textWidth = Math.max(textWidth, measure(item, font));
  }
  const width = Math.ceil(textWidth + MENU_PADDING * 2);
  const height = items.length * MENU_ROW_HEIGHT;

  const popup = canvas.showPopup({ x, y, width, height });
  menuPopup = popup;
  const pctx = popup.getContext("2d");
  if (!pctx) {
    // Without a context there is nothing to paint on, so the menu is
    // closed again instead of showing an empty box.
    popup.close();
    menuPopup = null;
    return;
  }

  popup.addEventListener("pointermove", (event) => {
    const index = menuRowAt(event.y);
    if (index === menuHoverIndex) {
      return;
    }
    menuHoverIndex = index;
    drawMenu(popup, pctx, items);
  });

  popup.addEventListener("pointerleave", () => {
    if (menuHoverIndex === -1) {
      return;
    }
    menuHoverIndex = -1;
    drawMenu(popup, pctx, items);
  });

  popup.addEventListener("click", (event) => {
    const index = menuRowAt(event.y);
    popup.close();
    if (index < 0) {
      return;
    }
    runMenuAction(index);
  });

  // The runtime closes the popup on its own when the widget moves or the
  // pointer clicks somewhere else. The reference is dropped here, so the
  // script never works on a popup that is already gone.
  popup.addEventListener("close", () => {
    if (menuPopup === popup) {
      menuPopup = null;
    }
    menuHoverIndex = -1;
  });

  drawMenu(popup, pctx, items);
}

/** Restart the current phase. */
function resetRound() {
  const task = tasks[round % tasks.length];
  remaining = (phase === PHASE_WORK ? task.work : task.rest) * 60;
  bigTextUntil = Date.now() + BIG_TEXT_SECONDS * 1000;
  painted = "";
  draw();
}

/** Skip the rest of the current phase. */
function skipPhase() {
  if (finished) {
    return;
  }
  remaining = 0;
  nextPhase();
  painted = "";
  draw();
}

/** Leave the timer. */
function quit() {
  canvas.destroy();
  process.exit(0);
}

canvas.addEventListener("contextmenu", (event) => {
  if (dragging) {
    // The menu would open on a line that is being moved.
    return;
  }
  openMenu(event.x, event.y);
});

// The docked line gets a faint background while the pointer is on it.
// The state is kept here, so the drawing code stays a pure function of the
// current state.
canvas.addEventListener("pointerenter", () => {
  if (hovered) {
    return;
  }
  hovered = true;
  painted = "";
  draw();
});

canvas.addEventListener("pointerleave", (event) => {
  // While a button is held the compositor keeps sending moves to the
  // surface, so the drag goes on. A leave without a button means that the
  // pointer really left the line.
  if (event.buttons === 0) {
    dragging = false;
  }
  if (!hovered) {
    return;
  }
  hovered = false;
  painted = "";
  draw();
});

// The compositor decides the size of the surface, so paint again when it
// changes. The first answer is the size of the output: the probe asks for
// a surface without a size, and the compositor stretches it over the whole
// output.
canvas.addEventListener("resize", (event) => {
  if (!ready) {
    outputWidth = event.width > 1 ? event.width : 0;
    outputHeight = event.height > 1 ? event.height : 0;
    ready = true;
  }
  painted = "";
  draw();
});

// ---------------------------------------------------------------------------
// The drag
// ---------------------------------------------------------------------------

// The docked line is dragged with the left mouse button. The huge block is
// not draggable: it belongs to the middle of the screen.
canvas.addEventListener("pointerdown", (event) => {
  if (event.button !== 0) {
    return;
  }
  // A new press ends an old drag: the pointer may have left the surface
  // while the button was held, and the runtime drops the pointer then.
  dragging = false;
  if (layoutBig) {
    return;
  }
  dragging = true;
  grabX = event.x;
  grabY = event.y;
});

canvas.addEventListener("pointermove", (event) => {
  if (!dragging) {
    return;
  }
  // The pointer coordinates are relative to the surface, and the surface
  // follows the pointer, so the place of the surface is the local
  // coordinate plus the margin the surface is at. The compositor applies
  // the margin of the last move before it sends the next one, so the
  // margin on screen is the one of the last move.
  docked.x = event.x + canvas.marginLeft - grabX;
  docked.y = event.y + canvas.marginTop - grabY;
  clampDocked(canvas.width, canvas.height);
  canvas.marginLeft = docked.x;
  canvas.marginTop = docked.y;
  dockedPlaced = true;
  // The place travels with a new frame, so the surface has to be painted
  // again to move.
  painted = "";
  draw();
});

canvas.addEventListener("pointerup", () => {
  dragging = false;
});

// ---------------------------------------------------------------------------
// Start
// ---------------------------------------------------------------------------

// The size of the output comes first: the docked line is placed by the
// script itself, so it cannot be drawn before that.
probeOutputSize();
draw();
setInterval(tick, TICK_MS);
