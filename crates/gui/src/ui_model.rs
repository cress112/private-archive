use crate::*;
use private_archive_gui::cache::{Page, Row, RowCache};
use slint::{Color, ModelNotify, ModelTracker};
use std::collections::BTreeSet;

#[derive(Clone, Copy)]
pub enum CursorMove {
    Select { column: usize, row: u64 },
    Parent { column: usize },
}

impl CursorMove {
    pub fn column(self) -> usize {
        match self {
            Self::Select { column, .. } | Self::Parent { column } => column,
        }
    }

    pub fn keeps_rows(self, columns: &ModelRc<ColumnData>) -> bool {
        match self {
            Self::Select { column, row } => {
                column + 1 == columns.row_count()
                    && columns
                        .row_data(column)
                        .and_then(|data| data.rows.row_data(row as usize))
                        .is_some_and(|row| row.loaded && row.kind == "object")
            }
            Self::Parent { .. } => false,
        }
    }
}

pub fn cursor_move(
    columns: &ModelRc<ColumnData>,
    direction: CursorDirection,
) -> Option<CursorMove> {
    let selected = columns
        .iter()
        .enumerate()
        .filter(|(_, column)| column.selected >= 0)
        .last();
    let (column, data) = match selected {
        Some(selection) => selection,
        None => {
            return match direction {
                CursorDirection::Up | CursorDirection::Down | CursorDirection::Right => columns
                    .row_data(0)
                    .filter(|data| data.rows.row_count() > 0)
                    .map(|_| CursorMove::Select { column: 0, row: 0 }),
                CursorDirection::Left => None,
            };
        }
    };
    let row = data.selected as u64;
    match direction {
        CursorDirection::Up => row
            .checked_sub(1)
            .map(|row| CursorMove::Select { column, row }),
        CursorDirection::Down => {
            (row + 1 < data.rows.row_count() as u64).then_some(CursorMove::Select {
                column,
                row: row + 1,
            })
        }
        CursorDirection::Left => column
            .checked_sub(1)
            .map(|column| CursorMove::Parent { column }),
        CursorDirection::Right => columns
            .row_data(column + 1)
            .filter(|child| child.rows.row_count() > 0)
            .map(|_| CursorMove::Select {
                column: column + 1,
                row: 0,
            }),
    }
}

/// Scroll just enough to bring the requested row or column into view.
pub fn reveal_offset(current: f32, viewport: f32, start: f32, size: f32, total: f32) -> f32 {
    if viewport <= 0.0 {
        return current;
    }
    let left = -current;
    let next = if start < left || size > viewport {
        start
    } else if start + size > left + viewport {
        start + size - viewport
    } else {
        left
    };
    -next.clamp(0.0, (total - viewport).max(0.0))
}

pub fn file_row(row: Row, marked: bool) -> FileRow {
    let [bg_r, bg_g, bg_b] = row.style.storage.background();
    let ([fg_r, fg_g, fg_b], filename_weight) = row.style.availability.filename();
    FileRow {
        name: row.name.into(),
        uri: row.uri.into(),
        kind: row.kind.into(),
        namespace: row.namespace.into(),
        loaded: true,
        marked,
        storage_background: Color::from_rgb_u8(bg_r, bg_g, bg_b),
        filename_color: Color::from_rgb_u8(fg_r, fg_g, fg_b),
        filename_weight,
    }
}

pub struct PagedModel {
    pub generation: u64,
    pub column: usize,
    pub count: usize,
    cache: Rc<RefCell<RowCache>>,
    pending: RefCell<BTreeSet<usize>>,
    sender: mpsc::Sender<Command>,
    notify: ModelNotify,
}
impl PagedModel {
    pub fn new(
        generation: u64,
        column: usize,
        count: usize,
        cache: Rc<RefCell<RowCache>>,
        sender: mpsc::Sender<Command>,
    ) -> Self {
        Self {
            generation,
            column,
            count,
            cache,
            pending: RefCell::new(BTreeSet::new()),
            sender,
            notify: ModelNotify::default(),
        }
    }
    pub fn received(&self, page: Page) {
        self.pending.borrow_mut().remove(&page.start);
        let start = page.start;
        let len = page.rows.len();
        self.cache.borrow_mut().insert(page);
        for row in start..start + len {
            self.notify.row_changed(row);
        }
    }
    pub fn mark_changed(&self, row: usize) {
        self.notify.row_changed(row);
    }
}
impl Model for PagedModel {
    type Data = FileRow;
    fn row_count(&self) -> usize {
        self.count
    }
    fn row_data(&self, row: usize) -> Option<FileRow> {
        if row >= self.count {
            return None;
        }
        if let Some(r) = self
            .cache
            .borrow_mut()
            .row(self.generation, self.column, row)
        {
            let marked = operation_ui::marked(&r.uri, &r.namespace, &r.kind);
            return Some(file_row(r, marked));
        }
        let start = self
            .cache
            .borrow()
            .request_start(self.generation, self.column, row);
        if !self.pending.borrow().contains(&start)
            && self
                .sender
                .try_send(Command::Page(self.generation, self.column, start))
                .is_ok()
        {
            self.pending.borrow_mut().insert(start);
        }
        Some(FileRow {
            name: "読み込み中…".into(),
            ..FileRow::default()
        })
    }
    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}
