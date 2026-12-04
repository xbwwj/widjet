//! The logging path, end to end.
//!
//! The logger is a process wide singleton, so this file holds a single test
//! that installs it once and checks what a run leaves behind in the log file.

use std::fs;

use widjet::{
    logging::{self, LogConfig},
    platform::mock::MockPlatform,
    script_thread::ScriptThread,
};

#[test]
fn a_run_leaves_a_readable_log_file() {
    let directory = tempfile::tempdir().expect("the temporary directory should exist");
    let path = directory.path().join("widjet.log");

    let config = LogConfig {
        level: log::LevelFilter::Debug,
        file: Some(path.clone()),
        ..LogConfig::default()
    };
    logging::init(config).expect("the logger should be installed");

    let script = r##"
        const canvas = new WidgetCanvas();
        canvas.width = 120;
        canvas.height = 60;
        canvas.getContext("2d");
        console.log("hello from the script");
        console.warn("a warning from the script");
        setTimeout(() => process.exit(0), 50);
    "##;

    ScriptThread::new(MockPlatform::new())
        .run(script, Vec::new())
        .expect("the script thread failed");

    let log = fs::read_to_string(&path).expect("the log file should exist");

    assert!(
        log.contains("[script] hello from the script"),
        "the script output should be in the log:\n{log}"
    );
    assert!(
        log.contains("[script] a warning from the script"),
        "the warning should be in the log:\n{log}"
    );
    assert!(
        log.contains("DEBUG"),
        "the debug lines should be in the log:\n{log}"
    );
    assert!(
        log.contains("creating the native surface of widget 1"),
        "the widget lifecycle should be in the log:\n{log}"
    );
    assert!(
        log.contains("stopped with 1 live widgets"),
        "the shutdown should be in the log:\n{log}"
    );
}
