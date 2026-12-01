//! GUI startup and local browsing. UI types stay outside the shared core.
use archive_config::{Overrides, Paths, Settings};
use archive_domain::{CopyAction, CopyMatch, Location, LogLevel, OperationError};
use archive_index::{
    BrowseControl, BrowseProjection, BrowseRequest, BrowseTarget, IndexBrowse, IndexListing,
    ListingPage, ListingSummary, SortSpec,
};
use archive_infra::{S3WriteJobs, SqliteIndex, prepare_index_path};
use archive_sync::{CopyJobs, CopyPreflightJobs};
use clap::Parser;
use std::{ffi::OsString, path::PathBuf};

pub const PAGE_SIZE: usize = 256;
pub mod browser;
pub mod cache;
pub mod input;
pub mod jobs;
pub mod operations;
pub mod reconcile;
pub mod row_style;
pub mod settings;

#[derive(Debug, Clone, Parser)]
#[command(
    name = "private-archive-gui",
    version,
    about = "Browse the saved private archive index",
    after_help = "Uses the same TOML settings and index as private-archive. Priority: built-in defaults, configuration file, runtime overrides. Runtime overrides are not saved. Startup reads the local copy only, including when index.location is an S3 URI; no authentication, remote fetch or bucket discovery is performed. Hidden names are included unless explicitly ignored."
)]
pub struct GuiArgs {
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,
    #[arg(long, value_name = "PATH_OR_URI")]
    pub index_location: Option<OsString>,
    #[arg(long, value_parser = ["standard", "archived"])]
    pub data_class: Option<String>,
    #[arg(
        long,
        value_name = "N",
        help = "Override copy.retry-count (additional attempts per file, default: 0)"
    )]
    pub retry_count: Option<u32>,
    #[arg(long = "match", value_parser = ["checksum", "mtime", "mtime-and-checksum"], help = "Override copy.match")]
    pub copy_match: Option<String>,
    #[arg(long = "on-same", value_parser = ["overwrite", "skip", "ask"], help = "Override copy.on-same")]
    pub copy_on_same: Option<String>,
    #[arg(long = "on-unknown", value_parser = ["overwrite", "skip", "ask"], help = "Handle files that cannot be compared (default: ask)")]
    pub copy_on_unknown: Option<String>,
    #[arg(
        long,
        value_name = "N",
        help = "Concurrent file copies per copy operation (1–10, default: 2)"
    )]
    pub copy_jobs: Option<CopyJobs>,
    #[arg(
        long,
        value_name = "N",
        help = "Concurrent copy preflight checks (1–32, default: 8)"
    )]
    pub preflight_jobs: Option<CopyPreflightJobs>,
    #[arg(
        long,
        value_name = "N",
        help = "Concurrent S3 writes per copy or move operation (1–10, default: 4)"
    )]
    pub s3_write_jobs: Option<S3WriteJobs>,
    #[arg(
        long,
        value_name = "N",
        help = "Concurrent GUI operations (1–4, default: 2)"
    )]
    pub operation_jobs: Option<jobs::OperationJobs>,
    #[arg(long, value_parser = ["Bulk", "Standard"])]
    pub restore_tier: Option<String>,
    #[arg(
        long,
        allow_hyphen_values = true,
        help = r"Comma-separated gitignore patterns; \, is a literal comma and \\ a backslash; empty clears configured patterns"
    )]
    pub ignore: Option<String>,
    #[arg(long, value_parser = ["error", "warn", "info", "debug", "trace"])]
    pub log_level: Option<String>,
    #[cfg(feature = "test-fixtures")]
    #[arg(long, hide = true, requires = "config")]
    pub test_report: Option<PathBuf>,
    #[cfg(feature = "test-fixtures")]
    #[arg(long, hide = true, requires_all = ["config", "index_location"])]
    pub test_endpoint: Option<String>,
    #[cfg(feature = "test-fixtures")]
    #[arg(long, hide = true, requires = "test_report")]
    pub test_actions: Option<PathBuf>,
}

#[derive(Debug)]
pub struct StartupError {
    pub exit_code: u8,
    pub message: String,
}
impl From<archive_config::ConfigError> for StartupError {
    fn from(e: archive_config::ConfigError) -> Self {
        Self {
            exit_code: if e.is_invalid_input() { 2 } else { 1 },
            message: e.to_string(),
        }
    }
}
impl From<OperationError> for StartupError {
    fn from(e: OperationError) -> Self {
        Self {
            exit_code: 1,
            message: e.to_string(),
        }
    }
}

