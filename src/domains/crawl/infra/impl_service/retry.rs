//! A retry is a new queue row. The original row lock serializes duplicate
//! requests, while the unique `retry_of` index preserves a single history chain.
use std::collections::{BTreeMap, HashSet};

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, DatabaseTransaction, EntityTrait as _,
    QueryFilter as _, QueryOrder as _, QuerySelect as _, Set, TransactionTrait as _,
};

use super::CrawlService;
use crate::common::error::AppError;
use crate::domains::crawl::domain::model::{
    BatchTaskInput, CodeResultStatus, CrawlTask, CrawlTaskInput, EntityAutoCrawlScope, TaskStatus,
    TaskType,
};
use crate::domains::crawl::infra::impl_repository::{
    acquire_type_advisory_lock, task_entity_to_domain,
};
use crate::entities::{crawl_code_result, crawl_entity_progress, crawl_page_result, crawl_task};

type Outcomes = BTreeMap<String, CodeResultStatus>;

fn remains(status: Option<&CodeResultStatus>) -> bool {
    !matches!(
        status,
        Some(CodeResultStatus::Success | CodeResultStatus::Skipped)
    )
}

fn retain_unresolved(codes: &mut Vec<String>, outcomes: &Outcomes) {
    let mut seen = HashSet::new();
    codes.retain(|code| {
        let key = code.to_uppercase();
        remains(outcomes.get(&key)) && seen.insert(key)
    });
}

fn known_unresolved(outcomes: &Outcomes) -> Vec<String> {
    outcomes
        .iter()
        .filter(|(_, status)| remains(Some(status)))
        .map(|(code, _)| code.clone())
        .collect()
}

/// A terminal task may have failed because of one code after discovery itself succeeded.
/// Only a contiguous, fully processed listing with its normal end proves no more codes remain.
async fn listing_finished(
    tx: &DatabaseTransaction,
    id: i64,
    max_pages: Option<u32>,
) -> Result<bool, AppError> {
    let pages = crawl_page_result::Entity::find()
        .select_only()
        .columns([
            crawl_page_result::Column::PageNumber,
            crawl_page_result::Column::Status,
            crawl_page_result::Column::RecordsFound,
            crawl_page_result::Column::ErrorMessage,
        ])
        .filter(crawl_page_result::Column::TaskId.eq(id))
        .order_by_asc(crawl_page_result::Column::PageNumber)
        .into_tuple::<(i32, String, i32, Option<String>)>()
        .all(tx)
        .await?;
    let mut saw_content = false;
    for (i, (number, status, found, error)) in pages.iter().enumerate() {
        if usize::try_from(*number).ok() != Some(i + 1) {
            return Ok(false);
        }
        let last = i + 1 == pages.len();
        if status != "success" {
            // Older entity runs persisted the terminal 404 in a failed page row.
            let entity_end = status == "end"
                || (status == "failed"
                    && error
                        .as_deref()
                        .is_some_and(|e| e.starts_with("Page not found (404)")));
            return Ok(max_pages.is_none() && saw_content && last && entity_end);
        }
        saw_content |= *found > 0;
        if max_pages.is_some_and(|max| *found == 0 || u32::try_from(*number) == Ok(max)) {
            return Ok(last);
        }
    }
    Ok(false)
}

