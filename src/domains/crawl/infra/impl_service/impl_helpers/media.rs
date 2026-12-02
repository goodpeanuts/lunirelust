use std::collections::{BTreeMap, BTreeSet};

use luneth::crawl::{CrawlError, RecordImageSource};
use sea_orm::{sea_query::OnConflict, ConnectionTrait, DbErr, EntityTrait as _, Set};

use crate::common::error::AppError;
use crate::domains::crawl::domain::service::CrawlerTrait;
use crate::domains::luna::dto::{
    ImageData, MediaInventoryDto, MediaType, RecordImageSlot, UploadImageDto,
};
use crate::entities::crawl_media_manifest as manifest;

use super::CrawlService;

#[derive(Default)]
pub(super) struct ImageRepair {
    pub downloaded: i32,
    pub pending: Option<String>,
}

pub(super) async fn load_sources<C: ConnectionTrait>(
    db: &C,
    id: &str,
) -> Result<Option<Vec<RecordImageSource>>, DbErr> {
    manifest::Entity::find_by_id(id)
        .one(db)
        .await?
        .map(|row| serde_json::from_value(row.sources).map_err(|err| DbErr::Json(err.to_string())))
        .transpose()
}

pub(super) async fn store_sources<C: ConnectionTrait>(
    db: &C,
    id: &str,
    sources: &[RecordImageSource],
) -> Result<(), DbErr> {
    manifest::Entity::insert(manifest::ActiveModel {
        record_id: Set(id.to_owned()),
        sources: Set(serde_json::to_value(sources).map_err(|err| DbErr::Json(err.to_string()))?),
    })
    .on_conflict(
        OnConflict::column(manifest::Column::RecordId)
            .update_column(manifest::Column::Sources)
            .to_owned(),
    )
    .exec_without_returning(db)
    .await?;
    Ok(())
}

// Two consecutive slots exhausting both network attempts suspend this origin
// for the rest of this record. Other origins and later tasks remain eligible.
const MAX_TRANSIENT_SLOTS_PER_ORIGIN: usize = 2;

async fn fetch_image(
    crawler: &dyn CrawlerTrait,
    source: &RecordImageSource,
) -> Result<luneth::common::ImageData, CrawlError> {
    match crawler.fetch_record_image(source).await {
        Err(err) if err.is_transient_image() => crawler.fetch_record_image(source).await,
        result => result,
    }
}

fn pending_slots(
    id: &str,
    sources: &[RecordImageSource],
    after: &MediaInventoryDto,
    errors: &BTreeMap<RecordImageSlot, &str>,
) -> Option<String> {
    // Include slots that disappeared during the repair. Another writer may also
    // have supplied a slot whose own request failed, so use the final inventory.
    let inaccessible = sources
        .iter()
        .filter_map(|source| {
            let Some(slot) = RecordImageSlot::from_name(id, &source.name) else {
                return Some("invalid slot name".to_owned());
            };
            (!slot.available(after)).then(|| {
                let reason = errors.get(&slot).copied().unwrap_or("missing");
                format!("{} ({reason})", source.name)
            })
        })
        .collect::<Vec<_>>();
    (!inaccessible.is_empty()).then(|| {
        let names = inaccessible
            .iter()
            .take(8)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        format!("{} image slot(s) pending: {names}", inaccessible.len())
    })
}

impl CrawlService {
    /// Downloads only missing, addressable slots. Each response is dropped or saved before the next request.
    pub(super) async fn repair_record_media(
        &self,
        id: &str,
        sources: &[RecordImageSource],
        crawler: &dyn CrawlerTrait,
    ) -> Result<ImageRepair, AppError> {
        let inventory = match self.file_service.record_media_inventory(id).await {
            Ok(inventory) => inventory,
            Err(err) => {
                return Ok(ImageRepair {
                    pending: Some(format!("Cannot inspect record images: {err}")),
                    ..ImageRepair::default()
                })
            }
        };
        let mut accessible = inventory.count();
        Self::update_local_img_count_direct(&self.db, id, accessible).await?;
        let mut saved = BTreeSet::new();
        let mut attempted = BTreeSet::new();
        let mut errors = BTreeMap::new();
        let mut transient_slots = BTreeMap::<String, usize>::new();
        for source in sources {
            let Some(slot) = RecordImageSlot::from_name(id, &source.name) else {
                continue;
            };
            if slot.available(&inventory) || !attempted.insert(slot) {
                continue;
            }
            let origin = url::Url::parse(&source.url)
                .map(|url| url.origin().ascii_serialization())
                .unwrap_or_default();
            let failures = transient_slots.entry(origin).or_default();
            if *failures >= MAX_TRANSIENT_SLOTS_PER_ORIGIN {
                errors.insert(slot, "origin temporarily unavailable");
                continue;
            }
            match fetch_image(crawler, source).await {
                Ok(image) if image.name == source.name => {
                    *failures = 0;
                    let upload = UploadImageDto {
                        id: id.to_owned(),
                        files: vec![ImageData {
                            name: image.name,
                            mime: image.mime,
                            bytes: image.bytes,
                        }],
                    };
                    match self
                        .file_service
                        .upload_images(MediaType::RecordImage, upload)
                        .await
                    {
                        Ok(published) => {
                            if published > 0 {
                                saved.insert(slot);
                            }
                            accessible = accessible.saturating_add(1);
                            Self::update_local_img_count_direct(&self.db, id, accessible).await?;
                        }
                        Err(_) => {
                            errors.insert(slot, "validation or storage failed");
                        }
                    }
                }
                Err(CrawlError::Cancelled) => {
                    errors.insert(slot, "cancelled");
                    break;
                }
                Err(err) if err.is_transient_image() => {
                    *failures += 1;
                    errors.insert(slot, "transient download failure");
                }
                Ok(_) | Err(_) => {
                    *failures = 0;
                    errors.insert(slot, "download failed");
                }
            }
        }
        // A process may have died after publishing a file and before updating the database.
        // Recount the actual files even when this attempt did no downloading.
        let after = if attempted.is_empty() {
            inventory
        } else {
            match self.file_service.record_media_inventory(id).await {
                Ok(inventory) => inventory,
                Err(err) => {
                    return Ok(ImageRepair {
                        downloaded: i32::try_from(saved.len()).unwrap_or(i32::MAX),
                        pending: Some(format!("Cannot verify saved images: {err}")),
                    })
                }
            }
        };
        if accessible != after.count() {
            Self::update_local_img_count_direct(&self.db, id, after.count()).await?;
        }
        let downloaded = saved
            .into_iter()
            .filter(|slot| slot.available(&after))
            .count();
        Ok(ImageRepair {
            downloaded: i32::try_from(downloaded).unwrap_or(i32::MAX),
            pending: pending_slots(id, sources, &after, &errors),
        })
    }
}
