use luneth::crawl::CrawlError;
use sea_orm::DbErr;
use tokio_util::sync::CancellationToken;

use super::{impl_auto::ListingProgress, CrawlService, TaskOutcome};
use crate::domains::crawl::domain::model::{
    EntityAutoCrawlTaskInput, PageResultStatus, ENTITY_AUTO_CRAWL_MAX_CONSECUTIVE_ERRORS,
};
use crate::domains::crawl::domain::service::CrawlerTrait;

impl CrawlService {
    pub(super) async fn execute_entity_auto_crawl_task(
        &self,
        task_id: i64,
        input: EntityAutoCrawlTaskInput,
        user_id: String,
        crawler: &dyn CrawlerTrait,
        cancel: CancellationToken,
    ) -> Result<TaskOutcome, DbErr> {
        let mut progress = ListingProgress::default();
        let mut consecutive_errors = 0;
        for page in 1..=i32::MAX {
            if cancel.is_cancelled() {
                break;
            }
            self.emit_page_start(task_id, &user_id, page).await;
            match crawler.crawl_page(&format!("{}/{page}", input.link)).await {
                Ok(pieces) => {
                    consecutive_errors = 0;
                    self.process_listing_page(
                        &mut progress,
                        task_id,
                        &user_id,
                        page,
                        pieces,
                        false,
                        false,
                        crawler,
                        &cancel,
                        true,
                    )
                    .await?;
                    if progress.no_progress >= 3 && !cancel.is_cancelled() {
                        return Ok(TaskOutcome::failed(
                            progress.total(),
                            "Three consecutive pages contained no new records",
                        ));
                    }
                }
                Err(_) if cancel.is_cancelled() => break,
                Err(error @ CrawlError::PageNotFound { .. }) => {
                    let status = if progress.total() > 0 {
                        PageResultStatus::End
                    } else {
                        PageResultStatus::Failed
                    };
                    self.repo
                        .create_page_result(
                            &self.db,
                            task_id,
                            page,
                            &status,
                            0,
                            matches!(status, PageResultStatus::Failed)
                                .then(|| error.to_string())
                                .as_deref(),
                        )
                        .await?;
                    break;
                }
                Err(error) => {
                    progress.failed = true;
                    self.repo
                        .create_page_result(
                            &self.db,
                            task_id,
                            page,
                            &PageResultStatus::Failed,
                            0,
                            Some(&error.to_string()),
                        )
                        .await?;
                    consecutive_errors += 1;
                    if consecutive_errors >= ENTITY_AUTO_CRAWL_MAX_CONSECUTIVE_ERRORS {
                        return Ok(TaskOutcome::failed(progress.total(), &format!("Circuit breaker: stopped after {consecutive_errors} consecutive page errors")));
                    }
                }
            }
        }
        Ok(TaskOutcome::from_counts(
            &cancel,
            progress.total(),
            i32::from(progress.failed || progress.total() == 0),
        ))
    }
}
