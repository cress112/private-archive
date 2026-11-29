use archive_domain::Location;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Notify;

const RECENT_ROWS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressKind {
    Copy,
    Remove,
    Move,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileAction {
    Copy,
    Remove,
    FinishMove,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilePhase {
    Waiting,
    Transferring,
    Verifying,
    Retrying,
    Deleting,
    Complete,
    Incomplete,
}

#[derive(Clone, Debug)]
pub struct ProgressRow {
    pub id: u64,
    pub action: FileAction,
    pub source: String,
    pub destination: Option<String>,
    pub size: Option<u64>,
    pub transferred: u64,
    pub phase: FilePhase,
    attempt: u64,
}

impl ProgressRow {
    pub fn finished(&self) -> bool {
        matches!(self.phase, FilePhase::Complete | FilePhase::Incomplete)
    }

    /// 100% is a confirmed result. A full body may still be uncommitted.
    pub fn percent(&self) -> Option<u64> {
        let size = self.size.filter(|&size| size != 0)?;
        matches!(self.phase, FilePhase::Transferring)
            .then(|| ((u128::from(self.transferred) * 100 / u128::from(size)) as u64).min(99))
    }

    pub fn receipt(&self) -> String {
        let (label, detail) = self.receipt_parts();
        match detail {
            Some(detail) => format!("{label} {detail}"),
            None => label,
        }
    }

    pub fn receipt_parts(&self) -> (String, Option<String>) {
        let action = match self.action {
            FileAction::Copy => "copy",
            FileAction::Remove => "remove",
            FileAction::FinishMove => "move",
        };
        let route = self.destination.as_ref().map_or_else(
            || self.source.clone(),
            |destination| format!("{} -> {destination}", self.source),
        );
        let detail = match (self.phase, self.action, self.size) {
            (FilePhase::Incomplete, _, _) => Some("incomplete".into()),
            (FilePhase::Complete, FileAction::Copy | FileAction::FinishMove, Some(bytes)) => {
                Some(format!("({} {bytes}bytes)", receipt_size(bytes)))
            }
            _ => None,
        };
        (format!("{action} {route:?}"), detail)
    }
}

fn receipt_size(bytes: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB", "PB", "EB"];
    let mut scale = 1_u128;
    let bytes = u128::from(bytes);
    for unit in units {
        let rounded = (bytes * 100 + scale / 2) / scale;
        if rounded < 100_000 {
            return format!("{}.{:02}{unit}", rounded / 100, rounded % 100);
        }
        scale *= 1000;
    }
    unreachable!("u64 sizes fit in EB")
}

#[derive(Clone, Debug)]
pub struct ProgressSnapshot {
    pub kind: ProgressKind,
    pub total: Option<u64>,
    pub completed: u64,
    pub copied: u64,
    pub rows: Vec<ProgressRow>,
    pub revision: u64,
}

#[derive(Default, Debug)]
struct State {
    total: Option<u64>,
    completed: u64,
    copied: u64,
    next_id: u64,
    revision: u64,
    last_notification: Option<Instant>,
    active: BTreeMap<u64, ProgressRow>,
    recent: VecDeque<ProgressRow>,
}

#[derive(Debug)]
pub struct Progress {
    kind: ProgressKind,
    state: Mutex<State>,
    changes: Option<Arc<Notify>>,
}

impl Progress {
    pub fn new(kind: ProgressKind, changes: Option<Arc<Notify>>) -> Self {
        Self {
            kind,
            state: Mutex::default(),
            changes,
        }
    }

    pub fn snapshot(&self) -> ProgressSnapshot {
        let state = self.state.lock().unwrap();
        let mut rows: Vec<_> = state
            .active
            .values()
            .chain(state.recent.iter())
            .cloned()
            .collect();
        rows.sort_unstable_by_key(|row| row.id);
        ProgressSnapshot {
            kind: self.kind,
            total: state.total,
            completed: state.completed,
            copied: state.copied,
            rows,
            revision: state.revision,
        }
    }

    fn changed(&self, state: &mut State, immediately: bool) {
        state.revision += 1;
        if let Some(changes) = &self.changes {
            let now = Instant::now();
            if immediately
                || state
                    .last_notification
                    .is_none_or(|last| now - last >= Duration::from_millis(125))
            {
                state.last_notification = Some(now);
                changes.notify_one();
            }
        }
    }

    pub(crate) fn planned(&self, total: u64) {
        let mut state = self.state.lock().unwrap();
        state.total = Some(total);
        self.changed(&mut state, true);
    }

    pub(crate) fn start(
        self: &Arc<Self>,
        action: FileAction,
        source: &Location,
        destination: Option<&Location>,
        size: Option<u64>,
    ) -> FileProgress {
        let mut state = self.state.lock().unwrap();
        state.next_id += 1;
        let id = state.next_id;
        state.active.insert(
            id,
            ProgressRow {
                id,
                action,
                source: source.display(),
                destination: destination.map(Location::display),
                size,
                transferred: 0,
                attempt: 0,
                phase: if action == FileAction::Copy {
                    FilePhase::Waiting
                } else {
                    FilePhase::Deleting
                },
            },
        );
        self.changed(&mut state, true);
        FileProgress {
            progress: Some((self.clone(), id)),
        }
    }

    fn retire(&self, id: u64, completed: bool, bytes: Option<u64>) {
        let mut state = self.state.lock().unwrap();
        let Some(mut row) = state.active.remove(&id) else {
            return;
        };
        row.phase = if completed {
            FilePhase::Complete
        } else {
            FilePhase::Incomplete
        };
        if completed {
            if let Some(bytes) = bytes {
                row.size = Some(bytes);
            }
            if self.kind == ProgressKind::Move && row.action == FileAction::Copy {
                state.copied += 1;
            } else {
                state.completed += 1;
            }
        }
        state.recent.push_back(row);
        if state.recent.len() > RECENT_ROWS {
            state.recent.pop_front();
        }
        self.changed(&mut state, true);
    }
}

#[derive(Default)]
pub(crate) struct FileProgress {
    progress: Option<(Arc<Progress>, u64)>,
}

impl FileProgress {
    pub(crate) fn attempt(&self) -> Option<TransferProgress> {
        let (progress, id) = self.progress.as_ref()?;
        let mut state = progress.state.lock().unwrap();
        let row = state.active.get_mut(id)?;
        row.attempt += 1;
        row.transferred = 0;
        row.phase = FilePhase::Waiting;
        let attempt = row.attempt;
        progress.changed(&mut state, true);
        Some(TransferProgress {
            progress: progress.clone(),
            id: *id,
            attempt,
        })
    }

    pub(crate) fn complete(mut self, bytes: Option<u64>) {
        if let Some((progress, id)) = self.progress.take() {
            progress.retire(id, true, bytes);
        }
    }
}

impl Drop for FileProgress {
    fn drop(&mut self) {
        if let Some((progress, id)) = self.progress.take() {
            progress.retire(id, false, None);
        }
    }
}

#[derive(Clone)]
pub(crate) struct TransferProgress {
    progress: Arc<Progress>,
    id: u64,
    attempt: u64,
}

impl std::fmt::Debug for TransferProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferProgress")
            .field("id", &self.id)
            .finish()
    }
}

