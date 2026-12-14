mod app;
mod backend;
mod config;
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
use std::process::ExitCode;

use anyhow::Result;
use tokio::sync::watch;
use tracing::{error, info};

use crate::app::Command;

fn main() -> ExitCode {
    // A log that cannot be placed is no reason not to run.
    if let Some(dir) = env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Into::into))
    {
        let dir: std::path::PathBuf = dir;
        logging::start(&dir);
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            error!("{problem:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let (command, _) = app::parse_arguments(env::args_os().skip(1))?;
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
