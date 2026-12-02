use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE crawl_media_manifest (
                    record_id varchar PRIMARY KEY REFERENCES record(id) ON DELETE CASCADE ON UPDATE CASCADE,
                    sources jsonb NOT NULL CHECK (jsonb_typeof(sources) = 'array')
                );
                CREATE INDEX idx_crawl_media_legacy_partial ON crawl_code_result(record_id)
                    WHERE status = 'partial' AND record_id IS NOT NULL",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "DROP INDEX idx_crawl_media_legacy_partial; DROP TABLE crawl_media_manifest",
            )
            .await?;
        Ok(())
    }
}
