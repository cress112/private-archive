//! Window-scoped operation state and observers for the existing engines.
use crate::{
    GuiArgs, PreparedGui,
    operations::{self, Kind, Request, Summary},
};
use archive_domain::*;
use archive_sync::*;
use std::{
    collections::{BTreeMap, VecDeque},
    fs::File,
    future::Future,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{Notify, oneshot},
    task::JoinHandle,
    time::Instant,
};

pub type JobId = u64;
pub type OperationJobs = Parallelism<2, 4>;
const RESULT_PAGE_ROWS: usize = 64;
const RESULT_ROW_BYTES: usize = 16 * 1024;
const DIAGNOSTIC_BYTES: usize = 60 * 1024;

#[derive(Debug, Clone)]
pub struct Confirmation {
    pub uri: String,
    pub objects: u64,
    pub bytes: Option<u64>,
    pub copy: Option<CopyConfirmation>,
}

#[derive(Debug, Clone)]
pub enum Outcome {
    Success,
    Failed(OperationError),
    Cancelled(OperationError),
    Declined(OperationError),
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Counts {
    pub copied: u64,
    pub copy_skips: CopySkips,
    pub bytes: u64,
    pub removed: u64,
    pub accepted: u64,
    pub observed: u64,
    pub ignored: u64,
    pub warnings: u64,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub id: JobId,
    pub kind: Kind,
    pub subject: String,
    pub counts: Counts,
    pub confirmation: Option<Confirmation>,
    pub current: Option<String>,
    pub progress: Option<ProgressSnapshot>,
    pub remote_call: Option<RemoteCall>,
    pub cancelling: bool,
    pub outcome: Option<Outcome>,
    pub diagnostics: String,
}

pub struct ResultPage {
    pub rows: Vec<String>,
    /// Byte offset for the next page. A live result can append more rows.
    pub next: u64,
    pub more: bool,
}

struct ResultLog {
    file: File,
    end: u64,
}

impl ResultLog {
    fn append(&mut self, mut row: String) -> io::Result<()> {
        truncate(&mut row, RESULT_ROW_BYTES - 1);
        row.push('\n');
        self.file.seek(SeekFrom::Start(self.end))?;
        self.file.write_all(row.as_bytes())?;
        self.end += row.len() as u64;
        Ok(())
    }

    fn page(&mut self, cursor: u64) -> io::Result<ResultPage> {
        if cursor >= self.end {
            return Ok(ResultPage {
                rows: Vec::new(),
                next: self.end,
                more: false,
            });
        }
        self.file.seek(SeekFrom::Start(cursor))?;
        let reader = BufReader::new((&mut self.file).take(self.end - cursor));
        let mut next = cursor;
        let mut rows = Vec::new();
        let mut reader = reader;
        for _ in 0..RESULT_PAGE_ROWS {
            let mut line = String::new();
            let len = reader.read_line(&mut line)?;
            if len == 0 {
                break;
            }
            next += len as u64;
            if line.ends_with('\n') {
                line.pop();
            }
            rows.push(line);
        }
        Ok(ResultPage {
            rows,
            next,
            more: next < self.end,
        })
    }
}

#[derive(Default)]
struct JobState {
    counts: Counts,
    reconcile_completed: ReconcileSummary,
    confirmation: Option<(Confirmation, oneshot::Sender<bool>)>,
    current: Option<String>,
    declined: bool,
    outcome: Option<Outcome>,
    diagnostics: VecDeque<String>,
    diagnostic_bytes: usize,
    output_failed: bool,
}

pub struct Job {
    id: JobId,
    kind: Kind,
    subject: String,
    level: LogLevel,
    cancel: CancelContext,
    changes: Arc<Notify>,
    state: Mutex<JobState>,
    log: Arc<Mutex<ResultLog>>,
}

impl Job {
    pub fn id(&self) -> JobId {
        self.id
    }

