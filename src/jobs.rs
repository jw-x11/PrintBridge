//! Print jobs and the queue that prints them one at a time.
//!
//! The job list lives in memory, so it is empty again after a restart.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, mpsc};

use crate::backend::Backend;
use crate::raster;
use crate::spool::Spool;

/// How many finished jobs are remembered.
const KEPT_FINISHED: usize = 100;

/// How long a job may wait for its document before it is given up.
pub const INCOMING_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Created, and waiting for its document.
    Held,
    /// Ready, and waiting for someone to release it.
    AwaitingRelease,
    Pending,
    Processing,
    Canceled,
    Aborted,
    Completed,
}

impl State {
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Canceled | Self::Aborted | Self::Completed)
    }

    /// Whether IPP clients are told there is nothing left to wait for. A held
    /// job counts: a phone sends nothing more until its last job is done, so it
    /// is told the job is done once the server has it.
    pub fn is_done_for_clients(self) -> bool {
        self.is_finished() || self == Self::AwaitingRelease
    }
}

/// The format and file extension of a document, judged by its first bytes.
pub fn sniff(data: &[u8]) -> Option<(&'static str, &'static str)> {
    let kinds: [(&[u8], &str, &str); 5] = [
        (b"%PDF-", "application/pdf", "pdf"),
        (&[0xFF, 0xD8, 0xFF], "image/jpeg", "jpg"),
        (b"\x89PNG\r\n\x1a\n", "image/png", "png"),
        (raster::URF_MAGIC, "image/urf", "urf"),
        (raster::PWG_MAGIC, "image/pwg-raster", "pwg"),
    ];
    kinds
        .iter()
        .find(|kind| data.starts_with(kind.0))
        .map(|kind| (kind.1, kind.2))
}

/// How a job is to be printed. `None` leaves the choice to the printer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ticket {
    pub copies: u16,
    pub color: Option<bool>,
    /// An IPP `sides` keyword.
    pub sides: Option<String>,
    /// A PWG paper size name.
    pub paper: Option<String>,
    pub scale: Scale,
    /// Pages to print, such as `1-3,5`. `None` means all of them.
    pub pages: Option<String>,
}

/// How a page is sized to the paper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scale {
    /// Grown or shrunk to fill the printable area.
    #[default]
    Fit,
    /// Shrunk only if it is too big.
    Shrink,
    ActualSize,
}

