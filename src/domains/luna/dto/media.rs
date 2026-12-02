use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub enum MediaType {
    RecordImage,
    IdolImage,
}

impl MediaType {
    pub fn get_sub_dir_name(&self) -> String {
        match self {
            Self::RecordImage => "record".to_owned(),
            Self::IdolImage => "idol".to_owned(),
        }
    }
}

/// DTO for media access request parameters
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MediaAccessDto {
    /// The unique identifier for the media
    pub id: String,
    /// The type of the media (e.g., "image", "video")
    pub media_type: MediaType,
    /// Optional sequence number for the media file (e.g., 1, 2, 3...)
    /// If not provided, returns the default image (id.jpg)
    pub n: Option<u32>,
}

impl MediaAccessDto {
    /// Creates a new `MediaAccessDto`
    pub fn new(id: String, media_type: MediaType, n: Option<u32>) -> Self {
        Self { id, media_type, n }
    }

    /// Generates the expected filename based on id and optional sequence number
    /// Returns filename without extension (e.g., "`id_1`" or "id")
    pub fn get_filename(&self) -> String {
        match self.n {
            Some(seq) => format!("{}_{}", self.id, seq),
            None => self.id.clone(),
        }
    }
}

/// Accessible record images. Numbered slots retain their original source indices.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MediaInventoryDto {
    pub display: bool,
    pub slots: Vec<u32>,
}

impl MediaInventoryDto {
    pub(crate) fn count(&self) -> i32 {
        i32::try_from(self.slots.len())
            .unwrap_or(i32::MAX)
            .saturating_add(i32::from(self.display))
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RecordImageSlot {
    Display,
    Numbered(u32),
}

impl RecordImageSlot {
    pub(crate) fn from_name(record_id: &str, name: &str) -> Option<Self> {
        if name == record_id {
            return Some(Self::Display);
        }
        let suffix = name.strip_prefix(record_id)?.strip_prefix('_')?;
        let number: u32 = suffix.parse().ok()?;
        (number.to_string() == suffix).then_some(Self::Numbered(number))
    }

    pub(crate) fn available(self, inventory: &MediaInventoryDto) -> bool {
        match self {
            Self::Display => inventory.display,
            Self::Numbered(n) => inventory.slots.binary_search(&n).is_ok(),
        }
    }
}

pub(crate) fn valid_media_component(name: &str) -> bool {
    !name.is_empty() && name != "." && !name.contains("..") && !name.contains(['/', '\\', '\0'])
}
