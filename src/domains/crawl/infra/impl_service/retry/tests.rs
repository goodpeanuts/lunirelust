use super::*;
use crate::common::config::{setup_test_database, Config};
use crate::domains::crawl::{CrawlRepo, CrawlTaskManager};
use crate::domains::luna::infra::{impl_service::file::FileService, RecordRepo};
use crate::domains::user::InteractionRepo;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::{broadcast, Mutex};

const OWNER: &str = "00000000-0000-0000-0000-000000000001";

async fn service() -> CrawlService {
    let config = Config::from_env().expect("run with the isolated test configuration");
    let db = setup_test_database(&config).await.expect("test database");
    CrawlService::new(
        db,
        config.clone(),
        Arc::new(CrawlRepo),
        Arc::new(CrawlRepo),
        Arc::new(InteractionRepo),
        Arc::new(RecordRepo),
        Arc::new(FileService::new(config)),
        Arc::new(Mutex::new(CrawlTaskManager::new(broadcast::channel(8).0))),
    )
}

async fn seed(service: &CrawlService, kind: &str, status: &str, input: Option<Value>) -> i64 {
    let row = crawl_task::ActiveModel {
        task_type: Set(kind.to_owned()),
        status: Set(status.to_owned()),
        user_id: Set(OWNER.to_owned()),
        input_payload: Set(input.map(|v| v.to_string())),
        created_at: Set(chrono::Utc::now()),
        partial_count: Set(1),
        ..Default::default()
    }
    .insert(&service.db)
    .await
    .expect("seed task");
    row.id
}

async fn cleanup(service: &CrawlService, parents: &[i64]) {
    crawl_task::Entity::delete_many()
        .filter(
            sea_orm::Condition::any()
                .add(crawl_task::Column::Id.is_in(parents.iter().copied()))
                .add(crawl_task::Column::RetryOf.is_in(parents.iter().copied())),
        )
        .exec(&service.db)
        .await
        .expect("remove test tasks");
}

