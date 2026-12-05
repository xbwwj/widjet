//! Runtime tests against the headless mock backend.
//!
//! The tests drive the script thread the way a compositor would: they inject
//! native events and observe what the script thread asks the backend to do.

use std::time::{Duration, Instant};

use widjet::{
    platform::{
        POPUP_ID_BASE, PlatformEvent,
        mock::{MockHandle, MockPlatform},
    },
    script_thread::ScriptThread,
    task::PointerKind,
};

/// Run a script and return the exit code it produced.
fn run(script: &str, args: Vec<&str>) -> i32 {
    let platform = MockPlatform::new();
    let args = args.into_iter().map(str::to_string).collect();
    ScriptThread::new(platform)
        .run(script, args)
        .expect("the script thread failed")
}

/// Run a script while another thread injects native events, and keep the
/// mock handle so the test can look at what the backend recorded.
fn run_with_events_and_handle(
    script: &str,
    events: Vec<(Duration, PlatformEvent)>,
) -> (i32, MockHandle) {
    let platform = MockPlatform::new();
    let handle = platform.handle();

    for (delay, event) in events {
        let handle = handle.clone();
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            handle.push_event(event);
        });
    }

    let code = ScriptThread::new(platform)
        .run(script, Vec::new())
        .expect("the script thread failed");
    (code, handle)
}

/// Run a script while another thread injects native events.
fn run_with_events(script: &str, events: Vec<(Duration, PlatformEvent)>) -> i32 {
    run_with_events_and_handle(script, events).0
}

#[test]
fn a_script_creates_a_widget_and_presents_it() {
    let platform = MockPlatform::new();
    let handle = platform.handle();

    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 200;
        canvas.height = 100;
        const ctx = canvas.getContext("2d");
        ctx.fillStyle = "#ff0000";
        ctx.fillRect(0, 0, 200, 100);
        setTimeout(() => process.exit(0), 100);
    "##;

    let code = ScriptThread::new(platform)
        .run(script, Vec::new())
        .expect("the script thread failed");

    assert_eq!(code, 0);
    assert_eq!(handle.created().len(), 1);

    let presented = handle.presented();
    assert!(!presented.is_empty(), "the canvas was never presented");
    let (_, snapshot) = &presented[0];
    assert_eq!(snapshot.size.width, 200);
    assert_eq!(snapshot.size.height, 100);
    assert_eq!(snapshot.pixel(10, 10), Some([255, 0, 0, 255]));
}

/// A translucent `rgba()` fill must stay translucent.
///
/// `parse_color` used to reject `rgb()` / `rgba()`, and the `fillStyle`
/// setter ignores a value it cannot parse. A translucent fill therefore
/// silently kept the previous colour and painted an opaque block, which is
/// what a hover background looks like when it turns solid white.
#[test]
fn a_translucent_fill_stays_translucent() {
    let platform = MockPlatform::new();
    let handle = platform.handle();

    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 100;
        canvas.height = 100;
        const ctx = canvas.getContext("2d");
        ctx.fillStyle = "rgba(255, 255, 255, 0.14)";
        ctx.fillRect(0, 0, 100, 100);
        setTimeout(() => process.exit(0), 100);
    "##;

    let code = ScriptThread::new(platform)
        .run(script, Vec::new())
        .expect("the script thread failed");

    assert_eq!(code, 0);

    let presented = handle.presented();
    assert!(!presented.is_empty(), "the canvas was never presented");
    let (_, snapshot) = &presented[0];
    // The snapshot is premultiplied, so a 14% white over nothing is a pixel
    // whose alpha is about 0.14 * 255 and whose channels equal that alpha.
    let Some([red, green, blue, alpha]) = snapshot.pixel(10, 10) else {
        panic!("the snapshot has no pixel at 10,10");
    };
    assert!(
        (30..=42).contains(&alpha),
        "the fill was not translucent: alpha {alpha}"
    );
    assert_eq!([red, green, blue], [alpha, alpha, alpha]);
}

