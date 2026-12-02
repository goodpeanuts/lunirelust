//! Durable transitions for the single crawler worker. A row lock orders a cancel
//! request against finalization; downstream events describe committed rows.
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr,
    FromQueryResult as _, Statement, TransactionTrait as _,
};

use super::impl_repository::task_entity_to_domain;
use crate::common::error::AppError;
use crate::domains::crawl::domain::model::{CrawlTask, CrawlTaskInput, TaskStatus};
use crate::entities::crawl_task;
use sea_orm::{sqlx, EntityTrait as _};

#[cfg(test)]
mod tests;

pub(super) fn query_error(error: sqlx::Error) -> DbErr {
    DbErr::Query(sea_orm::RuntimeErr::SqlxError(error))
}

pub(crate) async fn claim(
    db: &DatabaseConnection,
    lease: &mut sqlx::PgConnection,
) -> Result<Option<CrawlTask>, DbErr> {
    let id = sqlx::query_scalar::<_, i64>(
        "UPDATE crawl_task SET status='running', started_at=now(), revision=revision+1
         WHERE id=(SELECT id FROM crawl_task WHERE status='queued' ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED)
           AND status='queued' RETURNING id"
    ).fetch_optional(lease).await.map_err(query_error)?;
    let Some(id) = id else {
        return Ok(None);
    };
    let row = crawl_task::Entity::find_by_id(id)
        .one(db)
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("Claimed task disappeared".to_owned()))?;
    Ok(Some(task_entity_to_domain(row)?))
}

async fn lock_task<C: ConnectionTrait>(db: &C, id: i64) -> Result<Option<CrawlTask>, DbErr> {
    crawl_task::Model::find_by_statement(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT * FROM crawl_task WHERE id=$1 FOR UPDATE",
        [id.into()],
    ))
    .one(db)
    .await?
    .map(task_entity_to_domain)
    .transpose()
}

pub(crate) async fn cancel(
    db: &DatabaseConnection,
    owner: &str,
    id: i64,
) -> Result<CrawlTask, AppError> {
    let txn = db.begin().await?;
    let task = lock_task(&txn, id)
        .await?
        .filter(|task| task.user_id == owner)
        .ok_or_else(|| AppError::NotFound("Task not found".to_owned()))?;
    let result = match task.status {
        TaskStatus::Queued => {
            finish_locked(&txn, &task, &TaskStatus::Cancelled, task.total_codes, None).await?
        }
        TaskStatus::Running => {
            let row = crawl_task::Model::find_by_statement(Statement::from_sql_and_values(DatabaseBackend::Postgres,
                "UPDATE crawl_task SET status='cancelling', revision=revision+1 WHERE id=$1 RETURNING *", [id.into()]))
                .one(&txn).await?.ok_or_else(|| DbErr::RecordNotFound("locked task".to_owned()))?;
            task_entity_to_domain(row)?
        }
        TaskStatus::Cancelling | TaskStatus::Cancelled => task,
        _ => return Err(AppError::Conflict("Task has already finished".to_owned())),
    };
    txn.commit().await?;
    Ok(result)
}

pub(crate) async fn finish(
    db: &DatabaseConnection,
    id: i64,
    status: &TaskStatus,
    total: i32,
    error: Option<&str>,
) -> Result<CrawlTask, DbErr> {
    let txn = db.begin().await?;
    let task = lock_task(&txn, id)
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("Task missing at finalization".to_owned()))?;
    let result = match task.status {
        TaskStatus::Cancelling => {
            finish_locked(&txn, &task, &TaskStatus::Cancelled, total, None).await?
        }
        TaskStatus::Running => finish_locked(&txn, &task, status, total, error).await?,
        _ => {
            return Err(DbErr::Custom(format!(
                "Cannot finalize task {id} from {}",
                task.status.as_str()
            )))
        }
    };
    txn.commit().await?;
    Ok(result)
}

async fn finish_locked(
    txn: &DatabaseTransaction,
    task: &CrawlTask,
    status: &TaskStatus,
    total: i32,
    error: Option<&str>,
) -> Result<CrawlTask, DbErr> {
    txn.execute(Statement::from_sql_and_values(DatabaseBackend::Postgres,
        "UPDATE crawl_page_result SET status='failed', error_message=$2 WHERE task_id=$1 AND status='processing'",
        [task.id.into(),format!("Page processing interrupted: task {}",status.as_str()).into()])).await?;
    if let Some(CrawlTaskInput::EntityAutoCrawl(input)) = task
        .input_payload
        .as_deref()
        .and_then(|payload| serde_json::from_str(payload).ok())
    {
        txn.execute(Statement::from_sql_and_values(DatabaseBackend::Postgres,
            "UPDATE crawl_entity_progress SET last_crawled_at=now(), updated_at=now(),
               last_crawled_round=CASE WHEN $3='completed' THEN GREATEST(last_crawled_round,$4::int) ELSE last_crawled_round END
             WHERE entity_type=$1 AND entity_id=$2 AND last_task_id=$5",
            [input.entity_type.as_str().into(),input.entity_id.into(),status.as_str().into(),
                input.crawl_round.saturating_add(1).into(),task.id.into()])).await?;
    }
    let row = crawl_task::Model::find_by_statement(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE crawl_task SET status=$2, total_codes=GREATEST(total_codes,$3), error_message=$4,
            completed_at=now(),revision=revision+1 WHERE id=$1 RETURNING *",
        [
            task.id.into(),
            status.as_str().into(),
            total.into(),
            error.map(str::to_owned).into(),
        ],
    ))
    .one(txn)
    .await?
    .ok_or_else(|| DbErr::RecordNotFound("locked task".to_owned()))?;
    task_entity_to_domain(row)
}

/// Run only after the previous worker has stopped and before the next claim.
pub(crate) async fn recover(db: &DatabaseConnection) -> Result<(), DbErr> {
    let txn = db.begin().await?;
    let rows = crawl_task::Model::find_by_statement(Statement::from_string(
        DatabaseBackend::Postgres,
        "SELECT * FROM crawl_task WHERE status IN ('running','cancelling') ORDER BY id FOR UPDATE",
    ))
    .all(&txn)
    .await?;
    for row in rows {
        let task = task_entity_to_domain(row)?;
        // Older workers persisted code rows and counters in separate commits.
        txn.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE crawl_task SET success_count=counts.ok, fail_count=counts.failed,
                 skip_count=counts.skipped, partial_count=counts.partial
             FROM (SELECT count(*) FILTER (WHERE status='success')::int AS ok,
                          count(*) FILTER (WHERE status='failed')::int AS failed,
                          count(*) FILTER (WHERE status='skipped')::int AS skipped,
                          count(*) FILTER (WHERE status='partial')::int AS partial
                   FROM crawl_code_result WHERE task_id=$1) counts WHERE id=$1",
            [task.id.into()],
        ))
        .await?;
        let (status, error) = if task.status == TaskStatus::Cancelling {
            (TaskStatus::Cancelled, None)
        } else {
            (
                TaskStatus::Interrupted,
                Some("Worker stopped during execution"),
            )
        };
        finish_locked(&txn, &task, &status, task.total_codes, error).await?;
    }
    txn.commit().await
}

pub(crate) async fn successful_pages(db: &DatabaseConnection, id: i64) -> Result<i64, DbErr> {
    db.query_one(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT count(*) AS n FROM crawl_page_result WHERE task_id=$1 AND status='success'",
        [id.into()],
    ))
    .await?
    .ok_or_else(|| DbErr::Custom("Missing count".to_owned()))?
    .try_get("", "n")
}
