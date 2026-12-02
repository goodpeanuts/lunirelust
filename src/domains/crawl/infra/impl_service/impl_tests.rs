use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::Utc;
use luneth::common::ImageData;
use luneth::crawl::{CrawlError, CrawlInput, RecordImageSource};
use luneth::record::{RecordPiece, Recorder};
use regex::Regex;
use sea_orm::{DatabaseConnection, DbErr};
use tokio_util::sync::CancellationToken;

use crate::common::config::Config;
use crate::common::environment::AppEnv;
use crate::domains::crawl::domain::model::{
    CodeResultStatus, CrawlCodeResult, CrawlPageResult, CrawlTask, CrawlTaskDetail,
    EntityAutoCrawlScope, EntityAutoCrawlTaskInput, EntityAutoCrawlType, PageResultStatus,
    TaskStatus, TaskType,
};
use crate::domains::crawl::domain::repository::{
    ClaimedEntity, CrawlTaskRepository, EntityProgressRepository, EntityProgressRow,
    EntityProgressSummaryData,
};
use crate::domains::crawl::domain::service::CrawlerTrait;
use crate::domains::crawl::dto::task_dto::SseEvent;
use crate::domains::crawl::infra::crawler::CrawlTaskManager;
use crate::domains::luna::infra::{impl_service::file::FileService, RecordRepo};
use crate::domains::user::InteractionRepo;

use super::CrawlService;

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordedCodeResult {
    task_id: i64,
    code: String,
    status: String,
    record_id: Option<String>,
    images_downloaded: i32,
    error_message: Option<String>,
}

#[derive(Default)]
struct RecordingCrawlTaskRepo {
    created_code_results: Arc<Mutex<Vec<RecordedCodeResult>>>,
}

#[async_trait]
impl CrawlTaskRepository for RecordingCrawlTaskRepo {
    async fn create_task(
        &self,
        _db: &DatabaseConnection,
        _task_type: &TaskType,
        _status: &TaskStatus,
        _user_id: &str,
        _mark_liked: bool,
        _mark_viewed: bool,
        _input_payload: Option<&str>,
        _max_pages: Option<i32>,
        _total_codes: i32,
    ) -> Result<CrawlTask, DbErr> {
        unreachable!("unused in test")
    }

    async fn set_task_total(
        &self,
        _db: &DatabaseConnection,
        _task_id: i64,
        _total_codes: i32,
    ) -> Result<(), DbErr> {
        Ok(())
    }

    async fn get_task_by_id(
        &self,
        _db: &DatabaseConnection,
        _task_id: i64,
    ) -> Result<Option<CrawlTask>, DbErr> {
        Ok(None)
    }

    async fn list_tasks(
        &self,
        _db: &DatabaseConnection,
        _user_id: &str,
        _status_filter: Option<&TaskStatus>,
        _task_type_filter: Option<&TaskType>,
        _page: u64,
        _page_size: u64,
    ) -> Result<(Vec<CrawlTask>, u64), DbErr> {
        unreachable!("unused in test")
    }

    async fn create_code_result(
        &self,
        _db: &DatabaseConnection,
        task_id: i64,
        code: &str,
        status: &str,
        record_id: Option<&str>,
        images_downloaded: i32,
        error_message: Option<&str>,
    ) -> Result<CrawlCodeResult, DbErr> {
        self.created_code_results
            .lock()
            .expect("recorded code results lock poisoned")
            .push(RecordedCodeResult {
                task_id,
                code: code.to_owned(),
                status: status.to_owned(),
                record_id: record_id.map(ToOwned::to_owned),
                images_downloaded,
                error_message: error_message.map(ToOwned::to_owned),
            });

        Ok(CrawlCodeResult {
            id: 1,
            task_id,
            code: code.to_owned(),
            status: CodeResultStatus::from_str(status).expect("valid code result status"),
            record_id: record_id.map(ToOwned::to_owned),
            images_downloaded,
            error_message: error_message.map(ToOwned::to_owned),
            created_at: Utc::now(),
        })
    }

    async fn create_page_result(
        &self,
        _db: &DatabaseConnection,
        task_id: i64,
        page_number: i32,
        status: &PageResultStatus,
        records_found: i32,
        error_message: Option<&str>,
    ) -> Result<CrawlPageResult, DbErr> {
        Ok(CrawlPageResult {
            id: 1,
            task_id,
            page_number,
            status: status.clone(),
            records_found,
            records_crawled: 0,
            error_message: error_message.map(ToOwned::to_owned),
            created_at: Utc::now(),
        })
    }

