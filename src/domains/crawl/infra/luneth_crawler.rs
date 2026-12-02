use super::crawler::{BrowserState, CrawlTaskManager};
use std::cell::{Cell, RefCell};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use async_trait::async_trait;
use luneth::common::ImageData;
use luneth::crawl::{CrawlConfig, CrawlError, CrawlInput, RecordImageSource, WebCrawler};
use luneth::record::{RecordPiece, Recorder};

use crate::domains::crawl::domain::service::CrawlerTrait;

/// One browser session, used exclusively by its local worker thread.
pub struct LunethCrawler {
    inner: RefCell<Option<WebCrawler>>,
    started: Cell<bool>,
    manager: Option<Arc<Mutex<CrawlTaskManager>>>,
    start_error: RefCell<Option<String>>,
    config: RefCell<CrawlConfig>,
    token: RefCell<CancellationToken>,
}

impl LunethCrawler {
    pub fn new(crawler: WebCrawler) -> Self {
        Self {
            inner: RefCell::new(Some(crawler)),
            started: Cell::new(false),
            manager: None,
            start_error: RefCell::default(),
            config: RefCell::new(CrawlConfig::default()),
            token: RefCell::new(CancellationToken::new()),
        }
    }

    pub(super) fn with_manager(crawler: WebCrawler, manager: Arc<Mutex<CrawlTaskManager>>) -> Self {
        Self {
            manager: Some(manager),
            ..Self::new(crawler)
        }
    }
    pub(super) fn take_start_error(&self) -> Option<String> {
        self.start_error.take()
    }
    pub(super) fn bind_task(&self, token: CancellationToken) {
        self.token.replace(token);
    }
    pub(crate) fn cancellation_token(&self) -> CancellationToken {
        self.token.borrow().clone()
    }
    pub(super) fn is_started(&self) -> bool {
        self.started.get()
    }
    pub(super) fn is_ready(&self) -> bool {
        self.inner
            .borrow()
            .as_ref()
            .is_some_and(WebCrawler::browser_is_ready)
    }
    pub(super) fn browser_state(&self) -> BrowserState {
        if self.is_ready() {
            BrowserState::Ready
        } else if self.is_started() {
            BrowserState::Unavailable
        } else {
            BrowserState::Cold
        }
    }
    pub(super) async fn close(&self) -> Result<(), CrawlError> {
        let previous = self.inner.borrow_mut().take();
        self.started.set(false);
        if let Some(mut crawler) = previous {
            crawler.shutdown().await?;
        }
        self.inner
            .replace(Some(WebCrawler::with_config(self.config.borrow().clone())?));
        Ok(())
    }

    pub async fn ensure_started(&self) -> Result<(), CrawlError> {
        let token = self.cancellation_token();
        if token.is_cancelled() {
            return Err(CrawlError::Cancelled);
        }
        if self.is_ready() {
            if let Some(manager) = &self.manager {
                manager.lock().await.finish_warmup(&Ok(()));
            }
            return Ok(());
        }
        if let Some(manager) = &self.manager {
            manager.lock().await.browser_state(BrowserState::Starting);
        }
        let result = self.start_session(&token).await;
        if let Some(manager) = &self.manager {
            if let Err(ref error) = result {
                if !token.is_cancelled() {
                    self.start_error.replace(Some(error.to_string()));
                    token.cancel();
                }
            }
            manager
                .lock()
                .await
                .finish_warmup(&result.as_ref().copied().map_err(ToString::to_string));
        }
        result
    }

    async fn start_session(&self, token: &CancellationToken) -> Result<(), CrawlError> {
        if self.is_started() {
            self.close().await?;
        }
        let crawler = self.inner.borrow_mut().take();
        let crawler = match crawler {
            Some(crawler) => crawler,
            None => WebCrawler::with_config(self.config.borrow().clone())?,
        };
        match crawler.start_cancel(token).await {
            Ok(ready) => {
                self.inner.replace(Some(ready));
                self.started.set(true);
                Ok(())
            }
            Err(error) => {
                self.inner
                    .replace(Some(WebCrawler::with_config(self.config.borrow().clone())?));
                Err(error)
            }
        }
    }
}

#[async_trait(?Send)]
impl CrawlerTrait for LunethCrawler {
    async fn set_base_url(&self, base_url: String) -> Result<(), CrawlError> {
        self.config.borrow_mut().base_url = base_url.clone();
        let mut inner = self.inner.borrow_mut();
        if let Some(ref mut crawler) = *inner {
            crawler.set_base_url(base_url);
        } else {
            drop(inner);
            let new_crawler = WebCrawler::with_config(self.config.borrow().clone())?;
            *self.inner.borrow_mut() = Some(new_crawler);
        }
        Ok(())
    }

