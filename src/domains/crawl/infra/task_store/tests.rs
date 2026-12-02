use std::panic::AssertUnwindSafe;
use std::time::Duration;

use futures::FutureExt as _;
use sea_orm::{ColumnTrait as _, ConnectOptions, Database, EntityTrait as _, QueryFilter as _};
use tokio::time::{sleep, timeout};

use super::*;
use crate::common::bootstrap::build_app_state;
use crate::common::config::{setup_test_database, Config};
use crate::domains::crawl::domain::model::{PageResultStatus, TaskType};
use crate::domains::crawl::infra::crawler::WorkerState;
use crate::domains::crawl::{CrawlRepo, CrawlServiceTrait, CrawlTaskRepository as _};
use crate::entities::{crawl_code_result, crawl_entity_progress, crawl_page_result};

const OWNER: &str = "runtime-test-owner";

/// Claims and recovery inspect the whole queue. Give each test a private queue,
/// copied from the migrated database, on every pool connection it uses.
struct Queue {
    db: DatabaseConnection,
    admin: DatabaseConnection,
    schema: String,
    config: Config,
}

impl Queue {
    async fn new() -> Self {
        let config = Config::from_env().expect("run with the isolated test configuration");
        let admin = setup_test_database(&config)
            .await
            .expect("isolated test database");
        let schema = format!("crawl_test_{}", uuid::Uuid::new_v4().simple());
        let setup = admin.begin().await.expect("schema transaction");
        setup
            .execute_unprepared(&format!(
                "CREATE SCHEMA {schema}; SET LOCAL search_path TO {schema}"
            ))
            .await
            .expect("new test schema");
        for table in [
            "crawl_task",
            "crawl_code_result",
            "crawl_page_result",
            "crawl_entity_progress",
        ] {
            // LIKE copies serial defaults by reference. Allocate IDs solely in
            // this schema as well, including when a test runs beside a server.
            setup
                .execute_unprepared(&format!(
                    "CREATE TABLE {table} (LIKE public.{table} INCLUDING ALL);
                 CREATE SEQUENCE {table}_test_ids OWNED BY {table}.id;
                 ALTER TABLE {table} ALTER COLUMN id SET DEFAULT nextval('{table}_test_ids');"
                ))
                .await
                .expect("copy migrated crawl table");
        }
        setup.commit().await.expect("commit isolated fixtures");
        let mut options = ConnectOptions::new(&config.database_url);
        options.set_schema_search_path(&schema).max_connections(5);
        let db = Database::connect(options)
            .await
            .expect("isolated queue pool");
        Self {
            db,
            admin,
            schema,
            config,
        }
    }

