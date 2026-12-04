//! Runtime tests against the headless mock backend.
//!
//! The tests drive the script thread the way a compositor would: they inject
//! native events and observe what the script thread asks the backend to do.

use std::time::{Duration, Instant};

use widjet::{
    platform::{PlatformEvent, mock::MockPlatform},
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

/// Run a script while another thread injects native events.
fn run_with_events(script: &str, events: Vec<(Duration, PlatformEvent)>) -> i32 {
    let platform = MockPlatform::new();
    let handle = platform.handle();

    for (delay, event) in events {
        let handle = handle.clone();
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            handle.push_event(event);
        });
    }

    ScriptThread::new(platform)
        .run(script, Vec::new())
        .expect("the script thread failed")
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
                button: 0,
                buttons: 1,
            },
        )],
    );

    assert_eq!(code, 12 * 1000 + 34);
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
fn a_context_menu_is_handed_to_the_backend() {
    let platform = MockPlatform::new();
    let handle = platform.handle();

    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 100;
        canvas.height = 100;
        canvas.getContext("2d");
        canvas.showContextMenu(["暂停", "重置本轮"], { x: 12, y: 34 });
        setTimeout(() => process.exit(0), 100);
    "##;

    let code = ScriptThread::new(platform)
        .run(script, Vec::new())
        .expect("the script thread failed");

    assert_eq!(code, 0);

    let popups = handle.popups();
    assert_eq!(popups.len(), 1);
    let (widget_id, request) = &popups[0];
    assert_eq!(*widget_id, 1);
    assert_eq!(request.x, 12);
    assert_eq!(request.y, 34);
    assert_eq!(request.rows.len(), 2);
    assert!(request.height > 0);
    assert!(request.width > 0);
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
