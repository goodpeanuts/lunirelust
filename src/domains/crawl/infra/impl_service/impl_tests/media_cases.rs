use std::cell::{Cell, RefCell};
use std::fs;
use std::path::PathBuf;

use super::*;
use crate::domains::crawl::infra::impl_service::impl_helpers::ProcessResult;
use crate::domains::luna::dto::{
    ImageData as UploadedImage, MediaAccessDto, MediaInventoryDto, MediaType, UploadImageDto,
};
use crate::domains::luna::FileServiceTrait as _;

const GIF: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff!\xf9\x04\x01\x00\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02D\x01\x00;";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("synthetic-media-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).expect("create temporary asset root");
        Self(dir)
    }

    fn config(&self) -> Config {
        let mut config = test_config();
        config.assets_private_path = self.0.to_string_lossy().into_owned();
        config.asset_allowed_extensions = vec!["jpg".into(), "gif".into(), "txt".into()];
        config
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

#[tokio::test]
async fn inventory_keeps_sparse_slots_and_has_the_same_file_rules_as_serving() {
    let scratch = Scratch::new();
    let store = FileService::new(scratch.config());
    let dir = scratch.0.join("images/record/SYNTHETIC");
    fs::create_dir_all(&dir).expect("create synthetic gallery");
    for name in [
        "SYNTHETIC.gif",
        "SYNTHETIC_0.gif",
        "SYNTHETIC_3.gif",
        "SYNTHETIC_01.gif",
        "SYNTHETIC_7.txt",
        ".incoming-image",
    ] {
        fs::write(dir.join(name), GIF).expect("write synthetic file");
    }
    fs::write(dir.join("SYNTHETIC_2.jpg"), "<html>upstream error</html>")
        .expect("write malformed asset");
    #[cfg(unix)]
    std::os::unix::fs::symlink(dir.join("SYNTHETIC.gif"), dir.join("SYNTHETIC_9.gif"))
        .expect("create untrusted alias");

    let inventory = store
        .record_media_inventory("SYNTHETIC")
        .await
        .expect("scan gallery");
    assert_eq!(
        inventory,
        MediaInventoryDto {
            display: true,
            slots: vec![0, 3]
        }
    );
    for slot in [None, Some(0), Some(1), Some(2), Some(3), Some(7), Some(9)] {
        let response = store
            .serve_media_file(MediaAccessDto::new(
                "SYNTHETIC".into(),
                MediaType::RecordImage,
                slot,
            ))
            .await;
        assert_eq!(
            response.is_ok(),
            slot.is_none_or(|n| inventory.slots.contains(&n)),
            "slot {slot:?}"
        );
    }
    assert!(store.record_media_inventory("../untrusted").await.is_err());
}

fn upload(id: &str, name: &str, mime: &str, bytes: &[u8]) -> UploadImageDto {
    UploadImageDto {
        id: id.to_owned(),
        files: vec![UploadedImage {
            name: name.to_owned(),
            mime: mime.to_owned(),
            bytes: bytes.to_vec(),
        }],
    }
}

#[tokio::test]
async fn publishing_recovers_an_interrupted_file_and_keeps_valid_existing_slots() {
    let scratch = Scratch::new();
    let store = FileService::new(scratch.config());
    let dir = scratch.0.join("images/record/SYNTHETIC");
    fs::create_dir_all(&dir).expect("create synthetic gallery");
    fs::write(dir.join(".incoming-image"), &GIF[..15]).expect("stage interrupted write");
    fs::write(dir.join("SYNTHETIC_2.gif"), &GIF[..15]).expect("legacy truncated image");
    assert!(store
        .record_media_inventory("SYNTHETIC")
        .await
        .expect("empty inventory")
        .slots
        .is_empty());

    let invalid = upload(
        "SYNTHETIC",
        "SYNTHETIC_2",
        "image/gif",
        b"<html>error</html>",
    );
    assert!(store
        .upload_images(MediaType::RecordImage, invalid)
        .await
        .is_err());
    let first = upload("SYNTHETIC", "SYNTHETIC_2", "image/gif", GIF);
    assert_eq!(
        store
            .upload_images(MediaType::RecordImage, first)
            .await
            .expect("publish image"),
        1
    );
    assert!(!dir.join(".incoming-image").exists());
    let mut replacement = GIF.to_vec();
    replacement[13] = 42;
    let second = upload("SYNTHETIC", "SYNTHETIC_2", "image/gif", &replacement);
    assert_eq!(
        store
            .upload_images(MediaType::RecordImage, second)
            .await
            .expect("skip valid slot"),
        0
    );
    assert_eq!(
        fs::read(dir.join("SYNTHETIC_2.gif")).expect("read complete image"),
        GIF
    );
    assert!(store
        .upload_images(
            MediaType::RecordImage,
            upload("SYNTHETIC", "../escape", "image/gif", GIF)
        )
        .await
        .is_err());
    #[cfg(unix)]
    {
        let outside = Scratch::new();
        std::os::unix::fs::symlink(&outside.0, scratch.0.join("images/record/SYMLINK"))
            .expect("link record directory");
        assert!(store
            .upload_images(
                MediaType::RecordImage,
                upload("SYMLINK", "SYMLINK", "image/gif", GIF)
            )
            .await
            .is_err());
        assert_eq!(
            fs::read_dir(&outside.0)
                .expect("inspect outside folder")
                .count(),
            0
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Stall,
    InvalidImage,
    Reachable,
    HostOutage,
    CancelMetadata,
}

struct SyntheticCrawler {
    recorder: Recorder,
    sources: Vec<RecordImageSource>,
    scenario: Cell<Scenario>,
    metadata_reads: Cell<usize>,
    downloads: RefCell<Vec<String>>,
    stalled: tokio::sync::Notify,
}

impl SyntheticCrawler {
    fn new(id: &str, hosts: &[(&str, &str)]) -> Self {
        let html = format!(
            r#"<div class="container"><h3>{id} Synthetic record</h3>
            <p><span>識別碼:</span><span>{id}</span></p><p><span>發行日期:</span>2026-01-01</p>
            <p><span>長度:</span>60</p><a class="bigImage" href="/cover"></a></div>"#
        );
        let url = "https://record.example.invalid/synthetic";
        let recorder = Recorder::new(url.to_owned(), html, None).expect("parse synthetic metadata");
        Self {
            recorder,
            sources: hosts
                .iter()
                .map(|(suffix, host)| RecordImageSource {
                    name: format!("{id}{suffix}"),
                    url: format!("https://{host}/source{suffix}"),
                    referer: url.to_owned(),
                })
                .collect(),
            scenario: Cell::new(Scenario::Reachable),
            metadata_reads: Cell::new(0),
            downloads: RefCell::new(Vec::new()),
            stalled: tokio::sync::Notify::new(),
        }
    }

    fn take_downloads(&self) -> Vec<String> {
        std::mem::take(&mut *self.downloads.borrow_mut())
    }
}

#[async_trait(?Send)]
impl CrawlerTrait for SyntheticCrawler {
    async fn set_base_url(&self, _: String) -> Result<(), CrawlError> {
        Ok(())
    }

    async fn crawl_page(&self, _: &str) -> Result<Vec<RecordPiece>, CrawlError> {
        unreachable!("record fixture does not request listing pages")
    }

    async fn crawl_recorder(&self, _: CrawlInput) -> Result<Recorder, CrawlError> {
        self.metadata_reads.set(self.metadata_reads.get() + 1);
        if self.scenario.get() == Scenario::CancelMetadata {
            return Err(CrawlError::Cancelled);
        }
        Ok(self.recorder.clone())
    }

    fn record_image_sources(&self, _: &Recorder) -> Vec<RecordImageSource> {
        self.sources.clone()
    }

    async fn fetch_record_image(
        &self,
        source: &RecordImageSource,
    ) -> Result<ImageData, CrawlError> {
        self.downloads.borrow_mut().push(source.name.clone());
        if self.scenario.get() == Scenario::Stall && source.name.ends_with("_0") {
            self.stalled.notify_one();
            std::future::pending::<()>().await;
        }
        if self.scenario.get() == Scenario::HostOutage {
            let status = if source.url.starts_with("https://outage.invalid/") {
                503
            } else if source.url.starts_with("https://absent.invalid/") {
                404
            } else {
                200
            };
            reqwest::Response::from(
                axum::http::Response::builder()
                    .status(status)
                    .body(Vec::<u8>::new())
                    .expect("synthetic HTTP response"),
            )
            .error_for_status()?;
        }
        let bytes = if self.scenario.get() == Scenario::InvalidImage && source.name.ends_with("_0")
        {
            b"<html>not an image</html>".to_vec()
        } else {
            GIF.to_vec()
        };
        Ok(ImageData {
            name: source.name.clone(),
            mime: "image/gif".into(),
            bytes,
        })
    }

    async fn crawl_idol_image(&self, _: &str) -> Result<ImageData, CrawlError> {
        unreachable!("record fixture does not request idol images")
    }
}

async fn media_service(scratch: &Scratch) -> (CrawlService, Arc<Mutex<Vec<RecordedCodeResult>>>) {
    let config = Config::from_env().expect("run integration tests in the guarded test environment");
    let db = crate::common::config::setup_test_database(&config)
        .await
        .expect("isolated test database");
    let (mut service, _, results) = test_service(Arc::new(RecordRepo));
    service.db = db;
    service.config = scratch.config();
    service.file_service = Arc::new(FileService::new(service.config.clone()));
    (service, results)
}

async fn remove_record(service: &CrawlService, id: &str) {
    use sea_orm::TransactionTrait as _;
    let txn = service.db.begin().await.expect("start fixture cleanup");
    assert!(service
        .record_repo
        .delete(&txn, id.to_owned())
        .await
        .expect("delete synthetic record"));
    txn.commit().await.expect("commit fixture cleanup");
}

#[tokio::test]
#[expect(clippy::too_many_lines)]
async fn committed_sources_survive_interruption_and_repair_only_missing_images() {
    use crate::entities::{crawl_media_manifest, record};
    use sea_orm::{sea_query::Expr, ColumnTrait as _, EntityTrait as _, QueryFilter as _};

    let scratch = Scratch::new();
    let (service, results) = media_service(&scratch).await;
    let id = format!("SYNTHETIC-{}", uuid::Uuid::new_v4().simple()).to_uppercase();
    let crawler = SyntheticCrawler::new(
        &id,
        &[
            ("", "media.invalid"),
            ("_0", "media.invalid"),
            ("_3", "media.invalid"),
        ],
    );
    let code = || CrawlInput::Code(id.clone());
    let cover = format!("{id}_0");
    let sample = format!("{id}_3");
    crawler.scenario.set(Scenario::Stall);
    {
        let run = service.process_single_code(1, code(), false, false, "synthetic-user", &crawler);
        tokio::select! {
            result = run => panic!("first run should stall after publishing the display image: {result:?}"),
            () = crawler.stalled.notified() => {}
        }
    }
    let model = record::Entity::find_by_id(&id)
        .one(&service.db)
        .await
        .expect("read record")
        .expect("metadata committed");
    assert_eq!(
        model.local_img_count, 1,
        "the first slot is visible while the next request stalls"
    );
    let manifest = crawl_media_manifest::Entity::find_by_id(&id)
        .one(&service.db)
        .await
        .expect("read manifest")
        .expect("manifest committed");
    assert_eq!(
        manifest.sources,
        serde_json::to_value(&crawler.sources).expect("source descriptors")
    );
    assert_eq!(crawler.take_downloads(), [id.clone(), cover.clone()]);

    crawler.scenario.set(Scenario::InvalidImage);
    let partial = service
        .process_single_code(2, code(), false, false, "synthetic-user", &crawler)
        .await
        .expect("persist partial result");
    assert_eq!(partial, Some(ProcessResult::Partial));
    assert_eq!(crawler.take_downloads(), [cover.clone(), sample.clone()]);
    let outcome = results
        .lock()
        .expect("results")
        .last()
        .expect("partial attempt")
        .clone();
    assert_eq!(outcome.images_downloaded, 1);
    assert!(outcome
        .error_message
        .is_some_and(|message| message.contains(&cover)));
    assert_eq!(
        service
            .file_service
            .record_media_inventory(&id)
            .await
            .expect("sparse gallery"),
        MediaInventoryDto {
            display: true,
            slots: vec![3]
        }
    );
    assert_eq!(crawler.metadata_reads.get(), 1);

    let links = service
        .process_update_code(3, "synthetic-user", &id, false, false, &crawler)
        .await
        .expect("metadata-only update");
    assert_eq!(links, Some(ProcessResult::Skipped));
    assert_eq!(crawler.metadata_reads.get(), 2);
    assert!(
        crawler.take_downloads().is_empty(),
        "a link-only update makes zero image requests"
    );

    record::Entity::update_many()
        .col_expr(record::Column::LocalImgCount, Expr::value(40))
        .filter(record::Column::Id.eq(&id))
        .exec(&service.db)
        .await
        .expect("simulate stale legacy count");
    crawler.scenario.set(Scenario::Reachable);
    let repaired = service
        .process_update_code(4, "synthetic-user", &id, true, true, &crawler)
        .await
        .expect("targeted update retry");
    assert_eq!(repaired, Some(ProcessResult::Success));
    assert_eq!(crawler.take_downloads(), [cover]);
    assert_eq!(
        results
            .lock()
            .expect("results")
            .last()
            .expect("repair attempt")
            .images_downloaded,
        1
    );
    assert_eq!(
        crawler.metadata_reads.get(),
        2,
        "media-only retry keeps committed metadata"
    );
    let current = record::Entity::find_by_id(&id)
        .one(&service.db)
        .await
        .expect("read result")
        .expect("record");
    assert_eq!(current.local_img_count, 3);

    let fixture_user = "00000000-0000-0000-0000-000000000001";
    let duplicate = service
        .process_single_code(5, code(), true, true, fixture_user, &crawler)
        .await
        .expect("ordinary recrawl");
    assert_eq!(duplicate, Some(ProcessResult::Skipped));
    let marks = service
        .interaction_repo
        .batch_get_status(&service.db, fixture_user, std::slice::from_ref(&id))
        .await
        .expect("read interaction flags");
    let mark = marks
        .get(&id)
        .expect("interaction flags for complete record");
    assert!(mark.liked && mark.viewed);
    assert_eq!(
        results
            .lock()
            .expect("results")
            .last()
            .expect("last attempt")
            .images_downloaded,
        0
    );
    assert!(crawler.take_downloads().is_empty());
    assert_eq!(crawler.metadata_reads.get(), 2);

    crawl_media_manifest::Entity::delete_by_id(&id)
        .exec(&service.db)
        .await
        .expect("simulate a legacy record without a manifest");
    let legacy = service
        .process_single_code(6, code(), false, false, "synthetic-user", &crawler)
        .await
        .expect("ordinary legacy recrawl");
    assert_eq!(legacy, Some(ProcessResult::Skipped));
    assert_eq!(
        crawler.metadata_reads.get(),
        2,
        "complete legacy records avoid remote lookups"
    );
    let targeted_legacy = service
        .process_update_code(7, "synthetic-user", &id, true, true, &crawler)
        .await
        .expect("explicit legacy repair");
    assert_eq!(targeted_legacy, Some(ProcessResult::Skipped));
    assert_eq!(
        crawler.metadata_reads.get(),
        3,
        "explicit repair discovers missing legacy sources"
    );
    assert!(crawler.take_downloads().is_empty());
    remove_record(&service, &id).await;
    assert!(crawl_media_manifest::Entity::find_by_id(id)
        .one(&service.db)
        .await
        .expect("manifest cleanup")
        .is_none());
}

#[tokio::test]
async fn transient_origin_exhausts_a_bounded_budget_and_other_origins_continue() {
    let scratch = Scratch::new();
    let (service, results) = media_service(&scratch).await;
    let id = format!("SYNTHETIC-{}", uuid::Uuid::new_v4().simple()).to_uppercase();
    let hosts = [
        ("", "outage.invalid"),
        ("_0", "outage.invalid"),
        ("_1", "outage.invalid"),
        ("_2", "absent.invalid"),
        ("_4", "healthy.invalid"),
    ];
    let crawler = SyntheticCrawler::new(&id, &hosts);
    crawler.scenario.set(Scenario::HostOutage);
    let result = service
        .process_single_code(
            1,
            CrawlInput::Code(id.clone()),
            false,
            false,
            "synthetic-user",
            &crawler,
        )
        .await
        .expect("persist partial attempt");
    assert_eq!(result, Some(ProcessResult::Partial));
    assert_eq!(
        crawler.take_downloads(),
        [
            id.clone(),
            id.clone(),
            format!("{id}_0"),
            format!("{id}_0"),
            format!("{id}_2"),
            format!("{id}_4")
        ]
    );
    assert_eq!(
        results
            .lock()
            .expect("results")
            .last()
            .expect("partial attempt")
            .images_downloaded,
        1
    );
    let inventory = service
        .file_service
        .record_media_inventory(&id)
        .await
        .expect("inspect gallery");
    assert_eq!(
        inventory,
        MediaInventoryDto {
            display: false,
            slots: vec![4]
        }
    );
    remove_record(&service, &id).await;
}

#[tokio::test]
async fn manifest_write_failure_rolls_back_new_metadata() {
    use crate::entities::record;
    use sea_orm::EntityTrait as _;

    let scratch = Scratch::new();
    let (service, _) = media_service(&scratch).await;
    let id = format!("SYNTHETIC-{}", uuid::Uuid::new_v4().simple()).to_uppercase();
    let mut crawler = SyntheticCrawler::new(&id, &[("", "media.invalid")]);
    // PostgreSQL JSONB cannot represent a NUL inside a source string. This
    // injects a manifest write failure after the record insert in the same transaction.
    crawler.sources[0].url.push('\0');
    assert!(service
        .insert_crawled_record(&crawler.recorder.record, &crawler.sources)
        .await
        .is_err());
    assert!(record::Entity::find_by_id(id)
        .one(&service.db)
        .await
        .expect("read after failed transaction")
        .is_none());
}

#[tokio::test]
async fn redirected_metadata_cannot_create_or_mark_a_different_record() {
    use crate::entities::{crawl_media_manifest, record, user_record_interaction};
    use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};

    let scratch = Scratch::new();
    let (service, results) = media_service(&scratch).await;
    let fixture = uuid::Uuid::new_v4().simple().to_string().to_uppercase();
    let expected = format!("REQUEST-{fixture}");
    let unrelated = format!("UNRELATED-{fixture}");
    let crawler = SyntheticCrawler::new(&unrelated, &[("", "media.invalid")]);
    let status = service
        .process_single_code(
            8,
            CrawlInput::Code(expected.clone()),
            true,
            true,
            "00000000-0000-0000-0000-000000000001",
            &crawler,
        )
        .await
        .expect("record mismatch outcome");
    let stored = results
        .lock()
        .expect("results")
        .last()
        .expect("failed outcome")
        .clone();
    for id in [&expected, &unrelated] {
        assert!(
            record::Entity::find_by_id(id)
                .one(&service.db)
                .await
                .expect("read record")
                .is_none(),
            "unexpected record {id}"
        );
        assert!(crawl_media_manifest::Entity::find_by_id(id)
            .one(&service.db)
            .await
            .expect("read manifest")
            .is_none());
        assert!(user_record_interaction::Entity::find()
            .filter(user_record_interaction::Column::RecordId.eq(id))
            .one(&service.db)
            .await
            .expect("read user interactions")
            .is_none());
    }
    assert_eq!(status, Some(ProcessResult::Failed));
    assert_eq!(stored.code, expected);
    assert!(stored.record_id.is_none());
    assert!(crawler.take_downloads().is_empty());
}

#[tokio::test]
async fn cancelled_metadata_writes_no_failed_code_for_a_new_record_or_an_update() {
    let scratch = Scratch::new();
    let (service, results) = media_service(&scratch).await;
    let id = format!("CANCEL-{}", uuid::Uuid::new_v4().simple()).to_uppercase();
    let crawler = SyntheticCrawler::new(&id, &[("", "media.invalid")]);
    crawler.scenario.set(Scenario::CancelMetadata);
    let _first = service
        .process_single_code(
            1,
            CrawlInput::Code(id.clone()),
            false,
            false,
            "synthetic-user",
            &crawler,
        )
        .await
        .expect("cancelled record processing");
    service
        .insert_crawled_record(&crawler.recorder.record, &crawler.sources)
        .await
        .expect("setup existing record");
    let _update = service
        .process_update_code(2, "synthetic-user", &id, true, false, &crawler)
        .await
        .expect("cancelled update");
    remove_record(&service, &id).await;
    assert!(
        results.lock().expect("code results").is_empty(),
        "cancelled metadata is still unprocessed"
    );
    assert!(crawler.take_downloads().is_empty());
}

#[tokio::test]
async fn idol_targets_use_the_served_basename_and_recheck_while_queued() {
    use crate::entities::idol;
    use sea_orm::{
        ActiveModelTrait as _, ColumnTrait as _, EntityTrait as _, QueryFilter as _, Set,
    };

    let scratch = Scratch::new();
    let (service, results) = media_service(&scratch).await;
    let prefix = format!("IDOL-{}", uuid::Uuid::new_v4().simple());
    let mut fixtures = Vec::new();
    for suffix in ["truncated", "other-name", "ready"] {
        let name = format!("{prefix}-{suffix}");
        let model = idol::ActiveModel {
            name: Set(name.clone()),
            link: Set("https://idol.invalid/synthetic".into()),
            manual: Set(false),
            ..Default::default()
        }
        .insert(&service.db)
        .await
        .expect("insert synthetic idol");
        let dir = scratch.0.join("images/idol").join(&name);
        fs::create_dir_all(&dir).expect("create synthetic idol directory");
        let (stem, bytes) = match suffix {
            "truncated" => (name.as_str(), &GIF[..15]),
            "other-name" => ("other", GIF),
            _ => (name.as_str(), GIF),
        };
        fs::write(dir.join(format!("{stem}.gif")), bytes).expect("write synthetic idol image");
        fixtures.push(model);
    }
    let mut candidates = service
        .resolve_idols_without_images()
        .await
        .expect("resolve queued targets");
    candidates.retain(|idol| idol.name.starts_with(&prefix));
    candidates.sort_by_key(|idol| idol.id);
    let ids: Vec<_> = candidates.iter().map(|idol| idol.id).collect();
    let expected = vec![fixtures[0].id, fixtures[1].id];
    if ids == expected {
        for idol in &candidates {
            let dir = scratch.0.join("images/idol").join(&idol.name);
            fs::write(dir.join(format!("{}.gif", idol.name)), GIF)
                .expect("operator supplied the image while queued");
        }
        let crawler = SyntheticCrawler::new("SYNTHETIC", &[]);
        service
            .execute_idol_task(
                3,
                candidates,
                "synthetic-user".into(),
                &crawler,
                CancellationToken::new(),
            )
            .await
            .expect("queued idols should skip without contacting the browser");
        let saved = results.lock().expect("outcomes");
        assert_eq!(saved.len(), 2);
        assert!(saved
            .iter()
            .all(|result| result.status == "skipped" && result.images_downloaded == 0));
    }
    idol::Entity::delete_many()
        .filter(idol::Column::Id.is_in(fixtures.iter().map(|row| row.id)))
        .exec(&service.db)
        .await
        .expect("remove fixture idols");
    assert_eq!(
        ids, expected,
        "a corrupt or differently named file does not count as a served avatar"
    );
}