    pub fn snapshot(&self) -> Snapshot {
        let state = self.state.lock().unwrap();
        Snapshot {
            id: self.id,
            kind: self.kind,
            subject: self.subject.clone(),
            counts: state.counts,
            confirmation: state
                .confirmation
                .as_ref()
                .map(|(request, _)| request.clone()),
            current: state.current.clone(),
            progress: self.cancel.progress().map(Progress::snapshot),
            remote_call: self
                .cancel
                .remote_activity()
                .and_then(|activity| activity.snapshot()),
            cancelling: self.cancel.is_cancelled() && state.outcome.is_none(),
            outcome: state.outcome.clone(),
            diagnostics: state
                .diagnostics
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    pub async fn page(&self, cursor: u64) -> Result<ResultPage, OperationError> {
        let log = self.log.clone();
        tokio::task::spawn_blocking(move || log.lock().unwrap().page(cursor))
            .await
            .map_err(output_error)?
            .map_err(output_error)
    }

    fn confirmation<'a>(
        &'a self,
        request: Confirmation,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, bool> {
        Box::pin(async move {
            let (sender, response) = oneshot::channel();
            {
                let mut state = self.state.lock().unwrap();
                if cancel.is_cancelled() {
                    return Ok(false);
                }
                state.confirmation = Some((request, sender));
            }
            self.changes.notify_one();
            let approved = tokio::select! {
                biased;
                _ = cancel.cancelled() => false,
                response = response => response.unwrap_or(false),
            };
            self.state.lock().unwrap().confirmation.take();
            self.changes.notify_one();
            Ok(approved)
        })
    }

    fn active(&self) -> bool {
        self.state.lock().unwrap().outcome.is_none()
    }

    pub fn is_finished(&self) -> bool {
        !self.active()
    }

    fn cancel(&self) {
        self.cancel.cancel();
        self.state.lock().unwrap().confirmation.take();
        self.changes.notify_one();
    }

    fn reply(&self, approved: bool) -> bool {
        let mut state = self.state.lock().unwrap();
        if self.cancel.is_cancelled() || state.outcome.is_some() {
            return false;
        }
        let Some((confirmation, sender)) = state.confirmation.take() else {
            return false;
        };
        let accepted = sender.send(approved).is_ok();
        state.declined = accepted && !approved && confirmation.copy.is_none();
        self.changes.notify_one();
        accepted
    }

    fn finish(&self, result: Result<Summary, OperationError>) {
        let mut state = self.state.lock().unwrap();
        state.confirmation.take();
        if result.is_err() {
            self.cancel.record_failure();
        }
        let cancelled_first = self
            .cancel
            .cancelled_at()
            .is_some_and(|time| Some(time) == self.cancel.stopped_at());
        let outcome = match result {
            Ok(summary) => {
                match summary {
                    Summary::Copy(summary) => {
                        state.counts.copied = summary.files;
                        state.counts.copy_skips = summary.skips;
                        state.counts.bytes = summary.bytes;
                        state.counts.ignored = summary.ignored;
                    }
                    Summary::Move(summary) => {
                        state.counts.copied = summary.copied;
                        state.counts.removed = summary.removed;
                        state.counts.bytes = summary.bytes;
                        state.counts.ignored = summary.ignored;
                    }
                    Summary::Remove(summary) => {
                        state.counts.removed = summary.removed;
                        state.counts.ignored = summary.ignored;
                    }
                    Summary::Restore(summary) => {
                        state.counts.accepted = summary.accepted;
                        state.counts.ignored = summary.ignored;
                    }
                    Summary::Reconcile(summary) => {
                        state.counts.observed = summary.observed;
                        state.counts.removed = summary.removed;
                        state.counts.ignored = summary.ignored;
                    }
                }
                if cancelled_first {
                    Outcome::Cancelled(OperationError::new(
                        ErrorKind::Cancelled,
                        "gui-operation",
                        "操作を取り消しました",
                    ))
                } else {
                    Outcome::Success
                }
            }
            Err(error) if cancelled_first => Outcome::Cancelled(error),
            Err(error) if state.declined => Outcome::Declined(error),
            Err(error) => Outcome::Failed(error),
        };
        state.outcome = Some(outcome);
        self.changes.notify_one();
    }

    fn diagnostic(&self, severity: LogLevel, mut message: String) {
        if !self.level.allows(severity) {
            return;
        }
        truncate(&mut message, 8 * 1024);
        let line = format!("{severity}: {message}");
        let mut state = self.state.lock().unwrap();
        state.diagnostic_bytes += line.len() + 1;
        state.diagnostics.push_back(line);
        while state.diagnostic_bytes > DIAGNOSTIC_BYTES {
            if let Some(old) = state.diagnostics.pop_front() {
                state.diagnostic_bytes -= old.len() + 1;
            }
        }
        self.changes.notify_one();
    }

    fn ignored(&self, warning: Warning, direct: bool) {
        self.diagnostic(
            if direct {
                LogLevel::Warn
            } else {
                LogLevel::Debug
            },
            format!("ignore {}", warning.uri),
        );
    }

    fn set_ignored(&self, ignored: u64) {
        self.state.lock().unwrap().counts.ignored = ignored;
        if ignored != 0 {
            self.diagnostic(LogLevel::Info, format!("除外 {ignored}件"));
        }
        self.changes.notify_one();
    }

    async fn record(&self, update: impl FnOnce(&mut Counts), row: String) {
        let already_failed = {
            let mut state = self.state.lock().unwrap();
            update(&mut state.counts);
            state.output_failed
        };
        if already_failed {
            self.changes.notify_one();
            return;
        }
        let result = self.append_result(row).await;
        if let Err(error) = result {
            let mut state = self.state.lock().unwrap();
            if !state.output_failed {
                state.output_failed = true;
                state.counts.warnings += 1;
                drop(state);
                self.diagnostic(
                    LogLevel::Error,
                    format!("結果の明細を保存できません: {error}"),
                );
            }
        }
        self.changes.notify_one();
    }

    async fn append_result(&self, row: String) -> Result<(), OperationError> {
        let log = self.log.clone();
        tokio::task::spawn_blocking(move || log.lock().unwrap().append(row))
            .await
            .map_err(output_error)
            .and_then(|result| result.map_err(output_error))
    }
}

impl WarningSink for Job {
    fn warn<'a>(&'a self, warning: Warning) -> PortFuture<'a, ()> {
        Box::pin(async move {
            self.state.lock().unwrap().counts.warnings += 1;
            self.diagnostic(
                LogLevel::Warn,
                format!(
                    "{} {} {:?} {}",
                    warning.stage, warning.uri, warning.code, warning.message
                ),
            );
            self.changes.notify_one();
            Ok(())
        })
    }
}

impl OperationObserver for Job {
    fn copy_candidate<'a>(
        &'a self,
        source: &'a Location,
        destination: &'a Location,
        reason: CopyReason,
    ) -> PortFuture<'a, ()> {
        Box::pin(async move {
            let reason = match reason {
                CopyReason::Same => "同一",
                CopyReason::MtimeUnavailable => "元ファイルの更新日時を比較できない",
                CopyReason::ChecksumUnavailable => "ファイル全体のチェックサムを比較できない",
            };
            self.append_result(format!(
                "確認対象 {:?} → {:?} · {reason}",
                source.display(),
                destination.display()
            ))
            .await
        })
    }

    fn confirm_copy<'a>(
        &'a self,
        summary: CopyConfirmation,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, bool> {
        self.confirmation(
            Confirmation {
                uri: String::new(),
                objects: summary.same + summary.unknown,
                bytes: None,
                copy: Some(summary),
            },
            cancel,
        )
    }

    fn copy_skips(&self, skips: CopySkips) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.state.lock().unwrap().counts.copy_skips = skips;
            self.changes.notify_one();
            Ok(())
        })
    }

    fn copied<'a>(&'a self, outcome: CopyOutcome) -> PortFuture<'a, ()> {
        Box::pin(async move {
            self.record(
                |counts| {
                    counts.copied += 1;
                    counts.bytes += outcome.bytes;
                },
                format!(
                    "コピー {:?} → {:?} · {} bytes",
                    outcome.source.display(),
                    outcome.destination.display(),
                    outcome.bytes
                ),
            )
            .await;
            Ok(())
        })
    }

    fn ignored<'a>(&'a self, warning: Warning, direct: bool) -> PortFuture<'a, ()> {
        Box::pin(async move {
            self.ignored(warning, direct);
            Ok(())
        })
    }

    fn ignored_summary(&self, ignored: u64) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.set_ignored(ignored);
            Ok(())
        })
    }
}