/// The shadow properties start out with the values the browser uses.
#[test]
fn the_shadow_properties_have_the_browser_defaults() {
    let script = r##"
        const canvas = new WidgetCanvas();
        const ctx = canvas.getContext("2d");
        const ok =
          ctx.shadowColor === "rgba(0, 0, 0, 0)" &&
          ctx.shadowBlur === 0 &&
          ctx.shadowOffsetX === 0 &&
          ctx.shadowOffsetY === 0;
        process.exit(ok ? 0 : 1);
    "##;

    assert_eq!(run(script, Vec::new()), 0);
}

/// A value the canvas cannot use is ignored, the old one stays.
#[test]
fn invalid_shadow_values_are_ignored() {
    let script = r##"
        const canvas = new WidgetCanvas();
        const ctx = canvas.getContext("2d");
        ctx.shadowBlur = -4;
        ctx.shadowOffsetX = Number.NaN;
        ctx.shadowColor = "not a color";
        const ok =
          ctx.shadowBlur === 0 &&
          ctx.shadowOffsetX === 0 &&
          ctx.shadowColor === "rgba(0, 0, 0, 0)";
        process.exit(ok ? 0 : 1);
    "##;

    assert_eq!(run(script, Vec::new()), 0);
}

/// A shadow is painted behind the shape that casts it.
#[test]
fn a_shadow_is_painted_behind_the_shape() {
    let platform = MockPlatform::new();
    let handle = platform.handle();

    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 100;
        canvas.height = 100;
        const ctx = canvas.getContext("2d");
        ctx.fillStyle = "#ff0000";
        ctx.shadowColor = "rgba(0, 0, 0, 1)";
        ctx.shadowOffsetX = 20;
        ctx.shadowOffsetY = 0;
        ctx.fillRect(10, 10, 20, 20);
        setTimeout(() => process.exit(0), 100);
    "##;

    let code = ScriptThread::new(platform)
        .run(script, Vec::new())
        .expect("the script thread failed");

    assert_eq!(code, 0);

    let presented = handle.presented();
    assert!(!presented.is_empty(), "the canvas was never presented");
    let (_, snapshot) = &presented[0];
    // The shape keeps its own colour.
    assert_eq!(snapshot.pixel(15, 15), Some([255, 0, 0, 255]));
    // The shadow sits behind it, shifted to the right.
    assert_eq!(snapshot.pixel(35, 15), Some([0, 0, 0, 255]));
}

#[test]
fn a_pointer_event_reaches_the_listener() {
    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 100;
        canvas.height = 100;
        canvas.getContext("2d");
        canvas.addEventListener("pointerdown", (event) => {
            process.exit(Math.round(event.x) * 1000 + Math.round(event.y));
        });
    "##;

    let code = run_with_events(
        script,
        vec![(
            Duration::from_millis(50),
            PlatformEvent::Pointer {
                widget_id: 1,
                kind: PointerKind::Down,
                x: 12.0,
                y: 34.0,
                absolute_x: 12.0,
                absolute_y: 34.0,
                movement_x: 0.0,
                movement_y: 0.0,
                button: 0,
                buttons: 1,
            },
        )],
    );

    assert_eq!(code, 12 * 1000 + 34);
}

#[test]
fn the_absolute_position_reaches_the_listener() {
    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 100;
        canvas.height = 100;
        canvas.getContext("2d");
        canvas.addEventListener("pointermove", (event) => {
            // The absolute pair is what a drag has to be built from: the
            // local pair moves with the surface.
            const ok = event.x === 10 && event.y === 20 &&
                event.absoluteX === 310 && event.absoluteY === 420;
            process.exit(ok ? 0 : 1);
        });
    "##;

    let code = run_with_events(
        script,
        vec![(
            Duration::from_millis(50),
            PlatformEvent::Pointer {
                widget_id: 1,
                kind: PointerKind::Move,
                x: 10.0,
                y: 20.0,
                absolute_x: 310.0,
                absolute_y: 420.0,
                movement_x: 0.0,
                movement_y: 0.0,
                button: 0,
                buttons: 0,
            },
        )],
    );

    assert_eq!(code, 0);
}

