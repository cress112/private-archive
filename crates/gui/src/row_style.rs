use archive_domain::{RemoteScheme, RestoreState, StoredClass};
use archive_index::{IndexEntry, IndexEntryKind};
use std::time::SystemTime;

/// The class in which an object is stored, including during a temporary restore.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RowStorage {
    #[default]
    Virtual,
    S3Standard,
    S3Archived,
    Unclassified,
}

impl RowStorage {
    pub fn background(self) -> [u8; 3] {
        match self {
            Self::Virtual => [0xff, 0xff, 0xff],
            Self::S3Standard => [0xea, 0xf5, 0xff],
            Self::S3Archived => [0xff, 0xf1, 0xdf],
            Self::Unclassified => [0xf0, 0xf2, 0xf5],
        }
    }
}

/// Whether the locally indexed object is ready to serve as a copy source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CopyAvailability {
    #[default]
    NotApplicable,
    Ready,
    Restoring,
    NeedsRestore,
    Unknown,
}

impl CopyAvailability {
    pub fn filename(self) -> ([u8; 3], i32) {
        match self {
            Self::NotApplicable => ([0x27, 0x36, 0x4b], 400),
            Self::Ready => ([0x17, 0x4a, 0x65], 700),
            Self::Restoring => ([0x82, 0x56, 0x00], 400),
            Self::NeedsRestore => ([0x92, 0x2b, 0x43], 400),
            Self::Unknown => ([0x53, 0x62, 0x74], 400),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RowStyle {
    pub storage: RowStorage,
    pub availability: CopyAvailability,
}

impl RowStyle {
    const UNKNOWN_OBJECT: Self = Self {
        storage: RowStorage::Unclassified,
        availability: CopyAvailability::Unknown,
    };

    pub fn for_entry(entry: &IndexEntry, now: SystemTime) -> Self {
        match entry.kind {
            IndexEntryKind::Directory | IndexEntryKind::Root => return Self::default(),
            IndexEntryKind::Object => {}
        }
        match &entry.id.scheme {
            RemoteScheme::S3 => {
                let Some(meta) = &entry.metadata else {
                    return Self::UNKNOWN_OBJECT;
                };
                let storage = match &meta.data_class {
                    Some(StoredClass::Standard) => RowStorage::S3Standard,
                    Some(StoredClass::Archived) => RowStorage::S3Archived,
                    Some(StoredClass::Other(_)) | None => RowStorage::Unclassified,
                };
                let availability = if storage == RowStorage::S3Standard {
                    CopyAvailability::Ready
                } else {
                    match &meta.restore_state {
                        RestoreState::NotRequired if storage != RowStorage::S3Archived => {
                            CopyAvailability::Ready
                        }
                        RestoreState::NotRequired | RestoreState::Unknown => {
                            CopyAvailability::Unknown
                        }
                        RestoreState::Restoring => CopyAvailability::Restoring,
                        RestoreState::Archived => CopyAvailability::NeedsRestore,
                        RestoreState::Restored { until: Some(until) } if *until <= now => {
                            CopyAvailability::NeedsRestore
                        }
                        RestoreState::Restored { .. } => CopyAvailability::Ready,
                    }
                };
                Self {
                    storage,
                    availability,
                }
            }
            RemoteScheme::Unknown(_) => Self::UNKNOWN_OBJECT,
        }
    }
}