impl RemoveObserver for Job {
    fn confirm<'a>(
        &'a self,
        root: Location,
        summary: ObjectPlanSummary,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, bool> {
        self.confirm_multiple(root, &[], summary, cancel)
    }

    fn confirm_multiple<'a>(
        &'a self,
        root: Location,
        additional: &'a [Selection],
        summary: ObjectPlanSummary,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, bool> {
        let mut uri = root.display();
        for selection in additional.iter().take(4) {
            uri.push('\n');
            uri.push_str(&selection.root.display());
        }
        if additional.len() > 4 {
            uri.push_str(&format!("\nほか {} 件", additional.len() - 4));
        }
        self.confirmation(
            Confirmation {
                uri,
                objects: summary.objects,
                bytes: summary.total_bytes,
                copy: None,
            },
            cancel,
        )
    }

    fn removed(&self, location: Location) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.record(
                |counts| counts.removed += 1,
                format!("削除 {:?}", location.display()),
            )
            .await;
            Ok(())
        })
    }

    fn ignored<'a>(&'a self, warning: Warning, direct: bool) -> PortFuture<'a, ()> {
        Box::pin(async move {
            self.ignored(warning, direct);
            Ok(())
        })
    }

    fn finished(&self, summary: RemoveSummary) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.set_ignored(summary.ignored);
            Ok(())
        })
    }
}