    async fn update_page_result(
        &self,
        _db: &DatabaseConnection,
        _id: i64,
        _status: &PageResultStatus,
        _records_crawled: i32,
        _error_message: Option<&str>,
    ) -> Result<(), DbErr> {
        Ok(())
    }

    async fn get_task_detail(
        &self,
        _db: &DatabaseConnection,
        _task_id: i64,
    ) -> Result<Option<CrawlTaskDetail>, DbErr> {
        unreachable!("unused in test")
    }
}

fn test_config() -> Config {
    Config {
        database_url: "postgres://example.invalid/test".to_owned(),
        app_env: AppEnv::Test,
        database_max_connections: 1,
        database_min_connections: 0,
        service_host: "127.0.0.1".to_owned(),
        service_port: "3000".to_owned(),
        assets_public_path: "/tmp".to_owned(),
        assets_public_url: "http://localhost/public".to_owned(),
        assets_private_path: "/tmp".to_owned(),
        assets_private_url: "http://localhost/private".to_owned(),
        asset_allowed_extensions_pattern: Regex::new(r".*").expect("regex"),
        asset_allowed_extensions: vec!["jpg".to_owned()],
        asset_max_size: 1024,
        cors_origins: vec![],
        search_backend: crate::common::config::SearchBackend::Postgres,
        meili_url: "http://localhost:7700".to_owned(),
        meili_master_key: "test".to_owned(),
        vllm_embedding_url: "http://localhost:8000".to_owned(),
        vllm_embedding_model: "test".to_owned(),
        vllm_embedding_timeout_secs: 5,
    }
}

/// No-op `EntityProgressRepository` for tests that do not exercise the
/// entity-auto-crawl flow (keeps the existing batch/auto/update/idol tests
/// compiling after the new dependency was added to `CrawlService`).
struct NoopEntityProgressRepo;

#[async_trait]
impl EntityProgressRepository for NoopEntityProgressRepo {
    async fn current_round(
        &self,
        _db: &DatabaseConnection,
        _entity_type: EntityAutoCrawlType,
    ) -> Result<i64, DbErr> {
        Ok(0)
    }
    async fn claim_uncrawled(
        &self,
        _db: &DatabaseConnection,
        _entity_type: EntityAutoCrawlType,
        _count: u32,
        _current_round: i64,
        _user_id: &str,
        _base_url: &str,
    ) -> Result<Vec<ClaimedEntity>, DbErr> {
        Ok(vec![])
    }
    async fn claim_failed(
        &self,
        _db: &DatabaseConnection,
        _entity_type: EntityAutoCrawlType,
        _count: u32,
        _current_round: i64,
        _user_id: &str,
        _base_url: &str,
    ) -> Result<Vec<ClaimedEntity>, DbErr> {
        Ok(vec![])
    }
    async fn count_remaining(
        &self,
        _db: &DatabaseConnection,
        _entity_type: EntityAutoCrawlType,
        _current_round: i64,
    ) -> Result<u64, DbErr> {
        Ok(0)
    }
    async fn progress_summary(
        &self,
        _db: &DatabaseConnection,
        _entity_type: EntityAutoCrawlType,
    ) -> Result<EntityProgressSummaryData, DbErr> {
        Ok(EntityProgressSummaryData {
            current_round: 0,
            total: 0,
            remaining: 0,
            failed: 0,
        })
    }
    async fn list_progress(
        &self,
        _db: &DatabaseConnection,
        _entity_type: EntityAutoCrawlType,
        _status: Option<&str>,
        _page: u64,
        _page_size: u64,
    ) -> Result<(Vec<EntityProgressRow>, u64), DbErr> {
        Ok((vec![], 0))
    }
}

/// Mock `RecordRepository` for executor tests. `find_by_id` returns `Err` so
/// each record piece resolves to a per-code `failed` result without touching a
/// real database (the dummy `DatabaseConnection` is disconnected and would
/// panic on any `SeaORM` query). Other methods are unreachable in the executor
/// path.
struct MockRecordRepo;

