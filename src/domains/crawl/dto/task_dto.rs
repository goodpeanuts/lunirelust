use crate::domains::crawl::domain::model::{CrawlTask, TaskStatus};
use crate::domains::crawl::infra::crawler::{BrowserState, CrawlerStatus, WorkerState};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use validator::Validate;

// --- Request DTOs ---

fn default_false() -> bool {
    false
}

fn default_true() -> bool {
    true
}

fn default_uncrawled() -> String {
    "uncrawled".to_owned()
}

#[derive(Debug, Serialize, Deserialize, ToSchema, Validate)]
#[serde(deny_unknown_fields)]
pub struct StartBatchRequest {
    #[validate(length(min = 1, message = "Codes list must not be empty"))]
    pub codes: Vec<String>,
    pub base_url: Option<String>,
    #[serde(default = "default_false")]
    pub mark_liked: bool,
    #[serde(default = "default_false")]
    pub mark_viewed: bool,
}

#[derive(Debug, Serialize, Deserialize, ToSchema, Validate)]
#[serde(deny_unknown_fields)]
pub struct StartAutoRequest {
    #[validate(length(min = 1, message = "start_url must not be empty"))]
    pub start_url: String,
    #[validate(range(min = 1, message = "max_pages must be at least 1"))]
    pub max_pages: u32,
    pub base_url: Option<String>,
    #[serde(default = "default_false")]
    pub mark_liked: bool,
    #[serde(default = "default_false")]
    pub mark_viewed: bool,
    #[serde(default = "default_true")]
    pub append_page_path: bool,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(example = json!({"liked_only": true}))]
