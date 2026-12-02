use std::time::Duration;

use rand::Rng as _;
use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};
use tokio_util::sync::CancellationToken;

use crate::common::error::AppError;
use crate::domains::crawl::domain::model::IdolCrawlTarget;
use crate::domains::crawl::domain::service::CrawlerTrait;
use crate::domains::crawl::dto::task_dto::SseEvent;
use crate::entities::idol;

use super::{CrawlService, TaskOutcome};

impl CrawlService {
    pub(super) async fn resolve_idols_without_images(
        &self,
    ) -> Result<Vec<IdolCrawlTarget>, AppError> {
        let all_idols = idol::Entity::find()
            .filter(idol::Column::Id.gt(0))
            .all(&self.db)
            .await
            .map_err(AppError::DatabaseError)?;

        let mut targets = Vec::new();
        for m in all_idols {
            if !self.file_service.idol_image_exists(&m.name).await? {
                targets.push(IdolCrawlTarget {
                    id: m.id,
                    name: m.name,
                    link: m.link,
                });
            }
        }

        Ok(targets)
    }

    pub(super) async fn execute_idol_task(
        &self,
        task_id: i64,
        idols: Vec<IdolCrawlTarget>,
        user_id: String,
        crawler: &dyn CrawlerTrait,
        cancel_token: CancellationToken,
    ) -> Result<TaskOutcome, sea_orm::DbErr> {
        let total = idols.len() as i32;
        let mut failures = 0;
        for target in &idols {
            if cancel_token.is_cancelled() {
                break;
            }
            let result = match self.file_service.idol_image_exists(&target.name).await {
                Ok(true) => Ok(0),
                Ok(false) => {
                    let delay = rand::rng().random_range(3..=6);
                    tokio::select! {
                        biased;
                        () = cancel_token.cancelled() => break,
                        () = tokio::time::sleep(Duration::from_secs(delay)) => {}
                    }
                    match crawler.crawl_idol_image(&target.link).await {
                        Ok(image) => self
                            .save_idol_image(&target.name, image)
                            .await
                            .map_err(|e| e.to_string()),
                        Err(_) if cancel_token.is_cancelled() => break,
                        Err(e) => Err(e.to_string()),
                    }
                }
                Err(err) => Err(err.to_string()),
            };
            let (status, count, error) = match result {
                Ok(0) => ("skipped", 0, None),
                Ok(n) => ("success", n as i32, None),
                Err(message) => {
                    failures += 1;
                    ("failed", 0, Some(message))
                }
            };
            self.repo
                .create_code_result(
                    &self.db,
                    task_id,
                    &target.name,
                    status,
                    None,
                    count,
                    error.as_deref(),
                )
                .await?;
            self.task_manager
                .lock()
                .await
                .emit_event(SseEvent::IdolProgress {
                    task_id,
                    user_id: user_id.clone(),
                    idol_id: target.id,
                    idol_name: target.name.clone(),
                    status: status.to_owned(),
                    images_downloaded: count,
                });
            self.emit_stats_async(task_id).await?;
        }
        Ok(TaskOutcome::from_counts(&cancel_token, total, failures))
    }
}