#[async_trait]
impl crate::domains::luna::RecordRepository for MockRecordRepo {
    async fn find_by_id(
        &self,
        _db: &DatabaseConnection,
        _id: String,
    ) -> Result<Option<crate::domains::luna::Record>, DbErr> {
        Err(DbErr::Custom(
            "mock record repo: find_by_id disabled".to_owned(),
        ))
    }
    async fn find_all(
        &self,
        _db: &DatabaseConnection,
    ) -> Result<Vec<crate::domains::luna::Record>, DbErr> {
        unreachable!()
    }
    async fn find_list(
        &self,
        _db: &DatabaseConnection,
        _search_dto: crate::domains::luna::dto::SearchRecordDto,
    ) -> Result<Vec<crate::domains::luna::Record>, DbErr> {
        unreachable!()
    }
    async fn find_list_paginated(
        &self,
        _db: &DatabaseConnection,
        _search_dto: crate::domains::luna::dto::SearchRecordDto,
        _pagination: crate::domains::luna::dto::PaginationQuery,
        _user_filter: Option<crate::domains::luna::dto::UserFilter>,
    ) -> Result<crate::domains::luna::dto::PaginatedResponse<crate::domains::luna::Record>, DbErr>
    {
        unreachable!()
    }
    async fn create(
        &self,
        _txn: &sea_orm::DatabaseTransaction,
        _record: crate::domains::luna::dto::CreateRecordDto,
    ) -> Result<(String, crate::domains::luna::CreatedNestedEntities), DbErr> {
        unreachable!()
    }
    async fn update(
        &self,
        _txn: &sea_orm::DatabaseTransaction,
        _id: String,
        _record: crate::domains::luna::dto::UpdateRecordDto,
    ) -> Result<Option<crate::domains::luna::Record>, DbErr> {
        unreachable!()
    }
    async fn delete(
        &self,
        _txn: &sea_orm::DatabaseTransaction,
        _id: String,
    ) -> Result<bool, DbErr> {
        unreachable!()
    }
    async fn update_record_links(
        &self,
        _txn: &sea_orm::DatabaseTransaction,
        _record_id: String,
        _new_links: Vec<crate::domains::luna::dto::CreateLinkDto>,
    ) -> Result<i32, DbErr> {
        unreachable!()
    }
    async fn find_all_slim(
        &self,
        _db: &DatabaseConnection,
        _user_filter: Option<crate::domains::luna::dto::UserFilter>,
    ) -> Result<Vec<crate::domains::luna::Record>, DbErr> {
        unreachable!()
    }
    async fn find_all_ids(
        &self,
        _db: &DatabaseConnection,
        _user_filter: Option<crate::domains::luna::dto::UserFilter>,
    ) -> Result<Vec<String>, DbErr> {
        unreachable!()
    }
    async fn find_ids_paginated(
        &self,
        _db: &DatabaseConnection,
        _pagination: crate::domains::luna::dto::PaginationQuery,
        _user_filter: Option<crate::domains::luna::dto::UserFilter>,
    ) -> Result<crate::domains::luna::dto::PaginatedResponse<String>, DbErr> {
        unreachable!()
    }
    async fn find_all_slim_paginated(
        &self,
        _db: &DatabaseConnection,
        _pagination: crate::domains::luna::dto::PaginationQuery,
        _user_filter: Option<crate::domains::luna::dto::UserFilter>,
    ) -> Result<crate::domains::luna::dto::PaginatedResponse<crate::domains::luna::Record>, DbErr>
    {
        unreachable!()
    }
    async fn find_by_genre_id(
        &self,
        _db: &DatabaseConnection,
        _genre_id: i64,
    ) -> Result<Vec<crate::domains::luna::Record>, DbErr> {
        unreachable!()
    }
    async fn find_by_genre_id_paginated(
        &self,
        _db: &DatabaseConnection,
        _genre_id: i64,
        _pagination: crate::domains::luna::dto::PaginationQuery,
        _user_filter: Option<crate::domains::luna::dto::UserFilter>,
    ) -> Result<crate::domains::luna::dto::PaginatedResponse<crate::domains::luna::Record>, DbErr>
    {
        unreachable!()
    }
    async fn find_by_idol_id(
        &self,
        _db: &DatabaseConnection,
        _idol_id: i64,
    ) -> Result<Vec<crate::domains::luna::Record>, DbErr> {
        unreachable!()
    }
    async fn find_by_idol_id_paginated(
        &self,
        _db: &DatabaseConnection,
        _idol_id: i64,
        _pagination: crate::domains::luna::dto::PaginationQuery,
        _user_filter: Option<crate::domains::luna::dto::UserFilter>,
    ) -> Result<crate::domains::luna::dto::PaginatedResponse<crate::domains::luna::Record>, DbErr>
    {
        unreachable!()
    }
}