#[test]
fn the_movement_reaches_the_listener() {
    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 100;
        canvas.height = 100;
        canvas.getContext("2d");
        canvas.addEventListener("pointermove", (event) => {
            // A drag adds the movement to the place of the surface: the
            // movement does not depend on where the surface is.
            const ok = event.movementX === 3 && event.movementY === -4;
            process.exit(ok ? 0 : 1);
        });
    "##;

    let code = run_with_events(
        script,
        vec![(
            Duration::from_millis(50),
            PlatformEvent::Pointer {
                widget_id: 1,
                kind: PointerKind::Move,
                x: 10.0,
                y: 20.0,
                absolute_x: 310.0,
                absolute_y: 420.0,
                movement_x: 3.0,
                movement_y: -4.0,
                button: 0,
                buttons: 1,
            },
        )],
    );

    assert_eq!(code, 0);
}

#[test]
fn the_on_handler_runs_as_well() {
    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 100;
        canvas.height = 100;
        canvas.getContext("2d");
        canvas.onclick = (event) => process.exit(event.button);
    "##;

    let code = run_with_events(
        script,
        vec![(
            Duration::from_millis(50),
            PlatformEvent::Pointer {
                widget_id: 1,
                kind: PointerKind::Click,
                x: 1.0,
                y: 2.0,
                absolute_x: 1.0,
                absolute_y: 2.0,
                movement_x: 0.0,
                movement_y: 0.0,
                button: 2,
                buttons: 0,
            },
        )],
    );

    assert_eq!(code, 2);
}

#[test]
fn an_unreferenced_timer_does_not_keep_the_loop_alive() {
    let script = r##"
        const timer = setTimeout(() => {}, 60000);
        timer.unref();
    "##;

    let start = Instant::now();
    let code = run(script, Vec::new());
    let elapsed = start.elapsed();

    assert_eq!(code, 0);
    assert!(
        elapsed < Duration::from_secs(5),
        "the loop kept running for {elapsed:?}"
    );
}

#[test]
fn a_referenced_timer_keeps_the_loop_alive() {
    let script = r##"
        setTimeout(() => process.exit(42), 50);
    "##;

    let start = Instant::now();
    let code = run(script, Vec::new());
    let elapsed = start.elapsed();

    assert_eq!(code, 42);
    assert!(elapsed >= Duration::from_millis(40), "the timer did not wait");
}

#[test]
fn command_line_arguments_reach_the_script() {
    let script = r##"
        process.exit(process.args.length * 10 + (process.argv.length - 1));
    "##;

    assert_eq!(run(script, vec!["one", "two"]), 21);
}

#[test]
fn destroying_the_last_widget_ends_the_loop() {
    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 50;
        canvas.height = 50;
        canvas.getContext("2d");
        canvas.destroy();
    "##;

    let start = Instant::now();
    let code = run(script, Vec::new());
    let elapsed = start.elapsed();

    assert_eq!(code, 0);
    assert!(
        elapsed < Duration::from_secs(5),
        "the loop kept running for {elapsed:?}"
    );
}

#[test]
fn a_popup_is_handed_to_the_backend() {
    let platform = MockPlatform::new();
    let handle = platform.handle();

    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 100;
        canvas.height = 100;
        canvas.getContext("2d");
        const popup = canvas.showPopup({ x: 12, y: 34, width: 80, height: 40 });
        const ctx = popup.getContext("2d");
        ctx.fillStyle = "#0000ff";
        ctx.fillRect(0, 0, 80, 40);
        setTimeout(() => process.exit(0), 100);
    "##;

    let code = ScriptThread::new(platform)
        .run(script, Vec::new())
        .expect("the script thread failed");

    assert_eq!(code, 0);

    let popups = handle.popups();
    assert_eq!(popups.len(), 1);
    let (widget_id, popup_id, spec) = &popups[0];
    assert_eq!(*widget_id, 1);
    assert_eq!(spec.x, 12);
    assert_eq!(spec.y, 34);
    assert_eq!(spec.width, 80);
    assert_eq!(spec.height, 40);

    // The pixels of the popup reached the popup surface.
    let presented = handle.presented();
    let (_, snapshot) = presented
        .iter()
        .find(|(id, _)| id == popup_id)
        .expect("the popup canvas was never presented");
    assert_eq!(snapshot.size.width, 80);
    assert_eq!(snapshot.size.height, 40);
    assert_eq!(snapshot.pixel(10, 10), Some([0, 0, 255, 255]));
}

