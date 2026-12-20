mod content;
pub mod settings;
mod state;

use crate::connector::fetcher::FetchDemand;
use std::ops::ControlFlow;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::oneshot;

pub use content::kline::{DrawingLibrary, DrawingToolState, KlineChart};
pub use content::{Content, heatmap::HeatmapContent};
pub(super) use state::{ChartDataUpdate, Event};
pub use state::{Effect, Message, State, TickMode};

pub enum Action {
    Chart(ChartAction),
    ResolveStreams(Vec<data::stream::PersistStreamKind>),
    ResolveContent,
}

pub enum ChartAction {
    RequestFetch(Vec<FetchDemand>),
    RequestPalette,
}

enum Phase<Work, Output> {
    Prepared(Work),
    Running(oneshot::Receiver<Result<Option<Output>, Failure>>),
    Completed(Output),
}

struct BackgroundJob<Snapshot, Work, Output> {
    next_job: u64,
    pending: Option<Pending<Snapshot, Work, Output>>,
}

impl<Snapshot, Work, Output> Default for BackgroundJob<Snapshot, Work, Output> {
    fn default() -> Self {
        Self {
            next_job: 0,
            pending: None,
        }
    }
}

impl<Snapshot, Work, Output> BackgroundJob<Snapshot, Work, Output> {
    fn pending_job(&self) -> Option<u64> {
        self.pending.as_ref().map(|pending| pending.job_id)
    }

    fn snapshot(&self) -> Option<&Snapshot> {
        self.pending.as_ref().map(|pending| &pending.snapshot)
    }

    fn cancel(&mut self) {
        if let Some(pending) = &self.pending {
            pending.cancelled.0.store(true, Ordering::Relaxed);
        }
        if self.pending.as_ref().is_some_and(|pending| {
            matches!(pending.phase, Phase::Prepared(_) | Phase::Completed(_))
        }) {
            self.pending = None;
        }
    }

    fn prepare(&mut self, snapshot: Snapshot, work: Work) {
        self.next_job = self.next_job.wrapping_add(1);
        self.prepare_continuation(self.next_job, snapshot, work);
    }

    fn prepare_continuation(&mut self, job_id: u64, snapshot: Snapshot, work: Work) {
        assert!(self.pending.is_none());
        self.pending = Some(Pending {
            job_id,
            snapshot,
            cancelled: Cancellation(Arc::new(AtomicBool::new(false))),
            phase: Phase::Prepared(work),
        });
    }

    fn launch<F>(
        &mut self,
        calculate: F,
    ) -> Option<
        impl std::future::Future<Output = u64> + Send + 'static + use<Snapshot, Work, Output, F>,
    >
    where
        F: FnOnce(Work, Cancellation) -> Option<Output> + Send + 'static,
        Work: Send + 'static,
        Output: Send + 'static,
    {
        let pending = self.pending.as_mut()?;
        if !matches!(pending.phase, Phase::Prepared(_)) {
            return None;
        }
        let job_id = pending.job_id;
        let (result_tx, result_rx) = oneshot::channel();
        let Phase::Prepared(work) =
            std::mem::replace(&mut pending.phase, Phase::Running(result_rx))
        else {
            unreachable!();
        };
        let cancelled = Cancellation(Arc::clone(&pending.cancelled.0));

        Some(async move {
            let result = tokio::task::spawn_blocking(move || calculate(work, cancelled))
                .await
                .map_err(Failure::WorkerPanicked);
            let _ = result_tx.send(result);
            job_id
        })
    }

    /// Retain a completed result for `poll` and report whether it is ready for `job_id`.
    fn settle(&mut self, job_id: u64) -> bool {
        let Some(pending) = self.pending.as_mut() else {
            return false;
        };
        if pending.job_id != job_id {
            return false;
        }
        if matches!(pending.phase, Phase::Completed(_)) {
            return true;
        }
        let Phase::Running(receiver) = &mut pending.phase else {
            return false;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(oneshot::error::TryRecvError::Empty) => return false,
            Err(oneshot::error::TryRecvError::Closed) => Err(Failure::WorkerDropped),
        };

        let mut pending = self.pending.take().expect("background job exists");
        match result {
            Ok(Some(output)) if pending.cancelled.check().is_continue() => {
                pending.phase = Phase::Completed(output);
                self.pending = Some(pending);
                true
            }
            Ok(_) => false,
            Err(failure) => {
                log::error!("background job {job_id} failed: {failure}");
                false
            }
        }
    }

    /// The snapshot of a completed job whose output is retained for
    /// `poll`. Callers can validate against it without consuming the
    /// result or doing work for a job that has not finished.
    fn completed_snapshot(&mut self, job_id: u64) -> Option<&Snapshot> {
        self.settle(job_id).then(|| {
            let pending = self.pending.as_ref()?;
            (pending.job_id == job_id && matches!(pending.phase, Phase::Completed(_)))
                .then_some(&pending.snapshot)
        })?
    }

    fn poll(&mut self, job_id: u64) -> Option<Completed<Snapshot, Output>> {
        if !self.settle(job_id) {
            return None;
        }
        let pending = self.pending.take()?;
        let Pending {
            job_id: pending_job_id,
            snapshot,
            cancelled,
            phase,
        } = pending;
        match phase {
            Phase::Completed(output) => Some(Completed {
                job_id: pending_job_id,
                snapshot,
                output,
            }),
            phase => {
                self.pending = Some(Pending {
                    job_id: pending_job_id,
                    snapshot,
                    cancelled,
                    phase,
                });
                None
            }
        }
    }
}

impl<Snapshot, Work, Output> Drop for BackgroundJob<Snapshot, Work, Output> {
    fn drop(&mut self) {
        if let Some(pending) = &self.pending {
            pending.cancelled.0.store(true, Ordering::Relaxed);
        }
    }
}

struct Pending<Snapshot, Work, Output> {
    job_id: u64,
    snapshot: Snapshot,
    cancelled: Cancellation,
    phase: Phase<Work, Output>,
}

struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    pub(super) fn check(&self) -> ControlFlow<()> {
        if self.0.load(Ordering::Relaxed) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }
}

struct Completed<Snapshot, Output> {
    job_id: u64,
    snapshot: Snapshot,
    output: Output,
}

enum Failure {
    WorkerPanicked(tokio::task::JoinError),
    WorkerDropped,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WorkerPanicked(error) => write!(f, "background worker failed: {error}"),
            Self::WorkerDropped => {
                f.write_str("background worker dropped without reporting a result")
            }
        }
    }
}
