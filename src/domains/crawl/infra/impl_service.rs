mod impl_auto;
mod impl_batch;
mod impl_entity_auto_crawl;
mod impl_helpers;
mod impl_idol;
mod impl_update;
mod retry;
mod worker;

#[cfg(test)]
mod impl_tests;

use std::sync::Arc;

use async_trait::async_trait;
use sea_orm::DatabaseConnection;
use serde_json;

use crate::common::config::Config;
use crate::common::error::AppError;
use crate::domains::crawl::domain::model::{
    AutoTaskInput, BatchTaskInput, CrawlTask, CrawlTaskDetail, CrawlTaskInput,
    EntityAutoCrawlScope, EntityAutoCrawlType, IdolTaskInput, TaskStatus, TaskType, UpdateFilters,
    UpdateTaskInput,
};
use crate::domains::crawl::domain::repository::{CrawlTaskRepository, EntityProgressRepository};
use crate::domains::crawl::domain::service::CrawlServiceTrait;
use crate::domains::crawl::dto::task_dto::{
    EntityAutoCrawlTaskItem, EntityAutoCrawlTaskResponse, EntityProgressItem,
    EntityProgressListResponse, EntityProgressSummary, SseEvent,
};
use crate::domains::crawl::infra::crawler::{BrowserState, CrawlTaskManager, CrawlerStatus};
use crate::domains::crawl::infra::task_store;
use crate::domains::luna::{FileServiceTrait as LunaFileServiceTrait, RecordRepository};
use crate::domains::user::InteractionRepository;
use tokio_util::sync::CancellationToken;

pub struct CrawlService {
    pub(super) db: DatabaseConnection,
    pub(super) config: Config,
    pub(super) repo: Arc<dyn CrawlTaskRepository + Send + Sync>,
    pub(super) entity_repo: Arc<dyn EntityProgressRepository + Send + Sync>,
    pub(super) interaction_repo: Arc<dyn InteractionRepository + Send + Sync>,
    pub(super) record_repo: Arc<dyn RecordRepository + Send + Sync>,
    pub(super) file_service: Arc<dyn LunaFileServiceTrait + Send + Sync>,
    pub(super) task_manager: Arc<tokio::sync::Mutex<CrawlTaskManager>>,
}

impl CrawlService {
    fn resolve_base_url(base_url: Option<String>) -> Result<String, AppError> {
        match base_url {
            Some(url) => {
                if !url.starts_with("http://") && !url.starts_with("https://") {
                    return Err(AppError::ValidationError(
                        "base_url must start with http:// or https://".to_owned(),
                    ));
                }
                let mut url = url;
                if !url.ends_with('/') {
                    url.push('/');
                }
                Ok(url)
            }
            None => Ok(luneth::crawl::CrawlConfig::default().base_url),
        }
    }

    #[expect(clippy::too_many_arguments)]
    pub fn new(
        db: DatabaseConnection,
        config: Config,
        repo: Arc<dyn CrawlTaskRepository + Send + Sync>,
        entity_repo: Arc<dyn EntityProgressRepository + Send + Sync>,
        interaction_repo: Arc<dyn InteractionRepository + Send + Sync>,
        record_repo: Arc<dyn RecordRepository + Send + Sync>,
        file_service: Arc<dyn LunaFileServiceTrait + Send + Sync>,
        task_manager: Arc<tokio::sync::Mutex<CrawlTaskManager>>,
    ) -> Self {
        Self {
            db,
            config,
            repo,
            entity_repo,
            interaction_repo,
            record_repo,
            file_service,
            task_manager,
        }
    }
}

#[async_trait]
impl CrawlServiceTrait for CrawlService {
    fn create_service(
        db: DatabaseConnection,
        config: Config,
        crawl_repo: Arc<dyn CrawlTaskRepository + Send + Sync>,
        entity_repo: Arc<dyn EntityProgressRepository + Send + Sync>,
        interaction_repo: Arc<dyn InteractionRepository + Send + Sync>,
        record_repo: Arc<dyn RecordRepository + Send + Sync>,
        file_service: Arc<dyn LunaFileServiceTrait + Send + Sync>,
        task_manager: Arc<tokio::sync::Mutex<CrawlTaskManager>>,
    ) -> Arc<dyn CrawlServiceTrait> {
        Arc::new(Self {
            db,
            config,
            repo: crawl_repo,
            entity_repo,
            interaction_repo,
            record_repo,
            file_service,
            task_manager,
        })
    }