pub struct PreparedGui {
    pub paths: Paths,
    pub settings: Settings,
    pub namespace: String,
    pub copy_jobs: CopyJobs,
    pub preflight_jobs: CopyPreflightJobs,
    pub s3_write_jobs: S3WriteJobs,
}
impl GuiArgs {
    pub fn prepare(&self, paths: Paths) -> Result<PreparedGui, StartupError> {
        let ignore = self.ignore.as_deref().map(archive_sync::parse_ignore_list);
        let settings = archive_config::load(
            &paths,
            self.config.as_deref(),
            Overrides {
                index_location: self.index_location.clone(),
                data_class: self.data_class.clone(),
                copy_retry_count: self.retry_count,
                copy_match: self
                    .copy_match
                    .as_deref()
                    .map(str::parse::<CopyMatch>)
                    .transpose()
                    .map_err(archive_config::ConfigError::Invalid)?,
                copy_on_same: self
                    .copy_on_same
                    .as_deref()
                    .map(str::parse::<CopyAction>)
                    .transpose()
                    .map_err(archive_config::ConfigError::Invalid)?,
                copy_on_unknown: self
                    .copy_on_unknown
                    .as_deref()
                    .map(str::parse::<CopyAction>)
                    .transpose()
                    .map_err(archive_config::ConfigError::Invalid)?,

                restore_tier: self.restore_tier.clone(),
                ignore,
                log_level: self.log_level.clone(),
            },
        )?;
        let namespace = "aws".to_string();
        #[cfg(feature = "test-fixtures")]
        let namespace = match &self.test_endpoint {
            Some(endpoint) => {
                archive_infra::S3Store::fixture_namespace(endpoint).map_err(StartupError::from)?
            }
            None => namespace,
        };
        Ok(PreparedGui {
            paths,
            settings,
            namespace,
            copy_jobs: self.copy_jobs.unwrap_or_default(),
            preflight_jobs: self.preflight_jobs.unwrap_or_default(),
            s3_write_jobs: self.s3_write_jobs.unwrap_or_default(),
        })
    }
}

/// Owns a disposable local query result, never an S3 client or CLI process.
pub struct RootListing {
    listing: Box<dyn IndexListing>,
}
impl RootListing {
    pub fn summary(&self) -> ListingSummary {
        self.listing.summary()
    }
    pub async fn page(&self, start: u64) -> Result<ListingPage, OperationError> {
        self.listing.page(start, PAGE_SIZE).await
    }
    pub async fn excluded(
        &self,
        start: u64,
    ) -> Result<archive_index::ExcludedPage, OperationError> {
        self.listing.excluded(start, PAGE_SIZE).await
    }
}
impl PreparedGui {
    pub(crate) fn index_path(&self) -> Result<PathBuf, OperationError> {
        prepare_index_path(
            &self.paths.home,
            &self.settings.index_location.value,
            &self.namespace,
        )
    }
    pub(crate) async fn open_index(&self) -> Result<SqliteIndex, OperationError> {
        SqliteIndex::open(self.index_path()?).await
    }
    pub(crate) async fn browse_local(
        &self,
        request: BrowseRequest,
        control: BrowseControl,
    ) -> Result<Box<dyn IndexListing>, OperationError> {
        control.check()?;
        let index = self.open_index().await?;
        let result = index.browse(request, control).await;
        // The listing owns its private query file, so no source connection or
        // read transaction needs to live as long as the window.
        let closed = index.close().await;
        let listing = result?;
        closed?;
        Ok(listing)
    }
    pub async fn open_roots(&self, control: BrowseControl) -> Result<RootListing, OperationError> {
        let request = BrowseRequest {
            target: BrowseTarget::Roots {
                ignore: self.settings.ignore.value.clone(),
            },
            projection: BrowseProjection::Exact,
            sort: SortSpec::default(),
        };
        Ok(RootListing {
            listing: self.browse_local(request, control).await?,
        })
    }
    pub fn index_label(&self) -> String {
        match &self.settings.index_location.value {
            Location::Local(path) => path.display().to_string(),
            Location::Remote(id) => id.uri(),
        }
    }
    pub fn log_enabled(&self, level: LogLevel) -> bool {
        self.settings.log_level.value.allows(level)
    }
}
