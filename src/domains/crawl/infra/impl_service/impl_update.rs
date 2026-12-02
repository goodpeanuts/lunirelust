use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};
use tokio_util::sync::CancellationToken;

use crate::common::error::AppError;
use crate::domains::crawl::domain::service::CrawlerTrait;
use crate::entities::{record, user_record_interaction};

use super::impl_helpers::ProcessResult;
use super::{CrawlService, TaskOutcome};

impl CrawlService {
    pub(super) async fn resolve_update_targets(
        &self,
        user_id: &str,
        liked_only: bool,
        created_after: Option<&str>,
    ) -> Result<Vec<String>, AppError> {
        let mut query = record::Entity::find();

        if liked_only {
            query = query.filter(
                record::Column::Id.in_subquery(
                    sea_orm::sea_query::Query::select()
                        .column(user_record_interaction::Column::RecordId)
                        .from(user_record_interaction::Entity)
                        .and_where(
                            sea_orm::sea_query::Expr::col(user_record_interaction::Column::UserId)
                                .eq(user_id),
                        )
                        .and_where(
                            sea_orm::sea_query::Expr::col(user_record_interaction::Column::Liked)
                                .eq(true),
                        )
                        .to_owned(),
                ),
            );
        }

        if let Some(date_str) = created_after {
            let date = chrono::NaiveDate::parse_from_str(date_str, "%Y-%m-%d").map_err(|_e| {
                AppError::ValidationError(format!(
                    "Invalid created_after date format: {date_str}. Expected YYYY-MM-DD"
                ))
            })?;
            query = query.filter(record::Column::CreateTime.gte(date));
        }

        let records = query.all(&self.db).await.map_err(AppError::DatabaseError)?;
        Ok(records.into_iter().map(|r| r.id).collect())
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) async fn execute_update_task(
        &self,
        task_id: i64,
        target_ids: Vec<String>,
        user_id: String,
        crawler: &dyn CrawlerTrait,
        cancel_token: CancellationToken,
        update_images: bool,
        media_only: &[String],
    ) -> Result<TaskOutcome, sea_orm::DbErr> {
        let mut fail_count = 0i32;
        let total_codes = target_ids.len() as i32;

        for record_id in &target_ids {
            if cancel_token.is_cancelled() {
                break;
            }
            let Some(status) = self
                .process_update_code(
                    task_id,
                    &user_id,
                    record_id,
                    update_images,
                    media_only.contains(record_id),
                    crawler,
                )
                .await?
            else {
                break;
            };
            fail_count += i32::from(status == ProcessResult::Failed);
            self.emit_stats_async(task_id).await?;
        }

        Ok(TaskOutcome::from_counts(
            &cancel_token,
            total_codes,
            fail_count,
        ))
    }
}
