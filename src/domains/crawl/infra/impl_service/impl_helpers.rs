use chrono::Utc;
use luneth::common::ImageData;
use luneth::crawl::{CrawlError, CrawlInput, RecordImageSource};
use luneth::record::{RecordEntry, Recorder};
use sea_orm::{
    sea_query::Expr, ColumnTrait as _, DatabaseConnection, DbErr, EntityTrait as _,
    QueryFilter as _, TransactionTrait as _,
};

use crate::common::error::AppError;
use crate::domains::crawl::domain::service::CrawlerTrait;
use crate::domains::crawl::dto::task_dto::SseEvent;
use crate::domains::luna::dto::{
    valid_media_component, CreateDirectorDto, CreateGenreDto, CreateIdolDto, CreateLabelDto,
    CreateLinkDto, CreateRecordDto, CreateSeriesDto, CreateStudioDto,
};
use crate::domains::luna::outbox_entity_upsert;
use crate::domains::search::{
    OutboxRepo, OutboxRepository as _, SearchEntityType, TombstoneRepo, TombstoneRepository as _,
};
use crate::entities::{crawl_code_result, record};

use super::CrawlService;

mod media;
use media::{load_sources, store_sources, ImageRepair};

pub(super) use crate::domains::crawl::domain::model::CodeResultStatus as ProcessResult;

