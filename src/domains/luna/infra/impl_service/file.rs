use crate::common::{config::Config, error::AppError};
use crate::domains::luna::domain::FileServiceTrait;
use crate::domains::luna::dto::{MediaAccessDto, MediaInventoryDto, MediaType, UploadImageDto};
use async_trait::async_trait;
use axum::{
    body::Body,
    http::{header, StatusCode},
    response::Response,
};

mod store;
use store::ImageFolder;

/// Implementation of the file service for luna domain.
#[derive(Clone)]
pub struct FileService {
    config: Config,
}

impl FileService {
    pub fn new(config: Config) -> Self {
        Self { config }
    }
}

#[async_trait]
impl FileServiceTrait for FileService {
    async fn serve_media_file(&self, media_dto: MediaAccessDto) -> Result<Response, AppError> {
        let folder = ImageFolder::new(&self.config, &media_dto.media_type, &media_dto.id)?;
        let name = media_dto.get_filename();
        let (bytes, mime) = tokio::task::spawn_blocking(move || folder.read(&name))
            .await
            .map_err(|_err| AppError::InternalError)??;
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .header(header::CONTENT_LENGTH, bytes.len())
            .header(header::CACHE_CONTROL, "public, max-age=3600, immutable")
            .header(header::ETAG, format!("\"{:x}\"", md5::compute(&bytes)))
            .body(Body::from(bytes))
            .map_err(|_err| AppError::InternalError)
    }

    async fn record_media_inventory(&self, id: &str) -> Result<MediaInventoryDto, AppError> {
        let folder = ImageFolder::new(&self.config, &MediaType::RecordImage, id)?;
        tokio::task::spawn_blocking(move || folder.inventory())
            .await
            .map_err(|_err| AppError::InternalError)?
    }

    async fn idol_image_exists(&self, name: &str) -> Result<bool, AppError> {
        let name = name.to_owned();
        let folder = ImageFolder::new(&self.config, &MediaType::IdolImage, &name);
        tokio::task::spawn_blocking(move || match folder.and_then(|folder| folder.read(&name)) {
            Ok(_) => Ok(true),
            Err(AppError::NotFound(_)) => Ok(false),
            Err(err) => Err(err),
        })
        .await
        .map_err(|_err| AppError::InternalError)?
    }

    async fn upload_images(
        &self,
        ty: MediaType,
        upload_dto: UploadImageDto,
    ) -> Result<usize, AppError> {
        let folder = ImageFolder::new(&self.config, &ty, &upload_dto.id)?;
        tokio::task::spawn_blocking(move || {
            let mut uploaded = 0;
            for image in upload_dto.files {
                uploaded += usize::from(folder.save(&image.name, &image.mime, &image.bytes)?);
            }
            Ok(uploaded)
        })
        .await
        .map_err(|_err| AppError::InternalError)?
    }
}