    async fn start_batch(
        &self,
        user_id: &str,
        codes: Vec<String>,
        mark_liked: bool,
        mark_viewed: bool,
        base_url: Option<String>,
    ) -> Result<(i64, TaskStatus), AppError> {
        let canonical_codes: Vec<String> = codes.into_iter().map(|c| c.to_uppercase()).collect();
        let total = canonical_codes.len() as i32;
        let base_url = Self::resolve_base_url(base_url)?;

        let input = CrawlTaskInput::Batch(BatchTaskInput {
            codes: canonical_codes.clone(),
            base_url,
            mark_liked,
            mark_viewed,
        });
        let payload = serde_json::to_string(&input).map_err(|e| {
            AppError::InternalErrorWithMessage(format!("Failed to serialize input: {e}"))
        })?;

        let task = self
            .repo
            .create_task(
                &self.db,
                &TaskType::Batch,
                &TaskStatus::Queued,
                user_id,
                mark_liked,
                mark_viewed,
                Some(&payload),
                None,
                total,
            )
            .await
            .map_err(AppError::DatabaseError)?;

        self.task_manager.lock().await.notify();
        Ok((task.id, TaskStatus::Queued))
    }

    async fn start_auto(
        &self,
        user_id: &str,
        start_url: String,
        max_pages: u32,
        mark_liked: bool,
        mark_viewed: bool,
        append_page_path: bool,
        base_url: Option<String>,
    ) -> Result<(i64, TaskStatus), AppError> {
        let base_url = Self::resolve_base_url(base_url)?;

        let input = CrawlTaskInput::Auto(AutoTaskInput {
            start_url,
            max_pages,
            base_url,
            mark_liked,
            mark_viewed,
            append_page_path,
        });
        let payload = serde_json::to_string(&input).map_err(|e| {
            AppError::InternalErrorWithMessage(format!("Failed to serialize input: {e}"))
        })?;

        let task = self
            .repo
            .create_task(
                &self.db,
                &TaskType::Auto,
                &TaskStatus::Queued,
                user_id,
                mark_liked,
                mark_viewed,
                Some(&payload),
                Some(max_pages as i32),
                0,
            )
            .await
            .map_err(AppError::DatabaseError)?;

        self.task_manager.lock().await.notify();
        Ok((task.id, TaskStatus::Queued))
    }

    async fn start_update(
        &self,
        user_id: &str,
        codes: Option<Vec<String>>,
        liked_only: bool,
        created_after: Option<String>,
        base_url: Option<String>,
        update_images: bool,
    ) -> Result<(i64, TaskStatus), AppError> {
        let target_ids = if let Some(ref c) = codes {
            c.iter().map(|s| s.to_uppercase()).collect()
        } else {
            self.resolve_update_targets(user_id, liked_only, created_after.as_deref())
                .await?
        };

        if target_ids.is_empty() {
            return Err(AppError::ValidationError(
                "No records match the specified filters".to_owned(),
            ));
        }

        let base_url = Self::resolve_base_url(base_url)?;
        let filters = UpdateFilters {
            liked_only,
            created_after: created_after.clone(),
        };
        let input = CrawlTaskInput::Update(UpdateTaskInput {
            filters,
            target_ids: target_ids.clone(),
            base_url,
            update_images,
            media_only: Vec::new(),
        });
        let payload = serde_json::to_string(&input).map_err(|e| {
            AppError::InternalErrorWithMessage(format!("Failed to serialize input: {e}"))
        })?;

        let total = target_ids.len() as i32;
        let task = self
            .repo
            .create_task(
                &self.db,
                &TaskType::Update,
                &TaskStatus::Queued,
                user_id,
                false,
                false,
                Some(&payload),
                None,
                total,
            )
            .await
            .map_err(AppError::DatabaseError)?;

        self.task_manager.lock().await.notify();
        Ok((task.id, TaskStatus::Queued))
    }