    async fn run(test: impl AsyncFnOnce(&Self)) {
        let queue = Self::new().await;
        let result = AssertUnwindSafe(test(&queue)).catch_unwind().await;
        queue.db.close().await.expect("close queue connections");
        queue
            .admin
            .execute_unprepared(&format!("DROP SCHEMA {} CASCADE", queue.schema))
            .await
            .expect("remove this test's schema");
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    async fn task(&self, status: TaskStatus) -> CrawlTask {
        CrawlRepo
            .create_task(
                &self.db,
                &TaskType::Batch,
                &status,
                OWNER,
                false,
                false,
                None,
                None,
                4,
            )
            .await
            .expect("seed task")
    }

    async fn get(&self, id: i64) -> CrawlTask {
        CrawlRepo
            .get_task_by_id(&self.db, id)
            .await
            .expect("task query")
            .expect("seeded task")
    }

    async fn claim_next(&self) -> Option<CrawlTask> {
        let mut session = self
            .db
            .get_postgres_connection_pool()
            .acquire()
            .await
            .expect("claim session");
        claim(&self.db, &mut session).await.expect("claim")
    }

    async fn wait_for_task(&self, id: i64, status: TaskStatus) -> CrawlTask {
        timeout(Duration::from_secs(30), async {
            loop {
                let task = self.get(id).await;
                if task.status == status {
                    return task;
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("worker must reach target task state")
    }
}

#[tokio::test]
async fn recovery_recounts_committed_results_seals_pages_and_keeps_the_fifo_queue() {
    async fn verify(queue: &Queue) {
        let active = queue.task(TaskStatus::Queued).await;
        let cancelling = queue.task(TaskStatus::Cancelling).await;
        let next = queue.task(TaskStatus::Queued).await;
        let last = queue.task(TaskStatus::Queued).await;
        let claimed = queue.claim_next().await.expect("oldest queue row");
        assert_eq!(claimed.id, active.id);
        assert_eq!(claimed.status, TaskStatus::Running);
        assert!(claimed.started_at.is_some());
        for (code, status) in [
            ("A", "success"),
            ("B", "partial"),
            ("C", "failed"),
            ("D", "skipped"),
        ] {
            CrawlRepo
                .create_code_result(&queue.db, active.id, code, status, None, 0, None)
                .await
                .expect("committed code result");
        }
        let finished_page = CrawlRepo
            .create_page_result(&queue.db, active.id, 1, &PageResultStatus::Success, 3, None)
            .await
            .expect("completed listing page");
        let unfinished_page = CrawlRepo
            .create_page_result(
                &queue.db,
                active.id,
                2,
                &PageResultStatus::Processing,
                1,
                None,
            )
            .await
            .expect("interrupted listing page");
        queue.db.execute(Statement::from_sql_and_values(DatabaseBackend::Postgres,
        "UPDATE crawl_task SET success_count=0, partial_count=0, fail_count=0, skip_count=0 WHERE id=$1",
        [active.id.into()])).await.expect("simulate pre-migration stale counters");
        let before = queue.get(active.id).await;

        recover(&queue.db)
            .await
            .expect("recover after worker exits");
        let recovered = queue.get(active.id).await;
        assert_eq!(recovered.status, TaskStatus::Interrupted);
        assert!(recovered.revision > before.revision);
        assert!(recovered.completed_at.is_some());
        assert_eq!(
            (
                recovered.success_count,
                recovered.partial_count,
                recovered.fail_count,
                recovered.skip_count
            ),
            (1, 1, 1, 1)
        );
        assert_eq!(queue.get(cancelling.id).await.status, TaskStatus::Cancelled);
        let old_page = crawl_page_result::Entity::find_by_id(finished_page.id)
            .one(&queue.db)
            .await
            .expect("page query")
            .expect("first page");
        assert_eq!(old_page.status, "success");
        let sealed = crawl_page_result::Entity::find_by_id(unfinished_page.id)
            .one(&queue.db)
            .await
            .expect("page query")
            .expect("second page");
        assert_eq!(sealed.status, "failed");
        assert!(sealed
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("interrupted")));
        assert_eq!(
            successful_pages(&queue.db, active.id)
                .await
                .expect("successful pages"),
            1
        );
        recover(&queue.db).await.expect("second restart");
        assert_eq!(queue.get(active.id).await.revision, recovered.revision);
        assert_eq!(queue.get(next.id).await.status, TaskStatus::Queued);
        assert_eq!(queue.claim_next().await.expect("eligible task").id, next.id);
        assert_eq!(
            queue.claim_next().await.expect("following task").id,
            last.id
        );
        assert!(queue.claim_next().await.is_none());
    }
    Queue::run(verify).await;
}

#[tokio::test]
async fn cancellation_races_completion_without_reopening_a_terminal_row() {
    async fn verify(queue: &Queue) {
        let unauthorized = queue.task(TaskStatus::Queued).await;
        assert!(matches!(
            cancel(&queue.db, "different owner", unauthorized.id).await,
            Err(AppError::NotFound(_))
        ));
        assert_eq!(queue.get(unauthorized.id).await.status, TaskStatus::Queued);
        let queued_cancel = cancel(&queue.db, OWNER, unauthorized.id)
            .await
            .expect("cancel queued");
        assert_eq!(queued_cancel.status, TaskStatus::Cancelled);
        assert_eq!(
            cancel(&queue.db, OWNER, unauthorized.id)
                .await
                .expect("repeat cancel")
                .revision,
            queued_cancel.revision
        );
        for _ in 0..6 {
            let active = queue.task(TaskStatus::Running).await;
            let (cancelled, finalized) = tokio::join!(
                cancel(&queue.db, OWNER, active.id),
                finish(&queue.db, active.id, &TaskStatus::Completed, 4, None)
            );
            let finalized = finalized.expect("running task is finalized exactly once");
            match cancelled {
                Ok(ack) => {
                    assert_eq!(ack.status, TaskStatus::Cancelling);
                    assert_eq!(finalized.status, TaskStatus::Cancelled);
                }
                Err(AppError::Conflict(_)) => {
                    assert_eq!(finalized.status, TaskStatus::Completed);
                }
                Err(error) => panic!("unexpected cancel outcome: {error}"),
            }
            assert!(finish(&queue.db, active.id, &TaskStatus::Failed, 4, None)
                .await
                .is_err());
            assert_eq!(queue.get(active.id).await.revision, finalized.revision);
        }
    }
    Queue::run(verify).await;
}

#[tokio::test]
async fn database_failure_commits_neither_a_partial_count_nor_a_half_finished_entity() {
    async fn verify(queue: &Queue) {
        let input =
            serde_json::json!({"type":"entity_auto_crawl","entity_type":"genre","entity_id":17,
        "entity_name":"fixture","link":"http://127.0.0.1/list","base_url":"http://127.0.0.1/",
        "crawl_round":3,"scope":"uncrawled"})
            .to_string();
        let task = CrawlRepo
            .create_task(
                &queue.db,
                &TaskType::EntityAutoCrawl,
                &TaskStatus::Running,
                OWNER,
                false,
                false,
                Some(&input),
                None,
                1,
            )
            .await
            .expect("seed entity crawl");
        queue.db.execute(Statement::from_sql_and_values(DatabaseBackend::Postgres,
        "INSERT INTO crawl_entity_progress(entity_type,entity_id,entity_name,last_crawled_round,last_task_id)
         VALUES ('genre',17,'fixture',3,$1)", [task.id.into()])).await.expect("seed entity owner");
        let page = CrawlRepo
            .create_page_result(
                &queue.db,
                task.id,
                1,
                &PageResultStatus::Processing,
                1,
                None,
            )
            .await
            .expect("seed active page");
        queue
            .db
            .execute_unprepared(
                "ALTER TABLE crawl_task ADD CHECK (partial_count=0),
        ADD CONSTRAINT block_final CHECK (status <> 'completed')",
            )
            .await
            .expect("install test faults");
        assert!(CrawlRepo
            .create_code_result(&queue.db, task.id, "A", "partial", None, 0, None)
            .await
            .is_err());
        let outcomes = crawl_code_result::Entity::find()
            .filter(crawl_code_result::Column::TaskId.eq(task.id))
            .all(&queue.db)
            .await
            .expect("code results");
        assert!(outcomes.is_empty());
        assert!(finish(&queue.db, task.id, &TaskStatus::Completed, 1, None)
            .await
            .is_err());
        assert_eq!(queue.get(task.id).await.revision, task.revision);
        let page_state = crawl_page_result::Entity::find_by_id(page.id)
            .one(&queue.db)
            .await
            .expect("page query")
            .expect("active page");
        assert_eq!(page_state.status, "processing");
        let before = crawl_entity_progress::Entity::find()
            .one(&queue.db)
            .await
            .expect("entity query")
            .expect("entity");
        assert_eq!(before.last_crawled_round, 3);
        assert!(before.last_crawled_at.is_none());
        queue
            .db
            .execute_unprepared("ALTER TABLE crawl_task DROP CONSTRAINT block_final")
            .await
            .expect("resume finalization");
        assert_eq!(
            finish(&queue.db, task.id, &TaskStatus::Completed, 1, None)
                .await
                .expect("finish")
                .status,
            TaskStatus::Completed
        );
        let after = crawl_entity_progress::Entity::find_by_id(before.id)
            .one(&queue.db)
            .await
            .expect("entity query")
            .expect("entity");
        assert_eq!(after.last_crawled_round, 4);
        assert!(after.last_crawled_at.is_some());
        assert!(finish(&queue.db, task.id, &TaskStatus::Completed, 1, None)
            .await
            .is_err());
        let again = crawl_entity_progress::Entity::find_by_id(after.id)
            .one(&queue.db)
            .await
            .expect("read round after duplicate completion")
            .expect("progress row");
        assert_eq!(again.last_crawled_round, after.last_crawled_round);
    }
    Queue::run(verify).await;
}

async fn wait_for_worker(service: &dyn CrawlServiceTrait, target: WorkerState) {
    timeout(Duration::from_secs(25), async {
        loop {
            if service.crawler_status().await.worker_status == target {
                break;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("worker state transition");
}

#[tokio::test]
async fn supervisor_blocks_dispatch_on_recovery_failure_then_resumes_and_joins() {
    async fn verify(queue: &Queue) {
        let interrupted = queue.task(TaskStatus::Running).await;
        let waiting = queue.task(TaskStatus::Queued).await;
        queue.db.execute_unprepared("ALTER TABLE crawl_task ADD CONSTRAINT recovery_fault CHECK (status <> 'interrupted')")
        .await.expect("install recovery fault");
        let service = build_app_state(&queue.db, queue.config.clone()).crawl_service;
        let stop = service.task_manager().lock().await.shutdown_token();
        let _stop_on_panic = stop.clone().drop_guard();
        let worker = service.clone().start_worker();
        wait_for_worker(service.as_ref(), WorkerState::Unavailable).await;
        assert_eq!(queue.get(waiting.id).await.status, TaskStatus::Queued);
        assert_eq!(queue.get(interrupted.id).await.status, TaskStatus::Running);
        assert!(service.crawler_status().await.last_error.is_some());
        let init = timeout(Duration::from_secs(12), service.initialize_crawler())
            .await
            .expect("warm-up waiter must resolve");
        assert!(init.is_err());
        assert_eq!(
            service
                .cancel_task(OWNER, waiting.id)
                .await
                .expect("cancel without a worker"),
            TaskStatus::Cancelled
        );
        let missing_input = queue.task(TaskStatus::Queued).await;
        queue
            .db
            .execute_unprepared("ALTER TABLE crawl_task DROP CONSTRAINT recovery_fault")
            .await
            .expect("restore queue");
        // A fresh explicit request is unnecessary for two consecutive startup faults.
        wait_for_worker(service.as_ref(), WorkerState::Ready).await;
        let recovered = queue
            .wait_for_task(interrupted.id, TaskStatus::Interrupted)
            .await;
        assert!(recovered.completed_at.is_some());
        let failed = queue
            .wait_for_task(missing_input.id, TaskStatus::Failed)
            .await;
        assert!(failed
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("payload")));
        assert!(!service.crawler_status().await.initialized);
        stop.cancel();
        timeout(Duration::from_secs(5), worker)
            .await
            .expect("stop idle worker")
            .expect("join worker");
        assert_eq!(
            service.crawler_status().await.worker_status,
            WorkerState::Stopping
        );
        drop(service);
    }
    Queue::run(verify).await;
}

#[tokio::test]
async fn graceful_http_shutdown_finishes_a_live_stream_on_a_still_queued_task() {
    use crate::common::jwt::Claims;
    use crate::domains::crawl::crawl_routes;
    async fn verify(queue: &Queue) {
        let task = queue.task(TaskStatus::Queued).await;
        let state = build_app_state(&queue.db, queue.config.clone());
        let stop = state
            .crawl_service
            .task_manager()
            .lock()
            .await
            .shutdown_token();
        let _stop_on_panic = stop.clone().drop_guard();
        let router = crawl_routes()
            .with_state(state)
            .layer(axum::Extension(Claims {
                sub: OWNER.to_owned(),
                ..Default::default()
            }));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("loopback");
        let addr = listener.local_addr().expect("test port");
        let shutdown = stop.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
        });
        let mut response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("loopback client")
            .get(format!("http://{addr}/tasks/{}/stream", task.id))
            .send()
            .await
            .expect("open queued stream");
        assert!(response.status().is_success());
        let snapshot = response
            .chunk()
            .await
            .expect("SSE read")
            .expect("queue snapshot");
        assert!(String::from_utf8_lossy(&snapshot).contains("queued"));
        stop.cancel();
        // Retain the client connection while awaiting graceful shutdown.
        timeout(Duration::from_secs(5), server)
            .await
            .expect("shutdown with an open queued stream")
            .expect("server join")
            .expect("server");
        assert!(response
            .chunk()
            .await
            .expect("read closed stream")
            .is_none());
        assert_eq!(queue.get(task.id).await.status, TaskStatus::Queued);
    }
    Queue::run(verify).await;
}

async fn enqueue_local_listing(service: &dyn CrawlServiceTrait, origin: &str, path: &str) -> i64 {
    let (id, status) = service
        .start_auto(
            OWNER,
            format!("{origin}/{path}"),
            1,
            false,
            false,
            true,
            Some(origin.to_owned()),
        )
        .await
        .expect("queue local listing");
    assert_eq!(status, TaskStatus::Queued);
    id
}

#[tokio::test]
#[ignore = "requires the locked Playwright modules and Chromium already installed locally"]
async fn chromium_cancels_a_stalled_local_request_then_claims_the_next_durable_task() {
    use axum::{
        body::{Body, Bytes},
        routing::get,
        Router,
    };
    use std::sync::Arc;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;
    async fn verify(queue: &Queue) {
        let entered = Arc::new(Notify::new());
        let disconnected = CancellationToken::new();
        let started = entered.clone();
        let closed = disconnected.clone();
        let app = Router::new()
            .route("/held/page/1", get(move || {
                let entered = started.clone();
                let disconnected = closed.clone();
                async move {
                    Body::from_stream(async_stream::stream! {
                        let _notify_on_close = disconnected.drop_guard();
                        entered.notify_one();
                        yield Ok::<_, std::io::Error>(Bytes::from_static(b"<html>"));
                        futures::future::pending::<()>().await;
                    })
                }
            }))
            .route("/next/page/1", get(|| async {
                axum::response::Html("<html><head><title>Local</title></head><body><div id='waterfall' class='masonry'></div></body></html>")
            }));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("loopback fixture");
        let origin = format!("http://{}", listener.local_addr().expect("fixture port"));
        let site_shutdown = CancellationToken::new();
        let site_guard = site_shutdown.clone().drop_guard();
        let site = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(site_shutdown.cancelled_owned())
                .await
        });
        let service = build_app_state(&queue.db, queue.config.clone()).crawl_service;
        let held = enqueue_local_listing(service.as_ref(), &origin, "held").await;
        let next = enqueue_local_listing(service.as_ref(), &origin, "next").await;
        let stop = service.task_manager().lock().await.shutdown_token();
        let _stop_on_panic = stop.clone().drop_guard();
        let worker = service.clone().start_worker();
        timeout(Duration::from_secs(30), entered.notified())
            .await
            .expect("first browser request reached localhost");
        assert_eq!(service.crawler_status().await.current_task_id, Some(held));
        assert_eq!(queue.get(next).await.status, TaskStatus::Queued);
        assert_eq!(
            service
                .cancel_task(OWNER, held)
                .await
                .expect("durable cancellation"),
            TaskStatus::Cancelling
        );
        timeout(Duration::from_secs(10), disconnected.cancelled())
            .await
            .expect("Chromium closed the stalled HTTP connection");
        let cancelled = queue.wait_for_task(held, TaskStatus::Cancelled).await;
        assert_eq!(cancelled.fail_count, 0);
        let completed = queue.wait_for_task(next, TaskStatus::Completed).await;
        assert_eq!(
            successful_pages(&queue.db, next)
                .await
                .expect("next task pages"),
            1
        );
        assert_eq!(completed.fail_count, 0);
        stop.cancel();
        timeout(Duration::from_secs(10), worker)
            .await
            .expect("stop browser worker")
            .expect("join worker");
        drop(site_guard);
        timeout(Duration::from_secs(5), site)
            .await
            .expect("stop local fixture")
            .expect("join fixture")
            .expect("fixture");
    }
    Queue::run(verify).await;
}
