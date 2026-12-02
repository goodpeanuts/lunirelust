use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

use luneth::common::{ImageData, MAX_IMAGE_BYTES};

use crate::common::{config::Config, error::AppError};
use crate::domains::luna::dto::{
    valid_media_component, MediaInventoryDto, MediaType, RecordImageSlot,
};

pub(super) struct ImageFolder {
    root: PathBuf,
    category: String,
    id: String,
    extensions: Vec<String>,
}

fn content_type(ext: &str) -> Option<&'static str> {
    match ext {
        "jpg" | "jpeg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "used as a Result::map_err adapter"
)]
fn media_io(error: io::Error) -> AppError {
    tracing::warn!(%error, "Private image storage operation failed");
    AppError::InternalError
}

impl ImageFolder {
    pub(super) fn new(config: &Config, kind: &MediaType, id: &str) -> Result<Self, AppError> {
        if !valid_media_component(id) {
            return Err(AppError::NotFound("Media not found".to_owned()));
        }
        Ok(Self {
            root: PathBuf::from(&config.assets_private_path),
            category: kind.get_sub_dir_name(),
            id: id.to_owned(),
            extensions: config
                .asset_allowed_extensions
                .iter()
                .filter(|ext| content_type(ext).is_some())
                .cloned()
                .collect(),
        })
    }

    fn directory(&self, create: bool) -> Result<Option<PathBuf>, AppError> {
        if create {
            fs::create_dir_all(&self.root).map_err(media_io)?;
        }
        let mut dir = self.root.clone();
        for component in ["images", &self.category, &self.id] {
            dir.push(component);
            if create {
                match fs::create_dir(&dir) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(media_io(err)),
                }
            }
            match fs::symlink_metadata(&dir) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Err(AppError::NotFound("Media directory unavailable".to_owned())),
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(media_io(err)),
            }
        }
        Ok(Some(dir))
    }

    fn read_valid(path: &Path, ext: &str) -> Result<Option<(Vec<u8>, &'static str)>, AppError> {
        let Some(mime) = content_type(ext) else {
            return Ok(None);
        };
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() && meta.len() <= MAX_IMAGE_BYTES as u64 => {}
            Ok(_) => return Ok(None),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(media_io(err)),
        }
        let file = match File::open(path) {
            Ok(file) => file,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) =>
            {
                return Ok(None)
            }
            Err(err) => return Err(media_io(err)),
        };
        let mut bytes = Vec::new();
        file.take(MAX_IMAGE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(media_io)?;
        Ok((ImageData::detect_mime(&bytes) == Some(mime)).then_some((bytes, mime)))
    }

    fn find_in(&self, dir: &Path, name: &str) -> Result<Option<(Vec<u8>, &'static str)>, AppError> {
        for ext in &self.extensions {
            if let Some(image) = Self::read_valid(&dir.join(format!("{name}.{ext}")), ext)? {
                return Ok(Some(image));
            }
        }
        Ok(None)
    }

    pub(super) fn read(&self, name: &str) -> Result<(Vec<u8>, &'static str), AppError> {
        if let Some(dir) = self.directory(false)? {
            if let Some(image) = self.find_in(&dir, name)? {
                return Ok(image);
            }
        }
        Err(AppError::NotFound("Media not found".to_owned()))
    }

    pub(super) fn inventory(&self) -> Result<MediaInventoryDto, AppError> {
        let Some(dir) = self.directory(false)? else {
            return Ok(MediaInventoryDto::default());
        };
        let mut slots = BTreeSet::new();
        for entry in fs::read_dir(dir).map_err(media_io)? {
            let path = entry.map_err(media_io)?.path();
            let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
                continue;
            };
            let Some(slot) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|name| RecordImageSlot::from_name(&self.id, name))
            else {
                continue;
            };
            if !slots.contains(&slot)
                && self.extensions.iter().any(|allowed| allowed == ext)
                && Self::read_valid(&path, ext)?.is_some()
            {
                slots.insert(slot);
            }
        }
        Ok(MediaInventoryDto {
            display: slots.remove(&RecordImageSlot::Display),
            slots: slots
                .into_iter()
                .filter_map(|slot| match slot {
                    RecordImageSlot::Numbered(n) => Some(n),
                    RecordImageSlot::Display => None,
                })
                .collect(),
        })
    }

    pub(super) fn save(
        &self,
        name: &str,
        declared_type: &str,
        bytes: &[u8],
    ) -> Result<bool, AppError> {
        if !valid_media_component(name) {
            return Err(AppError::InvalidFileName);
        }
        let mime = declared_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let ext = self
            .extensions
            .iter()
            .find(|ext| content_type(ext) == Some(mime.as_str()))
            .ok_or(AppError::UnsupportedFileExtension)?;
        if ImageData::detect_mime(bytes) != Some(mime.as_str()) {
            return Err(AppError::ValidationError(
                "Invalid or incomplete image content".to_owned(),
            ));
        }
        let dir = self.directory(true)?.ok_or(AppError::InternalError)?;
        let directory_handle = File::open(&dir).map_err(media_io)?;
        directory_handle.lock().map_err(media_io)?;
        if self.find_in(&dir, name)?.is_some() {
            return Ok(false);
        }
        // A process killed before the rename can leave only this unpublished file.
        // Every writer holds the directory lock until the final name is durable.
        let pending = dir.join(".incoming-image");
        match fs::remove_file(&pending) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(media_io(err)),
        }
        let dest = dir.join(format!("{name}.{ext}"));
        let result = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&pending)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            fs::rename(&pending, &dest)?;
            directory_handle.sync_all()
        })();
        if result.is_err() {
            drop(fs::remove_file(pending));
        }
        result.map_err(media_io)?;
        Ok(true)
    }
}
