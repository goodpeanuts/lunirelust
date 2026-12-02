#![allow(clippy::unwrap_used)]

use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::response::Response;

use lunirelust::common::dto::RestApiResponse;

mod test_helpers;

use test_helpers::{deserialize_json_body, request_with_auth, request_with_auth_and_body};

#[tokio::test]
async fn test_batch_rejects_empty_codes() {
    let body = serde_json::json!({
        "codes": [],
        "mark_liked": false,
        "mark_viewed": false
    });
    let resp: Response<Body> =
        request_with_auth_and_body(Method::POST, "/crawl/batch", &body).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_auto_rejects_zero_max_pages() {
    let body = serde_json::json!({
        "start_url": "https://example.com",
        "max_pages": 0
    });
    let resp: Response<Body> = request_with_auth_and_body(Method::POST, "/crawl/auto", &body).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_update_rejects_no_filters() {
    let body = serde_json::json!({
        "liked_only": false
    });
    let resp: Response<Body> =
        request_with_auth_and_body(Method::POST, "/crawl/update", &body).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_list_tasks_returns_ok() {
    let resp: Response<Body> = request_with_auth(Method::GET, "/crawl/tasks").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let (_, body) = resp.into_parts();
    let result: RestApiResponse<serde_json::Value> = deserialize_json_body(body).await.unwrap();
    assert!(result.0.data.is_some());
}

#[tokio::test]
async fn test_get_task_detail_not_found() {
    let resp: Response<Body> = request_with_auth(Method::GET, "/crawl/tasks/999999").await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_cancel_nonexistent_task() {
    let resp: Response<Body> = request_with_auth(Method::POST, "/crawl/tasks/999999/cancel").await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_batch_creates_task() {
    let body = serde_json::json!({
        "codes": ["ABC-123", "DEF-456"],
        "mark_liked": true,
        "mark_viewed": false
    });
    let resp: Response<Body> =
        request_with_auth_and_body(Method::POST, "/crawl/batch", &body).await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let (_, body) = resp.into_parts();
    let result: RestApiResponse<serde_json::Value> = deserialize_json_body(body).await.unwrap();
    let data = result.0.data.unwrap();
    assert!(data["task_id"].as_i64().unwrap() > 0);
    let status = data["status"].as_str().unwrap();
    assert!(status == "running" || status == "queued");
}

#[tokio::test]
async fn test_update_with_future_date_returns_error() {
    let body = serde_json::json!({
        "liked_only": false,
        "created_after": "2099-12-31"
    });
    let resp: Response<Body> =
        request_with_auth_and_body(Method::POST, "/crawl/update", &body).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

async fn signed_in_owner(db: &sea_orm::DatabaseConnection) -> String {
    use sea_orm::{ConnectionTrait as _, DatabaseBackend, Statement};
    db.query_one(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT id FROM users WHERE username=$1",
        [test_helpers::TEST_CLIENT_ID.into()],
    ))
    .await
    .unwrap()
    .unwrap()
    .try_get("", "id")
    .unwrap()
}

/// Insert directly to simulate a task committed immediately before a process exits.
#[tokio::test]
async fn queued_task_can_be_cancelled_without_an_in_memory_entry() {
    use sea_orm::{ConnectionTrait as _, DatabaseBackend, Statement};
    let db = test_helpers::setup_test_db()
        .await
        .expect("isolated database");
    let row = db.query_one(Statement::from_sql_and_values(DatabaseBackend::Postgres,
        "INSERT INTO crawl_task (task_type,status,user_id,created_at) VALUES ('batch','queued',$1,now()) RETURNING id",
        [signed_in_owner(&db).await.into()])).await.unwrap().unwrap();
    let id: i64 = row.try_get("", "id").unwrap();
    let path = format!("/crawl/tasks/{id}/cancel");
    for _ in 0..2 {
        let response = request_with_auth(Method::POST, &path).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body: RestApiResponse<serde_json::Value> =
            deserialize_json_body(response.into_body()).await.unwrap();
        assert_eq!(body.0.data.unwrap()["status"], "cancelled");
    }
}

#[test]
fn retry_and_durable_health_are_present_in_the_crawl_contract() {
    use lunirelust::domains::crawl::CrawlApiDoc;
    use utoipa::OpenApi as _;
    let api = serde_json::to_value(CrawlApiDoc::openapi()).unwrap();
    assert!(api["paths"]["/crawl/tasks/{id}/retry"]["post"].is_object());
    let item = &api["components"]["schemas"]["TaskListItem"]["properties"];
    for key in ["revision", "can_retry", "retry_of", "partial_count"] {
        assert!(item.get(key).is_some(), "{key}");
    }
    let health = &api["components"]["schemas"]["CrawlerStatusResponse"]["properties"];
    for key in [
        "worker_status",
        "browser_status",
        "current_task_id",
        "last_error",
    ] {
        assert!(health.get(key).is_some(), "{key}");
    }
}

fn event_data(bytes: &[u8]) -> serde_json::Value {
    let raw = std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .unwrap();
    serde_json::from_str(raw).unwrap()
}

/// The router is wired normally, with synthetic claims and a dormant worker so
/// the test controls the precise order of database commits and SSE broadcasts.
#[tokio::test]
async fn stream_filters_stale_or_foreign_events_and_replays_a_terminal_snapshot_on_lag() {
    use axum::{http::Request, Extension};
    use futures::StreamExt as _;
    use lunirelust::common::{bootstrap::build_app_state, config::Config, jwt::Claims};
    use lunirelust::domains::crawl::{crawl_routes, dto::task_dto::SseEvent};
    use sea_orm::{ConnectionTrait as _, DatabaseBackend, Statement};
    use tokio::time::{timeout, Duration};
    use tower::ServiceExt as _;

    let db = test_helpers::setup_test_db().await.unwrap();
    let owner = test_helpers::TEST_USER_ID;
    let state = build_app_state(&db, Config::from_env().unwrap());
    let manager = state.crawl_service.task_manager();
    let id: i64 = db.query_one(Statement::from_sql_and_values(DatabaseBackend::Postgres,
        "INSERT INTO crawl_task (task_type,status,user_id,total_codes,revision,created_at) VALUES ('batch','running',$1,4,5,now()) RETURNING id",
        [owner.into()])).await.unwrap().unwrap().try_get("","id").unwrap();
    let url = format!("/tasks/{id}/stream");
    let route = |user: &str| {
        crawl_routes()
            .with_state(state.clone())
            .layer(Extension(Claims {
                sub: user.to_owned(),
                iat: 0,
                exp: usize::MAX,
            }))
    };
    let request = || Request::builder().uri(&url).body(Body::empty()).unwrap();
    let foreign = route("another-owner").oneshot(request()).await.unwrap();
    assert_eq!(foreign.status(), StatusCode::NOT_FOUND);
    let response = route(owner).oneshot(request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    let first = event_data(&stream.next().await.unwrap().unwrap());
    assert_eq!(first["status"], "running");
    assert_eq!(first["revision"], 5);

    {
        let manager = manager.lock().await;
        for (task_id, user, revision) in [
            (id + 1, owner, 90),
            (id, "another-owner", 80),
            (id, owner, 4),
            (id, owner, 6),
        ] {
            manager.emit_event(SseEvent::Stats {
                task_id,
                user_id: user.to_owned(),
                status: "running".to_owned(),
                revision,
                partial_count: 0,
                success_count: 0,
                fail_count: 0,
                skip_count: 0,
                total: 4,
            });
        }
    }
    let next = event_data(
        &timeout(Duration::from_secs(3), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    );
    assert_eq!(next["revision"], 6);
    assert_eq!(next["task_id"], id);
    db.execute(Statement::from_sql_and_values(DatabaseBackend::Postgres,
        "UPDATE crawl_task SET status='interrupted', revision=8, partial_count=1, completed_at=now() WHERE id=$1",
        [id.into()])).await.unwrap();
    {
        let manager = manager.lock().await;
        for _ in 0..2048 {
            manager.emit_event(SseEvent::TaskStarted {
                task_id: id + 1,
                user_id: owner.to_owned(),
                task_type: "batch".to_owned(),
            });
        }
    }
    let final_event = event_data(
        &timeout(Duration::from_secs(3), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    );
    assert_eq!(final_event["event"], "task:completed");
    assert_eq!(final_event["status"], "interrupted");
    assert_eq!(final_event["revision"], 8);
    assert_eq!(final_event["summary"]["partial"], 1);
    assert!(timeout(Duration::from_secs(3), stream.next())
        .await
        .unwrap()
        .is_none());
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "DELETE FROM crawl_task WHERE id=$1",
        [id.into()],
    ))
    .await
    .unwrap();
}

#[tokio::test]
async fn retry_endpoint_preserves_history_and_returns_the_existing_active_child() {
    use sea_orm::{ConnectionTrait as _, DatabaseBackend, Statement};
    let db = test_helpers::setup_test_db().await.unwrap();
    let payload = serde_json::json!({"type":"batch","codes":["SYNTHETIC"],"base_url":"https://fixture.invalid/","mark_liked":false,"mark_viewed":false});
    let source: i64 = db.query_one(Statement::from_sql_and_values(DatabaseBackend::Postgres,
        "INSERT INTO crawl_task (task_type,status,user_id,input_payload,total_codes,revision,created_at) VALUES ('batch','interrupted',$1,$2,1,7,now()) RETURNING id",
        [signed_in_owner(&db).await.into(),payload.to_string().into()])).await.unwrap().unwrap().try_get("","id").unwrap();
    let path = format!("/crawl/tasks/{source}/retry");
    let mut ids = Vec::new();
    for _ in 0..2 {
        let response = request_with_auth(Method::POST, &path).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let json: RestApiResponse<serde_json::Value> =
            deserialize_json_body(response.into_body()).await.unwrap();
        let data = json.0.data.unwrap();
        assert_eq!(data["status"], "queued");
        ids.push(data["task_id"].as_i64().unwrap());
    }
    assert_ne!(source, ids[0]);
    assert_eq!(ids[0], ids[1]);
    for (id, status, has_parent) in [(source, "interrupted", false), (ids[0], "queued", true)] {
        let response = request_with_auth(Method::GET, &format!("/crawl/tasks/{id}")).await;
        let json: RestApiResponse<serde_json::Value> =
            deserialize_json_body(response.into_body()).await.unwrap();
        let data = json.0.data.unwrap();
        assert_eq!(data["status"], status);
        assert_eq!(data["can_retry"], false);
        assert_eq!(data["retry_of"].as_i64(), has_parent.then_some(source));
    }
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "DELETE FROM crawl_task WHERE id=$1 OR retry_of=$1",
        [source.into()],
    ))
    .await
    .unwrap();
}

#[tokio::test]
async fn an_open_queued_stream_drains_on_application_shutdown() {
    use axum::{http::Request, Extension};
    use futures::StreamExt as _;
    use lunirelust::common::{bootstrap::build_app_state, config::Config, jwt::Claims};
    use lunirelust::domains::crawl::crawl_routes;
    use sea_orm::{ConnectionTrait as _, DatabaseBackend, Statement};
    use tokio::time::{timeout, Duration};
    use tower::ServiceExt as _;

    let db = test_helpers::setup_test_db().await.unwrap();
    let owner = test_helpers::TEST_USER_ID;
    let id: i64 = db.query_one(Statement::from_sql_and_values(DatabaseBackend::Postgres,
        "INSERT INTO crawl_task (task_type,status,user_id,created_at) VALUES ('batch','queued',$1,now()) RETURNING id",
        [owner.into()])).await.unwrap().unwrap().try_get("","id").unwrap();
    let state = build_app_state(&db, Config::from_env().unwrap());
    let stop = state
        .crawl_service
        .task_manager()
        .lock()
        .await
        .shutdown_token();
    let app = crawl_routes().with_state(state).layer(Extension(Claims {
        sub: owner.to_owned(),
        exp: usize::MAX,
        iat: 0,
    }));
    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/tasks/{id}/stream"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let mut stream = response.into_body().into_data_stream();
    assert_eq!(
        event_data(&stream.next().await.unwrap().unwrap())["status"],
        "queued"
    );
    stop.cancel();
    assert!(timeout(Duration::from_secs(1), stream.next())
        .await
        .unwrap()
        .is_none());
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "DELETE FROM crawl_task WHERE id=$1",
        [id.into()],
    ))
    .await
    .unwrap();
}