async fn result(service: &CrawlService, id: i64, code: &str, status: &str) {
    crawl_code_result::ActiveModel {
        task_id: Set(id),
        code: Set(code.to_owned()),
        status: Set(status.to_owned()),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(&service.db)
    .await
    .expect("seed code result");
}

async fn page(
    service: &CrawlService,
    task_id: i64,
    number: i32,
    status: &str,
    found: i32,
    error: Option<&str>,
) {
    use crate::entities::crawl_page_result;
    crawl_page_result::ActiveModel {
        task_id: Set(task_id),
        page_number: Set(number),
        status: Set(status.to_owned()),
        records_found: Set(found),
        error_message: Set(error.map(str::to_owned)),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(&service.db)
    .await
    .expect("page outcome");
}

fn batch(codes: &[&str]) -> Value {
    json!({"type":"batch","codes":codes,"mark_liked":true,"mark_viewed":false,"base_url":"https://fixture.invalid/"})
}

#[tokio::test]
async fn retry_filters_successes_serializes_concurrent_requests_and_keeps_history() {
    let svc = service().await;
    let id = seed(
        &svc,
        "batch",
        "interrupted",
        Some(batch(&["DONE", "MEDIA", "FAILED", "NEW", "SKIP"])),
    )
    .await;
    for (code, status) in [
        ("DONE", "success"),
        ("MEDIA", "partial"),
        ("MEDIA", "skipped"),
        ("FAILED", "failed"),
        ("SKIP", "skipped"),
    ] {
        result(&svc, id, code, status).await;
    }
    assert!(matches!(
        svc.create_retry("another-owner", id).await,
        Err(AppError::NotFound(_))
    ));
    let (a, b) = tokio::join!(svc.create_retry(OWNER, id), svc.create_retry(OWNER, id));
    let a = a.expect("first retry");
    assert_eq!(a.id, b.expect("idempotent retry").id);
    assert_eq!(a.retry_of, Some(id));
    assert_eq!(a.status, TaskStatus::Queued);
    assert_eq!(a.total_codes, 3);
    let payload: Value =
        serde_json::from_str(a.input_payload.as_deref().expect("payload")).expect("valid json");
    assert_eq!(payload["codes"], json!(["MEDIA", "FAILED", "NEW"]));
    assert_eq!(
        svc.lookup_retried_parents(OWNER, &[id, a.id])
            .await
            .expect("children"),
        HashSet::from([id])
    );
    let source = crawl_task::Entity::find_by_id(id)
        .one(&svc.db)
        .await
        .expect("query")
        .expect("source");
    assert_eq!(source.status, "interrupted");
    let mut child: crawl_task::ActiveModel = crawl_task::Entity::find_by_id(a.id)
        .one(&svc.db)
        .await
        .expect("query")
        .expect("child")
        .into();
    child.status = Set("completed".to_owned());
    child.update(&svc.db).await.expect("finish child");
    assert!(matches!(
        svc.create_retry(OWNER, id).await,
        Err(AppError::Conflict(_))
    ));
    assert!(matches!(
        svc.create_retry(OWNER, a.id).await,
        Err(AppError::Conflict(_))
    ));
    cleanup(&svc, &[id]).await;
}

#[tokio::test]
async fn update_retry_preserves_link_only_work_and_repairs_partial_media_only() {
    let svc = service().await;
    let payload = json!({"type":"update", "filters":{"liked_only":false}, "target_ids":["A","B","C","D"],
        "base_url":"https://fixture.invalid/","update_images":true, "media_only":["C"]});
    let id = seed(&svc, "update", "interrupted", Some(payload)).await;
    for (code, status) in [("A", "success"), ("B", "partial"), ("C", "failed")] {
        result(&svc, id, code, status).await;
    }
    let retry = svc.create_retry(OWNER, id).await.expect("retry");
    let payload: Value =
        serde_json::from_str(retry.input_payload.as_deref().expect("payload")).expect("valid json");
    assert_eq!(payload["target_ids"], json!(["B", "C", "D"]));
    assert_eq!(payload["media_only"], json!(["B", "C"]));
    let legacy = json!({"type":"update","filters":{"liked_only":true},"target_ids":["LINK"],"base_url":"https://fixture.invalid/"});
    let legacy_id = seed(&svc, "update", "failed", Some(legacy)).await;
    let retry = svc
        .create_retry(OWNER, legacy_id)
        .await
        .expect("legacy retry");
    let payload: Value =
        serde_json::from_str(retry.input_payload.as_deref().expect("payload")).expect("valid json");
    assert_eq!(payload["update_images"], false);
    assert_eq!(payload["media_only"], json!([]));
    cleanup(&svc, &[id, legacy_id]).await;
}

#[tokio::test]
async fn listing_and_idol_retries_preserve_unfinished_stages() {
    let svc = service().await;
    let input = json!({"type":"auto","start_url":"https://fixture.invalid/list","base_url":"https://fixture.invalid/",
        "max_pages":7,"mark_liked":false,"mark_viewed":true});
    let complete = seed(&svc, "auto", "completed", Some(input.clone())).await;
    page(&svc, complete, 1, "success", 2, None).await;
    page(&svc, complete, 2, "success", 0, None).await;
    result(&svc, complete, "A", "partial").await;
    result(&svc, complete, "B", "success").await;
    let repair = svc
        .create_retry(OWNER, complete)
        .await
        .expect("repair known codes");
    assert_eq!(repair.task_type, TaskType::Batch);
    let payload: Value = serde_json::from_str(repair.input_payload.as_deref().expect("payload"))
        .expect("valid json");
    assert_eq!(payload["codes"], json!(["A"]));
    assert_eq!(payload["mark_viewed"], true);
    let interrupted = seed(&svc, "auto", "interrupted", Some(input)).await;
    assert_eq!(
        svc.create_retry(OWNER, interrupted)
            .await
            .expect("retry listing")
            .task_type,
        TaskType::Auto
    );

    let input = json!({"type":"idol","base_url":"https://fixture.invalid/","idols":[
        {"id":1,"name":"first","link":"https://fixture.invalid/one"},
        {"id":2,"name":"second","link":"https://fixture.invalid/two"}]});
    let idol = seed(&svc, "idol", "failed", Some(input)).await;
    result(&svc, idol, "first", "success").await;
    let retry = svc.create_retry(OWNER, idol).await.expect("retry idol");
    let payload: Value =
        serde_json::from_str(retry.input_payload.as_deref().expect("payload")).expect("valid json");
    assert_eq!(payload["idols"].as_array().expect("targets").len(), 1);
    assert_eq!(payload["idols"][0]["name"], "second");
    let legacy = seed(&svc, "batch", "failed", None).await;
    assert!(matches!(
        svc.create_retry(OWNER, legacy).await,
        Err(AppError::Conflict(_))
    ));
    cleanup(&svc, &[complete, interrupted, idol, legacy]).await;
}

#[tokio::test]
async fn entity_retry_claims_the_same_entity_without_stealing_a_later_round() {
    use crate::entities::crawl_entity_progress;
    let svc = service().await;
    let mut input = json!({"type":"entity_auto_crawl","entity_type":"genre","entity_id":0,"entity_name":"synthetic",
        "link":"https://fixture.invalid/list","base_url":"https://fixture.invalid/","crawl_round":0,"scope":"uncrawled"});
    let first = seed(&svc, "entity_auto_crawl", "completed", Some(input.clone())).await;
    input["entity_id"] = json!(-first);
    let mut source: crawl_task::ActiveModel = crawl_task::Entity::find_by_id(first)
        .one(&svc.db)
        .await
        .expect("query")
        .expect("parent")
        .into();
    source.input_payload = Set(Some(input.to_string()));
    source.update(&svc.db).await.expect("set isolated entity");
    let now = chrono::Utc::now();
    let row = crawl_entity_progress::ActiveModel {
        entity_type: Set("genre".to_owned()),
        entity_id: Set(-first),
        entity_name: Set("synthetic".to_owned()),
        last_crawled_round: Set(1),
        last_task_id: Set(Some(first)),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&svc.db)
    .await
    .expect("progress");
    page(&svc, first, 1, "success", 1, None).await;
    page(
        &svc,
        first,
        2,
        "failed",
        0,
        Some("Page not found (404): fixture"),
    )
    .await;
    result(&svc, first, "HOLE", "partial").await;
    let child = svc.create_retry(OWNER, first).await.expect("repair entity");
    let payload: Value =
        serde_json::from_str(child.input_payload.as_deref().expect("payload")).expect("valid json");
    assert_eq!(payload["retry_codes"], json!(["HOLE"]));
    let progress = crawl_entity_progress::Entity::find_by_id(row.id)
        .one(&svc.db)
        .await
        .expect("query")
        .expect("progress");
    assert_eq!(progress.last_task_id, Some(child.id));
    assert_eq!(progress.last_crawled_round, 1);
    let stale = seed(&svc, "entity_auto_crawl", "interrupted", Some(input)).await;
    assert!(matches!(
        svc.create_retry(OWNER, stale).await,
        Err(AppError::Conflict(_))
    ));
    assert!(svc
        .lookup_retried_parents(OWNER, &[stale])
        .await
        .expect("children")
        .is_empty());
    crawl_entity_progress::Entity::delete_by_id(row.id)
        .exec(&svc.db)
        .await
        .expect("remove test progress");
    cleanup(&svc, &[first, stale]).await;
}

#[tokio::test]
async fn finished_discovery_retries_only_failed_codes_even_when_the_task_failed() {
    let svc = service().await;
    let mut parents = Vec::new();
    for (max_pages, pages, targeted) in [
        (2, vec![(1, "success", 2), (2, "success", 1)], true),
        (8, vec![(1, "success", 2), (2, "success", 0)], true),
        (2, vec![(1, "failed", 0), (2, "success", 1)], false),
        (8, vec![(1, "success", 2)], false),
        (3, vec![(1, "success", 2), (3, "success", 0)], false),
    ] {
        let original = json!({"type":"auto","start_url":"https://fixture.invalid/list","base_url":"https://fixture.invalid/",
            "max_pages":max_pages,"mark_liked":false,"mark_viewed":false});
        let id = seed(&svc, "auto", "failed", Some(original)).await;
        parents.push(id);
        result(&svc, id, "OK", "success").await;
        result(&svc, id, "FAIL", "failed").await;
        for (number, status, found) in pages {
            page(&svc, id, number, status, found, None).await;
        }
        let retry = svc.create_retry(OWNER, id).await.expect("retry");
        if targeted {
            assert_eq!(retry.task_type, TaskType::Batch);
            let payload: Value =
                serde_json::from_str(retry.input_payload.as_deref().expect("payload"))
                    .expect("json");
            assert_eq!(payload["codes"], json!(["FAIL"]));
        } else {
            assert_eq!(retry.task_type, TaskType::Auto);
        }
    }
    cleanup(&svc, &parents).await;
}

#[tokio::test]
async fn entity_discovery_requires_content_and_a_terminal_end_without_earlier_page_errors() {
    let svc = service().await;
    let legacy = Some("Page not found (404): fixture");
    let mut parents = Vec::new();
    for (pages, finished) in [
        (vec![("success", 1, None), ("end", 0, None)], true),
        (vec![("success", 1, None), ("failed", 0, legacy)], true),
        (vec![("failed", 0, legacy)], false),
        (vec![("success", 0, None), ("end", 0, None)], false),
        (vec![("success", 1, None), ("success", 0, None)], false),
        (
            vec![
                ("success", 1, None),
                ("failed", 0, Some("temporary page error")),
                ("end", 0, None),
            ],
            false,
        ),
    ] {
        let id = seed(&svc, "entity_auto_crawl", "failed", None).await;
        for (i, (status, found, error)) in pages.iter().enumerate() {
            page(
                &svc,
                id,
                i32::try_from(i + 1).expect("tiny fixture"),
                status,
                *found,
                *error,
            )
            .await;
        }
        let tx = svc.db.begin().await.expect("test transaction");
        assert_eq!(
            listing_finished(&tx, id, None)
                .await
                .expect("discovery proof"),
            finished
        );
        tx.commit().await.expect("end read transaction");
        parents.push(id);
    }
    cleanup(&svc, &parents).await;
}
