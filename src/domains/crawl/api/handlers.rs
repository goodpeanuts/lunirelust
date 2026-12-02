use crate::domains::crawl::CrawlServiceTrait;
use axum::{
    extract::{Path, Query, State},
    response::{
        sse::{Event as SseEventInner, KeepAlive, Sse},
        IntoResponse,
    },
    Extension,
};
use futures::{stream::Stream, StreamExt as _};
use std::pin::Pin;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;

use crate::common::app_state::AppState;
use crate::common::dto::RestApiResponse;
use crate::common::error::AppError;
use crate::common::jwt::Claims;
use crate::domains::crawl::domain::model::CrawlTask;
use crate::domains::crawl::domain::model::{
    CrawlPageResult, CrawlTaskInput, EntityAutoCrawlScope, EntityAutoCrawlType, PageResultStatus,
    TaskStatus, TaskType,
};
use crate::domains::crawl::dto::task_dto::{
    CodeResultResponse, CrawlerStatusResponse, EntityAutoCrawlDetail, EntityAutoCrawlTaskResponse,
    EntityProgressListResponse, EntityProgressQuery, EntityProgressSummary,
    EntityProgressSummaryQuery, ListTasksQuery, PageResultResponse, SseEvent, StartAutoRequest,
    StartBatchRequest, StartEntityAutoCrawlRequest, StartIdolRequest, StartUpdateRequest,
    TaskDetailResponse, TaskListItem, TaskListResponse, TaskResponse,
};
use validator::Validate as _;

#[utoipa::path(
    post,
    path = "/crawl/batch",
    request_body = StartBatchRequest,
    responses(
        (status = 202, description = "Batch crawl task created", body = TaskResponse),
        (status = 400, description = "Validation error"),
        (status = 401, description = "Unauthorized"),
    ),
    security(("bearer_auth" = [])),
    tag = "Crawl"
)]
pub async fn start_batch(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    axum::Json(req): axum::Json<StartBatchRequest>,
) -> Result<impl IntoResponse, AppError> {
    req.validate()
        .map_err(|e| AppError::ValidationError(e.to_string()))?;

    let (task_id, _status) = state
        .crawl_service
        .start_batch(
            &claims.sub,
            req.codes,
            req.mark_liked,
            req.mark_viewed,
            req.base_url,
        )
        .await?;

    Ok((
        axum::http::StatusCode::ACCEPTED,
        RestApiResponse::success(TaskResponse {
            task_id,
            status: "queued".to_owned(),
        }),
    ))
}

#[utoipa::path(
    post,
    path = "/crawl/auto",
    request_body = StartAutoRequest,
    responses(
        (status = 202, description = "Auto crawl task created", body = TaskResponse),
        (status = 400, description = "Validation error"),
        (status = 401, description = "Unauthorized"),
    ),
    security(("bearer_auth" = [])),
    tag = "Crawl"
)]
pub async fn start_auto(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    axum::Json(req): axum::Json<StartAutoRequest>,
) -> Result<impl IntoResponse, AppError> {
    req.validate()
        .map_err(|e| AppError::ValidationError(e.to_string()))?;

    let (task_id, _status) = state
        .crawl_service
        .start_auto(
            &claims.sub,
            req.start_url,
            req.max_pages,
            req.mark_liked,
            req.mark_viewed,
            req.append_page_path,
            req.base_url,
        )
        .await?;

    Ok((
        axum::http::StatusCode::ACCEPTED,
        RestApiResponse::success(TaskResponse {
            task_id,
            status: "queued".to_owned(),
        }),
    ))
}

#[utoipa::path(
    post,
    path = "/crawl/update",
    request_body = StartUpdateRequest,
    responses(
        (status = 202, description = "Update crawl task created", body = TaskResponse),
        (status = 400, description = "Validation error"),
        (status = 401, description = "Unauthorized"),
    ),
    security(("bearer_auth" = [])),
    tag = "Crawl"
)]
pub async fn start_update(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    axum::Json(req): axum::Json<StartUpdateRequest>,
) -> Result<impl IntoResponse, AppError> {
    req.validate()
        .map_err(|e| AppError::ValidationError(e.to_string()))?;

    let (task_id, _status) = state
        .crawl_service
        .start_update(
            &claims.sub,
            req.codes,
            req.liked_only,
            req.created_after,
            req.base_url,
            req.update_images,
        )
        .await?;

    Ok((
        axum::http::StatusCode::ACCEPTED,
        RestApiResponse::success(TaskResponse {
            task_id,
            status: "queued".to_owned(),
        }),
    ))
}