impl RestoreObserver for Job {
    fn accepted(
        &self,
        location: Location,
        days: RestoreDays,
        tier: RestoreTier,
    ) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.record(
                |counts| counts.accepted += 1,
                format!(
                    "復元受付 {:?} · {}日 · {tier:?}",
                    location.display(),
                    days.get()
                ),
            )
            .await;
            Ok(())
        })
    }

    fn ignored<'a>(&'a self, warning: Warning, direct: bool) -> PortFuture<'a, ()> {
        Box::pin(async move {
            self.ignored(warning, direct);
            Ok(())
        })
    }

    fn finished(&self, summary: RestoreSummary) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.set_ignored(summary.ignored);
            Ok(())
        })
    }
}

impl ReconcileObserver for Job {
    fn ignored<'a>(&'a self, warning: Warning, direct: bool) -> PortFuture<'a, ()> {
        Box::pin(async move {
            self.ignored(warning, direct);
            Ok(())
        })
    }

    fn progress(&self, current: Location, summary: ReconcileSummary) -> PortFuture<'_, ()> {
        Box::pin(async move {
            let mut uri = current.display();
            truncate(&mut uri, 2048);
            let mut state = self.state.lock().unwrap();
            state.current = Some(uri);
            state.counts.observed = state.reconcile_completed.observed + summary.observed;
            state.counts.ignored = state.reconcile_completed.ignored + summary.ignored;
            self.changes.notify_one();
            Ok(())
        })
    }

    fn finished(&self, summary: ReconcileSummary, succeeded: bool) -> PortFuture<'_, ()> {
        Box::pin(async move {
            let ignored = {
                let mut state = self.state.lock().unwrap();
                state.reconcile_completed.observed += summary.observed;
                state.reconcile_completed.ignored += summary.ignored;
                state.counts.observed = state.reconcile_completed.observed;
                if succeeded {
                    state.counts.removed += summary.removed;
                }
                state.reconcile_completed.ignored
            };
            self.set_ignored(ignored);
            Ok(())
        })
    }
}

fn truncate(text: &mut String, max: usize) {
    if text.len() > max {
        text.truncate(text.floor_char_boundary(max - '…'.len_utf8()));
        text.push('…');
    }
}

fn output_error(error: impl std::fmt::Display) -> OperationError {
    OperationError::new(ErrorKind::Io, "gui-results", error.to_string())
}

#[derive(Default)]
pub struct Jobs {
    changes: Arc<Notify>,
    state: Mutex<JobsState>,
    limit: OperationJobs,
}

#[derive(Default)]
struct JobsState {
    next_id: JobId,
    jobs: BTreeMap<JobId, Arc<Job>>,
    running: BTreeMap<JobId, JoinHandle<()>>,
    deadline: Option<Instant>,
}

impl Jobs {
    pub fn with_limit(limit: OperationJobs) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    /// Start on the frontend worker's Tokio LocalSet. The copy engine's
    /// borrowed stream is polled there alongside other operations.
    pub fn start(
        &self,
        args: GuiArgs,
        prepared: PreparedGui,
        request: Request,
        cancel: CancelContext,
    ) -> Result<Arc<Job>, OperationError> {
        self.spawn(
            request.kind(),
            request.subject(),
            prepared.settings.log_level.value,
            cancel,
            |job| async move {
                operations::execute(&args, &prepared, request, job.as_ref(), &job.cancel).await
            },
        )
    }