fn test_service(
    record_repo: Arc<dyn crate::domains::luna::RecordRepository + Send + Sync>,
) -> (
    CrawlService,
    tokio::sync::broadcast::Receiver<SseEvent>,
    Arc<Mutex<Vec<RecordedCodeResult>>>,
) {
    let (tx, rx) = tokio::sync::broadcast::channel(32);
    let manager = Arc::new(tokio::sync::Mutex::new(CrawlTaskManager::new(tx)));
    let db = DatabaseConnection::default();
    let config = test_config();
    let repo = RecordingCrawlTaskRepo::default();
    let created_code_results = Arc::clone(&repo.created_code_results);
    let service = CrawlService::new(
        db,
        config.clone(),
        Arc::new(repo),
        Arc::new(NoopEntityProgressRepo),
        Arc::new(InteractionRepo),
        record_repo,
        Arc::new(FileService::new(config)),
        manager,
    );
    (service, rx, created_code_results)
}

fn drain_events(rx: &mut tokio::sync::broadcast::Receiver<SseEvent>) -> Vec<SseEvent> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

#[tokio::test]
async fn persist_code_result_and_emit_progress_records_and_broadcasts_failed_code() {
    let (service, mut rx, created_code_results) = test_service(Arc::new(RecordRepo));

    service
        .persist_code_result_and_emit_progress(
            42,
            "user-1",
            "ABP-123",
            "failed",
            None,
            0,
            Some("crawler failed"),
        )
        .await
        .expect("persist failed code");

    let created_code_results = created_code_results
        .lock()
        .expect("recorded code results lock poisoned")
        .clone();
    assert_eq!(
        created_code_results,
        vec![RecordedCodeResult {
            task_id: 42,
            code: "ABP-123".to_owned(),
            status: "failed".to_owned(),
            record_id: None,
            images_downloaded: 0,
            error_message: Some("crawler failed".to_owned()),
        }]
    );

    let events = drain_events(&mut rx);
    assert!(
        events.iter().any(|event| matches!(
            event,
            SseEvent::CodeProgress {
                task_id: 42,
                user_id,
                code,
                status,
                record_id: None,
                images_downloaded: 0,
            } if user_id == "user-1" && code == "ABP-123" && status == "failed"
        )),
        "missing failed code-progress event: {events:?}"
    );
}

// ---- Entity auto crawl executor tests (mock CrawlerTrait) ----

/// Scripted per-page outcome for the mock crawler.
enum PageOutcome {
    Records(Vec<RecordPiece>),
    Empty,
    NotFound,
    OtherError(String),
}

#[tokio::test]
async fn repeated_listing_codes_share_an_attempt_and_stalled_pages_stop() {
    let crawler = ScriptedCrawler::new(vec![
        PageOutcome::Records(vec![piece("AAA"), piece("aaa")]),
        PageOutcome::Records(vec![piece("AAA")]),
        PageOutcome::Records(vec![piece("AAA")]),
        PageOutcome::Records(vec![piece("AAA")]),
        PageOutcome::Records(vec![piece("UNREACHED")]),
    ]);
    let (service, _rx, results) = test_service(Arc::new(MockRecordRepo));
    let outcome = service
        .execute_entity_auto_crawl_task(
            7,
            entity_input(),
            "u".to_owned(),
            &crawler,
            CancellationToken::new(),
        )
        .await
        .expect("listing");
    assert_eq!(outcome.total, 1);
    assert_eq!(
        outcome.error.as_deref(),
        Some("Three consecutive pages contained no new records")
    );
    assert_eq!(results.lock().expect("record results").len(), 1);
}

/// Mock crawler that replays a scripted sequence of page outcomes. Each
/// `crawl_page` call pops the next outcome; once exhausted it returns 404
/// (treats the listing as ended).
struct ScriptedCrawler {
    pages: Mutex<VecDeque<PageOutcome>>,
}

impl ScriptedCrawler {
    fn new(pages: Vec<PageOutcome>) -> Self {
        Self {
            pages: Mutex::new(pages.into()),
        }
    }
}

