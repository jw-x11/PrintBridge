//! Log messages go to the console and to a file next to the exe. A service has
//! no console, so for it the file is all there is.

use std::fs::{self, OpenOptions};
use std::path::Path;
use std::sync::Mutex;

use tracing_subscriber::fmt;
use tracing_subscriber::fmt::writer::MakeWriterExt;

const FILE_NAME: &str = "pc_print_server.log";

/// Past this size the log is set aside at startup and a new one begun.
const MAX_BYTES: u64 = 5 * 1024 * 1024;

/// Starts logging into `dir`. If the file cannot be opened, only the console is
/// used.
pub fn start(dir: &Path) {
    let path = dir.join(FILE_NAME);
    if fs::metadata(&path).is_ok_and(|metadata| metadata.len() > MAX_BYTES) {
        // One old log is kept.
        let _ = fs::rename(&path, path.with_extension("old.log"));
    }
    let subscriber = fmt().with_target(false).with_ansi(false);
    match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(file) => subscriber
            .with_writer(std::io::stdout.and(Mutex::new(file)))
            .init(),
        Err(problem) => {
            subscriber.init();
            tracing::warn!("cannot write {}: {problem}", path.display());
        }
    }
}
