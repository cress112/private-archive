//! Local-only column and listing sessions with selection identity.
use crate::{GuiArgs, PreparedGui, input::ListQuery};
use archive_domain::*;
use archive_index::*;
use archive_infra::SqliteIndex;
use archive_sync::IgnoreFilter;
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

pub struct Column {
    pub parent: Option<IndexEntry>,
    pub listing: Arc<dyn IndexListing>,
    pub selected: Option<IndexEntry>,
    pub selected_row: Option<u64>,
}
impl Column {
    fn new(parent: Option<IndexEntry>, listing: Box<dyn IndexListing>) -> Self {
        Self {
            parent,
            listing: Arc::from(listing),
            selected: None,
            selected_row: None,
        }
    }

    async fn entry(&self, row: u64) -> Result<IndexEntry, OperationError> {
        self.listing
            .page(row, 1)
            .await?
            .entries
            .into_iter()
            .next()
            .ok_or_else(|| input("row no longer exists"))
    }
}
pub struct Browser {
    pub prepared: PreparedGui,
    pub sort: SortSpec,
    pub columns: Vec<Column>,
    list_query: Option<ListQuery>,
}
pub fn input(message: impl Into<String>) -> OperationError {
    OperationError::new(ErrorKind::Input, "gui", message)
}
impl Browser {
    pub async fn new(
        prepared: PreparedGui,
        control: BrowseControl,
    ) -> Result<Self, OperationError> {
        let mut result = Self {
            prepared,
            sort: SortSpec::default(),
            columns: vec![],
            list_query: None,
        };
        let root = result.column(None, control).await?;
        result.columns.push(root);
        Ok(result)
    }
    async fn column(
        &self,
        parent: Option<IndexEntry>,
        control: BrowseControl,
    ) -> Result<Column, OperationError> {
        let target = match &parent {
            None => BrowseTarget::Roots {
                ignore: self.prepared.settings.ignore.value.clone(),
            },
            Some(entry) => BrowseTarget::View {
                scope: IndexScope {
                    root: entry.id.clone(),
                    recursive: true,
                    max_depth: None,
                    ignore: self.prepared.settings.ignore.value.clone(),
                },
                ignore_base: entry.id.with_key(String::new()),
            },
        };
        let request = BrowseRequest {
            target,
            projection: BrowseProjection::Children,
            sort: self.sort.clone(),
        };
        let listing = self.prepared.browse_local(request, control).await?;
        Ok(Column::new(parent, listing))
    }

    async fn listing_column(
        &self,
        query: &ListQuery,
        control: BrowseControl,
    ) -> Result<Column, OperationError> {
        let request = self.prepared.prepare_list(query, self.sort.clone())?;
        let listing = self.prepared.browse_local(request, control).await?;
        Ok(Column::new(None, listing))
    }

    pub async fn show_listing(
        &mut self,
        query: ListQuery,
        control: BrowseControl,
    ) -> Result<(), OperationError> {
        let column = self.listing_column(&query, control).await?;
        self.columns = vec![column];
        self.list_query = Some(query);
        Ok(())
    }

    pub fn is_listing(&self) -> bool {
        self.list_query.is_some()
    }
    pub fn selected(&self) -> Option<&IndexEntry> {
        self.columns.iter().rev().find_map(|c| c.selected.as_ref())
    }

    pub async fn top(&mut self, control: BrowseControl) -> Result<(), OperationError> {
        if self.is_listing() {
            self.columns = vec![self.column(None, control).await?];
            self.list_query = None;
            return Ok(());
        }
        self.columns.truncate(1);
        if let Some(c) = self.columns.first_mut() {
            c.selected = None;
            c.selected_row = None;
        }
        Ok(())
    }
    pub async fn select(
        &mut self,
        column: usize,
        row: u64,
        control: BrowseControl,
    ) -> Result<(), OperationError> {
        let mut entry = self
            .columns
            .get(column)
            .ok_or_else(|| input("column no longer exists"))?
            .entry(row)
            .await?;
        if self.is_listing() {
            self.columns[column].selected = Some(entry);
            self.columns[column].selected_row = Some(row);
            return Ok(());
        }
        // Refresh object details through a local lookup.
        if entry.kind == IndexEntryKind::Object {
            let index = self.prepared.open_index().await?;
            let meta = index.get(&entry.id).await;
            let close = index.close().await;
            entry.metadata = meta?;
            close?;
        }
        let child = if entry.kind != IndexEntryKind::Object {
            Some(self.column(Some(entry.clone()), control).await?)
        } else {
            None
        };
        self.columns.truncate(column + 1);
        self.columns[column].selected = Some(entry);
        self.columns[column].selected_row = Some(row);
        if let Some(child) = child {
            self.columns.push(child);
        }
        Ok(())
    }

