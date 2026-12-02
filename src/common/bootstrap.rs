use std::sync::Arc;

use sea_orm::DatabaseConnection;
use tokio::sync::{broadcast, Mutex};

use crate::common::config::Config;
use crate::domains::auth::{AuthService, AuthServiceTrait};
use crate::domains::crawl::{CrawlRepo, CrawlService, CrawlServiceTrait, CrawlTaskManager};
use crate::domains::device::{DeviceService, DeviceServiceTrait};
use crate::domains::file::{FileService, FileServiceTrait};
use crate::domains::luna::{
    infra::impl_service::file::FileService as LunaFileService, infra::RecordRepo, LunaService,
    LunaServiceTrait,
};
use crate::domains::search::{SearchService, SearchServiceTrait};
use crate::domains::user::{InteractionRepo, InteractionRepository, UserServiceTrait};
use crate::{common::app_state::AppState, domains::user::UserService};

use tracing_subscriber::{layer::SubscriberExt as _, util::SubscriberInitExt as _};

/// Constructs and wires all application services and returns a configured `AppState`.
pub fn build_app_state(pool: &DatabaseConnection, config: Config) -> AppState {
    let file_service: Arc<dyn FileServiceTrait> =
        FileService::create_service(config.clone(), pool.clone());
    let user_service: Arc<dyn UserServiceTrait> =
        UserService::create_service(pool.clone(), Arc::clone(&file_service));
    let auth_service: Arc<dyn AuthServiceTrait> =
        AuthService::create_service(pool.clone(), Arc::clone(&user_service));
    let device_service: Arc<dyn DeviceServiceTrait> = DeviceService::create_service(pool.clone());
    let luna_service: Arc<dyn LunaServiceTrait> =
        LunaService::create_service(config.clone(), pool.clone());
    let search_service: Arc<dyn SearchServiceTrait> =
        SearchService::create_service(config.clone(), pool.clone());

    // Crawl service wiring
    let interaction_repo: Arc<dyn InteractionRepository + Send + Sync> = Arc::new(InteractionRepo);
    let record_repo: Arc<dyn crate::domains::luna::RecordRepository + Send + Sync> =
        Arc::new(RecordRepo);
    let crawl_repo: Arc<dyn crate::domains::crawl::CrawlTaskRepository + Send + Sync> =
        Arc::new(CrawlRepo);
    let entity_repo: Arc<dyn crate::domains::crawl::EntityProgressRepository + Send + Sync> =
        Arc::new(CrawlRepo);

    let luna_file_service: Arc<dyn crate::domains::luna::FileServiceTrait + Send + Sync> =
        Arc::new(LunaFileService::new(config.clone()));

    let (broadcast_tx, _) = broadcast::channel(1024);
    let task_manager = Arc::new(Mutex::new(CrawlTaskManager::new(broadcast_tx)));
    let crawl_service: Arc<CrawlService> = Arc::new(CrawlService::new(
        pool.clone(),
        config.clone(),
        crawl_repo,
        entity_repo,
        interaction_repo,
        record_repo,
        luna_file_service,
        task_manager,
    ));

    let crawl_service_trait: Arc<dyn CrawlServiceTrait> = crawl_service.clone();

    AppState::new(
        config,
        auth_service,
        user_service,
        device_service,
        file_service,
        luna_service,
        search_service,
        crawl_service_trait,
    )
}

/// Setup tracing for the application.
pub fn setup_tracing() {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,sqlx=warn,tower_http=info,axum::rejection=trace".into()),
        )
        .with(
            tracing_subscriber::fmt::layer()
                .with_file(true)
                .with_line_number(true)
                .with_thread_ids(true)
                .with_thread_names(true)
                .with_target(true)
                .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE),
        )
        .init();
}

/// Shutdown signal handler
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler");
        tokio::select! {result=tokio::signal::ctrl_c()=>result.expect("install Ctrl-C handler"),_signal=term.recv()=>{}}
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c()
        .await
        .expect("install Ctrl-C handler");
}