#[derive(Debug, thiserror::Error)]
enum RecordWorkError {
    #[error("Metadata request failed: {0}")]
    Metadata(#[from] CrawlError),
    #[error(transparent)]
    Application(#[from] AppError),
    #[error(transparent)]
    Database(#[from] DbErr),
}

struct RecordWork {
    id: String,
    changed: bool,
    media: ImageRepair,
}

impl RecordWork {
    fn status(&self) -> ProcessResult {
        if self.media.pending.is_some() {
            ProcessResult::Partial
        } else if self.changed || self.media.downloaded > 0 {
            ProcessResult::Success
        } else {
            ProcessResult::Skipped
        }
    }
}

fn record_links(entry: &RecordEntry) -> Vec<CreateLinkDto> {
    entry
        .share_magnet_links
        .iter()
        .filter(|link| !link.link.trim().is_empty())
        .map(|link| CreateLinkDto {
            name: if link.name.is_empty() {
                "None".to_owned()
            } else {
                link.name.clone()
            },
            size: link.size.parse().ok(),
            date: link.date.parse().ok(),
            link: link.link.clone(),
            star: Some(link.star),
        })
        .collect()
}

fn validated_sources(
    id: &str,
    recorder: &Recorder,
    crawler: &dyn CrawlerTrait,
) -> Result<Vec<RecordImageSource>, AppError> {
    if !valid_media_component(id) || !id.eq_ignore_ascii_case(&recorder.record.id) {
        return Err(AppError::ValidationError(
            "Unexpected record identifier in metadata".to_owned(),
        ));
    }
    let mut sources = crawler.record_image_sources(recorder);
    for source in &mut sources {
        if let Some(suffix) = source.name.strip_prefix(&recorder.record.id) {
            source.name = format!("{id}{suffix}");
        }
    }
    Ok(sources)
}

impl CrawlService {
    async fn repair_existing_record(
        &self,
        id: String,
        input: CrawlInput,
        discover: bool,
        crawler: &dyn CrawlerTrait,
    ) -> Result<RecordWork, RecordWorkError> {
        let sources = if let Some(stored) = load_sources(&self.db, &id).await? {
            stored
        } else {
            // Older installations can have partial results from before manifests existed.
            let prior_partial = discover
                || crawl_code_result::Entity::find()
                    .filter(crawl_code_result::Column::RecordId.eq(&id))
                    .filter(crawl_code_result::Column::Status.eq("partial"))
                    .one(&self.db)
                    .await?
                    .is_some();
            if prior_partial {
                let recorder = crawler.crawl_recorder(input).await?;
                let sources = validated_sources(&id, &recorder, crawler)?;
                store_sources(&self.db, &id, &sources).await?;
                sources
            } else {
                Vec::new()
            }
        };
        let media = self.repair_record_media(&id, &sources, crawler).await?;
        Ok(RecordWork {
            id,
            changed: false,
            media,
        })
    }

    async fn crawl_record(
        &self,
        input: CrawlInput,
        crawler: &dyn CrawlerTrait,
    ) -> Result<RecordWork, RecordWorkError> {
        let code = input.get_code().to_uppercase();
        if let Some(existing) = self.record_repo.find_by_id(&self.db, code.clone()).await? {
            return self
                .repair_existing_record(existing.id, input, false, crawler)
                .await;
        }
        let recorder = crawler.crawl_recorder(input).await?;
        let sources = validated_sources(&code, &recorder, crawler)?;
        let mut entry = recorder.record;
        entry.id = code;
        let id = self.insert_crawled_record(&entry, &sources).await?;
        // The expected source list and metadata are committed before the first image request.
        let media = self.repair_record_media(&id, &sources, crawler).await?;
        Ok(RecordWork {
            id,
            changed: true,
            media,
        })
    }

    async fn record_work_result(
        &self,
        task_id: i64,
        user_id: &str,
        code: &str,
        result: Result<RecordWork, RecordWorkError>,
    ) -> Result<Option<ProcessResult>, DbErr> {
        match result {
            Err(RecordWorkError::Metadata(CrawlError::Cancelled)) => Ok(None),
            Ok(work) => {
                let result = work.status();
                self.persist_code_result_and_emit_progress(
                    task_id,
                    user_id,
                    code,
                    result.as_str(),
                    Some(&work.id),
                    work.media.downloaded,
                    work.media.pending.as_deref(),
                )
                .await?;
                Ok(Some(result))
            }
            Err(err) => {
                self.persist_code_result_and_emit_progress(
                    task_id,
                    user_id,
                    code,
                    "failed",
                    None,
                    0,
                    Some(&err.to_string()),
                )
                .await?;
                Ok(Some(ProcessResult::Failed))
            }
        }
    }

    pub(super) async fn process_single_code(
        &self,
        task_id: i64,
        input: CrawlInput,
        mark_liked: bool,
        mark_viewed: bool,
        user_id: &str,
        crawler: &dyn CrawlerTrait,
    ) -> Result<Option<ProcessResult>, DbErr> {
        let code = input.get_code().to_uppercase();
        let result = self.crawl_record(input, crawler).await;
        if let Ok(work) = &result {
            if mark_liked {
                self.interaction_repo
                    .mark_liked(&self.db, user_id, &work.id)
                    .await?;
            }
            if mark_viewed {
                self.interaction_repo
                    .mark_viewed(&self.db, user_id, &work.id)
                    .await?;
            }
        }
        self.record_work_result(task_id, user_id, &code, result)
            .await
    }

    pub(super) async fn process_update_code(
        &self,
        task_id: i64,
        user_id: &str,
        id: &str,
        update_images: bool,
        media_only: bool,
        crawler: &dyn CrawlerTrait,
    ) -> Result<Option<ProcessResult>, DbErr> {
        let result = self
            .update_record(id, update_images, media_only, crawler)
            .await;
        self.record_work_result(task_id, user_id, id, result).await
    }

    async fn update_record(
        &self,
        id: &str,
        update_images: bool,
        media_only: bool,
        crawler: &dyn CrawlerTrait,
    ) -> Result<RecordWork, RecordWorkError> {
        if self
            .record_repo
            .find_by_id(&self.db, id.to_owned())
            .await?
            .is_none()
        {
            return Err(AppError::NotFound("Record no longer exists".to_owned()).into());
        }
        let input = CrawlInput::Code(id.to_owned());
        if media_only {
            return self
                .repair_existing_record(id.to_owned(), input, true, crawler)
                .await;
        }
        let recorder = crawler.crawl_recorder(input).await?;
        if !id.eq_ignore_ascii_case(&recorder.record.id) {
            return Err(AppError::ValidationError(
                "Unexpected record identifier in metadata".to_owned(),
            )
            .into());
        }
        let links = record_links(&recorder.record);
        let txn = self.db.begin().await?;
        let changed = !links.is_empty()
            && self
                .record_repo
                .update_record_links(&txn, id.to_owned(), links)
                .await?
                > 0;
        let sources = if update_images {
            let mut sources = validated_sources(id, &recorder, crawler)?;
            if let Some(previous) = load_sources(&txn, id).await? {
                let names = sources
                    .iter()
                    .map(|source| source.name.clone())
                    .collect::<std::collections::HashSet<_>>();
                sources.extend(
                    previous
                        .into_iter()
                        .filter(|source| !names.contains(&source.name)),
                );
            }
            store_sources(&txn, id, &sources).await?;
            Some(sources)
        } else {
            None
        };
        txn.commit().await?;
        let media = match sources {
            Some(sources) => self.repair_record_media(id, &sources, crawler).await?,
            None => ImageRepair::default(),
        };
        Ok(RecordWork {
            id: id.to_owned(),
            changed,
            media,
        })
    }

    /// Commit metadata, nested entities, search events and the expected media in one transaction.
    pub(super) async fn insert_crawled_record(
        &self,
        entry: &RecordEntry,
        sources: &[RecordImageSource],
    ) -> Result<String, AppError> {
        let links = record_links(entry);
        let has_links = !links.is_empty();

        let director = entry
            .director
            .iter()
            .next()
            .map(|(name, lnk)| CreateDirectorDto {
                name: name.clone(),
                link: Some(lnk.clone()),
                manual: None,
            });
        let studio = entry
            .studio
            .iter()
            .next()
            .map(|(name, lnk)| CreateStudioDto {
                name: name.clone(),
                link: Some(lnk.clone()),
                manual: None,
            });
        let label = entry.label.iter().next().map(|(name, lnk)| CreateLabelDto {
            name: name.clone(),
            link: Some(lnk.clone()),
            manual: None,
        });
        let series = entry
            .series
            .iter()
            .next()
            .map(|(name, lnk)| CreateSeriesDto {
                name: name.clone(),
                link: Some(lnk.clone()),
                manual: None,
            });

        let genres: Vec<CreateGenreDto> = entry
            .genre
            .iter()
            .map(|(name, lnk)| CreateGenreDto {
                name: name.clone(),
                link: Some(lnk.clone()),
                manual: None,
            })
            .collect();

        let idols: Vec<CreateIdolDto> = entry
            .idols
            .iter()
            .map(|(name, lnk)| CreateIdolDto {
                name: name.clone(),
                link: Some(lnk.clone()),
                manual: None,
            })
            .collect();

        let date = chrono::NaiveDate::parse_from_str(&entry.release_date, "%Y-%m-%d")
            .unwrap_or_else(|_| Utc::now().date_naive());

        let duration: i32 = entry.length.parse().unwrap_or(0);

        let create_dto = CreateRecordDto {
            id: entry.id.clone(),
            title: entry.title.clone(),
            date,
            duration,
            director,
            studio,
            label,
            series,
            genres,
            idols,
            has_links,
            links,
            permission: 0,
            local_img_count: 0,
            creator: "crawl".to_owned(),
            modified_by: "crawl".to_owned(),
        };

        let txn = self.db.begin().await?;
        let (id, nested) = self.record_repo.create(&txn, create_dto).await?;
        store_sources(&txn, &id, sources).await?;
        if self.config.search_backend.indexing_enabled() {
            self.insert_nested_outbox_events(&txn, &nested).await?;
            let version = Utc::now()
                .timestamp_nanos_opt()
                .unwrap_or_else(|| Utc::now().timestamp_millis() * 1_000_000);
            OutboxRepo::insert_event(&txn, "record", &id, "upsert", version, None, None).await?;
            TombstoneRepo::upsert_version(&txn, "record", &id, version).await?;
        }
        txn.commit().await?;
        Ok(id)
    }

    pub(super) async fn save_idol_image(
        &self,
        idol_name: &str,
        image: ImageData,
    ) -> Result<usize, AppError> {
        use crate::domains::luna::dto::{ImageData as UploadImage, MediaType, UploadImageDto};
        self.file_service
            .upload_images(
                MediaType::IdolImage,
                UploadImageDto {
                    id: idol_name.to_owned(),
                    files: vec![UploadImage {
                        name: idol_name.to_owned(),
                        mime: image.mime,
                        bytes: image.bytes,
                    }],
                },
            )
            .await
    }

    pub(super) async fn insert_nested_outbox_events(
        &self,
        txn: &sea_orm::DatabaseTransaction,
        nested: &crate::domains::luna::CreatedNestedEntities,
    ) -> Result<(), AppError> {
        for (entity_type, entity_info) in [
            (SearchEntityType::Director, &nested.director),
            (SearchEntityType::Studio, &nested.studio),
            (SearchEntityType::Label, &nested.label),
            (SearchEntityType::Series, &nested.series),
        ] {
            if let Some((entity_id, entity_name)) = entity_info {
                outbox_entity_upsert(
                    txn,
                    self.config.search_backend,
                    entity_type,
                    *entity_id,
                    entity_name,
                    vec![],
                )
                .await
                .map_err(AppError::DatabaseError)?;
            }
        }

        for (genre_id, genre_name) in &nested.genres {
            outbox_entity_upsert(
                txn,
                self.config.search_backend,
                SearchEntityType::Genre,
                *genre_id,
                genre_name,
                vec![],
            )
            .await
            .map_err(AppError::DatabaseError)?;
        }

        for (idol_id, idol_name) in &nested.idols {
            outbox_entity_upsert(
                txn,
                self.config.search_backend,
                SearchEntityType::Idol,
                *idol_id,
                idol_name,
                vec![],
            )
            .await
            .map_err(AppError::DatabaseError)?;
        }

        Ok(())
    }

    pub(super) async fn emit_stats_async(&self, task_id: i64) -> Result<(), sea_orm::DbErr> {
        if let Some(task) = self.repo.get_task_by_id(&self.db, task_id).await? {
            self.task_manager
                .lock()
                .await
                .emit_event(SseEvent::snapshot(&task, 0));
        }
        Ok(())
    }

    pub(super) async fn emit_code_progress_async(
        &self,
        task_id: i64,
        user_id: &str,
        code: &str,
        status: &str,
        record_id: Option<&str>,
        images_downloaded: i32,
    ) {
        let mgr = self.task_manager.lock().await;
        mgr.emit_event(SseEvent::CodeProgress {
            task_id,
            user_id: user_id.to_owned(),
            code: code.to_owned(),
            status: status.to_owned(),
            record_id: record_id.map(|s| s.to_owned()),
            images_downloaded,
        });
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) async fn persist_code_result_and_emit_progress(
        &self,
        task_id: i64,
        user_id: &str,
        code: &str,
        status: &str,
        record_id: Option<&str>,
        images_downloaded: i32,
        error_message: Option<&str>,
    ) -> Result<(), sea_orm::DbErr> {
        self.repo
            .create_code_result(
                &self.db,
                task_id,
                code,
                status,
                record_id,
                images_downloaded,
                error_message,
            )
            .await?;

        self.emit_code_progress_async(task_id, user_id, code, status, record_id, images_downloaded)
            .await;
        Ok(())
    }

    pub(super) async fn update_local_img_count_direct(
        db: &DatabaseConnection,
        record_id: &str,
        count: i32,
    ) -> Result<(), AppError> {
        record::Entity::update_many()
            .col_expr(record::Column::LocalImgCount, Expr::value(count))
            .filter(record::Column::Id.eq(record_id))
            .filter(record::Column::LocalImgCount.ne(count))
            .exec(db)
            .await?;
        Ok(())
    }
}