    /// Adjacent file selections use the metadata in the current local listing.
    pub async fn select_listed_file(
        &mut self,
        column: usize,
        row: u64,
        control: BrowseControl,
    ) -> Result<(), OperationError> {
        let current = self
            .columns
            .get_mut(column)
            .ok_or_else(|| input("column no longer exists"))?;
        let entry = current.entry(row).await?;
        control.check()?;
        current.selected = Some(entry);
        current.selected_row = Some(row);
        Ok(())
    }

    /// The parent's selected folder stays open while its children lose the cursor.
    pub fn select_parent(&mut self, column: usize) -> Result<(), OperationError> {
        let child = self
            .columns
            .get_mut(column + 1)
            .ok_or_else(|| input("child column no longer exists"))?;
        child.selected = None;
        child.selected_row = None;
        self.columns.truncate(column + 2);
        Ok(())
    }
    /// Rebuild disposable results and restore by URI+kind, never by old row.
    pub async fn refresh(
        &mut self,
        prepared: Option<PreparedGui>,
        sort: Option<SortSpec>,
        control: BrowseControl,
    ) -> Result<(), OperationError> {
        let mut path: Vec<_> = self
            .columns
            .iter()
            .filter_map(|c| c.selected.clone())
            .collect();
        if let Some(prepared) = prepared {
            if self.prepared.settings.index_location.value != prepared.settings.index_location.value
            {
                path.clear();
                self.columns.clear();
            }
            self.prepared = prepared;
        }
        if let Some(sort) = sort {
            self.sort = sort;
        }
        if let Some(query) = &self.list_query {
            let mut column = self.listing_column(query, control).await?;
            if let Some(previous) = path.first()
                && let Some(row) = column.listing.position(&previous.id, previous.kind).await?
            {
                column.selected = Some(column.entry(row).await?);
                column.selected_row = Some(row);
            }
            self.columns = vec![column];
            return Ok(());
        }
        // Keep the old view on a failed query; commit only a complete new path.
        let mut fresh = vec![self.column(None, control.clone()).await?];
        for entry in path {
            let last = fresh.last_mut().unwrap();
            let Some(row) = last.listing.position(&entry.id, entry.kind).await? else {
                break;
            };
            last.selected = Some(entry.clone());
            last.selected_row = Some(row);
            if entry.kind == IndexEntryKind::Object {
                let index = self.prepared.open_index().await?;
                let meta = index.get(&entry.id).await;
                let closed = index.close().await;
                last.selected.as_mut().unwrap().metadata = meta?;
                closed?;
                break;
            }
            fresh.push(self.column(Some(entry), control.clone()).await?);
        }
        self.columns = fresh;
        Ok(())
    }
    pub async fn reload(
        &mut self,
        args: &GuiArgs,
        control: BrowseControl,
    ) -> Result<(), crate::StartupError> {
        let prepared = args.prepare(archive_config::Paths {
            home: self.prepared.paths.home.clone(),
            cwd: self.prepared.paths.cwd.clone(),
        })?;
        self.refresh(Some(prepared), None, control).await?;
        Ok(())
    }
}

fn timestamp(time: Option<SystemTime>) -> String {
    time.and_then(|t| {
        let nanos = match t.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(e) => -(e.duration().as_nanos() as i128),
        };
        time::OffsetDateTime::from_unix_timestamp_nanos(nanos)
            .ok()?
            .format(&time::format_description::well_known::Rfc3339)
            .ok()
    })
    .unwrap_or_else(|| "不明".into())
}
impl PreparedGui {
    /// Sum all visible descendants, using the same ignore origin as the directory view.
    pub fn directory_size(
        &self,
        root: ObjectId,
        control: BrowseControl,
    ) -> impl Future<Output = Result<u128, OperationError>> + Send + use<> {
        let path = self.index_path();
        let patterns = self.settings.ignore.value.clone();
        async move {
            control.check()?;
            let ignore =
                IgnoreFilter::new(Location::Remote(root.with_key(String::new())), &patterns)?;
            let scope = IndexScope {
                root,
                recursive: true,
                max_depth: None,
                ignore: vec![],
            };
            let index = SqliteIndex::open(path?).await?;
            let result = async {
                let mut cursor = None;
                let mut total = 0_u128;
                loop {
                    control.check()?;
                    let page = index.query(&scope, cursor, MAX_PAGE_ENTRIES).await?;
                    for object in page.entries {
                        control.check()?;
                        if !ignore.is_ignored(&object.location, false)? {
                            total = object
                                .size
                                .and_then(|size| total.checked_add(u128::from(size)))
                                .ok_or_else(|| {
                                    OperationError::new(
                                        ErrorKind::Integrity,
                                        "gui-directory-size",
                                        "directory size is incomplete",
                                    )
                                    .at(&object.location)
                                })?;
                        }
                    }
                    match page.next {
                        Some(next) => cursor = Some(next),
                        None => return Ok::<_, OperationError>(total),
                    }
                }
            }
            .await;
            let closed = index.close().await;
            let bytes = result?;
            closed?;
            Ok(bytes)
        }
    }
}