async fn retry_input(
    tx: &DatabaseTransaction,
    source: &CrawlTask,
    outcomes: &Outcomes,
) -> Result<(TaskType, CrawlTaskInput, i32), AppError> {
    let payload = source
        .input_payload
        .as_deref()
        .ok_or_else(|| AppError::Conflict("The original task input was not saved".to_owned()))?;
    if !source.can_retry() {
        return Err(AppError::Conflict("Task has no retryable work".to_owned()));
    }
    let input = serde_json::from_str(payload).map_err(|error| {
        AppError::Conflict(format!(
            "Unreadable saved input at line {}, column {}",
            error.line(),
            error.column()
        ))
    })?;
    let (kind, input, targets) = match input {
        CrawlTaskInput::Batch(mut spec) => {
            retain_unresolved(&mut spec.codes, outcomes);
            let count = spec.codes.len();
            (TaskType::Batch, CrawlTaskInput::Batch(spec), Some(count))
        }
        CrawlTaskInput::Update(mut spec) => {
            retain_unresolved(&mut spec.target_ids, outcomes);
            let prior_media: HashSet<String> = spec
                .media_only
                .into_iter()
                .map(|code| code.to_uppercase())
                .collect();
            spec.media_only = spec
                .target_ids
                .iter()
                .filter(|id| {
                    let key = id.to_uppercase();
                    prior_media.contains(&key)
                        || matches!(outcomes.get(&key), Some(CodeResultStatus::Partial))
                })
                .cloned()
                .collect();
            let count = spec.target_ids.len();
            (TaskType::Update, CrawlTaskInput::Update(spec), Some(count))
        }
        CrawlTaskInput::Idol(mut spec) => {
            spec.idols
                .retain(|target| remains(outcomes.get(&target.name)));
            let count = spec.idols.len();
            (TaskType::Idol, CrawlTaskInput::Idol(spec), Some(count))
        }
        CrawlTaskInput::Auto(spec)
            if listing_finished(tx, source.id, Some(spec.max_pages)).await? =>
        {
            let codes = known_unresolved(outcomes);
            let count = codes.len();
            let batch = BatchTaskInput {
                codes,
                base_url: spec.base_url,
                mark_liked: spec.mark_liked,
                mark_viewed: spec.mark_viewed,
            };
            (TaskType::Batch, CrawlTaskInput::Batch(batch), Some(count))
        }
        CrawlTaskInput::Auto(spec) => (TaskType::Auto, CrawlTaskInput::Auto(spec), None),
        CrawlTaskInput::EntityAutoCrawl(mut spec) => {
            // An unfinished listing may have undiscovered pages. Once the listing
            // finished, or for a retry of a targeted repair, only revisit its codes.
            if let Some(codes) = &mut spec.retry_codes {
                retain_unresolved(codes, outcomes);
            } else if listing_finished(tx, source.id, None).await? {
                spec.retry_codes = Some(known_unresolved(outcomes));
                if source.status == TaskStatus::Completed {
                    spec.scope = EntityAutoCrawlScope::Failed;
                }
            }
            let count = spec.retry_codes.as_ref().map(Vec::len);
            (
                TaskType::EntityAutoCrawl,
                CrawlTaskInput::EntityAutoCrawl(spec),
                count,
            )
        }
    };
    if targets == Some(0) {
        return Err(AppError::Conflict(
            "All saved targets are resolved".to_owned(),
        ));
    }
    let total = i32::try_from(targets.unwrap_or(0))
        .map_err(|error| AppError::Conflict(format!("Too many retry targets: {error}")))?;
    Ok((kind, input, total))
}

async fn recorded_outcomes(
    tx: &DatabaseTransaction,
    source: &CrawlTask,
) -> Result<Outcomes, AppError> {
    let rows = crawl_code_result::Entity::find()
        .select_only()
        .column(crawl_code_result::Column::Code)
        .column(crawl_code_result::Column::Status)
        .filter(crawl_code_result::Column::TaskId.eq(source.id))
        .order_by_asc(crawl_code_result::Column::Id)
        .into_tuple::<(String, String)>()
        .all(tx)
        .await?;
    let mut outcomes = Outcomes::new();
    for (code, status) in rows {
        let status = CodeResultStatus::from_str(&status)
            .ok_or_else(|| AppError::Conflict("Unrecognized saved target status".to_owned()))?;
        let key = if source.task_type == TaskType::Idol {
            code
        } else {
            code.to_uppercase()
        };
        // An old repeated listing can contain a skipped duplicate after the original partial.
        if status == CodeResultStatus::Skipped {
            outcomes.entry(key).or_insert(status);
        } else {
            outcomes.insert(key, status);
        }
    }
    Ok(outcomes)
}