#[test]
fn animation_frames_run_on_compositor_frames() {
    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 100;
        canvas.height = 100;
        const ctx = canvas.getContext("2d");
        let frames = 0;
        function frame(timestamp) {
            frames += 1;
            ctx.fillStyle = "#00ff00";
            ctx.fillRect(0, 0, 10, 10);
            if (frames >= 2) {
                process.exit(frames);
            }
            canvas.requestAnimationFrame(frame);
        }
        canvas.requestAnimationFrame(frame);
        setTimeout(() => process.exit(99), 5000);
    "##;

    let code = run_with_events(
        script,
        vec![
            (
                Duration::from_millis(50),
                PlatformEvent::FrameReady { widget_id: 1 },
            ),
            (
                Duration::from_millis(120),
                PlatformEvent::FrameReady { widget_id: 1 },
            ),
        ],
    );

    assert_eq!(code, 2);
}

/// A repaint waits for a frame callback.
///
/// The first buffer of a surface is shown right away, because a compositor
/// may never answer a frame request for a surface that showed nothing yet.
/// Every later repaint has to wait for the compositor, so the pixels and the
/// geometry of a frame reach the compositor together.
#[test]
fn a_repaint_waits_for_a_frame_callback() {
    let platform = MockPlatform::new();
    let handle = platform.handle();

    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 100;
        canvas.height = 100;
        const ctx = canvas.getContext("2d");
        ctx.fillStyle = "#ff0000";
        ctx.fillRect(0, 0, 100, 100);
        setTimeout(() => {
            ctx.fillStyle = "#00ff00";
            ctx.fillRect(0, 0, 100, 100);
        }, 20);
        setTimeout(() => process.exit(0), 150);
    "##;

    let code = ScriptThread::new(platform)
        .run(script, Vec::new())
        .expect("the script thread failed");

    assert_eq!(code, 0);

    assert!(
        !handle.frame_requests().is_empty(),
        "the repaint never asked the compositor for a frame"
    );

    let presented = handle.presented();
    assert!(presented.len() >= 2, "the repaint was never presented");
    let (_, snapshot) = &presented[1];
    assert_eq!(snapshot.pixel(10, 10), Some([0, 255, 0, 255]));
}

/// A listener may destroy its own widget.
///
/// The host holds a shared borrow of the instance while it dispatches, so a
/// `destroy()` that asked for `&mut self` used to throw inside the listener
/// and the rest of its body, `process.exit()` here, never ran.
#[test]
fn a_listener_may_destroy_its_widget_and_exit() {
    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 100;
        canvas.height = 100;
        canvas.getContext("2d");
        setInterval(() => {}, 200);
        canvas.addEventListener("pointerdown", () => {
            canvas.destroy();
            process.exit(7);
        });
    "##;

    let start = Instant::now();
    let code = run_with_events(
        script,
        vec![(
            Duration::from_millis(50),
            PlatformEvent::Pointer {
                widget_id: 1,
                kind: PointerKind::Down,
                x: 1.0,
                y: 1.0,
                absolute_x: 1.0,
                absolute_y: 1.0,
                movement_x: 0.0,
                movement_y: 0.0,
                button: 0,
                buttons: 1,
            },
        )],
    );
    let elapsed = start.elapsed();

    assert_eq!(code, 7);
    assert!(
        elapsed < Duration::from_secs(5),
        "the loop kept running for {elapsed:?}"
    );
}