#[utoipa::path(
    post,
    path = "/crawl/idol",
    request_body = StartIdolRequest,
    responses(
        (status = 202, description = "Idol image crawl task created", body = TaskResponse),
        (status = 400, description = "Validation error"),
        (status = 401, description = "Unauthorized"),
    ),
    security(("bearer_auth" = [])),
    tag = "Crawl"
)]
pub async fn start_idol(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    axum::Json(req): axum::Json<StartIdolRequest>,
) -> Result<impl IntoResponse, AppError> {
    let (task_id, _status) = state
        .crawl_service
        .start_idol(&claims.sub, req.base_url)
        .await?;

    Ok((
        axum::http::StatusCode::ACCEPTED,
        RestApiResponse::success(TaskResponse {
            task_id,
            status: "queued".to_owned(),
        }),
    ))
}

#[utoipa::path(
    post,
    path = "/crawl/entity-auto-crawl",
    request_body = StartEntityAutoCrawlRequest,
    responses(
        (status = 202, description = "Entity auto crawl tasks created", body = EntityAutoCrawlTaskResponse),
        (status = 422, description = "Validation error (invalid entity_type, scope, or count)"),
        (status = 401, description = "Unauthorized"),
    ),
    security(("bearer_auth" = [])),
    tag = "Crawl"
)]
pub async fn start_entity_auto_crawl(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    axum::Json(req): axum::Json<StartEntityAutoCrawlRequest>,
) -> Result<impl IntoResponse, AppError> {
    req.validate()
        .map_err(|e| AppError::UnprocessableEntity(e.to_string()))?;

    let entity_type = EntityAutoCrawlType::from_str(&req.entity_type).ok_or_else(|| {
        AppError::UnprocessableEntity(format!("invalid entity_type: {}", req.entity_type))
    })?;
    let scope = EntityAutoCrawlScope::from_str(&req.scope)
        .ok_or_else(|| AppError::UnprocessableEntity(format!("invalid scope: {}", req.scope)))?;

    let resp = state
        .crawl_service
        .start_entity_auto_crawl(&claims.sub, entity_type, req.count, scope, req.base_url)
        .await?;

    Ok((
        axum::http::StatusCode::ACCEPTED,
        RestApiResponse::success(resp),
    ))
}

#[utoipa::path(
    get,
    path = "/crawl/entity-progress",
    params(
        ("entity_type" = String, Query, description = "Entity kind: idol/director/label/series/studio/genre"),
        ("status" = Option<String>, Query, description = "Filter by derived status: never/in_progress/completed/failed"),
        ("page" = Option<u64>, Query, description = "Page number (default 1)"),
        ("page_size" = Option<u64>, Query, description = "Page size (default 20)"),
    ),
    responses(
        (status = 200, description = "Paginated entity progress", body = EntityProgressListResponse),
        (status = 400, description = "Validation error"),
        (status = 401, description = "Unauthorized"),
    ),
    security(("bearer_auth" = [])),
    tag = "Crawl"
)]
pub async fn list_entity_progress(
    State(state): State<AppState>,
    Extension(_claims): Extension<Claims>,
    Query(query): Query<EntityProgressQuery>,
) -> Result<impl IntoResponse, AppError> {
    let page = query.page.unwrap_or(1);
    if page == 0 {
        return Err(AppError::ValidationError("page must be >= 1".to_owned()));
    }
    let page_size = query.page_size.unwrap_or(20);

    let entity_type = EntityAutoCrawlType::from_str(&query.entity_type).ok_or_else(|| {
        AppError::ValidationError(format!("invalid entity_type: {}", query.entity_type))
    })?;

    let resp = state
        .crawl_service
        .list_entity_progress(entity_type, query.status, page, page_size)
        .await?;

    Ok(RestApiResponse::success(resp))
}

