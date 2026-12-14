mod app;
mod backend;
mod config;
mod configure;
mod ipp;
mod jobs;
mod logging;
mod mdns;
mod operations;
mod printer;
mod raster;
mod server;
mod service;
mod spool;
mod web;

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Result, bail, ensure};
use tokio::sync::watch;
use tracing::{error, info};

use crate::app::Command;
use crate::config::Config;
use crate::configure::Answers;

fn main() -> ExitCode {
    let arguments: Vec<OsString> = env::args_os().skip(1).collect();
    // Setup runs this before there is a config file or anywhere to log. It
    // records what is printed here in its own log.
    // Nor does removing the data, which must not open a log inside it.
    let setup_command = match arguments.first().and_then(|first| first.to_str()) {
        Some("configure") => Some(configure as fn(&[OsString]) -> Result<()>),
        Some("remove-data") => Some(remove_data as fn(&[OsString]) -> Result<()>),
        _ => None,
    };
    if let Some(command) = setup_command {
        return match command(&arguments[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(problem) => {
                eprintln!("{problem:#}");
                ExitCode::FAILURE
            }
        };
    }
    // A log that cannot be placed is no reason not to run.
    if let Some(dir) = log_folder(&arguments) {
        logging::start(&dir);
    }
    match run(arguments) {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            error!("{problem:#}");
            ExitCode::FAILURE
        }
    }
}

/// `configure --config <file>` followed by the settings.
fn configure(arguments: &[OsString]) -> Result<()> {
    let [option, path, answers @ ..] = arguments else {
        bail!("configure needs --config <file>");
    };
    ensure!(option == "--config", "configure needs --config <file>");
    let answers = Answers::parse(answers.iter().cloned())?;
    configure::write(&PathBuf::from(path), &answers)
}

/// `remove-data --config <file> --data-dir <folder>`.
fn remove_data(arguments: &[OsString]) -> Result<()> {
    let [config_option, config, data_option, data] = arguments else {
        bail!("remove-data needs --config <file> --data-dir <folder>");
    };
    ensure!(
        config_option == "--config" && data_option == "--data-dir",
        "remove-data needs --config <file> --data-dir <folder>"
    );
    let data: PathBuf = PathBuf::from(data).components().collect();
    configure::remove_data(&PathBuf::from(config), &data)
}

/// The folder the config file names, or else the config file's own; next to the
/// exe if there is no config file to go by. An installed copy with a config
/// file that cannot be read logs to its data folder, as it may not write beside
/// the file.
fn log_folder(arguments: &[OsString]) -> Option<PathBuf> {
    let chosen = arguments
        .iter()
        .position(|argument| argument == "--config")
        .and_then(|index| arguments.get(index + 1))
        .map(PathBuf::from);
    let path = app::config_path(chosen)
        .ok()
        .filter(|path| path.is_file())
        .or_else(|| env::current_exe().ok())?;
    let beside = path.parent().map(PathBuf::from);
    match Config::load(&path) {
        Ok(config) if !config.log_dir.as_os_str().is_empty() => Some(config.log_dir),
        Ok(_) => beside,
        Err(_) => env::var_os("ProgramData")
            .map(|data| PathBuf::from(data).join("PcPrintServer"))
            .filter(|data| data.is_dir())
            .or(beside),
    }
}

fn run(arguments: Vec<OsString>) -> Result<()> {
    let (command, _) = app::parse_arguments(arguments)?;
    let (path, config) = app::load_config()?;
    match command {
        Command::Run => tokio::runtime::Runtime::new()?.block_on(async {
            let (stop, stopping) = watch::channel(false);
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                info!("stopping");
                let _ = stop.send(true);
            });
            app::serve(path, config, stopping, || {}).await
        }),
        Command::Install => service::install(&config, &path),
        Command::Uninstall => service::uninstall(&config.service_name),
        Command::Service => service::dispatch(&config.service_name),
    }
}
