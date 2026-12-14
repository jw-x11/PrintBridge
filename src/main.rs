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
mod spool;
mod web;

use std::env;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use tokio::sync::watch;
use tracing::{error, info, warn};

use crate::backend::Backend;
use crate::config::Config;
use crate::jobs::Jobs;
use crate::mdns::{Advertiser, Announcement};
use crate::printer::Printer;
use crate::server::Server;
use crate::spool::Spool;

#[tokio::main]
async fn main() -> Result<()> {
    let exe = env::current_exe()?;
    logging::start(exe.parent().context("the exe has no folder")?);
    run().await.inspect_err(|problem| error!("{problem:#}"))
}

async fn run() -> Result<()> {
    let path = config_path()?;
    let config = Config::load(&path)?;

    let printer = if config.printer_name.is_empty() {
        "(Windows default)"
    } else {
        &config.printer_name
    };
    info!("config file: {}", path.display());
    info!("printer: {printer}");
    info!("spool folder: {}", config.spool_dir.display());
    if !config.dry_run && !config.sumatra_path.is_file() {
        warn!(
            "SumatraPDF was not found at {}; printing will not work",
            config.sumatra_path.display()
        );
    }
    let spool = Spool::open(&config.spool_dir)?;
    // The PC's name keeps two servers on one network from sharing a UUID.
    let host = env::var("COMPUTERNAME").unwrap_or_default();
    let mut printer = Printer::new(&format!("{}.{host}", config.service_name));
    printer.color = config.color;
    printer.duplex = config.duplex;
    let backend = if config.dry_run {
        info!("dry run: documents are saved, not printed");
        Backend::Save
    } else {
        Backend::Sumatra {
            program: config.sumatra_path.clone(),
            printer: config.printer_name.clone(),
        }
    };
    // Without printing, the saved document is the only result.
    let (jobs, queue) = Jobs::new(spool, printer.started, config.dry_run);
    tokio::spawn(jobs::work(jobs.clone(), queue, backend));
    // Phones cannot find the printer without this, but it can still be used by
    // address, so failing here does not stop the server.
    let _advertiser = Advertiser::start(&Announcement {
        instance: format!("PC Print Server ({host})"),
        computer: host,
        port: config.ipp_port,
        web_port: config.web_port,
        uuid: printer.uuid.to_string(),
        color: config.color,
        duplex: config.duplex,
    })
    .inspect_err(|problem| warn!("not announced on the network: {problem:#}"))
    .ok();
    // Both ports are claimed before serving, so a clash is reported at once.
    let ipp_listener = server::listen(config.ipp_port).await?;
    let web_listener = server::listen(config.web_port).await?;
    info!("IPP server listening on port {}", config.ipp_port);
    info!("upload page on http://localhost:{}/", config.web_port);

    // Tells both servers to finish.
    let (stop, stopping) = watch::channel(false);
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        info!("stopping");
        let _ = stop.send(true);
    });
    let stopped = |mut stopping: watch::Receiver<bool>| async move {
        let _ = stopping.wait_for(|stop| *stop).await;
    };

    let web = web::router(jobs.clone());
    let ipp = server::router(Server {
        printer,
        jobs,
        port: config.ipp_port,
    });
    tokio::try_join!(
        axum::serve(ipp_listener, ipp).with_graceful_shutdown(stopped(stopping.clone())),
        axum::serve(web_listener, web).with_graceful_shutdown(stopped(stopping)),
    )?;
    Ok(())
}

/// `--config <file>` if given; otherwise the first config file found next to
/// the exe, then in the current folder.
fn config_path() -> Result<PathBuf> {
    let mut args = env::args_os().skip(1);
    if let Some(arg) = args.next() {
        if arg != "--config" {
            bail!("usage: pc_print_server [--config <file>]");
        }
        let path = args.next().context("--config needs a file path")?;
        return Ok(std::path::absolute(path)?);
    }

    // The exe folder comes first because a service starts in System32.
    let mut dirs = Vec::new();
    if let Some(dir) = env::current_exe()?.parent() {
        dirs.push(dir.to_path_buf());
    }
    dirs.push(env::current_dir()?);
    config::find(&dirs).context("no config.toml found next to the exe or in the current folder")
}
