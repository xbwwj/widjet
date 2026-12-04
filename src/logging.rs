//! Runtime logging setup.
//!
//! The runtime uses the `log` facade, but the logger itself lives here
//! instead of in `env_logger`, for two reasons:
//!
//! * the output format is stable and readable, so a log file can be read
//!   months later without guessing what the columns mean;
//! * a log file can be written next to the standard error output, which is
//!   what makes a crash reproducible after the fact.
//!
//! Every message carries the elapsed time since the process started, the
//! level, and the module that produced it. The elapsed time is the interesting
//! one for frame scheduling bugs: it shows how long a frame callback took and
//! how the timers lined up with the compositor.
//!
//! # Levels
//!
//! | level   | what it shows                                                  |
//! |---------|----------------------------------------------------------------|
//! | `error`| something failed and the runtime could not continue            |
//! | `warn` | something unexpected happened but the runtime recovered         |
//! | `info` | lifecycle milestones: startup, script exit, widget created       |
//! | `debug`| the event loop itself: tasks, frames, presents, configuration  |
//! | `trace`| the fine grained details inside the steps above                |
//!
//! # Selecting a level
//!
//! The `WIDJET_LOG` environment variable and the `--log-level` option use
//! the same syntax:
//!
//! * `info` - one global level.
//! * `debug,wayland=trace` - a global level plus per-module overrides.
//!   A module matches its own name (`wayland`) or a path
//!   (`widjet::script_thread`).

use std::{
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Instant,
};

use log::{Level, LevelFilter, Metadata, Record};

/// The logging configuration of one process.
#[derive(Clone, Debug)]
pub struct LogConfig {
    /// The level applied to every target that has no override.
    pub level: LevelFilter,
    /// Per-target level overrides, matched against the target name.
    pub overrides: Vec<(String, LevelFilter)>,
    /// A file that receives the same lines as the standard error output.
    pub file: Option<PathBuf>,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: LevelFilter::Info,
            overrides: Vec::new(),
            file: None,
        }
    }
}

impl LogConfig {
    /// The level that applies to a target.
    pub fn level_for(&self, target: &str) -> LevelFilter {
        // The most specific match wins: a path beats a bare module name.
        let mut best: Option<(usize, LevelFilter)> = None;
        for (module, level) in &self.overrides {
            if !target_matches(target, module) {
                continue;
            }
            let score = module.len();
            if best.is_none_or(|(current, _)| score > current) {
                best = Some((score, *level));
            }
        }
        best.map_or(self.level, |(_, level)| level)
    }
}

/// Whether a log target belongs to a module.
///
/// The crate prefix is ignored on both sides, so `wayland` matches the
/// target `widjet::wayland` and its children such as
/// `widjet::wayland::menu`.
fn target_matches(target: &str, module: &str) -> bool {
    let target = strip_crate_prefix(target);
    let module = strip_crate_prefix(module);
    if module.is_empty() {
        return false;
    }
    target == module || target.starts_with(&format!("{module}::"))
}

/// Remove the crate prefix of a module path.
fn strip_crate_prefix(path: &str) -> &str {
    path.strip_prefix("widjet::").unwrap_or(path)
}

/// Parse a level name.
pub fn parse_level(name: &str) -> Option<LevelFilter> {
    match name.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => Some(LevelFilter::Off),
        "error" => Some(LevelFilter::Error),
        "warn" | "warning" => Some(LevelFilter::Warn),
        "info" => Some(LevelFilter::Info),
        "debug" => Some(LevelFilter::Debug),
        "trace" => Some(LevelFilter::Trace),
        _ => None,
    }
}

/// Parse a log specification.
///
/// The syntax is a comma separated list. An item without `=` sets the
/// global level, an item with `=` sets the level of one module.
pub fn parse_spec(spec: &str) -> Result<LogConfig, String> {
    let mut config = LogConfig::default();
    let mut global_seen = false;

    for item in spec.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        match item.split_once('=') {
            Some((module, level)) => {
                let module = module.trim();
                let level = parse_level(level)
                    .ok_or_else(|| format!("unknown log level \"{level}\" in \"{item}\""))?;
                if module.is_empty() {
                    return Err(format!("missing module name in \"{item}\""));
                }
                config.overrides.push((module.to_string(), level));
            }
            None => {
                let level = parse_level(item)
                    .ok_or_else(|| format!("unknown log level \"{item}\" in \"{spec}\""))?;
                config.level = level;
                global_seen = true;
            }
        }
    }

    if !global_seen && config.overrides.is_empty() {
        return Err(format!("empty log specification \"{spec}\""));
    }
    Ok(config)
}

/// The logger that writes the runtime's log lines.
struct Logger {
    start: Instant,
    config: LogConfig,
    file: Mutex<Option<std::fs::File>>,
}

impl Logger {
    fn level_for(&self, target: &str) -> LevelFilter {
        self.config.level_for(target)
    }