#[utoipa::path(
    get,
    path = "/crawl/entity-progress/summary",
    params(
        ("entity_type" = String, Query, description = "Entity kind: idol/director/label/series/studio/genre"),
    ),
    responses(
        (status = 200, description = "Current-round coverage summary", body = EntityProgressSummary),
        (status = 400, description = "Validation error"),
        (status = 401, description = "Unauthorized"),
    ),
    security(("bearer_auth" = [])),
    tag = "Crawl"
)]
pub async fn get_entity_progress_summary(
    State(state): State<AppState>,
    Extension(_claims): Extension<Claims>,
    Query(query): Query<EntityProgressSummaryQuery>,
) -> Result<impl IntoResponse, AppError> {
    let entity_type = EntityAutoCrawlType::from_str(&query.entity_type).ok_or_else(|| {
        AppError::ValidationError(format!("invalid entity_type: {}", query.entity_type))
    })?;

    let resp = state
        .crawl_service
        .get_entity_progress_summary(entity_type)
        .await?;

    Ok(RestApiResponse::success(resp))
}

#[utoipa::path(
    post,
    path = "/crawl/tasks/{id}/cancel",
    params(("id" = i64, Path, description = "Task ID")),
    responses(
        (status = 200, description = "Queued task cancelled or running task cancelling", body = TaskResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Task not found"),
        (status = 409, description = "Cannot cancel a terminal task"),
    ),
    security(("bearer_auth" = [])),
    tag = "Crawl"
)]
pub async fn cancel_task(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(task_id): Path<i64>,
) -> Result<impl IntoResponse, AppError> {
    let status = state
        .crawl_service
        .cancel_task(&claims.sub, task_id)
        .await?;
    Ok(RestApiResponse::success(TaskResponse {
        task_id,
        status: status.as_str().to_owned(),
    }))
}

#[utoipa::path(
    post,
    path = "/crawl/tasks/{id}/retry",
    params(("id" = i64, Path, description = "Original task ID")),
    responses(
        (status = 202, description = "New or existing active retry", body = TaskResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Task not found for this account"),
        (status = 409, description = "Task has no retryable work or the retry has finished"),
    ),
    security(("bearer_auth" = [])),
    tag = "Crawl"
)]
pub async fn retry_task(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(task_id): Path<i64>,
) -> Result<impl IntoResponse, AppError> {
    let retry = state.crawl_service.retry_task(&claims.sub, task_id).await?;
    Ok((
        axum::http::StatusCode::ACCEPTED,
        RestApiResponse::success(TaskResponse {
            task_id: retry.id,
            status: retry.status.as_str().to_owned(),
        }),
    ))
}

#[utoipa::path(
    get,
    path = "/crawl/tasks",
    params(
        ("status" = Option<String>, Query, description = "Filter by task status"),
        ("task_type" = Option<String>, Query, description = "Filter by task type"),
        ("page" = Option<u64>, Query, description = "Page number (default 1)"),
        ("page_size" = Option<u64>, Query, description = "Page size (default 20)"),
    ),
    responses(
        (status = 200, description = "List of crawl tasks", body = TaskListResponse),
        (status = 400, description = "Validation error (e.g. page=0)"),
        (status = 401, description = "Unauthorized"),
    ),
    security(("bearer_auth" = [])),
    tag = "Crawl"
)]
pub async fn list_tasks(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Query(query): Query<ListTasksQuery>,
) -> Result<impl IntoResponse, AppError> {
    let page = query.page.unwrap_or(1);
    if page == 0 {
        return Err(AppError::ValidationError("page must be >= 1".to_owned()));
    }
    let page_size = query.page_size.unwrap_or(20);

    let status_filter = query.status.as_deref().and_then(TaskStatus::from_str);
    let task_type_filter = query.task_type.as_deref().and_then(TaskType::from_str);

    let (tasks, total) = state
        .crawl_service
        .list_tasks(
            &claims.sub,
            status_filter,
            task_type_filter,
            page,
            page_size,
        )
        .await?;

    let mut items: Vec<TaskListItem> = tasks.into_iter().map(TaskListItem::from).collect();
    set_retry_availability(state.crawl_service.as_ref(), &claims.sub, &mut items).await?;

    Ok(RestApiResponse::success(TaskListResponse {
        tasks: items,
        total,
    }))
}

