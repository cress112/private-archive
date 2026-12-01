use crate::progress::{FileAction, FilePhase, FileProgress, Progress, TransferProgress};
use crate::{IgnoreFilter, RemoteActivity, Selection};
use archive_domain::{Checksum, ErrorKind, Location, ObjectMetadata, OperationError, Warning};
use std::{future::Future, pin::Pin, sync::Arc};
use tokio::{io::AsyncRead, sync::watch, time::Instant};

pub type PortFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, OperationError>> + Send + 'a>>;
pub type BodyReader = Pin<Box<dyn AsyncRead + Send>>;
pub const LOCAL_BUFFER_BYTES: usize = 1024 * 1024;

/// Shared cancellation with an optional deadline.
#[derive(Debug, Clone)]
pub struct CancelContext {
    signal: Arc<watch::Sender<Option<Instant>>>,
    deadline: Option<Instant>,
    failure_time: Arc<std::sync::Mutex<Option<Instant>>>,
    attempt_failure_time: Option<Arc<std::sync::Mutex<Option<Instant>>>>,
    copy_failure: Option<Arc<watch::Sender<Option<OperationError>>>>,
    copy_route: Option<Arc<(String, String)>>,
    progress: Option<Arc<Progress>>,
    remote_activity: Option<Arc<RemoteActivity>>,
    transfer_progress: Option<TransferProgress>,
}
impl Default for CancelContext {
    fn default() -> Self {
        Self::new()
    }
}
impl CancelContext {
    pub fn new() -> Self {
        Self {
            signal: Arc::new(watch::channel(None).0),
            deadline: None,
            failure_time: Arc::new(std::sync::Mutex::new(None)),
            attempt_failure_time: None,
            copy_failure: None,
            copy_route: None,
            progress: None,
            remote_activity: None,
            transfer_progress: None,
        }
    }
    pub fn with_progress(mut self, progress: Arc<Progress>) -> Self {
        self.progress = Some(progress);
        self
    }
    pub fn progress(&self) -> Option<&Progress> {
        self.progress.as_deref()
    }
    pub fn with_remote_activity(mut self, activity: Arc<RemoteActivity>) -> Self {
        self.remote_activity = Some(activity);
        self
    }
    pub fn remote_activity(&self) -> Option<&Arc<RemoteActivity>> {
        self.remote_activity.as_ref()
    }
    pub(crate) fn plan_progress(&self, total: u64) {
        if let Some(progress) = self.progress() {
            progress.planned(total);
        }
    }
    pub(crate) fn file_progress(
        &self,
        action: FileAction,
        source: &Location,
        destination: Option<&Location>,
        size: Option<u64>,
    ) -> FileProgress {
        self.progress
            .as_ref()
            .map_or_else(FileProgress::default, |progress| {
                progress.start(action, source, destination, size)
            })
    }
    pub(crate) fn observe_transfer(mut self, file: &FileProgress) -> Self {
        self.transfer_progress = file.attempt();
        self
    }
    pub fn transfer_bytes(&self, bytes: u64) {
        self.transfer_phase(FilePhase::Transferring, bytes);
    }
    pub fn sent_bytes(&self, bytes: u64) {
        if let Some(progress) = &self.transfer_progress {
            progress.sent(bytes);
        }
    }
    pub fn verifying_transfer(&self) {
        self.transfer_phase(FilePhase::Verifying, 0);
    }
    pub(crate) fn retrying_transfer(&self) {
        self.transfer_phase(FilePhase::Retrying, 0);
    }
    fn transfer_phase(&self, phase: FilePhase, bytes: u64) {
        if let Some(progress) = &self.transfer_progress {
            progress.update(phase, bytes);
        }
    }
    pub fn with_deadline(&self, deadline: Instant) -> Self {
        Self {
            deadline: Some(self.deadline.map_or(deadline, |old| old.min(deadline))),
            ..self.clone()
        }
    }
    pub(crate) fn stop_copy_on_failure(&self) -> Self {
        Self {
            copy_failure: Some(Arc::new(watch::channel(None).0)),
            ..self.clone()
        }
    }
    pub(crate) fn for_copy_route(&self, source: &Location, destination: &Location) -> Self {
        Self {
            copy_route: Some(Arc::new((source.display(), destination.display()))),
            ..self.clone()
        }
    }
    pub(crate) fn copy_failure(&self) -> Option<OperationError> {
        self.copy_failure.as_ref()?.borrow().clone()
    }
    pub(crate) fn for_retry_attempt(&self) -> Self {
        Self {
            attempt_failure_time: Some(Arc::new(std::sync::Mutex::new(None))),
            ..self.clone()
        }
    }
    /// Record the cause before cleanup so other in-flight files can stop. The
    /// copy-only signal leaves the command's Ctrl+C status independent.
    pub fn record_error(&self, error: &OperationError) {
        self.record_failure();
        if self.attempt_failure_time.is_some() && error.context.retryable {
            return;
        }
        if let Some(signal) = &self.copy_failure {
            self.failure_time
                .lock()
                .unwrap()
                .get_or_insert_with(Instant::now);
            signal.send_if_modified(|first| {
                if first.is_some() {
                    return false;
                }
                let mut error = error.clone();
                if let Some(route) = &self.copy_route {
                    error.context.source_uri = Some(route.0.clone());
                    error.context.destination_uri = Some(route.1.clone());
                }
                *first = Some(error);
                true
            });
        }
    }
    pub fn record_failure(&self) {
        self.attempt_failure_time
            .as_ref()
            .unwrap_or(&self.failure_time)
            .lock()
            .unwrap()
            .get_or_insert_with(Instant::now);
    }
    pub fn stopped_at(&self) -> Option<Instant> {
        self.cancelled_at()
            .into_iter()
            .chain(*self.failure_time.lock().unwrap())
            .chain(
                self.attempt_failure_time
                    .as_ref()
                    .and_then(|time| *time.lock().unwrap()),
            )
            .min()
    }
    pub fn cleanup_deadline(&self) -> Instant {
        self.stopped_at().unwrap_or_else(Instant::now) + std::time::Duration::from_secs(50)
    }
    pub fn ancillary_deadline(
        &self,
        maximum: std::time::Duration,
        reserve: std::time::Duration,
    ) -> Instant {
        let normal = Instant::now() + maximum;
        self.stopped_at().map_or(normal, |stopped| {
            normal.min(stopped + std::time::Duration::from_secs(50) - reserve)
        })
    }
    pub fn cancel(&self) {
        self.signal.send_if_modified(|time| {
            if time.is_none() {
                *time = Some(Instant::now());
                true
            } else {
                false
            }
        });
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancelled_at().is_some()
    }
    pub fn cancelled_at(&self) -> Option<Instant> {
        let requested = *self.signal.borrow();
        let expired = self.deadline.filter(|d| Instant::now() >= *d);
        let failed = self.copy_failure.as_ref().and_then(|signal| {
            signal.borrow().as_ref()?;
            *self.failure_time.lock().unwrap()
        });
        requested.into_iter().chain(expired).chain(failed).min()
    }
    pub fn check(&self, stage: &'static str) -> Result<(), OperationError> {
        if self.is_cancelled() {
            Err(OperationError::new(
                ErrorKind::Cancelled,
                stage,
                "operation cancelled or deadline reached",
            ))
        } else {
            Ok(())
        }
    }
    pub async fn cancelled(&self) {
        let mut user = self.signal.subscribe();
        let wait_failure = async {
            if let Some(signal) = &self.copy_failure {
                let _ = signal.subscribe().wait_for(Option::is_some).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let wait_deadline = async {
            if let Some(deadline) = self.deadline {
                tokio::time::sleep_until(deadline).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = user.wait_for(Option::is_some) => {},
            _ = wait_failure => {},
            _ = wait_deadline => {},
        }
    }
}

/// Ancillary work shares the stop budget and leaves time for manifest cleanup.
pub async fn ancillary<T>(
    cancel: &CancelContext,
    maximum: std::time::Duration,
    reserve: std::time::Duration,
    future: impl Future<Output = T>,
) -> Option<T> {
    let deadline = cancel.ancillary_deadline(maximum, reserve);
    if Instant::now() >= deadline {
        return None;
    }
    tokio::pin!(future);
    tokio::select! {biased;
        result=tokio::time::timeout_at(deadline,&mut future)=>result.ok(),
        _=cancel.cancelled()=>tokio::time::timeout_at(deadline.min(cancel.cleanup_deadline()-reserve),&mut future).await.ok(),
    }
}

pub enum EnumerationItem {
    Entry(Box<ObjectMetadata>),
    Skipped(Warning),
}
pub trait EntryCursor: Send + Sync {
    fn next<'a>(&'a mut self, cancel: &'a CancelContext)
    -> PortFuture<'a, Option<EnumerationItem>>;
}

pub struct OpenedSource {
    pub metadata: ObjectMetadata,
    pub body: BodyReader,
}

pub trait Loader: Send + Sync {
    fn stat<'a>(
        &'a self,
        location: &'a Location,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, ObjectMetadata>;
    /// Compute a comparable whole-file checksum when the adapter supports it.
    fn checksum<'a>(
        &'a self,
        _metadata: &'a ObjectMetadata,
        _expected: &'a Checksum,
        _cancel: &'a CancelContext,
    ) -> PortFuture<'a, Option<Vec<u8>>> {
        Box::pin(async { Ok(None) })
    }

    fn enumerate<'a>(
        &'a self,
        selection: &'a Selection,
        ignore: &'a IgnoreFilter,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, Box<dyn EntryCursor>>;
    fn open<'a>(
        &'a self,
        location: &'a Location,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, OpenedSource>;
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum DestinationObservation {
    Missing,
    Existing(Box<ObjectMetadata>),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verification {
    SizeAndChecksum,
    SizeOnly,
}
pub struct SaveOutcome {
    pub destination: Location,
    pub bytes: u64,
    pub verification: Verification,
    /// A real destination observation already obtained by the adapter.
    pub observed: Option<Box<ObjectMetadata>>,
}

/// Server-side copy; implementations must never fall back to downloading a body.
pub trait RemoteCopy: Send + Sync {
    fn copy<'a>(
        &'a self,
        source: &'a ObjectMetadata,
        destination: &'a Location,
        warnings: &'a dyn WarningSink,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, SaveOutcome>;
    fn copy_checked<'a>(
        &'a self,
        source: &'a ObjectMetadata,
        destination: &'a Location,
        _expected_destination: Option<&'a DestinationObservation>,
        warnings: &'a dyn WarningSink,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, SaveOutcome> {
        self.copy(source, destination, warnings, cancel)
    }
}

pub trait WarningSink: Send + Sync {
    fn warn<'a>(&'a self, warning: Warning) -> PortFuture<'a, ()>;
}

pub trait Saver: Send + Sync {
    fn probe<'a>(
        &'a self,
        destination: &'a Location,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, DestinationObservation>;
    fn begin<'a>(
        &'a self,
        destination: &'a Location,
        source: &'a ObjectMetadata,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, Box<dyn WriteSession>>;
    fn begin_checked<'a>(
        &'a self,
        destination: &'a Location,
        source: &'a ObjectMetadata,
        _expected_destination: Option<&'a DestinationObservation>,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, Box<dyn WriteSession>> {
        self.begin(destination, source, cancel)
    }
}

