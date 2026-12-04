/// <reference path="../widjet.d.ts" />

// A pomodoro timer for a Wayland desktop.
//
//   * the break shows a huge topic with a small clock below it, filling
//     the screen,
//   * a work round starts with the huge text and then shrinks into a small
//     line that is docked to the top edge of the screen,
//   * the right mouse button opens a native menu with the usual commands.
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
/** The size of the time below the huge topic. */
const BIG_TIME_SIZE = 40;
/** The gap between the huge topic and the time below it. */
const BIG_STACK_GAP = 20;
/** A vertical nudge of the big block, a positive value moves it down. */
const BIG_BLOCK_OFFSET_Y = 0;

/** The size of the topic on the first docked line, the bigger one. */
const SMALL_TOPIC_SIZE = 28;
/** The size of the time on the second docked line, the smaller one. */
const SMALL_TIME_SIZE = 18;
/** The gap between the two docked lines. */
const SMALL_STACK_GAP = 4;
/** The height of the docked block. */
const SMALL_HEIGHT = 60;

/** The label that is shown when no argument was given. */
const DEFAULT_LABEL = "番茄钟";
/** The font used for the countdown and the label. */
const FONT_FAMILY = "Noto Sans CJK SC";

/** How often the clock is checked. */
const TICK_MS = 200;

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
/** The text that is currently on screen, to avoid useless redraws. */
let painted = "";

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

/**
 * Apply the layout to the surface.
 *
 * The huge layout stretches over the whole screen: the surface is anchored to
 * every edge and the compositor gives it the size of the screen.
 */
function applyLayout(big) {
  if (big) {
    canvas.anchor =
      WidgetAnchor.TOP |
      WidgetAnchor.BOTTOM |
      WidgetAnchor.LEFT |
      WidgetAnchor.RIGHT;
    canvas.marginTop = 0;
    canvas.marginBottom = 0;
    canvas.marginLeft = 0;
    canvas.marginRight = 0;
    canvas.width = 0;
    canvas.height = 0;
  } else {
    // The docked block spans the whole width of the screen, so the two
    // centered lines sit in the middle of the top edge.
    canvas.anchor = WidgetAnchor.TOP | WidgetAnchor.LEFT | WidgetAnchor.RIGHT;
    canvas.marginTop = 0;
    canvas.marginLeft = 0;
    canvas.marginRight = 0;
    canvas.width = 0;
    canvas.height = SMALL_HEIGHT;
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
  const big = wantsBigLayout();
  const time = formatTime(remaining);
  const label = finished
    ? "完成"
    : phase === PHASE_BREAK
      ? "休息"
      : currentLabel();
  const key = `${big}|${time}|${label}|${paused}`;

  // Change the surface before painting: resizing clears the canvas.
  if (big !== layoutBig) {
    layoutBig = big;
    applyLayout(big);
    painted = "";
  }
  if (key === painted) {
    return;
  }
  painted = key;

  const width = canvas.width;
  const height = canvas.height;
  ctx.clearRect(0, 0, width, height);

  if (big) {
    // The topic is huge and sits above the clock, the clock is the small
    // line below it.
    const topicY =
      height / 2 + BIG_BLOCK_OFFSET_Y - (BIG_STACK_GAP + BIG_TIME_SIZE) / 2;
    const timeY =
      topicY + BIG_TOPIC_SIZE / 2 + BIG_STACK_GAP + BIG_TIME_SIZE / 2;

    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    ctx.fillStyle = "#ffffff";
    ctx.font = `900 ${BIG_TOPIC_SIZE}px ${FONT_FAMILY}`;
    ctx.fillText(label, width / 2, topicY);

    ctx.font = `700 ${BIG_TIME_SIZE}px ${FONT_FAMILY}`;
    ctx.fillText(time, width / 2, timeY);

    if (paused) {
      ctx.fillStyle = "#ff5f6d";
      ctx.font = `700 ${BIG_TIME_SIZE}px ${FONT_FAMILY}`;
      ctx.fillText("已暂停", width / 2, timeY + BIG_TIME_SIZE + BIG_STACK_GAP);
    }
    return;
  }

  // The docked block: two centered lines at the top edge of the screen.
  // The topic is on the first line, the clock below it.
  ctx.textAlign = "center";
  ctx.textBaseline = "middle";
  ctx.fillStyle = "#ffffff";
  ctx.font = `700 ${SMALL_TOPIC_SIZE}px ${FONT_FAMILY}`;
  const topicY = SMALL_TOPIC_SIZE / 2 + 4;
  ctx.fillText(label, width / 2, topicY);

  const timeY =
    topicY + SMALL_TOPIC_SIZE / 2 + SMALL_STACK_GAP + SMALL_TIME_SIZE / 2;

  ctx.font = `700 ${SMALL_TIME_SIZE}px ${FONT_FAMILY}`;
  if (paused) {
    // Keep the clock and the pause mark centered as a whole.
    const timeWidth = ctx.measureText(time).width;
    const pauseWidth = ctx.measureText("⏸").width;
    const groupWidth = timeWidth + 12 + pauseWidth;
    ctx.fillText(time, width / 2 - groupWidth / 2 + timeWidth / 2, timeY);
    ctx.fillStyle = "#ff5f6d";
    ctx.fillText("⏸", width / 2 + groupWidth / 2 - pauseWidth / 2, timeY);
  } else {
    ctx.fillText(time, width / 2, timeY);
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
  layoutBig = true;
  applyLayout(true);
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

/** Open the context menu at the pointer. */
function openMenu(x, y) {
  const items = [paused ? "继续" : "暂停", "重置本轮", "重置所有", "退出"];
  canvas.showContextMenu(items, { x, y });
}

/** Restart the current phase. */
function resetRound() {
  const task = tasks[round % tasks.length];
  remaining = (phase === PHASE_WORK ? task.work : task.rest) * 60;
  bigTextUntil = Date.now() + BIG_TEXT_SECONDS * 1000;
  layoutBig = true;
  applyLayout(true);
  painted = "";
  draw();
}

/** Restart everything. */
function resetAll() {
  round = 0;
  phase = PHASE_WORK;
  paused = false;
  finished = false;
  clearTimeout(quitTimer);
  remaining = tasks[0].work * 60;
  bigTextUntil = Date.now() + BIG_TEXT_SECONDS * 1000;
  layoutBig = true;
  applyLayout(true);
  painted = "";
  draw();
}

/** Leave the timer. */
function quit() {
  canvas.destroy();
  process.exit(0);
}

canvas.addEventListener("contextmenu", (event) => {
  openMenu(event.x, event.y);
});

canvas.addEventListener("menuaction", (event) => {
  switch (event.detail) {
    case 0:
      paused = !paused;
      painted = "";
      draw();
      break;
    case 1:
      resetRound();
      break;
    case 2:
      resetAll();
      break;
    case 3:
      quit();
      break;
    default:
      break;
  }
});

// The compositor decides the size of the surface, so paint again when it
// changes.
canvas.addEventListener("resize", () => {
  painted = "";
  draw();
});

// ---------------------------------------------------------------------------
// Start
// ---------------------------------------------------------------------------

applyLayout(true);
draw();
setInterval(tick, TICK_MS);