impl TransferProgress {
    pub(crate) fn update(&self, phase: FilePhase, bytes: u64) {
        self.change(phase, |previous| previous.saturating_add(bytes));
    }

    pub(crate) fn sent(&self, bytes: u64) {
        self.change(FilePhase::Transferring, |previous| previous.max(bytes));
    }

    fn change(&self, phase: FilePhase, bytes: impl FnOnce(u64) -> u64) {
        let mut state = self.progress.state.lock().unwrap();
        let Some(row) = state
            .active
            .get_mut(&self.id)
            .filter(|row| row.attempt == self.attempt)
        else {
            return;
        };
        if phase == FilePhase::Transferring
            && matches!(row.phase, FilePhase::Retrying | FilePhase::Verifying)
        {
            return;
        }
        let immediately = row.phase != phase;
        row.phase = phase;
        row.transferred = bytes(row.transferred).min(row.size.unwrap_or(u64::MAX));
        self.progress.changed(&mut state, immediately);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use archive_domain::ObjectId;

    #[test]
    fn retains_start_order_across_parallel_completion_and_resets_on_retry() {
        let progress = Arc::new(Progress::new(ProgressKind::Copy, None));
        progress.planned(5);
        let source = Location::Local("/source/A".into());
        let destination = Location::Remote(ObjectId::parse_s3("s3://bucket/A").unwrap());
        let a = progress.start(FileAction::Copy, &source, Some(&destination), Some(20_000));
        let b = progress.start(FileAction::Copy, &source, Some(&destination), Some(12_334));
        let attempt = a.attempt().unwrap();
        attempt.update(FilePhase::Transferring, 6_000);
        b.complete(Some(12_334));
        let c = progress.start(FileAction::Copy, &source, Some(&destination), Some(100));
        let snapshot = progress.snapshot();
        assert_eq!(snapshot.total, Some(5));
        assert_eq!(snapshot.completed, 1);
        assert_eq!(
            snapshot.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(snapshot.rows[0].percent(), Some(30));
        assert_eq!(snapshot.rows[1].phase, FilePhase::Complete);
        assert!(snapshot.rows[1].receipt().ends_with("(12.33KB 12334bytes)"));
        let retry = a.attempt().unwrap();
        attempt.update(FilePhase::Transferring, 15_000);
        assert_eq!(progress.snapshot().rows[0].transferred, 0);
        retry.update(FilePhase::Transferring, 20_000);
        assert_eq!(progress.snapshot().rows[0].percent(), Some(99));
        retry.update(FilePhase::Verifying, 0);
        assert_eq!(progress.snapshot().rows[0].percent(), None);
        a.complete(Some(20_000));
        drop(c);
        let snapshot = progress.snapshot();
        assert_eq!(snapshot.completed, 2);
        assert_eq!(snapshot.rows[2].phase, FilePhase::Incomplete);
    }

    #[test]
    fn move_counts_copies_and_confirmed_deletes_independently() {
        let progress = Arc::new(Progress::new(ProgressKind::Move, None));
        let source = Location::Remote(ObjectId::parse_s3("s3://bucket/A").unwrap());
        progress.planned(1);
        progress
            .start(FileAction::Copy, &source, Some(&source), Some(1))
            .complete(Some(1));
        let copy = progress.snapshot();
        assert_eq!((copy.completed, copy.copied), (0, 1));
        progress
            .start(FileAction::FinishMove, &source, Some(&source), Some(1))
            .complete(Some(1));
        let moved = progress.snapshot();
        assert_eq!((moved.completed, moved.copied), (1, 1));
    }
}