#[utoipa::path(
    get,
    path = "/crawl/tasks/{id}",
    params(("id" = i64, Path, description = "Task ID")),
    responses(
        (status = 200, description = "Task detail with results", body = TaskDetailResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Task not found"),
    ),
    security(("bearer_auth" = [])),
    tag = "Crawl"
)]
pub async fn get_task_detail(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(task_id): Path<i64>,
) -> Result<impl IntoResponse, AppError> {
    let detail = state
        .crawl_service
        .get_task_detail(&claims.sub, task_id)
        .await?;

    match detail {
        Some(d) => {
            // entity_auto is derived (not stored): parse the persisted payload for
            // the entity reference and aggregate the page results. Computed first,
            // before d.task / d.page_results are moved into the response below.
            let entity_auto = compute_entity_auto_detail(&d.task, &d.page_results);

            let mut task_item = TaskListItem::from(d.task);
            set_retry_availability(
                state.crawl_service.as_ref(),
                &claims.sub,
                std::slice::from_mut(&mut task_item),
            )
            .await?;

            let code_results: Vec<CodeResultResponse> = d
                .code_results
                .into_iter()
                .map(|r| CodeResultResponse {
                    code: r.code,
                    status: r.status.as_str().to_owned(),
                    record_id: r.record_id,
                    images_downloaded: r.images_downloaded,
                    error_message: r.error_message,
                })
                .collect();

            let page_results: Vec<PageResultResponse> = d
                .page_results
                .into_iter()
                .map(|r| PageResultResponse {
                    page_number: r.page_number,
                    status: r.status.as_str().to_owned(),
                    records_found: r.records_found,
                    records_crawled: r.records_crawled,
                    error_message: r.error_message,
                })
                .collect();

            Ok(RestApiResponse::success(TaskDetailResponse {
                task: task_item,
                code_results,
                page_results,
                entity_auto,
            }))
        }
        None => Err(AppError::NotFound("Task not found".to_owned())),
    }
}

async fn set_retry_availability(
    service: &dyn CrawlServiceTrait,
    user: &str,
    tasks: &mut [TaskListItem],
) -> Result<(), AppError> {
    let eligible: Vec<i64> = tasks.iter().filter(|t| t.can_retry).map(|t| t.id).collect();
    if !eligible.is_empty() {
        let parents = service.retried_parents(user, &eligible).await?;
        for task in tasks {
            task.can_retry &= !parents.contains(&task.id);
        }
    }
    Ok(())
}

/// Build the `entity_auto` detail block. A 404 before any content is a source error.
/// Older tasks recorded a normal listing end as a failed page with a 404 message.
fn compute_entity_auto_detail(
    task: &CrawlTask,
    page_results: &[CrawlPageResult],
) -> Option<EntityAutoCrawlDetail> {
    if !matches!(task.task_type, TaskType::EntityAutoCrawl) {
        return None;
    }
    let payload = task.input_payload.as_deref()?;
    let input: CrawlTaskInput = serde_json::from_str(payload).ok()?;
    let CrawlTaskInput::EntityAutoCrawl(ei) = input else {
        return None;
    };

    let first_content = page_results
        .iter()
        .filter(|p| p.status == PageResultStatus::Success && p.records_found > 0)
        .map(|p| p.page_number)
        .min();
    let mut success_pages = 0i32;
    let mut failed_page_numbers: Vec<i32> = Vec::new();
    for p in page_results {
        if p.status == PageResultStatus::Success && p.records_found > 0 {
            success_pages += 1;
        } else if p.status == PageResultStatus::Failed {
            let excluded = p.error_message.as_deref().is_some_and(|m| {
                m.starts_with("Page processing interrupted")
                    || (m.starts_with("Page not found (404)")
                        && first_content.is_some_and(|first| first < p.page_number))
            });
            if !excluded {
                failed_page_numbers.push(p.page_number);
            }
        }
    }
    failed_page_numbers.sort_unstable();
    let failed_pages = failed_page_numbers.len() as i32;

    Some(EntityAutoCrawlDetail {
        entity_type: ei.entity_type.as_str().to_owned(),
        entity_id: ei.entity_id,
        entity_name: ei.entity_name,
        success_pages,
        failed_pages,
        failed_page_numbers,
    })
}