/// The pointer events of a popup reach the popup itself.
///
/// The coordinates are local to the popup surface, and the flat event model
/// reports an enter under two names.
#[test]
fn popup_pointer_events_reach_the_popup() {
    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 100;
        canvas.height = 100;
        canvas.getContext("2d");
        const popup = canvas.showPopup({ x: 0, y: 0, width: 60, height: 60 });
        const seen = [];
        for (const kind of ["pointerenter", "pointerover", "pointermove", "pointerdown", "pointerup", "click", "pointerleave", "pointerout"]) {
            popup.addEventListener(kind, (event) => {
                seen.push(kind);
                if (kind === "pointerout") {
                    // The exit code carries the number of events and the
                    // position of the last one.
                    process.exit(seen.length * 1000 + Math.round(event.x) * 10 + Math.round(event.y));
                }
            });
        }
    "##;

    let popup_id = POPUP_ID_BASE;
    let code = run_with_events(
        script,
        vec![
            (
                Duration::from_millis(50),
                PlatformEvent::PopupPointer {
                    popup_id,
                    kind: PointerKind::Enter,
                    x: 5.0,
                    y: 6.0,
                    absolute_x: 5.0,
                    absolute_y: 6.0,
                    movement_x: 0.0,
                    movement_y: 0.0,
                    button: 0,
                    buttons: 0,
                },
            ),
            (
                Duration::from_millis(80),
                PlatformEvent::PopupPointer {
                    popup_id,
                    kind: PointerKind::Move,
                    x: 7.0,
                    y: 8.0,
                    absolute_x: 7.0,
                    absolute_y: 8.0,
                    movement_x: 0.0,
                    movement_y: 0.0,
                    button: 0,
                    buttons: 0,
                },
            ),
            (
                Duration::from_millis(110),
                PlatformEvent::PopupPointer {
                    popup_id,
                    kind: PointerKind::Down,
                    x: 7.0,
                    y: 8.0,
                    absolute_x: 7.0,
                    absolute_y: 8.0,
                    movement_x: 0.0,
                    movement_y: 0.0,
                    button: 0,
                    buttons: 1,
                },
            ),
            (
                Duration::from_millis(140),
                PlatformEvent::PopupPointer {
                    popup_id,
                    kind: PointerKind::Up,
                    x: 7.0,
                    y: 8.0,
                    absolute_x: 7.0,
                    absolute_y: 8.0,
                    movement_x: 0.0,
                    movement_y: 0.0,
                    button: 0,
                    buttons: 0,
                },
            ),
            (
                Duration::from_millis(170),
                PlatformEvent::PopupPointer {
                    popup_id,
                    kind: PointerKind::Click,
                    x: 7.0,
                    y: 8.0,
                    absolute_x: 7.0,
                    absolute_y: 8.0,
                    movement_x: 0.0,
                    movement_y: 0.0,
                    button: 0,
                    buttons: 0,
                },
            ),
            (
                Duration::from_millis(200),
                PlatformEvent::PopupPointer {
                    popup_id,
                    kind: PointerKind::Leave,
                    x: 9.0,
                    y: 3.0,
                    absolute_x: 9.0,
                    absolute_y: 3.0,
                    movement_x: 0.0,
                    movement_y: 0.0,
                    button: 0,
                    buttons: 0,
                },
            ),
        ],
    );

    // Eight events: enter and over, move, down, up, click, leave and out.
    assert_eq!(code, 8 * 1000 + 9 * 10 + 3);
}

/// A popup does not steal the pointer of the widget.
///
/// The backend swallows the press that closed a popup, so the script
/// thread must not filter anything on its own.
#[test]
fn a_widget_pointer_reaches_the_widget_while_a_popup_is_open() {
    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 100;
        canvas.height = 100;
        canvas.getContext("2d");
        canvas.showPopup({ x: 0, y: 0, width: 50, height: 50 });
        canvas.addEventListener("pointerdown", (event) => {
            process.exit(Math.round(event.x) * 1000 + Math.round(event.y));
        });
    "##;

    let code = run_with_events(
        script,
        vec![(
            Duration::from_millis(50),
            PlatformEvent::Pointer {
                widget_id: 1,
                kind: PointerKind::Down,
                x: 3.0,
                y: 4.0,
                absolute_x: 3.0,
                absolute_y: 4.0,
                movement_x: 0.0,
                movement_y: 0.0,
                button: 0,
                buttons: 1,
            },
        )],
    );

    assert_eq!(code, 3 * 1000 + 4);
}

/// The script of the close tests: it opens a popup and counts the pointer
/// events the popup receives.
const POPUP_CLOSE_SCRIPT: &str = r##"
    const canvas = new WidgetCanvas();
    canvas.width = 100;
    canvas.height = 100;
    canvas.getContext("2d");
    const popup = canvas.showPopup({ x: 0, y: 0, width: 50, height: 50 });
    let moves = 0;
    popup.addEventListener("pointermove", () => { moves += 1; });
    setTimeout(() => process.exit(moves), 400);