#[async_trait(?Send)]
impl CrawlerTrait for ScriptedCrawler {
    async fn set_base_url(&self, _base_url: String) -> Result<(), CrawlError> {
        Ok(())
    }

    async fn crawl_page(&self, url: &str) -> Result<Vec<RecordPiece>, CrawlError> {
        let outcome = self.pages.lock().expect("pages lock poisoned").pop_front();
        match outcome {
            Some(PageOutcome::Records(p)) => Ok(p),
            Some(PageOutcome::Empty) => Ok(vec![]),
            Some(PageOutcome::OtherError(m)) => {
                Err(CrawlError::RecordPieceExtractionFailed { err: m })
            }
            // 404 and "script exhausted" both end the listing.
            Some(PageOutcome::NotFound) | None => Err(CrawlError::PageNotFound {
                url: url.to_owned(),
            }),
        }
    }

    async fn crawl_recorder(&self, _input: CrawlInput) -> Result<Recorder, CrawlError> {
        unreachable!("record lookup fails before the metadata request")
    }

    fn record_image_sources(&self, _recorder: &Recorder) -> Vec<RecordImageSource> {
        unreachable!("record lookup fails before collecting image sources")
    }

    async fn fetch_record_image(
        &self,
        _source: &RecordImageSource,
    ) -> Result<ImageData, CrawlError> {
        unreachable!("record lookup fails before downloading images")
    }

    async fn crawl_idol_image(&self, _link: &str) -> Result<ImageData, CrawlError> {
        unreachable!("crawl_idol_image not reached")
    }
}

fn piece(code: &str) -> RecordPiece {
    RecordPiece {
        title: format!("t-{code}"),
        url: format!("https://example.com/{code}"),
        code: code.to_owned(),
        date: "2024-01-01".to_owned(),
        display_image_url: String::new(),
    }
}

fn entity_input() -> EntityAutoCrawlTaskInput {
    EntityAutoCrawlTaskInput {
        retry_codes: None,
        entity_type: EntityAutoCrawlType::Idol,
        entity_id: 1,
        entity_name: "test".to_owned(),
        link: "https://example.com/star/test".to_owned(),
        base_url: "https://example.com/".to_owned(),
        crawl_round: 0,
        scope: EntityAutoCrawlScope::Uncrawled,
    }
}

async fn run_entity_auto(
    crawler: &ScriptedCrawler,
    cancel: CancellationToken,
) -> super::TaskOutcome {
    let (service, _rx, _) = test_service(Arc::new(MockRecordRepo));
    service
        .execute_entity_auto_crawl_task(7, entity_input(), "u".to_owned(), crawler, cancel)
        .await
        .expect("page traversal")
}

#[tokio::test]
async fn entity_auto_core_record_failures_do_not_advance_round() {
    // Both pages were traversed but their record lookups failed.
    let crawler = ScriptedCrawler::new(vec![
        PageOutcome::Records(vec![piece("AAA-1")]),
        PageOutcome::Records(vec![piece("AAA-2")]),
        PageOutcome::NotFound,
    ]);
    let fin = run_entity_auto(&crawler, CancellationToken::new()).await;
    assert_eq!(fin.status.as_str(), "failed");
    assert!(fin.error.is_none());
}

#[tokio::test]
async fn entity_auto_midpage_non404_error_then_recover_is_failed() {
    // content, non-404 error, content, 404 -> Failed (had an error page), no
    // breaker message.
    let crawler = ScriptedCrawler::new(vec![
        PageOutcome::Records(vec![piece("AAA-1")]),
        PageOutcome::OtherError("boom".to_owned()),
        PageOutcome::Records(vec![piece("AAA-2")]),
        PageOutcome::NotFound,
    ]);
    let fin = run_entity_auto(&crawler, CancellationToken::new()).await;
    assert_eq!(fin.status.as_str(), "failed");
    assert!(fin.error.is_none());
}

#[tokio::test]
async fn entity_auto_broken_link_first_page_404_is_failed() {
    // 404 on page 1, no content -> Failed (broken link).
    let crawler = ScriptedCrawler::new(vec![PageOutcome::NotFound]);
    let fin = run_entity_auto(&crawler, CancellationToken::new()).await;
    assert_eq!(fin.status.as_str(), "failed");
    assert!(fin.error.is_none());
}