    #[expect(clippy::await_holding_refcell_ref)]
    async fn crawl_page(&self, url: &str) -> Result<Vec<RecordPiece>, CrawlError> {
        self.ensure_started().await?;
        let mut guard = self.inner.borrow_mut();
        let crawler = guard
            .as_mut()
            .ok_or_else(|| CrawlError::RecordError("Crawler not initialized".to_owned()))?;
        crawler
            .crawl_page_cancel(url, &self.cancellation_token())
            .await
    }

    #[expect(clippy::await_holding_refcell_ref)]
    async fn crawl_recorder(&self, input: CrawlInput) -> Result<Recorder, CrawlError> {
        self.ensure_started().await?;
        let mut guard = self.inner.borrow_mut();
        let crawler = guard
            .as_mut()
            .ok_or_else(|| CrawlError::RecordError("Crawler not initialized".to_owned()))?;
        crawler
            .crawl_recorder_cancel(input, &self.cancellation_token())
            .await
    }

    fn record_image_sources(&self, recorder: &Recorder) -> Vec<RecordImageSource> {
        self.inner
            .borrow()
            .as_ref()
            .map(|crawler| crawler.record_image_sources(recorder))
            .unwrap_or_default()
    }

    #[expect(clippy::await_holding_refcell_ref)]
    async fn fetch_record_image(
        &self,
        source: &RecordImageSource,
    ) -> Result<ImageData, CrawlError> {
        let guard = self.inner.borrow();
        let crawler = guard
            .as_ref()
            .ok_or_else(|| CrawlError::RecordError("Crawler not initialized".to_owned()))?;
        crawler
            .fetch_record_image(source, &self.cancellation_token())
            .await
    }

    #[expect(clippy::await_holding_refcell_ref)]
    async fn crawl_idol_image(&self, link: &str) -> Result<ImageData, CrawlError> {
        self.ensure_started().await?;
        let full_url = {
            let base = self.config.borrow().base_url.clone();
            if link.starts_with("http") {
                link.to_owned()
            } else {
                format!(
                    "{}/{}",
                    base.trim_end_matches('/'),
                    link.trim_start_matches('/')
                )
            }
        };
        let mut guard = self.inner.borrow_mut();
        let crawler = guard
            .as_mut()
            .ok_or_else(|| CrawlError::RecordError("Crawler not initialized".to_owned()))?;
        crawler
            .crawl_idol_image_cancel(&full_url, &self.cancellation_token())
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    struct BridgePathBlocker {
        bridge_path: PathBuf,
        backup_path: Option<PathBuf>,
    }

    impl BridgePathBlocker {
        fn install() -> Self {
            let bridge_path = std::env::temp_dir().join("luneth").join("bridge");
            let backup_path = if bridge_path.exists() {
                let suffix = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .expect("clock")
                    .as_nanos();
                let backup = bridge_path.with_file_name(format!("bridge-backup-{suffix}"));
                fs::rename(&bridge_path, &backup).expect("backup bridge path");
                Some(backup)
            } else {
                None
            };

            fs::create_dir_all(bridge_path.parent().expect("bridge parent"))
                .expect("create bridge parent");
            fs::write(&bridge_path, b"blocked").expect("block bridge path");

            Self {
                bridge_path,
                backup_path,
            }
        }
    }

    impl Drop for BridgePathBlocker {
        fn drop(&mut self) {
            drop(fs::remove_file(&self.bridge_path));
            drop(fs::remove_dir_all(&self.bridge_path));
            if let Some(backup) = &self.backup_path {
                drop(fs::rename(backup, &self.bridge_path));
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ensure_started_keeps_crawler_available_after_start_failure() {
        let _blocker = {
            let _guard = env_lock().lock().expect("lock env");
            BridgePathBlocker::install()
        };

        let crawler = LunethCrawler::new(WebCrawler::new().expect("create crawler"));

        let first_err = crawler
            .ensure_started()
            .await
            .expect_err("start should fail when bridge path is blocked");
        assert!(
            first_err.to_string().contains("bridge cache"),
            "unexpected first error: {first_err}"
        );
        assert!(
            crawler.inner.borrow().is_some(),
            "crawler instance should remain available for retry"
        );

        let second_err = crawler
            .ensure_started()
            .await
            .expect_err("retry should attempt startup again");
        assert!(
            second_err.to_string().contains("bridge cache"),
            "unexpected retry error: {second_err}"
        );
    }
}