"##;

/// A pointer event that arrives after the popup is gone.
fn late_popup_pointer() -> (Duration, PlatformEvent) {
    (
        Duration::from_millis(200),
        PlatformEvent::PopupPointer {
            popup_id: POPUP_ID_BASE,
            kind: PointerKind::Move,
            x: 1.0,
            y: 2.0,
            absolute_x: 1.0,
            absolute_y: 2.0,
            movement_x: 0.0,
            movement_y: 0.0,
            button: 0,
            buttons: 0,
        },
    )
}

/// The script closes its own popup.
#[test]
fn a_popup_closed_by_the_script_is_gone() {
    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 100;
        canvas.height = 100;
        canvas.getContext("2d");
        const popup = canvas.showPopup({ x: 0, y: 0, width: 50, height: 50 });
        let moves = 0;
        popup.addEventListener("pointermove", () => { moves += 1; });
        setTimeout(() => popup.close(), 50);
        setTimeout(() => process.exit(moves), 400);
    "##;

    let (code, handle) = run_with_events_and_handle(script, vec![late_popup_pointer()]);

    assert_eq!(code, 0, "the popup still received events after it was closed");
    assert!(handle.closed_popups().contains(&POPUP_ID_BASE));
}

/// The backend closes the popup on its own.
#[test]
fn a_popup_closed_by_the_backend_is_gone() {
    let (code, handle) = run_with_events_and_handle(
        POPUP_CLOSE_SCRIPT,
        vec![
            (
                Duration::from_millis(50),
                PlatformEvent::PopupClosed {
                    popup_id: POPUP_ID_BASE,
                },
            ),
            // Closing a popup twice must not be an error.
            (
                Duration::from_millis(80),
                PlatformEvent::PopupClosed {
                    popup_id: POPUP_ID_BASE,
                },
            ),
            late_popup_pointer(),
        ],
    );

    assert_eq!(code, 0, "the popup still received events after it was closed");
    assert!(handle.closed_popups().contains(&POPUP_ID_BASE));
}

/// The owner of the popup changes its geometry.
#[test]
fn a_popup_of_a_resized_widget_is_gone() {
    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 100;
        canvas.height = 100;
        canvas.getContext("2d");
        const popup = canvas.showPopup({ x: 0, y: 0, width: 50, height: 50 });
        let moves = 0;
        popup.addEventListener("pointermove", () => { moves += 1; });
        setTimeout(() => { canvas.width = 200; }, 50);
        setTimeout(() => process.exit(moves), 400);
    "##;

    let (code, handle) = run_with_events_and_handle(script, vec![late_popup_pointer()]);

    assert_eq!(code, 0, "the popup still received events after it was closed");
    assert!(handle.closed_popups().contains(&POPUP_ID_BASE));
}

/// The owner of the popup is destroyed.
#[test]
fn a_popup_of_a_destroyed_widget_is_gone() {
    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 100;
        canvas.height = 100;
        canvas.getContext("2d");
        const popup = canvas.showPopup({ x: 0, y: 0, width: 50, height: 50 });
        let moves = 0;
        popup.addEventListener("pointermove", () => { moves += 1; });
        setTimeout(() => { canvas.destroy(); }, 50);
        setTimeout(() => process.exit(moves), 400);
    "##;

    let (code, handle) = run_with_events_and_handle(script, vec![late_popup_pointer()]);

    assert_eq!(code, 0, "the popup still received events after it was closed");
    assert!(handle.closed_popups().contains(&POPUP_ID_BASE));
}

