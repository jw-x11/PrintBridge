//! Loading the settings and running the print server.

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::sync::watch;
use tracing::{info, warn};

use crate::backend::Backend;
use crate::config::{self, Config};
use crate::jobs::{self, Jobs};
use crate::mdns::{Advertiser, Announcement};
use crate::printer::Printer;
use crate::server::{self, Server};
use crate::spool::Spool;
use crate::web;

const USAGE: &str = "usage: printbridge [run | install | uninstall] [--config <file>]\n\
       printbridge configure --config <file> [--printer <name>] [--color 0|1] [--duplex 0|1] [--dry-run 0|1] [--display-name <name>] [--service-name <name>] [--web-port <port>] [--data-dir <folder>] [--cleanup-minutes <n>]\n\
       printbridge remove-data --config <file> --data-dir <folder>";

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    /// Serve from this terminal.
    Run,
    Install,
    Uninstall,
    /// Serve as a Windows service. Used by Windows, not by people.
    Service,
}

/// Splits the arguments into the command and the `--config` file.
pub fn parse_arguments(
    arguments: impl IntoIterator<Item = OsString>,
) -> Result<(Command, Option<PathBuf>)> {
    let mut arguments = arguments.into_iter().peekable();
    let command = match arguments.peek().and_then(|first| first.to_str()) {
        None | Some("--config") => Command::Run,
        Some(word) => {
            let command = match word {
                "run" => Command::Run,
                "install" => Command::Install,
                "uninstall" => Command::Uninstall,
                "service" => Command::Service,
                _ => bail!(USAGE),
            };
            arguments.next();
            command
        }
    };
    let mut config = None;
    if let Some(argument) = arguments.next() {
        if argument != "--config" {
            bail!(USAGE);
        }
        config = Some(
            arguments
                .next()
                .context("--config needs a file path")?
                .into(),
        );
    }
    if arguments.next().is_some() {
        bail!(USAGE);
    }
    Ok((command, config))
}

/// The full path of the file named by `--config`; otherwise of the first config
/// file found next to the exe, in the current folder, or where setup puts it.
pub fn config_path(chosen: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = chosen {
        return Ok(std::path::absolute(path)?);
    }
    // The exe folder comes first because a service starts in System32.
    let mut dirs = Vec::new();
    if let Some(dir) = env::current_exe()?.parent() {
        dirs.push(dir.to_path_buf());
    }
    dirs.push(env::current_dir()?);
    if let Some(data) = env::var_os("ProgramData") {
        dirs.push(PathBuf::from(data).join("PrintBridge"));
    }
    config::find(&dirs).context("no config.toml found next to the exe or in the current folder")
}

/// Finds the config file as [`config_path`] does, and loads it.
pub fn load_config() -> Result<(PathBuf, Config)> {
    let (_, chosen) = parse_arguments(env::args_os().skip(1))?;
    let path = config_path(chosen)?;
    let config = Config::load(&path)?;
    Ok((path, config))
}

/// Runs the server until `stopping` becomes true. `ready` is called once the
/// ports are open.
pub async fn serve(
    path: PathBuf,
    config: Config,
    stopping: watch::Receiver<bool>,
    ready: impl FnOnce(),
) -> Result<()> {
    let printer_name = if config.printer_name.is_empty() {
        "(Windows default)"
    } else {
        &config.printer_name
    };
    info!("config file: {}", path.display());
    info!("printer: {printer_name}");
    info!("spool folder: {}", config.spool_dir.display());

    let spool = Spool::open(&config.spool_dir)?;
    // The PC's name keeps two servers on one network from sharing a UUID.
    let host = env::var("COMPUTERNAME").unwrap_or_default();
    let mut printer = Printer::new(&format!("{}.{host}", config.service_name));
    printer.color = config.color;
    printer.duplex = config.duplex;
    if !config.display_name.is_empty() {
        printer.name.clone_from(&config.display_name);
    }
    let backend = if config.dry_run {
        info!("dry run: documents are saved, not printed");
        Backend::Save
    } else {
        if !config.sumatra_path.is_file() {
            warn!(
                "SumatraPDF was not found at {}; printing will not work",
                config.sumatra_path.display()
            );
        }
        Backend::Sumatra {
            program: config.sumatra_path.clone(),
            printer: config.printer_name.clone(),
        }
    };

    // Both ports are claimed before serving, so a clash is reported at once.
    let ipp_listener = server::listen(config.ipp_port).await?;
    let web_listener = server::listen(config.web_port).await?;
    info!("IPP server listening on port {}", config.ipp_port);
    info!("upload page on http://localhost:{}/", config.web_port);

    // Without printing, the saved document is the only result.
    let (jobs, queue) = Jobs::new(spool, printer.started, config.dry_run);
    // Nothing left from an earlier run can be printed or released any more.
    jobs.clear_finished();
    let every = Duration::from_secs(u64::from(config.cleanup_minutes) * 60);
    let cleaner = tokio::spawn(jobs::clear_regularly(jobs.clone(), every));
    let worker = tokio::spawn(jobs::work(jobs.clone(), queue, backend));
    // Phones cannot find the printer without this, but it can still be used by
    // address, so failing here does not stop the server.
    let _advertiser = Advertiser::start(&Announcement {
        instance: if config.display_name.is_empty() {
            format!("PrintBridge ({host})")
        } else {
            config.display_name.clone()
        },
        computer: host,
        port: config.ipp_port,
        web_port: config.web_port,
        uuid: printer.uuid.to_string(),
        color: config.color,
        duplex: config.duplex,
    })
    .inspect_err(|problem| warn!("not announced on the network: {problem:#}"))
    .ok();
    ready();

    let stopped = |mut stopping: watch::Receiver<bool>| async move {
        let _ = stopping.wait_for(|stop| *stop).await;
    };
    let web = web::router(jobs.clone(), config.duplex);
    let ipp = server::router(Server {
        printer,
        jobs,
        port: config.ipp_port,
    });
    let result = tokio::try_join!(
        axum::serve(ipp_listener, ipp).with_graceful_shutdown(stopped(stopping.clone())),
        axum::serve(web_listener, web).with_graceful_shutdown(stopped(stopping)),
    );
    // Stops any print still in progress.
    cleaner.abort();
    worker.abort();
    let _ = worker.await;
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<(Command, Option<PathBuf>)> {
        parse_arguments(line.split_whitespace().map(OsString::from))
    }

    #[test]
    fn reads_commands_and_the_config_option() {
        let file = Some(PathBuf::from("a.toml"));
        for (line, expected) in [
            ("", (Command::Run, None)),
            ("run", (Command::Run, None)),
            ("--config a.toml", (Command::Run, file.clone())),
            ("install --config a.toml", (Command::Install, file.clone())),
            ("uninstall", (Command::Uninstall, None)),
            ("service --config a.toml", (Command::Service, file)),
        ] {
            assert_eq!(parse(line).unwrap(), expected, "{line}");
        }
        for line in ["start", "run extra", "--config", "--config a.toml b"] {
            assert!(parse(line).is_err(), "accepted: {line}");
        }
    }
}