    fn spawn<F, Run>(
        &self,
        kind: Kind,
        mut subject: String,
        level: LogLevel,
        cancel: CancelContext,
        run: Run,
    ) -> Result<Arc<Job>, OperationError>
    where
        F: Future<Output = Result<Summary, OperationError>> + 'static,
        Run: FnOnce(Arc<Job>) -> F,
    {
        let mut state = self.state.lock().unwrap();
        if state.deadline.is_some() {
            return Err(OperationError::new(
                ErrorKind::Cancelled,
                "gui-operation",
                "終了処理中です",
            ));
        }
        state.running.retain(|_, handle| !handle.is_finished());
        if state
            .running
            .keys()
            .filter(|id| state.jobs[id].active())
            .count()
            >= self.limit.get()
        {
            return Err(OperationError::new(
                ErrorKind::Unavailable,
                "gui-operation",
                "実行枠が埋まっています。操作の終了後にもう一度実行してください",
            ));
        }
        let file = tempfile::tempfile().map_err(output_error)?;
        let progress_kind = match kind {
            Kind::Copy => Some(ProgressKind::Copy),
            Kind::Move => Some(ProgressKind::Move),
            Kind::Remove => Some(ProgressKind::Remove),
            Kind::Restore | Kind::Reconcile => None,
        };
        let cancel =
            cancel.with_remote_activity(Arc::new(RemoteActivity::new(Some(self.changes.clone()))));
        let cancel = if let Some(kind) = progress_kind {
            cancel.with_progress(Arc::new(Progress::new(kind, Some(self.changes.clone()))))
        } else {
            cancel
        };
        truncate(&mut subject, 2048);
        state.next_id += 1;
        let job = Arc::new(Job {
            id: state.next_id,
            kind,
            subject,
            level,
            cancel,
            changes: self.changes.clone(),
            state: Mutex::default(),
            log: Arc::new(Mutex::new(ResultLog { file, end: 0 })),
        });
        let future = run(job.clone());
        let completion = Completion(Some(job.clone()));
        let stop = job.cancel.clone();
        let task = tokio::task::spawn_local(async move {
            tokio::pin!(future);
            let result = tokio::select! {
                biased;
                result = &mut future => result,
                _ = stop.cancelled() => tokio::time::timeout_at(stop.cleanup_deadline(), &mut future).await.unwrap_or_else(|_| Err(stopped_error(&stop))),
            };
            completion.finish(result);
        });
        state.jobs.insert(job.id, job.clone());
        state.running.insert(job.id, task);
        self.changes.notify_one();
        Ok(job)
    }

    pub fn get(&self, id: JobId) -> Option<Arc<Job>> {
        self.state.lock().unwrap().jobs.get(&id).cloned()
    }

    pub fn snapshots(&self) -> Vec<Snapshot> {
        self.state
            .lock()
            .unwrap()
            .jobs
            .values()
            .map(|job| job.snapshot())
            .collect()
    }

    pub fn reply(&self, id: JobId, approved: bool) -> bool {
        self.get(id).is_some_and(|job| job.reply(approved))
    }

    pub fn cancel(&self, id: JobId) {
        if let Some(job) = self.get(id).filter(|job| job.active()) {
            job.cancel();
        }
    }

    pub async fn changed(&self) {
        self.changes.notified().await;
    }

    pub fn close(&self) -> Instant {
        let mut state = self.state.lock().unwrap();
        if let Some(deadline) = state.deadline {
            return deadline;
        }
        let limit = Instant::now() + Duration::from_secs(50);
        let mut operation_deadlines = None::<Instant>;
        for id in state.running.keys() {
            let job = &state.jobs[id];
            if job.active() {
                job.cancel();
                let deadline = job.cancel.cleanup_deadline();
                operation_deadlines =
                    Some(operation_deadlines.map_or(deadline, |old| old.max(deadline)));
            }
        }
        let deadline = operation_deadlines.map_or(limit, |deadline| limit.min(deadline));
        state.deadline = Some(deadline);
        deadline
    }

    pub async fn shutdown(&self) {
        let deadline = self.close();
        let tasks = std::mem::take(&mut self.state.lock().unwrap().running);
        for (_, mut task) in tasks {
            if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                task.abort();
            }
        }
    }
}

fn stopped_error(cancel: &CancelContext) -> OperationError {
    if cancel.is_cancelled() {
        OperationError::new(
            ErrorKind::Cancelled,
            "gui-operation",
            "取消の収束期限に達しました",
        )
    } else {
        OperationError::new(ErrorKind::Io, "gui-operation", "実行タスクが中断されました")
    }
}

struct Completion(Option<Arc<Job>>);
impl Completion {
    fn finish(mut self, result: Result<Summary, OperationError>) {
        self.0.take().unwrap().finish(result);
    }
}
impl Drop for Completion {
    fn drop(&mut self) {
        if let Some(job) = self.0.take() {
            job.finish(Err(stopped_error(&job.cancel)));
        }
    }
}

#[cfg(test)]
mod tests;