pub const SIZE_DETAIL_ROW: usize = 2;

pub fn format_size(bytes: u128) -> String {
    if bytes < 1000 {
        return format!("{bytes} B ({bytes} bytes)");
    }
    const UNITS: &[&str] = &[
        "B", "kB", "MB", "GB", "TB", "PB", "EB", "ZB", "YB", "RB", "QB",
    ];
    let mut divisor = 1000;
    let mut unit = 1;
    loop {
        let whole = bytes / divisor;
        if whole < 1000 {
            let hundredths = whole * 100 + (bytes % divisor * 100 + divisor / 2) / divisor;
            // Promote to the next unit if rounding produces a fourth digit.
            if hundredths < 100_000 {
                let unit = UNITS
                    .get(unit)
                    .map_or_else(|| format!("× 10^{} B", unit * 3), |unit| (*unit).into());
                return format!(
                    "{}.{:02} {unit} ({bytes} bytes)",
                    hundredths / 100,
                    hundredths % 100
                );
            }
        }
        divisor *= 1000;
        unit += 1;
    }
}

pub fn details(entry: Option<&IndexEntry>) -> Vec<(String, String)> {
    let Some(entry) = entry else { return vec![] };
    let m = entry.metadata.as_ref();
    let unknown = || "不明".to_string();
    let (size_label, size) = match entry.kind {
        IndexEntryKind::Directory => ("配下の合計サイズ", "計算中".into()),
        IndexEntryKind::Root => ("サイズ", unknown()),
        IndexEntryKind::Object => (
            "サイズ",
            m.and_then(|m| m.size)
                .map(|bytes| format_size(u128::from(bytes)))
                .unwrap_or_else(unknown),
        ),
    };
    let (state, until) = match m.map(|m| &m.restore_state) {
        Some(RestoreState::NotRequired) => ("不要", None),
        Some(RestoreState::Archived) => ("未復元", None),
        Some(RestoreState::Restoring) => ("復元中", None),
        Some(RestoreState::Restored { until }) => ("復元済み", *until),
        Some(RestoreState::Unknown) | None => ("不明", None),
    };
    vec![
        ("URI".into(), entry.uri()),
        (
            "種別".into(),
            match entry.kind {
                IndexEntryKind::Root => "バケット",
                IndexEntryKind::Directory => "フォルダ",
                IndexEntryKind::Object => "ファイル",
            }
            .into(),
        ),
        (size_label.into(), size),
        (
            "保存クラス".into(),
            m.and_then(|m| m.data_class.as_ref())
                .map(|c| match c {
                    StoredClass::Standard => "standard".into(),
                    StoredClass::Archived => "archived".into(),
                    StoredClass::Other(v) => v.clone(),
                })
                .unwrap_or_else(unknown),
        ),
        ("復元状態".into(), state.into()),
        ("復元期限".into(), timestamp(until)),
        (
            "元の更新日時".into(),
            timestamp(m.and_then(|m| m.original_mtime)),
        ),
        (
            "元の作成日時".into(),
            timestamp(m.and_then(|m| m.original_creation_time)),
        ),
        (
            "UNIX mode".into(),
            m.and_then(|m| m.unix_mode)
                .map(|n| format!("{n:04o}"))
                .unwrap_or_else(unknown),
        ),
        (
            "最終照会日時".into(),
            timestamp(m.and_then(|m| m.queried_at)),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::format_size;

    #[test]
    fn sizes_keep_exact_bytes_and_promote_at_rounding_boundaries() {
        for (bytes, expected) in [
            (0, "0 B (0 bytes)"),
            (999, "999 B (999 bytes)"),
            (1_000, "1.00 kB (1000 bytes)"),
            (1_235, "1.24 kB (1235 bytes)"),
            (999_994, "999.99 kB (999994 bytes)"),
            (999_995, "1.00 MB (999995 bytes)"),
            (1_234_567, "1.23 MB (1234567 bytes)"),
            (
                u128::MAX,
                "340.28 × 10^36 B (340282366920938463463374607431768211455 bytes)",
            ),
        ] {
            assert_eq!(format_size(bytes), expected);
        }
    }
}
