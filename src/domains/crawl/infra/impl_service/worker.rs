use std::{panic::AssertUnwindSafe, sync::Arc, time::Duration};

use futures::FutureExt as _;
use luneth::crawl::WebCrawler;
use sea_orm::{sqlx, DbErr};
use tokio::sync::Notify;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use super::{CrawlService, TaskOutcome};
use crate::domains::crawl::domain::model::{CrawlTask, TaskStatus};
use crate::domains::crawl::dto::task_dto::SseEvent;
use crate::domains::crawl::infra::crawler::{BrowserState, WorkerState};
use crate::domains::crawl::infra::{luneth_crawler::LunethCrawler, task_store};

const IDLE_RELEASE: Duration = Duration::from_secs(120);
const QUEUE_CHECK: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
enum WorkerError {
    #[error("{0}")]
    Database(#[from] DbErr),
    #[error("{0}")]
    Browser(String),
    #[error("{0}")]
    Runtime(String),
}

impl CrawlService {
    pub(super) async fn supervise(self: Arc<Self>, stop: CancellationToken) {
        let wake = self.task_manager.lock().await.wake.clone();
        let mut failures = 0u32;
        let mut verify_browser = false;
        while !stop.is_cancelled() {
            let service = self.clone();
            let signal = stop.clone();
            let notify = wake.clone();
            let since = Instant::now();
            self.task_manager
                .lock()
                .await
                .worker_state(WorkerState::Recovering, None);
            let run = tokio::task::spawn_blocking(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| WorkerError::Runtime(error.to_string()))?;
                tokio::task::LocalSet::new()
                    .block_on(&rt, service.work(&signal, &notify, verify_browser))
            })
            .await;
            if stop.is_cancelled() {
                break;
            }
            let error = match run {
                Ok(Err(error)) => error,
                Ok(Ok(())) => WorkerError::Runtime("Worker exited before shutdown".to_owned()),
                Err(error) => WorkerError::Runtime(error.to_string()),
            };
            verify_browser = matches!(error, WorkerError::Browser(_));
            tracing::error!(%error, "Crawler dispatch suspended");
            self.task_manager
                .lock()
                .await
                .worker_state(WorkerState::Unavailable, Some(error.to_string()));
            if since.elapsed() >= IDLE_RELEASE {
                failures = 0;
            }
            failures += 1;
            if failures >= 3 {
                loop {
                    tokio::select! {
                        () = stop.cancelled() => break,
                        () = wake.notified() => if self.task_manager.lock().await.wants_warmup() { break; },
                    }
                }
                failures = 0;
            } else {
                tokio::select! {
                    () = stop.cancelled() => break,
                    () = tokio::time::sleep(Duration::from_secs(u64::from(failures) * 2)) => {}
                }
            }
        }
        let mut manager = self.task_manager.lock().await;
        manager.release();
        manager.finish_warmup(&Err("Worker stopped".to_owned()));
        manager.browser_state(BrowserState::Cold);
        manager.worker_state(WorkerState::Stopping, None);
    }

    async fn work(
        &self,
        stop: &CancellationToken,
        wake: &Notify,
        verify_browser: bool,
    ) -> Result<(), WorkerError> {
        // Dropping the detached PostgreSQL session releases ownership even on process death.
        let mut lease = self
            .db
            .get_postgres_connection_pool()
            .acquire()
            .await
            .map_err(task_store::query_error)?
            .detach();
        if !sqlx::query_scalar::<_, bool>(
            "SELECT pg_try_advisory_lock(hashtext('lunirelust_crawl_worker')::bigint)",
        )
        .fetch_one(&mut lease)
        .await
        .map_err(task_store::query_error)?
        {
            return Err(WorkerError::Runtime(
                "Another crawler worker owns this database".to_owned(),
            ));
        }
        task_store::recover(&self.db).await?;
        let crawler = LunethCrawler::with_manager(
            WebCrawler::new().map_err(browser_error)?,
            self.task_manager.clone(),
        );
        self.task_manager
            .lock()
            .await
            .browser_state(BrowserState::Cold);
        let dispatch =
            AssertUnwindSafe(self.dispatch(stop, wake, &mut lease, &crawler, verify_browser))
                .catch_unwind()
                .await;
        // Explicitly join the owned browser on every exit before dropping its local runtime.
        let cleanup = crawler.close().await.map_err(browser_error);
        dispatch.map_err(|panic| {
            let cause = panic
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            WorkerError::Runtime(format!("Crawler dispatch panicked: {cause}"))
        })??;
        cleanup
    }

    async fn dispatch(
        &self,
        stop: &CancellationToken,
        wake: &Notify,
        lease: &mut sqlx::PgConnection,
        crawler: &LunethCrawler,
        verify_browser: bool,
    ) -> Result<(), WorkerError> {
        let mut last_work = Instant::now();
        if verify_browser {
            crawler.bind_task(stop.child_token());
            crawler.ensure_started().await.map_err(browser_error)?;
        }
        self.task_manager
            .lock()
            .await
            .worker_state(WorkerState::Ready, None);
        while !stop.is_cancelled() {
            // Claim on the session that owns the advisory lock. A lost connection
            // cannot take another job while its successor recovers the queue.
            if self.task_manager.lock().await.wants_warmup() {
                crawler.bind_task(stop.child_token());
                crawler.ensure_started().await.map_err(browser_error)?;
                last_work = Instant::now();
            }
            if let Some(task) = task_store::claim(&self.db, lease).await? {
                let token = self.task_manager.lock().await.begin(task.id);
                crawler.bind_task(token.clone());
                let result = self.run_task(&task, crawler, &token, stop, lease).await;
                self.task_manager.lock().await.release();
                result?;
                last_work = Instant::now();
                continue;
            }
            if last_work.elapsed() >= IDLE_RELEASE && crawler.is_started() {
                crawler.close().await.map_err(browser_error)?;
            }
            self.task_manager
                .lock()
                .await
                .browser_state(crawler.browser_state());
            tokio::select! {
                () = stop.cancelled() => break,
                () = wake.notified() => {},
                () = tokio::time::sleep(QUEUE_CHECK) => {}
            }
        }
        Ok(())
    }

    async fn run_task(
        &self,
        task: &CrawlTask,
        crawler: &LunethCrawler,
        token: &CancellationToken,
        stop: &CancellationToken,
        lease: &mut sqlx::PgConnection,
    ) -> Result<(), WorkerError> {
        let mut watch = tokio::time::interval(Duration::from_secs(2));
        watch.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let operation = self.execute_input(task, crawler, token.clone());
        tokio::pin!(operation);
        let mut lost = None;
        let mut first = true;
        let mut outcome = loop {
            tokio::select! {
                biased;
                _ = watch.tick(), if !token.is_cancelled() => {
                    let status = sqlx::query_scalar::<_, String>("SELECT status FROM crawl_task WHERE id=$1")
                        .bind(task.id).fetch_optional(&mut *lease).await;
                    match status {
                        Ok(Some(state)) if state == "running" => {
                            if first { self.task_manager.lock().await.emit_event(SseEvent::snapshot(task, 0)); }
                        }
                        Ok(Some(state)) if state == "cancelling" => token.cancel(),
                        Err(error) => { lost = Some(task_store::query_error(error)); token.cancel(); }
                        Ok(_) => { lost = Some(DbErr::Custom("Task ownership changed".to_owned())); token.cancel(); }
                    }
                    first = false;
                },
                result = &mut operation => break result?,
            }
        };
        if let Some(error) = lost {
            return Err(error.into());
        }
        let start_error = crawler.take_start_error();
        if start_error.is_some()
            || token.is_cancelled()
            || (crawler.is_started() && !crawler.is_ready())
        {
            crawler.close().await.map_err(browser_error)?;
            self.task_manager
                .lock()
                .await
                .browser_state(BrowserState::Cold);
        }
        if stop.is_cancelled() {
            outcome.status = TaskStatus::Interrupted;
            outcome.error = Some("Worker shutting down".to_owned());
        } else if let Some(error) = &start_error {
            outcome = TaskOutcome::failed(outcome.total, error);
        }
        let stored = task_store::finish(
            &self.db,
            task.id,
            &outcome.status,
            outcome.total,
            outcome.error.as_deref(),
        )
        .await?;
        let pages = task_store::successful_pages(&self.db, task.id).await?;
        self.task_manager
            .lock()
            .await
            .emit_event(SseEvent::snapshot(&stored, pages));
        if let Some(error) = start_error {
            return Err(WorkerError::Browser(error));
        }
        Ok(())
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "map_err passes the owned failure"
)]
fn browser_error(error: luneth::crawl::CrawlError) -> WorkerError {
    WorkerError::Browser(error.to_string())
}