impl CrawlService {
    pub(super) async fn lookup_retried_parents(
        &self,
        user: &str,
        ids: &[i64],
    ) -> Result<HashSet<i64>, AppError> {
        let parents = crawl_task::Entity::find()
            .select_only()
            .column(crawl_task::Column::RetryOf)
            .filter(crawl_task::Column::UserId.eq(user))
            .filter(crawl_task::Column::RetryOf.is_in(ids.iter().copied()))
            .into_tuple::<i64>()
            .all(&self.db)
            .await?;
        Ok(parents.into_iter().collect())
    }

    pub(super) async fn create_retry(
        &self,
        user: &str,
        task_id: i64,
    ) -> Result<CrawlTask, AppError> {
        let tx = self.db.begin().await?;
        let row = crawl_task::Entity::find_by_id(task_id)
            .filter(crawl_task::Column::UserId.eq(user))
            .lock_exclusive()
            .one(&tx)
            .await?
            .ok_or_else(|| AppError::NotFound("Task not found".to_owned()))?;
        let source = task_entity_to_domain(row)?;
        if let Some(row) = crawl_task::Entity::find()
            .filter(crawl_task::Column::RetryOf.eq(task_id))
            .one(&tx)
            .await?
        {
            let child = task_entity_to_domain(row)?;
            if child.user_id != user {
                return Err(AppError::Conflict(
                    "This task already has a retry".to_owned(),
                ));
            }
            if child.status.is_terminal() {
                return Err(AppError::Conflict(format!(
                    "Retry task #{} already finished",
                    child.id
                )));
            }
            tx.commit().await?;
            return Ok(child);
        }
        let outcomes = recorded_outcomes(&tx, &source).await?;
        let (kind, input, total) = retry_input(&tx, &source, &outcomes).await?;
        let entity = if let CrawlTaskInput::EntityAutoCrawl(spec) = &input {
            acquire_type_advisory_lock(&tx, spec.entity_type).await?;
            Some(spec)
        } else {
            None
        };
        let payload = serde_json::to_string(&input)
            .map_err(|error| AppError::InternalErrorWithMessage(error.to_string()))?;
        let child = crawl_task::ActiveModel {
            task_type: Set(kind.as_str().to_owned()),
            status: Set(TaskStatus::Queued.as_str().to_owned()),
            user_id: Set(source.user_id),
            mark_liked: Set(source.mark_liked),
            mark_viewed: Set(source.mark_viewed),
            input_payload: Set(Some(payload)),
            max_pages: Set(if kind == TaskType::Auto {
                source.max_pages
            } else {
                None
            }),
            total_codes: Set(total),
            retry_of: Set(Some(task_id)),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&tx)
        .await?;
        if let Some(spec) = entity {
            let result = crawl_entity_progress::Entity::update_many()
                .col_expr(
                    crawl_entity_progress::Column::LastTaskId,
                    sea_orm::sea_query::Expr::value(child.id),
                )
                .col_expr(
                    crawl_entity_progress::Column::UpdatedAt,
                    sea_orm::sea_query::Expr::value(Utc::now()),
                )
                .filter(crawl_entity_progress::Column::EntityType.eq(spec.entity_type.as_str()))
                .filter(crawl_entity_progress::Column::EntityId.eq(spec.entity_id))
                .filter(crawl_entity_progress::Column::LastTaskId.eq(task_id))
                .exec(&tx)
                .await?;
            if result.rows_affected != 1 {
                return Err(AppError::Conflict(
                    "A newer claim owns this entity".to_owned(),
                ));
            }
        }
        let retry = task_entity_to_domain(child)?;
        tx.commit().await?;
        Ok(retry)
    }
}

#[cfg(test)]
mod tests;
