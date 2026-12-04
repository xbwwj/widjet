use std::{fs, path::PathBuf, process::ExitCode};

use clap::Parser;
use log::error;
use widjet::{script_thread::ScriptThread, wayland::WaylandPlatform};

/// A lightweight widget runtime for Wayland.
#[derive(Debug, Parser)]
#[command(name = "widjet", version, about)]
struct Cli {
    /// Path to the JavaScript widget script.
    script: PathBuf,

    /// Arguments handed to the script as `process.args`.
    #[arg(trailing_var_arg = true)]
    args: Vec<String>,
}

fn main() -> ExitCode {
    env_logger::init();

    let cli = Cli::parse();

    let js = match fs::read_to_string(&cli.script) {
        Ok(js) => js,
        Err(error) => {
            error!("widjet: failed to read {}: {error}", cli.script.display());
            return ExitCode::FAILURE;
        }
    };

    let platform = match WaylandPlatform::new() {
        Ok(platform) => platform,
        Err(error) => {
            error!("widjet: {error}");
            return ExitCode::FAILURE;
        }
    };

    match ScriptThread::new(platform).run(&js, cli.args) {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(0)),
        Err(error) => {
            error!("widjet: {error}");
            ExitCode::FAILURE
        }
    }
}