    /// The module name of a target, without the crate prefix.
    fn module_of(target: &str) -> &str {
        if target == "widjet" {
            // The binary crate itself.
            return "main";
        }
        strip_crate_prefix(target)
    }

    fn format(&self, record: &Record) -> String {
        self.format_line(record.level(), record.target(), &record.args().to_string())
    }

    /// Build one log line.
    fn format_line(&self, level: Level, target: &str, message: &str) -> String {
        let elapsed_ms = self.start.elapsed().as_secs_f64() * 1000.0;
        let level = match level {
            Level::Error => "ERROR",
            Level::Warn => "WARN ",
            Level::Info => "INFO ",
            Level::Debug => "DEBUG",
            Level::Trace => "TRACE",
        };
        format!(
            "[{:>10.3}ms] {} {}: {message}",
            elapsed_ms,
            level,
            Self::module_of(target)
        )
    }
}

impl log::Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= self.level_for(metadata.target())
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = self.format(record);

        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "{line}");

        if let Ok(mut file) = self.file.lock()
            && let Some(file) = file.as_mut()
        {
            let _ = writeln!(file, "{line}");
            let _ = file.flush();
        }
    }

    fn flush(&self) {
        if let Ok(mut file) = self.file.lock()
            && let Some(file) = file.as_mut()
        {
            let _ = file.flush();
        }
    }
}

/// Open the log file, appending to it if it already exists.
fn open_log_file(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

/// Install the logger.
///
/// This may only be called once per process; a second call returns an error.
pub fn init(config: LogConfig) -> Result<(), String> {
    let file =
        match &config.file {
            Some(path) => Some(open_log_file(path).map_err(|error| {
                format!("failed to open the log file {}: {error}", path.display())
            })?),
            None => None,
        };

    // The global maximum has to be at least as high as the most verbose
    // override, otherwise the filter in `log` drops the record before the
    // logger ever sees it.
    let max_level = config
        .overrides
        .iter()
        .map(|(_, level)| *level)
        .chain(std::iter::once(config.level))
        .max()
        .unwrap_or(LevelFilter::Info);

    let logger = Logger {
        start: Instant::now(),
        config,
        file: Mutex::new(file),
    };

    log::set_boxed_logger(Box::new(logger))
        .map_err(|_| "a logger has already been installed".to_string())?;
    log::set_max_level(max_level);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_level_name_is_parsed() {
        assert_eq!(parse_level("debug"), Some(LevelFilter::Debug));
        assert_eq!(parse_level("WARNING"), Some(LevelFilter::Warn));
        assert_eq!(parse_level("off"), Some(LevelFilter::Off));
        assert_eq!(parse_level("loud"), None);
    }

    #[test]
    fn a_spec_without_a_module_sets_the_global_level() {
        let config = parse_spec("trace").expect("the spec should parse");
        assert_eq!(config.level, LevelFilter::Trace);
        assert!(config.overrides.is_empty());
    }

    #[test]
    fn a_spec_can_override_one_module() {
        let config = parse_spec("info,wayland=trace").expect("the spec should parse");
        assert_eq!(config.level, LevelFilter::Info);
        assert_eq!(
            config.level_for("widjet::wayland"),
            LevelFilter::Trace,
            "the module should be more verbose"
        );
        assert_eq!(
            config.level_for("widjet::script_thread"),
            LevelFilter::Info,
            "the other modules should keep the global level"
        );
    }

    #[test]
    fn a_module_override_covers_its_children() {
        let config = parse_spec("info,wayland=trace").expect("the spec should parse");
        assert_eq!(config.level_for("widjet::wayland"), LevelFilter::Trace);
        assert_eq!(
            config.level_for("widjet::wayland::menu"),
            LevelFilter::Trace
        );
        assert_eq!(config.level_for("widjet::script_thread"), LevelFilter::Info);
    }

    #[test]
    fn the_most_specific_override_wins() {
        let config = parse_spec("info,wayland=trace,widjet::wayland::menu=debug")
            .expect("the spec should parse");
        assert_eq!(
            config.level_for("widjet::wayland::menu"),
            LevelFilter::Debug
        );
        assert_eq!(config.level_for("widjet::wayland"), LevelFilter::Trace);
    }

    #[test]
    fn a_broken_spec_is_reported() {
        assert!(parse_spec("loud").is_err());
        assert!(parse_spec("wayland=loud").is_err());
        assert!(parse_spec("=trace").is_err());
    }

    #[test]
    fn a_log_line_names_the_level_and_the_module() {
        let logger = Logger {
            start: Instant::now(),
            config: LogConfig::default(),
            file: Mutex::new(None),
        };
        let line = logger.format_line(
            Level::Debug,
            "widjet::script_thread",
            "the widget 7 was created",
        );
        assert!(
            line.contains("DEBUG"),
            "the level should be in the line: {line}"
        );
        assert!(
            line.contains("script_thread"),
            "the module should be in the line: {line}"
        );
        assert!(
            line.contains("the widget 7 was created"),
            "the message should be in the line: {line}"
        );
    }
}