pub struct StartUpdateRequest {
    pub codes: Option<Vec<String>>,
    #[serde(default = "default_false")]
    pub liked_only: bool,
    pub created_after: Option<String>,
    pub base_url: Option<String>,
    #[serde(default = "default_false")]
    pub update_images: bool,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StartIdolRequest {
    pub base_url: Option<String>,
}

/// Request body for `POST /crawl/entity-auto-crawl`.
///
/// `entity_type` and `scope` are carried as strings and validated against their
/// enums in the service layer (so the validation error surface stays uniform).
/// `count` is range-checked here. `mark_liked` / `mark_viewed` are not accepted:
/// they are always `false` for this task type.
#[derive(Debug, Serialize, Deserialize, ToSchema, Validate)]
#[serde(deny_unknown_fields)]
pub struct StartEntityAutoCrawlRequest {
    pub entity_type: String,
    #[validate(range(min = 1, max = 100, message = "count must be between 1 and 100"))]
    pub count: u32,
    #[serde(default = "default_uncrawled")]
    pub scope: String,
    pub base_url: Option<String>,
}

impl Validate for StartUpdateRequest {
    fn validate(&self) -> Result<(), validator::ValidationErrors> {
        let mut errors = validator::ValidationErrors::new();

        let has_codes = self.codes.as_ref().is_some_and(|c| !c.is_empty());
        let has_filters = self.liked_only || self.created_after.is_some();

        if !has_codes && !has_filters {
            errors.add(
                "filters",
                validator::ValidationError::new(
                    "Update mode requires codes or at least one filter (liked_only or created_after)",
                ),
            );
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

// --- Response DTOs ---

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct TaskResponse {
    pub task_id: i64,
    pub status: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct TaskListItem {
    pub id: i64,
    pub task_type: String,
    pub status: String,
    pub total_codes: i32,
    pub success_count: i32,
    pub partial_count: i32,
    pub revision: i64,
    pub retry_of: Option<i64>,
    pub can_retry: bool,
    pub fail_count: i32,
    pub skip_count: i32,
    pub error_message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
}

impl From<CrawlTask> for TaskListItem {
    fn from(task: CrawlTask) -> Self {
        Self {
            id: task.id,
            task_type: task.task_type.as_str().to_owned(),
            status: task.status.as_str().to_owned(),
            total_codes: task.total_codes,
            success_count: task.success_count,
            partial_count: task.partial_count,
            fail_count: task.fail_count,
            skip_count: task.skip_count,
            revision: task.revision,
            retry_of: task.retry_of,
            can_retry: task.can_retry(),
            error_message: task.error_message,
            created_at: task.created_at,
            started_at: task.started_at,
            completed_at: task.completed_at,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CodeResultResponse {
    pub code: String,
    pub status: String,
    pub record_id: Option<String>,
    pub images_downloaded: i32,
    pub error_message: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct PageResultResponse {
    pub page_number: i32,
    pub status: String,
    pub records_found: i32,
    pub records_crawled: i32,
    pub error_message: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct TaskDetailResponse {
    #[serde(flatten)]
    pub task: TaskListItem,
    pub code_results: Vec<CodeResultResponse>,
    pub page_results: Vec<PageResultResponse>,
    /// Populated only for `entity_auto_crawl` tasks; `None` (omitted from JSON)
    /// for all other task types (backwards compatible).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity_auto: Option<EntityAutoCrawlDetail>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct TaskListResponse {
    pub tasks: Vec<TaskListItem>,
    pub total: u64,
}

// --- Entity auto crawl DTOs ---

/// One created task within an entity-auto-crawl batch response.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct EntityAutoCrawlTaskItem {
    pub entity_id: i64,
    pub entity_name: String,
    pub task_id: i64,
}

/// Response body for `POST /crawl/entity-auto-crawl`.
///
/// `picked` is the number of tasks actually created (`min(count, candidates)`),
/// and `remaining` is how many uncrawled-scope candidates are still selectable
/// after this pick (the current round's not-yet-claimed entities).
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct EntityAutoCrawlTaskResponse {
    pub tasks: Vec<EntityAutoCrawlTaskItem>,
    pub picked: u32,
    pub remaining: u64,
}

/// Response body for `GET /crawl/entity-progress/summary`.
///
/// `remaining` is built on the same `link <> ''` base as `total`, so it never
/// exceeds `total`. `remaining` and `failed` are NOT mutually exclusive.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct EntityProgressSummary {
    pub entity_type: String,
    pub current_round: i64,
    pub total: u64,
    pub remaining: u64,
    pub failed: u64,
}

/// One row of `GET /crawl/entity-progress`. `status` is derived (not stored):
/// read from `crawl_task.status` via the `last_task_id` join. `last_*` fields
/// are `None` when the entity has no progress row.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct EntityProgressItem {
    pub entity_id: i64,
    pub entity_name: String,
    pub status: String,
    pub last_crawled_round: Option<i32>,
    pub last_crawled_at: Option<DateTime<Utc>>,
    pub last_task_id: Option<i64>,
}

/// Response body for `GET /crawl/entity-progress`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct EntityProgressListResponse {
    pub items: Vec<EntityProgressItem>,
    pub total: u64,
}

/// Entity-auto-crawl detail block attached to `TaskDetailResponse`.
///
/// `failed_pages` and `failed_page_numbers` count source errors, including a
/// 404 before any listing content. A normal end after content and interrupted
/// pages are excluded. The task status and error message carry the stop reason.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct EntityAutoCrawlDetail {
    pub entity_type: String,
    pub entity_id: i64,
    pub entity_name: String,
    pub success_pages: i32,
    pub failed_pages: i32,
    pub failed_page_numbers: Vec<i32>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CrawlerStatusResponse {
    pub initialized: bool,
    pub idle: bool,
    pub worker_status: WorkerState,
    pub browser_status: BrowserState,
    /// Visible only to the task owner.
    pub current_task_id: Option<i64>,
    pub last_error: Option<String>,
}

impl From<CrawlerStatus> for CrawlerStatusResponse {
    fn from(status: CrawlerStatus) -> Self {
        Self {
            initialized: status.initialized,
            idle: status.idle,
            worker_status: status.worker_status,
            browser_status: status.browser_status,
            current_task_id: status.current_task_id,
            last_error: status.last_error,
        }
    }
}

// --- SSE Event DTOs ---

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event")]
pub enum SseEvent {
    #[serde(rename = "task:started")]
    TaskStarted {
        task_id: i64,
        user_id: String,
        task_type: String,
    },
    #[serde(rename = "task:page:start")]
    PageStart {
        task_id: i64,
        user_id: String,
        page_number: i32,
    },
    #[serde(rename = "task:code:progress")]
    CodeProgress {
        task_id: i64,
        user_id: String,
        code: String,
        status: String,
        record_id: Option<String>,
        images_downloaded: i32,
    },
    #[serde(rename = "task:idol:progress")]
    IdolProgress {
        task_id: i64,
        user_id: String,
        idol_id: i64,
        idol_name: String,
        status: String,
        images_downloaded: i32,
    },
    #[serde(rename = "task:stats")]
    Stats {
        task_id: i64,
        user_id: String,
        status: String,
        revision: i64,
        partial_count: i32,
        success_count: i32,
        fail_count: i32,
        skip_count: i32,
        total: i32,
    },
    #[serde(rename = "task:page:complete")]
    PageComplete {
        task_id: i64,
        user_id: String,
        page_number: i32,
        records_found: i32,
        records_crawled: i32,
    },
    #[serde(rename = "task:completed")]
    TaskCompleted {
        task_id: i64,
        user_id: String,
        revision: i64,
        status: String,
        summary: TaskSummary,
    },
    #[serde(rename = "task:cancelled")]
    TaskCancelled {
        task_id: i64,
        user_id: String,
        status: String,
        revision: i64,
        summary: TaskSummary,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskSummary {
    pub total: i32,
    pub success: i32,
    pub partial: i32,
    pub failed: i32,
    pub skipped: i32,
    pub pages_crawled: i64,
}

impl SseEvent {
    pub fn snapshot(task: &CrawlTask, pages: i64) -> Self {
        let task_id = task.id;
        let user_id = task.user_id.clone();
        let revision = task.revision;
        let status = task.status.as_str().to_owned();
        if !task.status.is_terminal() {
            return Self::Stats {
                task_id,
                user_id,
                status,
                revision,
                total: task.total_codes,
                success_count: task.success_count,
                partial_count: task.partial_count,
                fail_count: task.fail_count,
                skip_count: task.skip_count,
            };
        }
        let summary = TaskSummary {
            total: task.total_codes,
            success: task.success_count,
            partial: task.partial_count,
            failed: task.fail_count,
            skipped: task.skip_count,
            pages_crawled: pages,
        };
        if task.status == TaskStatus::Cancelled {
            Self::TaskCancelled {
                task_id,
                user_id,
                status,
                revision,
                summary,
            }
        } else {
            Self::TaskCompleted {
                task_id,
                user_id,
                status,
                revision,
                summary,
            }
        }
    }

    pub fn revision(&self) -> Option<i64> {
        match self {
            Self::Stats { revision, .. }
            | Self::TaskCompleted { revision, .. }
            | Self::TaskCancelled { revision, .. } => Some(*revision),
            _ => None,
        }
    }

    pub fn task_id(&self) -> i64 {
        match self {
            Self::TaskStarted { task_id, .. }
            | Self::PageStart { task_id, .. }
            | Self::CodeProgress { task_id, .. }
            | Self::IdolProgress { task_id, .. }
            | Self::Stats { task_id, .. }
            | Self::PageComplete { task_id, .. }
            | Self::TaskCompleted { task_id, .. }
            | Self::TaskCancelled { task_id, .. } => *task_id,
        }
    }

    pub fn user_id(&self) -> &str {
        match self {
            Self::TaskStarted { user_id, .. }
            | Self::PageStart { user_id, .. }
            | Self::CodeProgress { user_id, .. }
            | Self::IdolProgress { user_id, .. }
            | Self::Stats { user_id, .. }
            | Self::PageComplete { user_id, .. }
            | Self::TaskCompleted { user_id, .. }
            | Self::TaskCancelled { user_id, .. } => user_id,
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::TaskCompleted { .. } | Self::TaskCancelled { .. }
        )
    }

    pub fn event_type(&self) -> &'static str {
        match self {
            Self::TaskStarted { .. } => "task:started",
            Self::PageStart { .. } => "task:page:start",
            Self::CodeProgress { .. } => "task:code:progress",
            Self::IdolProgress { .. } => "task:idol:progress",
            Self::Stats { .. } => "task:stats",
            Self::PageComplete { .. } => "task:page:complete",
            Self::TaskCompleted { .. } => "task:completed",
            Self::TaskCancelled { .. } => "task:cancelled",
        }
    }
}

// --- Query params ---

#[derive(Debug, Deserialize)]
pub struct ListTasksQuery {
    pub status: Option<String>,
    pub task_type: Option<String>,
    pub page: Option<u64>,
    pub page_size: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct EntityProgressQuery {
    pub entity_type: String,
    pub status: Option<String>,
    pub page: Option<u64>,
    pub page_size: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct EntityProgressSummaryQuery {
    pub entity_type: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn batch_request_validates_empty_codes() {
        let req = StartBatchRequest {
            codes: vec![],
            base_url: None,
            mark_liked: false,
            mark_viewed: false,
        };
        assert!(req.validate().is_err());
    }

    #[test]
    fn batch_request_accepts_valid_codes() {
        let req = StartBatchRequest {
            codes: vec!["ABC-123".to_owned()],
            base_url: None,
            mark_liked: true,
            mark_viewed: false,
        };
        assert!(req.validate().is_ok());
    }

    #[test]
    fn auto_request_validates_zero_max_pages() {
        let req = StartAutoRequest {
            start_url: "https://example.com".to_owned(),
            max_pages: 0,
            base_url: None,
            mark_liked: false,
            mark_viewed: false,
            append_page_path: true,
        };
        assert!(req.validate().is_err());
    }

    #[test]
    fn auto_request_accepts_valid_input() {
        let req = StartAutoRequest {
            start_url: "https://example.com".to_owned(),
            max_pages: 5,
            base_url: None,
            mark_liked: true,
            mark_viewed: true,
            append_page_path: true,
        };
        assert!(req.validate().is_ok());
    }

    #[test]
    fn update_request_requires_filter() {
        let req = StartUpdateRequest {
            codes: None,
            liked_only: false,
            created_after: None,
            base_url: None,
            update_images: false,
        };
        assert!(req.validate().is_err());
    }

    #[test]
    fn update_request_accepts_liked_only() {
        let req = StartUpdateRequest {
            codes: None,
            liked_only: true,
            created_after: None,
            base_url: None,
            update_images: false,
        };
        assert!(req.validate().is_ok());
    }

    #[test]
    fn update_request_accepts_created_after() {
        let req = StartUpdateRequest {
            codes: None,
            liked_only: false,
            created_after: Some("2024-01-01".to_owned()),
            base_url: None,
            update_images: false,
        };
        assert!(req.validate().is_ok());
    }

    #[test]
    fn sse_event_task_id_and_user_id() {
        let event = SseEvent::TaskStarted {
            task_id: 42,
            user_id: "user1".to_owned(),
            task_type: "batch".to_owned(),
        };
        assert_eq!(event.task_id(), 42);
        assert_eq!(event.user_id(), "user1");
        assert!(!event.is_terminal());
        assert_eq!(event.event_type(), "task:started");
    }

    #[test]
    fn sse_event_terminal_detection() {
        let completed = SseEvent::TaskCompleted {
            task_id: 1,
            user_id: "u".to_owned(),
            status: "completed".to_owned(),
            revision: 4,
            summary: TaskSummary {
                total: 10,
                success: 8,
                partial: 0,
                failed: 1,
                skipped: 1,
                pages_crawled: 3,
            },
        };
        assert!(completed.is_terminal());

        let cancelled = SseEvent::TaskCancelled {
            task_id: 1,
            user_id: "u".to_owned(),
            revision: 7,
            status: "cancelled".to_owned(),
            summary: TaskSummary {
                total: 10,
                success: 5,
                partial: 0,
                failed: 0,
                skipped: 0,
                pages_crawled: 1,
            },
        };
        assert!(cancelled.is_terminal());
    }

    #[test]
    fn task_status_from_str_roundtrip() {
        use crate::domains::crawl::domain::model::TaskStatus;
        assert_eq!(TaskStatus::from_str("queued"), Some(TaskStatus::Queued));
        assert_eq!(TaskStatus::from_str("running"), Some(TaskStatus::Running));
        assert_eq!(
            TaskStatus::from_str("completed"),
            Some(TaskStatus::Completed)
        );
        assert_eq!(TaskStatus::from_str("failed"), Some(TaskStatus::Failed));
        assert_eq!(
            TaskStatus::from_str("cancelled"),
            Some(TaskStatus::Cancelled)
        );
        assert_eq!(TaskStatus::from_str("invalid"), None);
    }

    #[test]
    fn task_type_from_str_roundtrip() {
        use crate::domains::crawl::domain::model::TaskType;
        assert_eq!(TaskType::from_str("batch"), Some(TaskType::Batch));
        assert_eq!(TaskType::from_str("auto"), Some(TaskType::Auto));
        assert_eq!(TaskType::from_str("update"), Some(TaskType::Update));
        assert_eq!(TaskType::from_str("idol"), Some(TaskType::Idol));
        assert_eq!(TaskType::Idol.as_str(), "idol");
        assert_eq!(TaskType::from_str("invalid"), None);
    }
}