    async fn start_idol(
        &self,
        user_id: &str,
        base_url: Option<String>,
    ) -> Result<(i64, TaskStatus), AppError> {
        let base_url = Self::resolve_base_url(base_url)?;

        let idols = self.resolve_idols_without_images().await?;

        if idols.is_empty() {
            return Err(AppError::ValidationError(
                "All idols already have images".to_owned(),
            ));
        }

        let total = idols.len() as i32;
        let input = CrawlTaskInput::Idol(IdolTaskInput { base_url, idols });
        let payload = serde_json::to_string(&input).map_err(|e| {
            AppError::InternalErrorWithMessage(format!("Failed to serialize input: {e}"))
        })?;

        let task = self
            .repo
            .create_task(
                &self.db,
                &TaskType::Idol,
                &TaskStatus::Queued,
                user_id,
                false,
                false,
                Some(&payload),
                None,
                total,
            )
            .await
            .map_err(AppError::DatabaseError)?;

        self.task_manager.lock().await.notify();
        Ok((task.id, TaskStatus::Queued))
    }

    async fn cancel_task(&self, user_id: &str, task_id: i64) -> Result<TaskStatus, AppError> {
        let task = task_store::cancel(&self.db, user_id, task_id).await?;
        self.task_manager.lock().await.signal_cancel(task_id);
        let pages = task_store::successful_pages(&self.db, task_id).await?;
        self.task_manager
            .lock()
            .await
            .emit_event(SseEvent::snapshot(&task, pages));
        Ok(task.status)
    }

    async fn retried_parents(
        &self,
        user_id: &str,
        ids: &[i64],
    ) -> Result<std::collections::HashSet<i64>, AppError> {
        self.lookup_retried_parents(user_id, ids).await
    }

    async fn task_snapshot(
        &self,
        user_id: &str,
        task_id: i64,
    ) -> Result<Option<CrawlTask>, AppError> {
        Ok(self
            .repo
            .get_task_by_id(&self.db, task_id)
            .await?
            .filter(|task| task.user_id == user_id))
    }

    async fn successful_pages(&self, task_id: i64) -> Result<i64, AppError> {
        Ok(task_store::successful_pages(&self.db, task_id).await?)
    }

    async fn retry_task(&self, user_id: &str, task_id: i64) -> Result<CrawlTask, AppError> {
        let task = self.create_retry(user_id, task_id).await?;
        self.task_manager.lock().await.notify();
        Ok(task)
    }

    async fn list_tasks(
        &self,
        user_id: &str,
        status_filter: Option<TaskStatus>,
        task_type_filter: Option<TaskType>,
        page: u64,
        page_size: u64,
    ) -> Result<(Vec<CrawlTask>, u64), AppError> {
        self.repo
            .list_tasks(
                &self.db,
                user_id,
                status_filter.as_ref(),
                task_type_filter.as_ref(),
                page,
                page_size,
            )
            .await
            .map_err(AppError::DatabaseError)
    }

    async fn get_task_detail(
        &self,
        user_id: &str,
        task_id: i64,
    ) -> Result<Option<CrawlTaskDetail>, AppError> {
        let detail = self
            .repo
            .get_task_detail(&self.db, task_id)
            .await
            .map_err(AppError::DatabaseError)?;

        match detail {
            Some(d) if d.task.user_id == user_id => Ok(Some(d)),
            _ => Ok(None),
        }
    }

    async fn start_entity_auto_crawl(
        &self,
        user_id: &str,
        entity_type: EntityAutoCrawlType,
        count: u32,
        scope: EntityAutoCrawlScope,
        base_url: Option<String>,
    ) -> Result<EntityAutoCrawlTaskResponse, AppError> {
        let base_url = Self::resolve_base_url(base_url)?;
        let current_round = self
            .entity_repo
            .current_round(&self.db, entity_type)
            .await
            .map_err(AppError::DatabaseError)?;

        // Atomic claim: select + round-effect + task creation in one transaction,
        // guarded by a per-type advisory lock.
        let claimed = match scope {
            EntityAutoCrawlScope::Uncrawled => {
                self.entity_repo
                    .claim_uncrawled(
                        &self.db,
                        entity_type,
                        count,
                        current_round,
                        user_id,
                        &base_url,
                    )
                    .await
            }
            EntityAutoCrawlScope::Failed => {
                self.entity_repo
                    .claim_failed(
                        &self.db,
                        entity_type,
                        count,
                        current_round,
                        user_id,
                        &base_url,
                    )
                    .await
            }
        }
        .map_err(AppError::DatabaseError)?;

        self.task_manager.lock().await.notify();
        let tasks = claimed
            .iter()
            .map(|c| EntityAutoCrawlTaskItem {
                entity_id: c.entity_id,
                entity_name: c.entity_name.clone(),
                task_id: c.task_id,
            })
            .collect();
        let remaining = self
            .entity_repo
            .count_remaining(&self.db, entity_type, current_round)
            .await
            .map_err(AppError::DatabaseError)?;

        Ok(EntityAutoCrawlTaskResponse {
            tasks,
            picked: claimed.len() as u32,
            remaining,
        })
    }