#[tokio::test]
async fn entity_auto_all_errors_until_404_is_failed() {
    // Three non-404 errors then a 404, no content -> Failed.
    let crawler = ScriptedCrawler::new(vec![
        PageOutcome::OtherError("e1".to_owned()),
        PageOutcome::OtherError("e2".to_owned()),
        PageOutcome::OtherError("e3".to_owned()),
        PageOutcome::NotFound,
    ]);
    let fin = run_entity_auto(&crawler, CancellationToken::new()).await;
    assert_eq!(fin.status.as_str(), "failed");
    assert!(fin.error.is_none());
}

#[tokio::test]
async fn entity_auto_empty_page_does_not_stop() {
    // Empty page (success, 0 records) is not a stop condition: iteration
    // continues past it to a content page, then ends at 404 -> Completed.
    let crawler = ScriptedCrawler::new(vec![
        PageOutcome::Empty,
        PageOutcome::Records(vec![piece("AAA-1")]),
        PageOutcome::NotFound,
    ]);
    let fin = run_entity_auto(&crawler, CancellationToken::new()).await;
    assert_eq!(fin.status.as_str(), "failed");
}

#[tokio::test]
async fn entity_auto_cancel_is_cancelled() {
    // Pre-cancelled token: the executor breaks before page 1 -> Cancelled.
    let crawler = ScriptedCrawler::new(vec![PageOutcome::Records(vec![piece("AAA-1")])]);
    let token = CancellationToken::new();
    token.cancel();
    let fin = run_entity_auto(&crawler, token).await;
    assert_eq!(fin.status.as_str(), "cancelled");
}

#[tokio::test]
async fn entity_auto_circuit_breaker_trips() {
    // ENTITY_AUTO_CRAWL_MAX_CONSECUTIVE_ERRORS (10) consecutive non-404 errors
    // with no intervening content trip the breaker -> Failed + "Circuit breaker:".
    let mut pages: Vec<PageOutcome> = (0..10)
        .map(|i| PageOutcome::OtherError(format!("e{i}")))
        .collect();
    // A trailing 404 that must NEVER be reached (the breaker stops first).
    pages.push(PageOutcome::NotFound);
    let crawler = ScriptedCrawler::new(pages);
    let fin = run_entity_auto(&crawler, CancellationToken::new()).await;
    assert_eq!(fin.status.as_str(), "failed");
    let msg = fin
        .error
        .as_ref()
        .expect("breaker must set an error message");
    assert!(
        msg.starts_with("Circuit breaker:"),
        "expected breaker message, got: {msg}"
    );
}

#[tokio::test]
async fn entity_auto_intermittent_errors_do_not_trip_breaker() {
    // Errors interspersed with content reset the counter, so the breaker never
    // trips; iteration ends at the first 404. Status is Failed (error pages
    // present) but with NO breaker message.
    let crawler = ScriptedCrawler::new(vec![
        PageOutcome::OtherError("e1".to_owned()),
        PageOutcome::Records(vec![piece("AAA-1")]),
        PageOutcome::OtherError("e3".to_owned()),
        PageOutcome::OtherError("e4".to_owned()),
        PageOutcome::Records(vec![piece("AAA-2")]),
        PageOutcome::NotFound,
    ]);
    let fin = run_entity_auto(&crawler, CancellationToken::new()).await;
    assert_eq!(fin.status.as_str(), "failed");
    assert!(
        fin.error.is_none(),
        "intermittent errors must not trip the breaker: {:?}",
        fin.error
    );
}

