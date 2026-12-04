use std::{fs, path::PathBuf, process::ExitCode};

use clap::Parser;
use log::error;
use widjet::{logging, script_thread::ScriptThread, wayland::WaylandPlatform};

/// A lightweight widget runtime for Wayland.
#[derive(Debug, Parser)]
#[command(name = "widjet", version, about)]
struct Cli {
    /// Path to the JavaScript widget script.
    script: PathBuf,

    /// Log level: error, warn, info, debug, or trace.
    ///
    /// A module can be singled out with `module=level`, for example
    /// `debug,wayland=trace`. The WIDJET_LOG environment variable uses
    /// the same syntax and is used when this option is absent.
    #[arg(long, value_name = "SPEC")]
    log_level: Option<String>,

    /// Write the log to this file as well as to the standard error output.
    #[arg(long, value_name = "PATH")]
    log_file: Option<PathBuf>,

    /// Shorthand for `--log-level debug`.
    #[arg(short, long)]
    verbose: bool,

    /// Arguments handed to the script as `process.args`.
    #[arg(trailing_var_arg = true)]
    args: Vec<String>,
}

/// Build the logging configuration from the command line and the environment.
fn log_config(cli: &Cli) -> Result<logging::LogConfig, String> {
    let spec = cli
        .log_level
        .clone()
        .or_else(|| std::env::var("WIDJET_LOG").ok())
        .filter(|spec| !spec.trim().is_empty());

    let mut config = match spec {
        Some(spec) => logging::parse_spec(&spec)?,
        None => logging::LogConfig::default(),
    };

    if cli.verbose {
        config.level = log::LevelFilter::Debug;
    }
    config.file = cli.log_file.clone();
    Ok(config)
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    // The logger comes first: everything after this point is worth recording.
    let config = match log_config(&cli) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("widjet: {error}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(path) = &config.file {
        eprintln!("widjet: logging to {}", path.display());
    }
    if let Err(error) = logging::init(config) {
        eprintln!("widjet: {error}");
        return ExitCode::FAILURE;
    }

    log::info!(
        "starting {} with script {}",
        env!("CARGO_PKG_VERSION"),
        cli.script.display()
    );

    let js = match fs::read_to_string(&cli.script) {
        Ok(js) => {
            log::debug!("read {} bytes of script", js.len());
            js
        }
        Err(error) => {
            error!("failed to read {}: {error}", cli.script.display());
            return ExitCode::FAILURE;
        }
    };

    let platform = match WaylandPlatform::new() {
        Ok(platform) => platform,
        Err(error) => {
            error!("{error}");
            return ExitCode::FAILURE;
        }
    };

    match ScriptThread::new(platform).run(&js, cli.args) {
        Ok(code) => {
            log::info!("exited with code {code}");
            ExitCode::from(u8::try_from(code).unwrap_or(0))
        }
        Err(error) => {
            error!("{error}");
            ExitCode::FAILURE
        }
    }
}