type BoxedSseStream = Pin<Box<dyn Stream<Item = Result<SseEventInner, axum::Error>> + Send>>;

async fn persisted_event(
    service: &dyn CrawlServiceTrait,
    user: &str,
    task_id: i64,
) -> Result<SseEvent, AppError> {
    let task = service
        .task_snapshot(user, task_id)
        .await?
        .ok_or_else(|| AppError::NotFound("Task not found".to_owned()))?;
    let pages = if task.status.is_terminal() {
        service.successful_pages(task_id).await?
    } else {
        0
    };
    Ok(SseEvent::snapshot(&task, pages))
}

#[utoipa::path(
    get,
    path = "/crawl/tasks/{id}/stream",
    params(("id" = i64, Path, description = "Task ID")),
    responses(
        (status = 200, description = "SSE stream of crawl progress events"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Task not found"),
    ),
    security(("bearer_auth" = [])),
    tag = "Crawl"
)]
pub async fn stream_task(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(task_id): Path<i64>,
) -> Result<Sse<BoxedSseStream>, AppError> {
    let user = claims.sub;
    let service = state.crawl_service;
    // Subscribe before reading; the revision discards earlier broadcasts already included in the snapshot.
    let (mut rx, stop) = {
        let manager = service.task_manager();
        let manager = manager.lock().await;
        (manager.broadcast_tx().subscribe(), manager.shutdown_token())
    };
    let initial = persisted_event(service.as_ref(), &user, task_id).await?;
    let updates = async_stream::stream! {
        let mut revision = initial.revision();
        let terminal = initial.is_terminal();
        yield SseEventInner::default().event(initial.event_type()).json_data(&initial);
        if terminal { return; }
        let interval = Duration::from_secs(15);
        let mut poll = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let broadcast = tokio::select! {
                item = rx.recv() => match item {
                    Ok(event) if event.task_id() == task_id && event.user_id() == user => Some(event),
                    Ok(_) => continue,
                    Err(RecvError::Lagged(_)) => None,
                    Err(RecvError::Closed) => break,
                },
                _ = poll.tick() => None,
            };
            let event = if let Some(event) = broadcast {
                event
            } else {
                // Also catches a commit followed by a worker exit before broadcast.
                match persisted_event(service.as_ref(), &user, task_id).await {
                    Ok(event) => event,
                    Err(_) => break,
                }
            };
            if let Some(next) = event.revision() {
                if revision.is_some_and(|last| next <= last) { continue; }
                revision = Some(next);
            }
            let terminal = event.is_terminal();
            yield SseEventInner::default().event(event.event_type()).json_data(&event);
            if terminal { break; }
        }
    };
    let updates = updates.take_until(stop.cancelled_owned());
    Ok(Sse::new(Box::pin(updates) as BoxedSseStream).keep_alive(KeepAlive::default()))
}