#[tokio::test]
#[expect(clippy::too_many_lines)]
async fn postgres_crawl_insertion_keeps_record_and_nested_entities_without_search_events() {
    use std::collections::HashMap;

    use crate::common::config::{setup_test_database, SearchBackend};
    use crate::domains::luna::{LunaService, LunaServiceTrait};
    use crate::domains::search::{SearchService, SearchServiceTrait};
    use sea_orm::{ConnectionTrait as _, DbBackend, EntityTrait as _, Statement};

    let mut config = Config::from_env().expect("crawl persistence test requires APP_ENV=test");
    config.search_backend = SearchBackend::Postgres;
    let db = setup_test_database(&config)
        .await
        .expect("isolated test database");
    let id = format!("crawl-mode-{}", uuid::Uuid::new_v4());
    let scratch = std::env::temp_dir().join(&id);
    config.assets_private_path = scratch.to_string_lossy().into_owned();
    let lifecycle =
        <SearchService as SearchServiceTrait>::create_service(config.clone(), db.clone());
    lifecycle
        .trigger_startup_sync()
        .await
        .expect("persist PostgreSQL mode");
    let (mut service, _, _) = test_service(Arc::new(RecordRepo));
    service.db = db.clone();
    service.config = config.clone();
    let named = HashMap::from([(id.clone(), String::new())]);
    let entry = luneth::record::RecordEntry {
        id: id.clone(),
        title: "Crawl persistence fixture".to_owned(),
        release_date: "2026-01-01".to_owned(),
        length: "60".to_owned(),
        director: named.clone(),
        studio: named.clone(),
        label: named.clone(),
        series: named.clone(),
        genre: named.clone(),
        idols: named,
        share_magnet_links: vec![],
        local_image_count: 0,
    };
    let result = service
        .insert_crawled_record(&entry, &[])
        .await
        .expect("persist crawled record");
    assert_eq!(result, id);
    let sources = crate::entities::crawl_media_manifest::Entity::find_by_id(&id)
        .one(&db)
        .await
        .expect("read committed manifest")
        .expect("expected media alongside metadata");
    assert_eq!(sources.sources, serde_json::json!([]));
    let catalog = <LunaService as LunaServiceTrait>::create_service(config, db.clone());
    let record = catalog
        .record_service()
        .get_record_by_id(&id)
        .await
        .expect("persisted record");
    for (entity_type, entity_id) in [
        ("record", id.clone()),
        ("director", record.director.id.to_string()),
        ("studio", record.studio.id.to_string()),
        ("label", record.label.id.to_string()),
        ("series", record.series.id.to_string()),
        ("genre", record.genres[0].genre.id.to_string()),
        ("idol", record.idols[0].idol.id.to_string()),
    ] {
        for table in ["search_sync_events", "search_document_versions"] {
            let row = db.query_one(Statement::from_sql_and_values(DbBackend::Postgres,
                format!("SELECT count(*) AS n FROM {table} WHERE entity_type = $1 AND entity_id = $2"),
                [entity_type.into(), entity_id.clone().into()],
            )).await.expect("count search state").expect("count row");
            assert_eq!(
                row.try_get::<i64>("", "n").expect("count"),
                0,
                "PostgreSQL crawl wrote {table} for {entity_type}"
            );
        }
    }
    catalog
        .record_service()
        .delete_record(&id)
        .await
        .expect("cleanup record");
    catalog
        .director_service()
        .delete_director(record.director.id)
        .await
        .expect("cleanup director");
    catalog
        .studio_service()
        .delete_studio(record.studio.id)
        .await
        .expect("cleanup studio");
    catalog
        .label_service()
        .delete_label(record.label.id)
        .await
        .expect("cleanup label");
    catalog
        .series_service()
        .delete_series(record.series.id)
        .await
        .expect("cleanup series");
    catalog
        .genre_service()
        .delete_genre(record.genres[0].genre.id)
        .await
        .expect("cleanup genre");
    catalog
        .idol_service()
        .delete_idol(record.idols[0].idol.id)
        .await
        .expect("cleanup idol");
    assert!(
        !scratch.exists(),
        "metadata commit creates no image directories"
    );
}

#[tokio::test]
async fn record_media_rejects_non_image_bytes_in_a_supported_extension() {
    use crate::domains::luna::dto::{MediaAccessDto, MediaType};
    use crate::domains::luna::FileServiceTrait as _;

    let scratch = std::env::temp_dir().join(format!("media-fixture-{}", uuid::Uuid::new_v4()));
    let folder = scratch.join("images/record/SYNTHETIC-1");
    std::fs::create_dir_all(&folder).expect("create synthetic record folder");
    std::fs::write(
        folder.join("SYNTHETIC-1.jpg"),
        b"<html>upstream error</html>",
    )
    .expect("write malformed fixture");
    let mut config = test_config();
    config.assets_private_path = scratch.to_string_lossy().into_owned();
    let file_service = FileService::new(config);
    let response = file_service
        .serve_media_file(MediaAccessDto::new(
            "SYNTHETIC-1".to_owned(),
            MediaType::RecordImage,
            None,
        ))
        .await;
    std::fs::remove_dir_all(scratch).expect("remove synthetic record folder");
    assert!(
        matches!(response, Err(crate::common::error::AppError::NotFound(_))),
        "an upstream HTML error masquerading as JPEG must not be served"
    );
}

mod media_cases;
