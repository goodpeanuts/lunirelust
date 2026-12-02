use std::collections::HashSet;

use luneth::crawl::CrawlInput;
use luneth::record::RecordPiece;
use sea_orm::DbErr;
use tokio_util::sync::CancellationToken;

use super::impl_helpers::ProcessResult;
use super::{CrawlService, TaskOutcome};
use crate::domains::crawl::domain::model::PageResultStatus;
use crate::domains::crawl::domain::service::CrawlerTrait;
use crate::domains::crawl::dto::task_dto::SseEvent;

/// Both forms of pagination process a code at most once per task, including
/// failed or partial codes. A later explicit retry receives a fresh budget.
#[derive(Default)]
pub(super) struct ListingProgress {
    seen: HashSet<String>,
    pub(super) failed: bool,
    pub(super) no_progress: u8,
}

impl ListingProgress {
    pub(super) fn total(&self) -> i32 {
        i32::try_from(self.seen.len()).unwrap_or(i32::MAX)
    }
}

impl CrawlService {
    pub(super) async fn emit_page_start(&self, task_id: i64, user: &str, page: i32) {
        self.task_manager
            .lock()
            .await
            .emit_event(SseEvent::PageStart {
                task_id,
                user_id: user.to_owned(),
                page_number: page,
            });
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) async fn process_listing_page(
        &self,
        progress: &mut ListingProgress,
        task_id: i64,
        user: &str,
        page: i32,
        pieces: Vec<RecordPiece>,
        mark_liked: bool,
        mark_viewed: bool,
        crawler: &dyn CrawlerTrait,
        cancel: &CancellationToken,
        stop_after_stall: bool,
    ) -> Result<(), DbErr> {
        let records_found = i32::try_from(pieces.len()).unwrap_or(i32::MAX);
        let new: Vec<_> = pieces
            .into_iter()
            .filter(|piece| progress.seen.insert(piece.code.to_uppercase()))
            .collect();
        progress.no_progress = if new.is_empty() {
            progress.no_progress.saturating_add(1)
        } else {
            0
        };
        self.repo
            .set_task_total(&self.db, task_id, progress.total())
            .await?;
        let result = self
            .repo
            .create_page_result(
                &self.db,
                task_id,
                page,
                &PageResultStatus::Processing,
                records_found,
                None,
            )
            .await?;
        let mut crawled = 0;
        for piece in new {
            if cancel.is_cancelled() {
                break;
            }
            match self
                .process_single_code(
                    task_id,
                    CrawlInput::Piece(piece),
                    mark_liked,
                    mark_viewed,
                    user,
                    crawler,
                )
                .await?
            {
                Some(ProcessResult::Partial | ProcessResult::Success) => crawled += 1,
                Some(ProcessResult::Failed) => progress.failed = true,
                Some(ProcessResult::Skipped) => {}
                None => break,
            }
            self.emit_stats_async(task_id).await?;
        }
        let error = if cancel.is_cancelled() {
            Some("Page processing interrupted")
        } else if stop_after_stall && progress.no_progress >= 3 {
            Some("Three consecutive pages contained no new records")
        } else {
            None
        };
        let status = if error.is_some() {
            PageResultStatus::Failed
        } else {
            PageResultStatus::Success
        };
        self.repo
            .update_page_result(&self.db, result.id, &status, crawled, error)
            .await?;
        if error.is_none() {
            self.task_manager
                .lock()
                .await
                .emit_event(SseEvent::PageComplete {
                    task_id,
                    user_id: user.to_owned(),
                    page_number: page,
                    records_found,
                    records_crawled: crawled,
                });
        }
        Ok(())
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) async fn execute_auto_task(
        &self,
        task_id: i64,
        start_url: String,
        max_pages: u32,
        mark_liked: bool,
        mark_viewed: bool,
        append_page_path: bool,
        user_id: String,
        crawler: &dyn CrawlerTrait,
        cancel: CancellationToken,
    ) -> Result<TaskOutcome, DbErr> {
        let mut progress = ListingProgress::default();
        for num in 1..=max_pages {
            if cancel.is_cancelled() {
                break;
            }
            let page = i32::try_from(num).map_err(|error| DbErr::Custom(error.to_string()))?;
            let url = if append_page_path {
                format!("{start_url}/page/{page}")
            } else {
                format!("{start_url}/{page}")
            };
            self.emit_page_start(task_id, &user_id, page).await;
            match crawler.crawl_page(&url).await {
                Ok(pieces) => {
                    let end = pieces.is_empty();
                    self.process_listing_page(
                        &mut progress,
                        task_id,
                        &user_id,
                        page,
                        pieces,
                        mark_liked,
                        mark_viewed,
                        crawler,
                        &cancel,
                        false,
                    )
                    .await?;
                    if end {
                        break;
                    }
                }
                Err(_) if cancel.is_cancelled() => break,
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
                }
            }
        }
        Ok(TaskOutcome::from_counts(
            &cancel,
            progress.total(),
            i32::from(progress.failed),
        ))
    }
}
