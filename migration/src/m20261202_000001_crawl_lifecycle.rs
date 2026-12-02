use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(
            "ALTER TABLE crawl_task ADD COLUMN revision bigint NOT NULL DEFAULT 0,
                ADD COLUMN partial_count integer NOT NULL DEFAULT 0,
                ADD COLUMN retry_of bigint REFERENCES crawl_task(id) ON DELETE SET NULL;
             CREATE UNIQUE INDEX idx_crawl_task_retry_of ON crawl_task(retry_of) WHERE retry_of IS NOT NULL;
             UPDATE crawl_task t SET partial_count=p.n, success_count=GREATEST(0,t.success_count-p.n)
             FROM (SELECT task_id,count(*)::int AS n FROM crawl_code_result
                   WHERE status='partial' GROUP BY task_id) p WHERE t.id=p.task_id;"
        ).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(
            "UPDATE crawl_task SET success_count=success_count+partial_count,
                 status=CASE WHEN status='interrupted' THEN 'failed'
                             WHEN status='cancelling' THEN 'cancelled' ELSE status END,
                 completed_at=CASE WHEN status='cancelling' THEN now() ELSE completed_at END;
             ALTER TABLE crawl_task DROP COLUMN retry_of, DROP COLUMN partial_count, DROP COLUMN revision;"
        ).await?;
        Ok(())
    }
}
