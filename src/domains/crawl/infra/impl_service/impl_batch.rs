use luneth::crawl::CrawlInput;
use tokio_util::sync::CancellationToken;

use crate::domains::crawl::domain::model::CrawlTaskInput;
use crate::domains::crawl::domain::service::CrawlerTrait;

use super::impl_helpers::ProcessResult;
use super::{CrawlService, TaskOutcome};

/// Extract the origin (`scheme://host[:port]/`) from an absolute URL, e.g.
/// `https://www.example.com/star/xkf` -> `https://www.example.com/`. Returns
/// `None` if the input is not a well-formed absolute `http(s)` URL. Used to
/// derive the crawler `base_url` for entity-auto-crawl from the entity's listing
/// link, so relative thumbnail paths resolve against the real site host.
fn origin_of(link: &str) -> Option<String> {
    let (scheme, rest) = link.split_once("://")?;
    if scheme != "http" && scheme != "https" {
        return None;
    }
    // Host (with optional port) is everything up to the first '/', '?' or '#'.
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .filter(|h| !h.is_empty())?;
    Some(format!("{scheme}://{host}/"))
}

impl CrawlService {
    pub(super) async fn execute_input(
        &self,
        task: &crate::domains::crawl::domain::model::CrawlTask,
        crawler: &dyn CrawlerTrait,
        token: CancellationToken,
    ) -> Result<TaskOutcome, sea_orm::DbErr> {
        let input = task
            .input_payload
            .as_deref()
            .and_then(|p| serde_json::from_str::<CrawlTaskInput>(p).ok());
        let Some(input) = input else {
            return Ok(TaskOutcome::failed(
                task.total_codes,
                "Invalid or missing task payload",
            ));
        };
        let base = match &input {
            CrawlTaskInput::Batch(i) => i.base_url.clone(),
            CrawlTaskInput::Auto(i) => i.base_url.clone(),
            CrawlTaskInput::Update(i) => i.base_url.clone(),
            CrawlTaskInput::Idol(i) => i.base_url.clone(),
            CrawlTaskInput::EntityAutoCrawl(i) => {
                origin_of(&i.link).unwrap_or_else(|| i.base_url.clone())
            }
        };
        if let Err(e) = crawler.set_base_url(base).await {
            return Ok(TaskOutcome::failed(task.total_codes, &e.to_string()));
        }
        let id = task.id;
        let user = task.user_id.clone();
        match input {
            CrawlTaskInput::Batch(i) => {
                self.execute_batch_task(
                    id,
                    i.codes,
                    i.mark_liked,
                    i.mark_viewed,
                    user,
                    crawler,
                    token,
                )
                .await
            }
            CrawlTaskInput::Auto(i) => {
                self.execute_auto_task(
                    id,
                    i.start_url,
                    i.max_pages,
                    i.mark_liked,
                    i.mark_viewed,
                    i.append_page_path,
                    user,
                    crawler,
                    token,
                )
                .await
            }
            CrawlTaskInput::Update(i) => {
                self.execute_update_task(
                    id,
                    i.target_ids,
                    user,
                    crawler,
                    token,
                    i.update_images,
                    &i.media_only,
                )
                .await
            }
            CrawlTaskInput::Idol(i) => {
                self.execute_idol_task(id, i.idols, user, crawler, token)
                    .await
            }
            CrawlTaskInput::EntityAutoCrawl(i) => match i.retry_codes {
                Some(codes) => {
                    self.execute_batch_task(id, codes, false, false, user, crawler, token)
                        .await
                }
                None => {
                    self.execute_entity_auto_crawl_task(id, i, user, crawler, token)
                        .await
                }
            },
        }
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) async fn execute_batch_task(
        &self,
        task_id: i64,
        codes: Vec<String>,
        mark_liked: bool,
        mark_viewed: bool,
        user_id: String,
        crawler: &dyn CrawlerTrait,
        cancel_token: CancellationToken,
    ) -> Result<TaskOutcome, sea_orm::DbErr> {
        let mut fail_count = 0i32;
        let total_codes = codes.len() as i32;

        let mut seen_codes = std::collections::HashSet::new();
        for code in &codes {
            if cancel_token.is_cancelled() {
                break;
            }
            let result = if seen_codes.insert(code.to_uppercase()) {
                self.process_single_code(
                    task_id,
                    CrawlInput::Code(code.clone()),
                    mark_liked,
                    mark_viewed,
                    &user_id,
                    crawler,
                )
                .await?
            } else {
                self.persist_code_result_and_emit_progress(
                    task_id,
                    &user_id,
                    code,
                    "skipped",
                    Some(code),
                    0,
                    Some("Duplicate code in same request"),
                )
                .await?;
                Some(ProcessResult::Skipped)
            };
            let Some(status) = result else {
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

#[cfg(test)]
mod tests {
    use super::origin_of;

    #[test]
    fn origin_of_extracts_scheme_and_host() {
        assert_eq!(
            origin_of("https://www.example.com/star/xkf"),
            Some("https://www.example.com/".to_owned())
        );
        assert_eq!(
            origin_of("https://www.example.com/star/xkf/3"),
            Some("https://www.example.com/".to_owned())
        );
        assert_eq!(
            origin_of("http://example.com"),
            Some("http://example.com/".to_owned())
        );
    }

    #[test]
    fn origin_of_keeps_port_and_ignores_query_fragment() {
        assert_eq!(
            origin_of("https://host:8443/path?a=1#frag"),
            Some("https://host:8443/".to_owned())
        );
    }

    #[test]
    fn origin_of_rejects_non_http_or_malformed() {
        assert_eq!(origin_of("ftp://host/x"), None);
        assert_eq!(origin_of("not-a-url"), None);
        assert_eq!(origin_of("https://"), None);
        assert_eq!(origin_of(""), None);
    }
}