/// The owner of the popup opens another popup.
#[test]
fn a_popup_is_gone_when_the_owner_opens_another_one() {
    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 100;
        canvas.height = 100;
        canvas.getContext("2d");
        const first = canvas.showPopup({ x: 0, y: 0, width: 50, height: 50 });
        let moves = 0;
        first.addEventListener("pointermove", () => { moves += 1; });
        canvas.showPopup({ x: 0, y: 0, width: 60, height: 60 });
        setTimeout(() => process.exit(moves), 400);
    "##;

    let (code, handle) = run_with_events_and_handle(script, vec![late_popup_pointer()]);

    assert_eq!(code, 0, "the popup still received events after it was closed");
    assert!(handle.closed_popups().contains(&POPUP_ID_BASE));
    // The second popup is still there.
    assert_eq!(handle.popups().len(), 2);
    assert!(!handle.closed_popups().contains(&(POPUP_ID_BASE + 1)));
}

/// Entering and leaving a widget is reported under two names.
///
/// The event model is flat, so `pointerenter` and `pointerover` mean the
/// same thing, and a script may use either one.
#[test]
fn a_widget_enter_also_reports_pointer_over() {
    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 100;
        canvas.height = 100;
        canvas.getContext("2d");
        const seen = [];
        canvas.addEventListener("pointerenter", () => seen.push("enter"));
        canvas.addEventListener("pointerover", () => seen.push("over"));
        canvas.addEventListener("pointerleave", () => seen.push("leave"));
        canvas.addEventListener("pointerout", () => {
            seen.push("out");
            // The exit code carries the number of events and whether they
            // arrived in the expected order.
            process.exit(seen.length * 10 + (seen.join(",") === "enter,over,leave,out" ? 1 : 0));
        });
    "##;

    let code = run_with_events(
        script,
        vec![
            (
                Duration::from_millis(50),
                PlatformEvent::Pointer {
                    widget_id: 1,
                    kind: PointerKind::Enter,
                    x: 1.0,
                    y: 1.0,
                    absolute_x: 1.0,
                    absolute_y: 1.0,
                    movement_x: 0.0,
                    movement_y: 0.0,
                    button: 0,
                    buttons: 0,
                },
            ),
            (
                Duration::from_millis(100),
                PlatformEvent::Pointer {
                    widget_id: 1,
                    kind: PointerKind::Leave,
                    x: 1.0,
                    y: 1.0,
                    absolute_x: 1.0,
                    absolute_y: 1.0,
                    movement_x: 0.0,
                    movement_y: 0.0,
                    button: 0,
                    buttons: 0,
                },
            ),
        ],
    );

    assert_eq!(code, 41);
}

/// A shadow puts a dark border around the glyphs it belongs to.
///
/// This is what keeps white text readable on a white background: the dark
/// halo is invisible on a dark one, but it defines the letter shape on a
/// light one.
#[test]
fn a_shadow_darkens_the_area_around_the_glyphs() {
    let platform = MockPlatform::new();
    let handle = platform.handle();

    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 120;
        canvas.height = 80;
        const ctx = canvas.getContext("2d");
        ctx.font = "700 40px sans-serif";
        ctx.shadowColor = "rgba(0, 0, 0, 0.5)";
        ctx.shadowBlur = 4;
        ctx.shadowOffsetX = 0;
        ctx.shadowOffsetY = 0;
        ctx.strokeText("H", 20, 55);
        ctx.shadowColor = "transparent";
        ctx.fillStyle = "#ffffff";
        ctx.fillText("H", 20, 55);
        setTimeout(() => process.exit(0), 100);
    "##;

    let code = ScriptThread::new(platform)
        .run(script, Vec::new())
        .expect("the script thread failed");

    assert_eq!(code, 0);

    let presented = handle.presented();
    assert!(!presented.is_empty(), "the canvas was never presented");
    let (_, snapshot) = &presented[0];

    let mut white = 0usize;
    let mut dark = 0usize;
    for y in 0..snapshot.size.height {
        for x in 0..snapshot.size.width {
            let Some([red, green, blue, alpha]) = snapshot.pixel(x, y) else {
                continue;
            };
            if alpha == 0 {
                continue;
            }
            if red == 255 && green == 255 && blue == 255 {
                white += 1;
            }
            // The halo and the outline are black, so their premultiplied
            // channels are zero.
            if red == 0 && green == 0 && blue == 0 {
                dark += 1;
            }
        }
    }

    assert!(white > 0, "the glyph was not painted");
    assert!(dark > 0, "there is no dark halo around the glyph");
}








