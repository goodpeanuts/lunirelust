use crate::domains::crawl::dto::task_dto::SseEvent;
use serde::Serialize;
use std::sync::Arc;
use tokio::sync::{broadcast, oneshot, Notify};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkerState {
    Recovering,
    Ready,
    Unavailable,
    Stopping,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BrowserState {
    Cold,
    Starting,
    Ready,
    Unavailable,
}

#[derive(Debug, Clone, Serialize)]
pub struct CrawlerStatus {
    pub initialized: bool,
    pub idle: bool,
    pub worker_status: WorkerState,
    pub browser_status: BrowserState,
    pub current_task_id: Option<i64>,
    pub last_error: Option<String>,
}

/// Process-local handles. Waiting tasks and cancellation intent live in `PostgreSQL`.
pub struct CrawlTaskManager {
    active: Option<(i64, CancellationToken)>,
    broadcast_tx: broadcast::Sender<SseEvent>,
    pub(super) wake: Arc<Notify>,
    pub(crate) shutdown: CancellationToken,
    worker: WorkerState,
    browser: BrowserState,
    error: Option<String>,
    warmup: Vec<oneshot::Sender<Result<(), String>>>,
}

impl CrawlTaskManager {
    pub fn new(broadcast_tx: broadcast::Sender<SseEvent>) -> Self {
        Self {
            active: None,
            broadcast_tx,
            wake: Arc::new(Notify::new()),
            shutdown: CancellationToken::new(),
            worker: WorkerState::Recovering,
            browser: BrowserState::Cold,
            error: None,
            warmup: Vec::new(),
        }
    }

    /// Shared with open HTTP streams and the worker for graceful application shutdown.
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }
    pub fn broadcast_tx(&self) -> &broadcast::Sender<SseEvent> {
        &self.broadcast_tx
    }
    pub fn emit_event(&self, event: SseEvent) {
        drop(self.broadcast_tx.send(event));
    }
    pub(super) fn notify(&self) {
        self.wake.notify_one();
    }
    pub(super) fn signal_cancel(&self, id: i64) {
        if let Some((active, token)) = &self.active {
            if *active == id {
                token.cancel();
            }
        }
    }
    pub(super) fn begin(&mut self, id: i64) -> CancellationToken {
        let token = self.shutdown.child_token();
        self.active = Some((id, token.clone()));
        token
    }
    pub(super) fn release(&mut self) {
        self.active = None;
    }
    pub(super) fn status(&self) -> CrawlerStatus {
        CrawlerStatus {
            initialized: self.browser == BrowserState::Ready,
            idle: self.active.is_none(),
            worker_status: self.worker,
            browser_status: self.browser,
            current_task_id: self.active.as_ref().map(|(id, _)| *id),
            last_error: self.error.clone(),
        }
    }
    pub(super) fn worker_state(&mut self, state: WorkerState, error: Option<String>) {
        self.worker = state;
        self.error = error;
        if self.worker == WorkerState::Unavailable {
            self.release();
            self.browser = BrowserState::Unavailable;
            self.finish_warmup(&Err(self
                .error
                .clone()
                .unwrap_or_else(|| "Worker unavailable".to_owned())));
        }
    }
    pub(super) fn browser_state(&mut self, state: BrowserState) {
        self.browser = state;
    }
    pub(super) fn wants_warmup(&self) -> bool {
        self.warmup.iter().any(|request| !request.is_closed())
    }
    pub(super) fn request_warmup(&mut self) -> oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = oneshot::channel();
        self.warmup.retain(|request| !request.is_closed());
        self.warmup.push(tx);
        self.notify();
        rx
    }
    pub(super) fn finish_warmup(&mut self, result: &Result<(), String>) {
        self.browser = if result.is_ok() {
            BrowserState::Ready
        } else {
            BrowserState::Unavailable
        };
        self.error = result.as_ref().err().cloned();
        for request in self.warmup.drain(..) {
            drop(request.send(result.clone()));
        }
    }
}
