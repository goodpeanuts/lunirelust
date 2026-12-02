use std::sync::Arc;

use async_trait::async_trait;
use luneth::common::ImageData;
use luneth::crawl::{CrawlError, CrawlInput, RecordImageSource};
use luneth::record::{RecordPiece, Recorder};
use sea_orm::DatabaseConnection;

use crate::common::config::Config;
use crate::common::error::AppError;
use crate::domains::crawl::domain::model::{
    CrawlTask, CrawlTaskDetail, EntityAutoCrawlScope, EntityAutoCrawlType, TaskStatus, TaskType,
};
use crate::domains::crawl::dto::task_dto::{
    EntityAutoCrawlTaskResponse, EntityProgressListResponse, EntityProgressSummary,
};
use crate::domains::crawl::infra::crawler::{CrawlTaskManager, CrawlerStatus};
use crate::domains::luna::{FileServiceTrait as LunaFileServiceTrait, RecordRepository};
use crate::domains::user::InteractionRepository;

use super::repository::{CrawlTaskRepository, EntityProgressRepository};

/// Abstraction for crawl operations. Not required to be Send/Sync
/// because it runs exclusively on the dedicated crawl runner thread.
#[async_trait(?Send)]
pub trait CrawlerTrait {
    async fn set_base_url(&self, base_url: String) -> Result<(), CrawlError>;
    async fn crawl_page(&self, url: &str) -> Result<Vec<RecordPiece>, CrawlError>;
    async fn crawl_recorder(&self, input: CrawlInput) -> Result<Recorder, CrawlError>;
    fn record_image_sources(&self, recorder: &Recorder) -> Vec<RecordImageSource>;
    async fn fetch_record_image(&self, source: &RecordImageSource)
        -> Result<ImageData, CrawlError>;

    async fn crawl_idol_image(&self, link: &str) -> Result<ImageData, CrawlError>;
}

#[async_trait]
#[expect(clippy::too_many_arguments)]
pub trait CrawlServiceTrait: Send + Sync {
    fn create_service(
        db: DatabaseConnection,
        config: Config,
        crawl_repo: Arc<dyn CrawlTaskRepository + Send + Sync>,
        entity_repo: Arc<dyn EntityProgressRepository + Send + Sync>,
        interaction_repo: Arc<dyn InteractionRepository + Send + Sync>,
        record_repo: Arc<dyn RecordRepository + Send + Sync>,
        file_service: Arc<dyn LunaFileServiceTrait + Send + Sync>,
        task_manager: Arc<tokio::sync::Mutex<CrawlTaskManager>>,
    ) -> Arc<dyn CrawlServiceTrait>
    where
        Self: Sized;

    async fn start_batch(
        &self,
        user_id: &str,
        codes: Vec<String>,
        mark_liked: bool,
        mark_viewed: bool,
        base_url: Option<String>,
    ) -> Result<(i64, TaskStatus), AppError>;

    #[expect(clippy::too_many_arguments)]
    async fn start_auto(
        &self,
        user_id: &str,
        start_url: String,
        max_pages: u32,
        mark_liked: bool,
        mark_viewed: bool,
        append_page_path: bool,
        base_url: Option<String>,
    ) -> Result<(i64, TaskStatus), AppError>;

    async fn start_update(
        &self,
        user_id: &str,
        codes: Option<Vec<String>>,
        liked_only: bool,
        created_after: Option<String>,
        base_url: Option<String>,
        update_images: bool,
    ) -> Result<(i64, TaskStatus), AppError>;

    async fn start_idol(
        &self,
        user_id: &str,
        base_url: Option<String>,
    ) -> Result<(i64, TaskStatus), AppError>;

    async fn cancel_task(&self, user_id: &str, task_id: i64) -> Result<TaskStatus, AppError>;
    async fn task_snapshot(
        &self,
        user_id: &str,
        task_id: i64,
    ) -> Result<Option<CrawlTask>, AppError>;
    async fn successful_pages(&self, task_id: i64) -> Result<i64, AppError>;
    async fn retry_task(&self, user_id: &str, task_id: i64) -> Result<CrawlTask, AppError>;
    async fn retried_parents(
        &self,
        user_id: &str,
        ids: &[i64],
    ) -> Result<std::collections::HashSet<i64>, AppError>;

    async fn list_tasks(
        &self,
        user_id: &str,
        status_filter: Option<TaskStatus>,
        task_type_filter: Option<TaskType>,
        page: u64,
        page_size: u64,
    ) -> Result<(Vec<CrawlTask>, u64), AppError>;

    async fn get_task_detail(
        &self,
        user_id: &str,
        task_id: i64,
    ) -> Result<Option<CrawlTaskDetail>, AppError>;

    fn task_manager(&self) -> Arc<tokio::sync::Mutex<CrawlTaskManager>>;

    async fn initialize_crawler(&self) -> Result<(), AppError>;

    async fn crawler_status(&self) -> CrawlerStatus;

    fn start_worker(self: Arc<Self>) -> tokio::task::JoinHandle<()>;

    /// Create up to `count` entity-auto-crawl tasks for entities of the given
    /// type and selection scope. Claims leave the round untouched until a
    /// task completes. Returns the created tasks and remaining candidates.
    async fn start_entity_auto_crawl(
        &self,
        user_id: &str,
        entity_type: EntityAutoCrawlType,
        count: u32,
        scope: EntityAutoCrawlScope,
        base_url: Option<String>,
    ) -> Result<EntityAutoCrawlTaskResponse, AppError>;

    /// Paginated per-entity progress listing with an optional derived-status
    /// filter (`never` / `in_progress` / `completed` / `failed`).
    async fn list_entity_progress(
        &self,
        entity_type: EntityAutoCrawlType,
        status: Option<String>,
        page: u64,
        page_size: u64,
    ) -> Result<EntityProgressListResponse, AppError>;

    /// Current-round coverage summary for an entity type.
    async fn get_entity_progress_summary(
        &self,
        entity_type: EntityAutoCrawlType,
    ) -> Result<EntityProgressSummary, AppError>;
}