/// A failed write/finish is terminal. Call abort explicitly to observe cleanup
/// failures. Dropping the session is only a best-effort fallback.
pub trait WriteSession: Send + Sync {
    fn destination(&self) -> &Location;
    /// Wake the producer when an asynchronous write fails while it is waiting
    /// for input. Local sessions have no background requests.
    fn failure(&self) -> Pin<Box<dyn Future<Output = OperationError> + Send + '_>> {
        Box::pin(std::future::pending())
    }
    fn write<'a>(&'a mut self, chunk: &'a [u8], cancel: &'a CancelContext) -> PortFuture<'a, ()>;
    fn finish<'a>(
        &'a mut self,
        body_complete: bool,
        warnings: &'a dyn WarningSink,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, SaveOutcome>;
    /// Cleanup uses its own deadline; it must remain callable after cancellation.
    fn abort<'a>(&'a mut self) -> PortFuture<'a, ()>;
}

/// Shared bounded pump. EOF must be observed even when Content-Length is known;
/// bytes beyond the expected size and errors after the last chunk remain errors.
/// This does not resolve targets or implement the full cp use case (P1-08).
pub async fn stream_to_session(
    body: &mut BodyReader,
    session: &mut dyn WriteSession,
    warnings: &dyn WarningSink,
    cancel: &CancelContext,
) -> Result<SaveOutcome, OperationError> {
    use tokio::io::AsyncReadExt;
    let transfer = async {
        let mut buffer = vec![0; LOCAL_BUFFER_BYTES];
        loop {
            cancel.check("read")?;
            let count = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(OperationError::new(ErrorKind::Cancelled, "read", "operation cancelled")),
                error = session.failure() => return Err(error),
                result = body.read(&mut buffer) => result.map_err(|error| {
                    let mut failure = OperationError::new(ErrorKind::Io, "read", error.to_string());
                    failure.context.retryable = matches!(error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::UnexpectedEof);
                    failure
                })?,
            };
            if count == 0 { break; }
            session.write(&buffer[..count], cancel).await?;
        }
        session.finish(true, warnings, cancel).await
    }.await;
    if let Err(error) = &transfer {
        cancel.record_error(error);
        // Leave five seconds of the shared 50-second cleanup budget for
        // diagnostics; a future multipart adapter can use 30s + 15s to abort.
        match tokio::time::timeout_at(
            cancel.cleanup_deadline() - std::time::Duration::from_secs(5),
            session.abort(),
        )
        .await
        {
            Ok(Ok(())) => {}
            failure => {
                let message = match failure {
                    Ok(Err(e)) => e.to_string(),
                    _ => "cleanup exceeded 45 seconds".into(),
                };
                let warning = Warning {
                    category: archive_domain::WarningCategory::Cleanup,
                    stage: "abort",
                    uri: session.destination().display(),
                    code: None,
                    message,
                };
                // Preserve the original failure even if diagnostic delivery fails.
                let _ = tokio::time::timeout_at(
                    (Instant::now() + std::time::Duration::from_millis(100))
                        .min(cancel.cleanup_deadline()),
                    warnings.warn(warning),
                )
                .await;
            }
        }
    }
    transfer
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ResolvedCopy {
    pub route: crate::CopyRoute,
    pub source_metadata: ObjectMetadata,
    pub destination_observation: DestinationObservation,
    #[serde(default)]
    pub retries_used: u32,
    #[serde(default)]
    pub disposition: CopyDisposition,
}
pub trait PlanStore: Send + Sync {
    fn set_cleanup_deadline(&mut self, _deadline: Instant) {}
    fn append<'a>(
        &'a mut self,
        entry: ResolvedCopy,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, ()>;
    fn seal<'a>(&'a mut self, cancel: &'a CancelContext) -> PortFuture<'a, ()>;
    fn next<'a>(&'a mut self, cancel: &'a CancelContext) -> PortFuture<'a, Option<ResolvedCopy>>;
    fn rewind(&mut self) -> PortFuture<'_, ()> {
        Box::pin(async {
            Err(OperationError::new(
                ErrorKind::Unsupported,
                "cp-manifest",
                "manifest cannot be rewound",
            ))
        })
    }
    fn discard<'a>(&'a mut self) -> PortFuture<'a, ()>;
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CopyDisposition {
    #[default]
    Transfer,
    Skip(CopyReason),
    Confirm(CopyReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CopyReason {
    Same,
    MtimeUnavailable,
    ChecksumUnavailable,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CopySkips {
    pub same: u64,
    pub unknown: u64,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct CopyConfirmation {
    pub same: u64,
    pub unknown: u64,
}

pub struct CopyOutcome {
    pub source: Location,
    pub destination: Location,
    pub bytes: u64,
    pub verification: Verification,
}
pub trait OperationObserver: WarningSink {
    fn copied<'a>(&'a self, outcome: CopyOutcome) -> PortFuture<'a, ()>;
    fn copy_candidate<'a>(
        &'a self,
        _source: &'a Location,
        _destination: &'a Location,
        _reason: CopyReason,
    ) -> PortFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn confirm_copy<'a>(
        &'a self,
        _summary: CopyConfirmation,
        _cancel: &'a CancelContext,
    ) -> PortFuture<'a, bool> {
        Box::pin(async {
            Err(OperationError::new(
                ErrorKind::Unsupported,
                "cp-confirm",
                "copy confirmation is unavailable",
            ))
        })
    }
    fn copy_skips(&self, _skips: CopySkips) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn ignored<'a>(&'a self, warning: Warning, _direct: bool) -> PortFuture<'a, ()> {
        self.warn(warning)
    }
    fn ignored_summary<'a>(&'a self, _observed: u64) -> PortFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}
#[derive(Debug, Default)]
pub struct CopySummary {
    pub skips: CopySkips,
    pub files: u64,
    pub bytes: u64,
    pub warnings: u64,
    pub ignored: u64,
}
