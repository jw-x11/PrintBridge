//! The folder where received documents are saved.

use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};

use anyhow::{Context, Result};

/// The file that marks manual release as on.
const MANUAL_RELEASE: &str = "manual-release";

pub struct Spool {
    dir: PathBuf,
    next_id: AtomicI32,
}

impl Spool {
    /// Creates the folder if needed. Job ids carry on after those of the files
    /// already there, so a restart does not overwrite them.
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)
            .with_context(|| format!("cannot create spool folder {}", dir.display()))?;
        let mut last_id: i32 = 0;
        for entry in fs::read_dir(dir)? {
            let name = entry?.file_name();
            let id = name
                .to_str()
                .and_then(|name| name.strip_prefix("job-"))
                .and_then(|rest| rest.split('.').next())
                .and_then(|id| id.parse().ok());
            last_id = last_id.max(id.unwrap_or(0));
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            next_id: AtomicI32::new(last_id.saturating_add(1)),
        })
    }

    /// Whether jobs wait to be released by hand. Remembered as a file here, so
    /// that it survives a restart.
    pub fn manual_release(&self) -> bool {
        self.dir.join(MANUAL_RELEASE).exists()
    }

    pub fn set_manual_release(&self, manual: bool) -> Result<()> {
        let path = self.dir.join(MANUAL_RELEASE);
        let result = if manual {
            fs::write(&path, b"")
        } else {
            match fs::remove_file(&path) {
                Err(problem) if problem.kind() != ErrorKind::NotFound => Err(problem),
                _ => Ok(()),
            }
        };
        result.context("cannot save the release setting")
    }

    /// A job id that has not been used.
    pub fn next_id(&self) -> i32 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Saves a job's document as `job-<id>.<extension>` and returns its path.
    pub fn save(&self, id: i32, document: &[u8], extension: &str) -> Result<PathBuf> {
        let path = self.dir.join(format!("job-{id}.{extension}"));
        // Written under another name first, so a file with the final name is
        // always whole.
        let partial = self.dir.join(format!("job-{id}.part"));
        write_new(&partial, document)
            .and_then(|()| fs::rename(&partial, &path))
            .inspect_err(|_| {
                let _ = fs::remove_file(&partial);
            })
            .with_context(|| format!("cannot save {}", path.display()))?;
        tracing::info!("saved job {id}: {}", path.display());
        Ok(path)
    }
}

fn write_new(path: &Path, data: &[u8]) -> std::io::Result<()> {
    File::create_new(path)?.write_all(data)
}

#[cfg(test)]
pub mod tests {
    use std::ops::Deref;

    use super::*;

    /// A folder for one test, removed when dropped.
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new() -> Self {
            static COUNT: AtomicI32 = AtomicI32::new(0);
            let name = format!(
                "pc_print_server-test-{}-{}",
                std::process::id(),
                COUNT.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(name);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Deref for TempDir {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn saves_documents_under_new_ids() {
        let dir = TempDir::new();
        let spool = Spool::open(&dir).unwrap();
        assert_eq!((spool.next_id(), spool.next_id()), (1, 2));
        spool.save(1, b"one", "pdf").unwrap();
        spool.save(2, b"two", "jpg").unwrap();
        assert_eq!(fs::read(dir.join("job-1.pdf")).unwrap(), b"one");
        assert_eq!(fs::read(dir.join("job-2.jpg")).unwrap(), b"two");
        assert_eq!(fs::read_dir(&*dir).unwrap().count(), 2);
    }

    #[test]
    fn remembers_the_release_setting() {
        let dir = TempDir::new();
        let spool = Spool::open(&dir).unwrap();
        assert!(!spool.manual_release());
        spool.set_manual_release(true).unwrap();
        assert!(Spool::open(&dir).unwrap().manual_release());
        spool.set_manual_release(false).unwrap();
        spool.set_manual_release(false).unwrap();
        assert!(!spool.manual_release());
    }

    #[test]
    fn ids_carry_on_after_a_restart() {
        let dir = TempDir::new();
        fs::write(dir.join("job-41.pdf"), b"old").unwrap();
        fs::write(dir.join("notes.txt"), b"not a job").unwrap();
        let spool = Spool::open(&dir).unwrap();
        assert_eq!(spool.next_id(), 42);
    }
}
