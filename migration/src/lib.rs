pub use sea_orm_migration::prelude::*;

mod m20250807_073903_create_users_table;
mod m20250807_073910_create_devices_table;
mod m20250807_073914_create_uploaded_files_table;
mod m20250807_073919_create_user_auth_table;
mod m20250807_074248_seed_initial_data;
mod m20250809_120000_create_basic_tables;
mod m20250809_121000_create_record_table;
mod m20250809_122000_create_junction_tables;
mod m20250809_123000_create_links_table;
mod m20250809_124000_seed_default_data;
mod m20250809_125000_create_tag_tables;
mod m20250813_130000_create_admin_user;
mod m20260408_000001_create_search_tables;
mod m20260421_000001_create_user_record_interaction_table;
mod m20260422_000001_add_viewed_index;
mod m20260428_000001_create_crawl_tables;
mod m20260428_000002_collapse_duplicate_links;
mod m20260509_000001_add_record_date_index;
mod m20260714_000001_create_crawl_entity_progress;
mod m20260827_000001_add_record_detail_indexes;

mod m20261114_000001_create_search_index_state;
mod m20261114_000002_index_postgres_search;

mod m20261202_000001_crawl_lifecycle;
mod m20261202_000002_crawl_media;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20250807_073903_create_users_table::Migration),
            Box::new(m20250807_073910_create_devices_table::Migration),
            Box::new(m20250807_073914_create_uploaded_files_table::Migration),
            Box::new(m20250807_073919_create_user_auth_table::Migration),
            Box::new(m20250807_074248_seed_initial_data::Migration),
            Box::new(m20250809_120000_create_basic_tables::Migration),
            Box::new(m20250809_121000_create_record_table::Migration),
            Box::new(m20250809_122000_create_junction_tables::Migration),
            Box::new(m20250809_123000_create_links_table::Migration),
            Box::new(m20250809_125000_create_tag_tables::Migration),
            Box::new(m20250809_124000_seed_default_data::Migration),
            Box::new(m20250813_130000_create_admin_user::Migration),
            Box::new(m20260408_000001_create_search_tables::Migration),
            Box::new(m20260421_000001_create_user_record_interaction_table::Migration),
            Box::new(m20260422_000001_add_viewed_index::Migration),
            Box::new(m20260428_000001_create_crawl_tables::Migration),
            Box::new(m20260428_000002_collapse_duplicate_links::Migration),
            Box::new(m20260509_000001_add_record_date_index::Migration),
            Box::new(m20260714_000001_create_crawl_entity_progress::Migration),
            Box::new(m20260827_000001_add_record_detail_indexes::Migration),
            Box::new(m20261114_000001_create_search_index_state::Migration),
            Box::new(m20261114_000002_index_postgres_search::Migration),
            Box::new(m20261202_000001_crawl_lifecycle::Migration),
            Box::new(m20261202_000002_crawl_media::Migration),
        ]
    }
}
