//! Helper threads of the Master worker. One plug-in can need a third of a core,
//! so several Parts must not wait for each other. The callback never uses them.
use super::parts::Branch;
use crate::ScopedDenormalGuard;
use msk_plugin::ProcessTransportContext;
use std::{
    sync::mpsc::{self, Receiver, Sender},
    thread::{self, JoinHandle},
};

struct Job {
    branch: Box<Branch>,
    frames: usize,
    transport: ProcessTransportContext,
}

struct Helper {
    jobs: Option<Sender<Job>>,
    done: Receiver<Box<Branch>>,
    thread: Option<JoinHandle<()>>,
}

impl Helper {
    fn new() -> std::io::Result<Self> {
        let (jobs, rx) = mpsc::channel::<Job>();
        let (tx, done) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("msk-master-part".into())
            .spawn(move || {
                let _guard = ScopedDenormalGuard::new();
                while let Ok(mut job) = rx.recv() {
                    job.branch.process(job.frames, &job.transport);
                    if tx.send(job.branch).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            jobs: Some(jobs),
            done,
            thread: Some(thread),
        })
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        self.jobs = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Without any helper, for instance if none could start, work stays inline.
#[derive(Default)]
pub(super) struct Crew(Vec<Helper>);

impl Crew {
    pub fn new() -> Self {
        // Leave room for the callback, the display and this worker itself.
        let cores = thread::available_parallelism().map_or(1, |n| n.get());
        let count = cores.saturating_sub(3).clamp(1, 4);
        Self((0..count).map_while(|_| Helper::new().ok()).collect())
    }

    /// Starts one slice of a Part. The same `index` always meets the same
    /// thread. A refused Part comes back for the caller to process.
    pub fn start(
        &self,
        index: usize,
        branch: Box<Branch>,
        frames: usize,
        transport: &ProcessTransportContext,
    ) -> Option<Box<Branch>> {
        let job = Job {
            branch,
            frames,
            transport: *transport,
        };
        let helper = index.checked_rem(self.0.len()).map(|i| &self.0[i]);
        match helper.and_then(|h| h.jobs.as_ref()) {
            Some(jobs) => jobs.send(job).err().map(|refused| refused.0.branch),
            None => Some(job.branch),
        }
    }

    /// Waits for the Part started with `index`. Collect in starting order.
    /// None if its instrument crashed the thread.
    pub fn finish(&self, index: usize) -> Option<Box<Branch>> {
        let helper = index.checked_rem(self.0.len()).map(|i| &self.0[i])?;
        helper.done.recv().ok()
    }
}