impl Default for Ticket {
    fn default() -> Self {
        Self {
            copies: 1,
            color: None,
            sides: None,
            paper: None,
            scale: Scale::Fit,
            pages: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Job {
    pub id: i32,
    pub name: String,
    pub user: String,
    pub state: State,
    pub ticket: Ticket,
    /// When it was created, started and finished, in seconds of uptime.
    pub created: i32,
    pub processing: Option<i32>,
    pub completed: Option<i32>,
    pub document: Option<PathBuf>,
    /// Set while a document is being saved, and once it has been.
    claimed: bool,
    touched: Instant,
}

#[derive(Debug)]
pub enum AddError {
    NoSuchJob,
    /// The job already has a document.
    SecondDocument,
    Finished,
    Save(anyhow::Error),
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReleaseError {
    NoSuchJob,
    NotHeld,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CancelError {
    NoSuchJob,
    Finished,
}

pub struct Jobs {
    inner: Mutex<Inner>,
    spool: Spool,
    queue: mpsc::UnboundedSender<i32>,
    started: Instant,
    /// Whether documents stay on disk after they have been printed.
    keep_documents: bool,
}

#[derive(Default)]
struct Inner {
    jobs: Vec<Job>,
    /// The job being printed, and how to stop it.
    printing: Option<(i32, Arc<Notify>)>,
}

impl Inner {
    fn job(&mut self, id: i32) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|job| job.id == id)
    }

    /// Gives up jobs whose document never came, and forgets old finished ones.
    fn tidy(&mut self, now: i32) {
        for job in &mut self.jobs {
            if job.state == State::Held && job.touched.elapsed() > INCOMING_TIMEOUT {
                job.state = State::Aborted;
                job.completed = Some(now);
            }
        }
        let finished = self.jobs.iter().filter(|j| j.state.is_finished()).count();
        let mut excess = finished.saturating_sub(KEPT_FINISHED);
        self.jobs.retain(|job| {
            let forget = excess > 0 && job.state.is_finished();
            excess -= usize::from(forget);
            !forget
        });
    }
}

impl Jobs {
    /// The job list, and the queue to give to [`work`].
    pub fn new(
        spool: Spool,
        started: Instant,
        keep_documents: bool,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<i32>) {
        let (queue, receiver) = mpsc::unbounded_channel();
        let jobs = Self {
            inner: Mutex::default(),
            spool,
            queue,
            started,
            keep_documents,
        };
        (Arc::new(jobs), receiver)
    }

    /// Seconds since the server started; at least 1, as IPP requires.
    pub fn up_time(&self) -> i32 {
        i32::try_from(self.started.elapsed().as_secs())
            .unwrap_or(i32::MAX)
            .saturating_add(1)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // The data stays usable if a thread panicked while holding the lock.
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.tidy(self.up_time());
        inner
    }

    /// Adds a job that has no document yet.
    pub fn create(&self, name: String, user: String, ticket: Ticket) -> i32 {
        let job = Job {
            id: self.spool.next_id(),
            name,
            user,
            state: State::Held,
            ticket,
            created: self.up_time(),
            processing: None,
            completed: None,
            document: None,
            claimed: false,
            touched: Instant::now(),
        };
        let id = job.id;
        self.lock().jobs.push(job);
        id
    }

    /// Saves the document of a job that is waiting for one.
    pub fn add_document(&self, id: i32, data: &[u8], extension: &str) -> Result<(), AddError> {
        {
            let mut inner = self.lock();
            let job = inner.job(id).ok_or(AddError::NoSuchJob)?;
            if job.claimed {
                return Err(AddError::SecondDocument);
            }
            if job.state != State::Held {
                return Err(AddError::Finished);
            }
            job.claimed = true;
            job.touched = Instant::now();
        }

        // Writing the file can be slow, so the lock is not held meanwhile.
        let saved = self.spool.save(id, data, extension);

        let mut inner = self.lock();
        let job = inner.job(id);
        match (saved, job) {
            (Ok(path), Some(job)) if job.state == State::Held => {
                job.document = Some(path);
                job.touched = Instant::now();
                Ok(())
            }
            // Canceled while the file was being written.
            (Ok(path), _) => {
                let _ = fs::remove_file(path);
                Err(AddError::Finished)
            }
            (Err(problem), job) => {
                if let Some(job) = job {
                    job.state = State::Aborted;
                    job.completed = Some(self.up_time());
                }
                Err(AddError::Save(problem))
            }
        }
    }

    pub fn manual_release(&self) -> bool {
        self.spool.manual_release()
    }

    /// Turns holding of new jobs on or off. Jobs already held stay held, so that
    /// nothing prints without someone asking for it.
    pub fn set_manual_release(&self, manual: bool) -> anyhow::Result<()> {
        self.spool.set_manual_release(manual)
    }

    /// Sends a held job to the print queue.
    pub fn release(&self, id: i32) -> Result<(), ReleaseError> {
        let mut inner = self.lock();
        let job = inner.job(id).ok_or(ReleaseError::NoSuchJob)?;
        if job.state != State::AwaitingRelease {
            return Err(ReleaseError::NotHeld);
        }
        job.state = State::Pending;
        // Fails only if the worker is gone, when the program is stopping.
        let _ = self.queue.send(id);
        Ok(())
    }

    /// Takes a job whose document has arrived: it is queued for printing, or
    /// held if release is manual. A job with no document is aborted.
    pub fn submit(&self, id: i32) {
        let manual = self.manual_release();
        let mut inner = self.lock();
        let Some(job) = inner.job(id).filter(|job| job.state == State::Held) else {
            return;
        };
        if job.document.is_some() && manual {
            job.state = State::AwaitingRelease;
        } else if job.document.is_some() {
            job.state = State::Pending;
            // Fails only if the worker is gone, when the program is stopping.
            let _ = self.queue.send(id);
        } else {
            job.state = State::Aborted;
            job.completed = Some(self.up_time());
        }
    }

    /// Forgets finished jobs and deletes their files, along with any file that
    /// no job owns. At startup that is every job file, as the list is empty.
    pub fn clear_finished(&self) {
        // The lock is held while deleting, so no job can start meanwhile.
        let mut inner = self.lock();
        inner.jobs.retain(|job| !job.state.is_finished());
        let mut keep: Vec<i32> = inner.jobs.iter().map(|job| job.id).collect();
        // A job canceled while printing is finished, but its file is in use.
        keep.extend(inner.printing.as_ref().map(|printing| printing.0));
        self.spool.remove_job_files(&keep);
    }

    pub fn get(&self, id: i32) -> Option<Job> {
        self.lock().job(id).cloned()
    }

    /// Every remembered job, oldest first.
    pub fn list(&self) -> Vec<Job> {
        self.lock().jobs.clone()
    }

    /// Whether a job is printing, and how many clients should see as waiting.
    pub fn activity(&self) -> (bool, i32) {
        let inner = self.lock();
        let unfinished = inner
            .jobs
            .iter()
            .filter(|job| !job.state.is_done_for_clients())
            .count();
        (
            inner.printing.is_some(),
            i32::try_from(unfinished).unwrap_or(i32::MAX),
        )
    }

    pub fn cancel(&self, id: i32) -> Result<(), CancelError> {
        let mut inner = self.lock();
        let printing = inner.printing.clone();
        let job = inner.job(id).ok_or(CancelError::NoSuchJob)?;
        if job.state.is_finished() {
            return Err(CancelError::Finished);
        }
        job.state = State::Canceled;
        job.completed = Some(self.up_time());
        match printing {
            // The worker removes the file once printing has stopped.
            Some((printing_id, stop)) if printing_id == id => stop.notify_one(),
            _ => {
                if let Some(path) = job.document.take() {
                    let _ = fs::remove_file(path);
                }
            }
        }
        Ok(())
    }

    /// Takes a queued job for printing, unless it has been canceled.
    fn start(&self, id: i32) -> Option<(PathBuf, Ticket, Arc<Notify>)> {
        let mut inner = self.lock();
        let now = self.up_time();
        let job = inner.job(id).filter(|job| job.state == State::Pending)?;
        job.state = State::Processing;
        job.processing = Some(now);
        let work = (job.document.clone()?, job.ticket.clone());
        let stop = Arc::new(Notify::new());
        inner.printing = Some((id, stop.clone()));
        Some((work.0, work.1, stop))
    }

    /// Records how printing went. `outcome` is `None` if the job was canceled.
    fn finish(&self, id: i32, outcome: Option<anyhow::Result<()>>) {
        let mut inner = self.lock();
        inner.printing = None;
        let now = self.up_time();
        let Some(job) = inner.job(id) else {
            return;
        };
        match outcome {
            Some(Ok(())) if job.state == State::Processing => {
                job.state = State::Completed;
                job.completed = Some(now);
                tracing::info!("job {id} completed");
            }
            Some(Err(problem)) if job.state == State::Processing => {
                job.state = State::Aborted;
                job.completed = Some(now);
                // The document is kept so that the failure can be looked into.
                tracing::error!("job {id} failed: {problem:#}");
                return;
            }
            _ => tracing::info!("job {id} canceled"),
        }
        let remove = job.state == State::Canceled || !self.keep_documents;
        if remove && let Some(path) = job.document.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Clears finished jobs each time `every` has passed.
pub async fn clear_regularly(jobs: Arc<Jobs>, every: Duration) {
    let first = tokio::time::Instant::now() + every;
    let mut timer = tokio::time::interval_at(first, every);
    loop {
        timer.tick().await;
        tracing::info!("cleaning up finished jobs");
        jobs.clear_finished();
    }
}

/// Prints queued jobs, one at a time, until the queue is closed.
pub async fn work(jobs: Arc<Jobs>, mut queue: mpsc::UnboundedReceiver<i32>, backend: Backend) {
    while let Some(id) = queue.recv().await {
        let Some((path, ticket, stop)) = jobs.start(id) else {
            continue;
        };
        // Dropping the print future stops the printing program.
        let outcome = tokio::select! {
            result = backend.print(&path, &ticket) => Some(result),
            () = stop.notified() => None,
        };
        jobs.finish(id, outcome);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spool::tests::TempDir;

    fn jobs(keep: bool) -> (TempDir, Arc<Jobs>, mpsc::UnboundedReceiver<i32>) {
        let dir = TempDir::new();
        let spool = Spool::open(&dir).unwrap();
        let (jobs, queue) = Jobs::new(spool, Instant::now(), keep);
        (dir, jobs, queue)
    }

    fn submitted(jobs: &Jobs) -> i32 {
        let id = jobs.create("test".into(), "me".into(), Ticket::default());
        jobs.add_document(id, b"%PDF-", "pdf").unwrap();
        jobs.submit(id);
        id
    }

    #[tokio::test]
    async fn prints_queued_jobs_in_turn() {
        let (dir, jobs, queue) = jobs(false);
        let first = submitted(&jobs);
        let second = submitted(&jobs);
        assert_eq!(jobs.activity(), (false, 2));

        let worker = tokio::spawn(work(jobs.clone(), queue, Backend::Save));
        while jobs.activity().1 > 0 {
            tokio::task::yield_now().await;
        }
        worker.abort();

        for id in [first, second] {
            assert_eq!(jobs.get(id).unwrap().state, State::Completed);
        }
        // Printed documents are removed.
        assert_eq!(fs::read_dir(&*dir).unwrap().count(), 0);
    }

    #[test]
    fn manual_release_holds_jobs_until_asked() {
        let (dir, jobs, mut queue) = jobs(true);
        jobs.set_manual_release(true).unwrap();
        let first = submitted(&jobs);
        let second = submitted(&jobs);
        assert_eq!(jobs.get(first).unwrap().state, State::AwaitingRelease);
        assert!(queue.try_recv().is_err());

        // Turning the setting off does not print what is already held.
        jobs.set_manual_release(false).unwrap();
        assert!(queue.try_recv().is_err());

        jobs.release(second).unwrap();
        assert_eq!(queue.try_recv(), Ok(second));
        assert_eq!(jobs.release(second), Err(ReleaseError::NotHeld));
        assert_eq!(jobs.release(99), Err(ReleaseError::NoSuchJob));

        // A held job can be discarded, which removes its document.
        jobs.cancel(first).unwrap();
        assert!(!dir.join(format!("job-{first}.pdf")).exists());
    }

    #[test]
    fn clearing_removes_only_finished_jobs() {
        let (dir, jobs, _queue) = jobs(true);
        fs::write(dir.join("job-90.pdf"), b"left from an earlier run").unwrap();
        jobs.set_manual_release(true).unwrap();
        let held = submitted(&jobs);
        jobs.set_manual_release(false).unwrap();
        let printing = submitted(&jobs);
        let waiting = submitted(&jobs);
        let receiving = jobs.create("test".into(), "me".into(), Ticket::default());
        let failed = submitted(&jobs);
        assert!(jobs.start(failed).is_some());
        jobs.finish(failed, Some(Err(anyhow::anyhow!("no printer"))));
        assert!(jobs.start(printing).is_some());

        jobs.clear_finished();

        let left: Vec<i32> = jobs.list().iter().map(|job| job.id).collect();
        assert_eq!(left, [held, printing, waiting, receiving]);
        for id in [held, printing, waiting] {
            assert!(dir.join(format!("job-{id}.pdf")).exists(), "job {id}");
        }
        assert_eq!(fs::read_dir(&*dir).unwrap().count(), 3);
    }

    #[test]
    fn a_job_canceled_while_printing_keeps_its_file_until_it_stops() {
        let (dir, jobs, _queue) = jobs(true);
        let id = submitted(&jobs);
        assert!(jobs.start(id).is_some());
        jobs.cancel(id).unwrap();
        jobs.clear_finished();
        assert!(dir.join(format!("job-{id}.pdf")).exists());
    }

    #[test]
    fn a_canceled_job_is_not_printed() {
        let (dir, jobs, _queue) = jobs(true);
        let id = submitted(&jobs);
        jobs.cancel(id).unwrap();
        assert!(jobs.start(id).is_none());
        assert_eq!(jobs.get(id).unwrap().state, State::Canceled);
        assert_eq!(jobs.cancel(id), Err(CancelError::Finished));
        assert_eq!(jobs.cancel(99), Err(CancelError::NoSuchJob));
        assert_eq!(fs::read_dir(&*dir).unwrap().count(), 0);
    }

    #[test]
    fn takes_one_document_per_job() {
        let (_dir, jobs, _queue) = jobs(true);
        let id = jobs.create("test".into(), "me".into(), Ticket::default());
        jobs.add_document(id, b"%PDF-", "pdf").unwrap();
        assert!(matches!(
            jobs.add_document(id, b"%PDF-", "pdf"),
            Err(AddError::SecondDocument)
        ));
    }

    #[test]
    fn gives_up_jobs_that_never_get_a_document() {
        let (_dir, jobs, _queue) = jobs(true);
        let id = jobs.create("test".into(), "me".into(), Ticket::default());
        jobs.lock().job(id).unwrap().touched -= INCOMING_TIMEOUT + Duration::from_secs(1);
        assert_eq!(jobs.get(id).unwrap().state, State::Aborted);
    }

    #[test]
    fn remembers_a_limited_number_of_finished_jobs() {
        let (_dir, jobs, _queue) = jobs(true);
        for _ in 0..KEPT_FINISHED + 5 {
            let id = jobs.create("test".into(), "me".into(), Ticket::default());
            jobs.submit(id); // no document, so it is aborted
        }
        let list = jobs.list();
        assert_eq!(list.len(), KEPT_FINISHED);
        assert_eq!(list[0].id, 6);
    }
}