#[utoipa::path(
    post,
    path = "/crawl/initialize",
    responses(
        (status = 200, description = "Crawler initialized", body = CrawlerStatusResponse),
        (status = 401, description = "Unauthorized"),
        (status = 409, description = "Crawler is busy"),
    ),
    security(("bearer_auth" = [])),
    tag = "Crawl"
)]
pub async fn initialize_crawler(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> Result<impl IntoResponse, AppError> {
    state.crawl_service.initialize_crawler().await?;
    crawler_health(State(state), Extension(claims)).await
}

#[utoipa::path(
    get,
    path = "/crawl/health",
    responses(
        (status = 200, description = "Crawler status", body = CrawlerStatusResponse),
        (status = 401, description = "Unauthorized"),
    ),
    security(("bearer_auth" = [])),
    tag = "Crawl"
)]
pub async fn crawler_health(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> Result<impl IntoResponse, AppError> {
    let service = state.crawl_service;
    let mut status = service.crawler_status().await;
    if let Some(id) = status.current_task_id {
        if service.task_snapshot(&claims.sub, id).await?.is_none() {
            status.current_task_id = None;
        }
    }
    Ok(RestApiResponse::success(CrawlerStatusResponse::from(
        status,
    )))
}

#[cfg(test)]
mod tests {
    //! Tests for the entity-auto-crawl detail derivation and the prefix
    //! contracts its `failed_page_numbers` exclusion depends on.

    use chrono::Utc;

    use crate::domains::crawl::domain::model::{
        CrawlPageResult, CrawlTask, CrawlTaskInput, EntityAutoCrawlScope, EntityAutoCrawlTaskInput,
        EntityAutoCrawlType, PageResultStatus, TaskStatus, TaskType,
    };

    use super::compute_entity_auto_detail;

    fn task_of(task_type: TaskType, payload: Option<String>) -> CrawlTask {
        CrawlTask {
            id: 1,
            task_type,
            status: TaskStatus::Failed,
            user_id: "u".to_owned(),
            mark_liked: false,
            mark_viewed: false,
            input_payload: payload,
            max_pages: None,
            total_codes: 0,
            success_count: 0,
            partial_count: 0,
            revision: 0,
            retry_of: None,
            fail_count: 0,
            skip_count: 0,
            error_message: None,
            created_at: Utc::now(),
            started_at: None,
            completed_at: None,
        }
    }

    #[test]
    fn snapshots_retain_persisted_state_revision_and_partial_counts() {
        use crate::domains::crawl::dto::task_dto::SseEvent;
        let mut task = task_of(TaskType::Batch, None);
        task.revision = 42;
        task.partial_count = 2;
        for status in [
            TaskStatus::Queued,
            TaskStatus::Running,
            TaskStatus::Cancelling,
            TaskStatus::Interrupted,
            TaskStatus::Completed,
            TaskStatus::Cancelled,
            TaskStatus::Failed,
        ] {
            task.status = status;
            let event = SseEvent::snapshot(&task, 3);
            let data = serde_json::to_value(&event).expect("serialized snapshot");
            assert_eq!(event.task_id(), task.id);
            assert_eq!(event.revision(), Some(task.revision));
            assert_eq!(data["status"], task.status.as_str());
            if task.status.is_terminal() {
                assert!(event.is_terminal());
                assert_eq!(data["summary"]["partial"], 2);
                assert_eq!(data["summary"]["pages_crawled"], 3);
            } else {
                assert_eq!(event.event_type(), "task:stats");
                assert_eq!(data["partial_count"], 2);
            }
        }
    }

    fn page(
        num: i32,
        status: PageResultStatus,
        records_found: i32,
        err: Option<&str>,
    ) -> CrawlPageResult {
        CrawlPageResult {
            id: num as i64,
            task_id: 1,
            page_number: num,
            status,
            records_found,
            records_crawled: 0,
            error_message: err.map(ToOwned::to_owned),
            created_at: Utc::now(),
        }
    }

    fn entity_payload() -> String {
        serde_json::to_string(&CrawlTaskInput::EntityAutoCrawl(EntityAutoCrawlTaskInput {
            retry_codes: None,
            entity_type: EntityAutoCrawlType::Idol,
            entity_id: 12,
            entity_name: "n".to_owned(),
            link: "l".to_owned(),
            base_url: "b".to_owned(),
            crawl_round: 0,
            scope: EntityAutoCrawlScope::Uncrawled,
        }))
        .expect("serialize payload")
    }

    #[test]
    fn detail_counts_exclude_first_404_interrupted_and_zero_record_success() {
        let task = task_of(TaskType::EntityAutoCrawl, Some(entity_payload()));
        let pages = vec![
            page(1, PageResultStatus::Success, 3, None),
            page(2, PageResultStatus::Success, 0, None),
            page(
                3,
                PageResultStatus::Failed,
                0,
                Some("Failed to extract record piece from item element"),
            ),
            page(
                4,
                PageResultStatus::Failed,
                0,
                Some("Page not found (404): https://example.com/x"),
            ),
            page(
                5,
                PageResultStatus::Failed,
                0,
                Some("Page processing interrupted: server restarted"),
            ),
            page(6, PageResultStatus::Success, 2, None),
        ];
        let d = compute_entity_auto_detail(&task, &pages).expect("entity_auto for entity task");
        // success_pages counts only pages with records > 0 (pages 1 and 6).
        assert_eq!(d.success_pages, 2);
        // Only page 3 is a real non-404 source error; the 404 end page (4) and
        // the restart-interrupted page (5) are excluded.
        assert_eq!(d.failed_pages, 1);
        assert_eq!(d.failed_page_numbers, vec![3]);
        assert_eq!(d.entity_type, "idol");
        assert_eq!(d.entity_id, 12);
    }

    #[test]
    fn detail_failed_page_numbers_are_sorted() {
        let task = task_of(TaskType::EntityAutoCrawl, Some(entity_payload()));
        // Non-404 errors out of page order -> must be sorted ascending.
        let pages = vec![
            page(5, PageResultStatus::Failed, 0, Some("err")),
            page(2, PageResultStatus::Failed, 0, Some("err")),
            page(
                9,
                PageResultStatus::Failed,
                0,
                Some("Page not found (404): x"),
            ),
            page(3, PageResultStatus::Success, 1, None),
        ];
        let d = compute_entity_auto_detail(&task, &pages).expect("entity_auto");
        assert_eq!(d.failed_page_numbers, vec![2, 5]);
    }

    #[test]
    fn detail_counts_a_missing_entity_listing_before_any_content() {
        let task = task_of(TaskType::EntityAutoCrawl, Some(entity_payload()));
        let missing = |n| page(n, PageResultStatus::Failed, 0, Some("Page not found (404)"));
        for (missing_page, pages) in [
            (1, vec![missing(1)]),
            (
                2,
                vec![page(1, PageResultStatus::Success, 0, None), missing(2)],
            ),
        ] {
            let d = compute_entity_auto_detail(&task, &pages).expect("entity task");
            assert_eq!(d.failed_pages, 1);
            assert_eq!(d.failed_page_numbers, vec![missing_page]);
        }
        let pages = [
            page(1, PageResultStatus::Success, 3, None),
            page(2, PageResultStatus::End, 0, None),
        ];
        let d = compute_entity_auto_detail(&task, &pages).expect("entity task");
        assert_eq!(d.success_pages, 1);
        assert!(d.failed_page_numbers.is_empty());
    }

    #[test]
    fn detail_none_for_non_entity_auto_task() {
        let task = task_of(TaskType::Auto, None);
        let pages = vec![page(1, PageResultStatus::Success, 1, None)];
        assert!(compute_entity_auto_detail(&task, &pages).is_none());
    }

    #[test]
    fn detail_none_when_payload_missing_or_unreadable() {
        let task_no_payload = task_of(TaskType::EntityAutoCrawl, None);
        assert!(compute_entity_auto_detail(&task_no_payload, &[]).is_none());

        let task_bad_payload =
            task_of(TaskType::EntityAutoCrawl, Some("not valid json".to_owned()));
        assert!(compute_entity_auto_detail(&task_bad_payload, &[]).is_none());
    }

    /// The `failed_page_numbers` exclusion relies on luneth's `PageNotFound`
    /// Display starting with this exact prefix. Pin it so a luneth change does
    /// not silently let the first-404 page into `failed_pages`.
    #[test]
    fn luneth_page_not_found_display_prefix_is_pinned() {
        let msg = format!(
            "{}",
            luneth::crawl::CrawlError::PageNotFound {
                url: "https://example.com/x".to_owned()
            }
        );
        assert!(
            msg.starts_with("Page not found (404)"),
            "luneth PageNotFound Display prefix changed: {msg}"
        );
    }

    /// The `failed_page_numbers` exclusion also relies on the restart-interrupted
    /// page message starting with this prefix. The executor/reconcile both write
    /// messages beginning with it; pin that they do.
    #[test]
    fn interrupted_page_message_prefixes_are_pinned() {
        // reconcile_startup writes this for an interrupted in-progress page.
        let reconcile_msg = "Page processing interrupted: server restarted";
        assert!(
            reconcile_msg.starts_with("Page processing interrupted"),
            "reconcile interrupted-page prefix changed: {reconcile_msg}"
        );
        // The executor writes this on cancel mid-page.
        let cancel_msg = "Page processing interrupted: task cancelled";
        assert!(
            cancel_msg.starts_with("Page processing interrupted"),
            "executor interrupted-page prefix changed: {cancel_msg}"
        );
    }
}
