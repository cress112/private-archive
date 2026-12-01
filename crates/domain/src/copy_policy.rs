use std::str::FromStr;

use serde::Deserialize;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CopyMatch {
    #[default]
    Checksum,
    Mtime,
    MtimeAndChecksum,
}

impl CopyMatch {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Checksum => "checksum",
            Self::Mtime => "mtime",
            Self::MtimeAndChecksum => "mtime-and-checksum",
        }
    }
}

impl FromStr for CopyMatch {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        [Self::Checksum, Self::Mtime, Self::MtimeAndChecksum]
            .into_iter()
            .find(|criterion| criterion.as_str() == value)
            .ok_or_else(|| "match must be checksum, mtime or mtime-and-checksum".into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CopyAction {
    Overwrite,
    Skip,
    Ask,
}

impl CopyAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Overwrite => "overwrite",
            Self::Skip => "skip",
            Self::Ask => "ask",
        }
    }
}

impl FromStr for CopyAction {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        [Self::Overwrite, Self::Skip, Self::Ask]
            .into_iter()
            .find(|action| action.as_str() == value)
            .ok_or_else(|| "action must be overwrite, skip or ask".into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyPolicy {
    pub compare: CopyMatch,
    pub on_same: CopyAction,
    pub on_unknown: CopyAction,
}

impl Default for CopyPolicy {
    fn default() -> Self {
        Self {
            compare: CopyMatch::Checksum,
            on_same: CopyAction::Skip,
            on_unknown: CopyAction::Ask,
        }
    }
}

impl CopyPolicy {
    pub fn unconditional(self) -> bool {
        self.on_same == CopyAction::Overwrite && self.on_unknown == CopyAction::Overwrite
    }
}