    async fn list_entity_progress(
        &self,
        entity_type: EntityAutoCrawlType,
        status: Option<String>,
        page: u64,
        page_size: u64,
    ) -> Result<EntityProgressListResponse, AppError> {
        let status_filter = match status.as_deref() {
            Some(s) if matches!(s, "never" | "in_progress" | "completed" | "failed") => Some(s),
            Some(_) => {
                return Err(AppError::ValidationError(
                    "status must be one of: never, in_progress, completed, failed".to_owned(),
                ));
            }
            None => None,
        };
        let (rows, total) = self
            .entity_repo
            .list_progress(&self.db, entity_type, status_filter, page, page_size)
            .await
            .map_err(AppError::DatabaseError)?;
        let items = rows
            .into_iter()
            .map(|r| EntityProgressItem {
                entity_id: r.entity_id,
                entity_name: r.entity_name,
                status: r.status,
                last_crawled_round: r.last_crawled_round,
                last_crawled_at: r.last_crawled_at,
                last_task_id: r.last_task_id,
            })
            .collect();
        Ok(EntityProgressListResponse { items, total })
    }

    async fn get_entity_progress_summary(
        &self,
        entity_type: EntityAutoCrawlType,
    ) -> Result<EntityProgressSummary, AppError> {
        let s = self
            .entity_repo
            .progress_summary(&self.db, entity_type)
            .await
            .map_err(AppError::DatabaseError)?;
        Ok(EntityProgressSummary {
            entity_type: entity_type.as_str().to_owned(),
            current_round: s.current_round,
            total: s.total,
            remaining: s.remaining,
            failed: s.failed,
        })
    }

    fn task_manager(&self) -> Arc<tokio::sync::Mutex<CrawlTaskManager>> {
        self.task_manager.clone()
    }

    async fn initialize_crawler(&self) -> Result<(), AppError> {
        let mut mgr = self.task_manager.lock().await;
        let state = mgr.status();
        if state.browser_status == BrowserState::Ready {
            return Ok(());
        }
        if !state.idle && state.browser_status != BrowserState::Starting {
            return Err(AppError::Conflict("Worker is executing a task".to_owned()));
        }
        let stop = mgr.shutdown_token();
        let rx = mgr.request_warmup();
        drop(mgr);
        let received = tokio::select! {
            () = stop.cancelled() => return Err(AppError::Conflict("Worker is stopping".to_owned())),
            result = rx => result,
        };
        received
            .map_err(|error| {
                AppError::InternalErrorWithMessage(format!(
                    "Worker stopped before warm-up: {error}"
                ))
            })?
            .map_err(AppError::InternalErrorWithMessage)
    }

    async fn crawler_status(&self) -> CrawlerStatus {
        self.task_manager.lock().await.status()
    }
    fn start_worker(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let stop = self.task_manager.lock().await.shutdown_token();
            self.supervise(stop).await;
        })
    }
}

#[derive(Debug)]
pub(super) struct TaskOutcome {
    pub(super) status: TaskStatus,
    pub(super) total: i32,
    pub(super) error: Option<String>,
}

impl TaskOutcome {
    fn failed(total: i32, error: &str) -> Self {
        Self {
            status: TaskStatus::Failed,
            total,
            error: Some(error.to_owned()),
        }
    }
    fn from_counts(cancel: &CancellationToken, total: i32, failures: i32) -> Self {
        let status = if cancel.is_cancelled() {
            TaskStatus::Cancelled
        } else if failures > 0 {
            TaskStatus::Failed
        } else {
            TaskStatus::Completed
        };
        Self {
            status,
            total,
            error: None,
        }
    }
}
