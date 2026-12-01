use crate::progress::{TerminalProgress, dimensions};
use archive_domain::*;
use archive_sync::*;
use std::{
    fs::File,
    io::{self, IsTerminal, Write},
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd},
    os::unix::fs::{FileTypeExt, MetadataExt},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{io::unix::AsyncFd, sync::Mutex};
struct Descriptor {
    file: File,
    flags: i32,
}
impl Descriptor {
    fn duplicate(fd: i32) -> io::Result<Self> {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
        if copy < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            file: unsafe { File::from_raw_fd(copy) },
            flags,
        })
    }
}
impl AsFd for Descriptor {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}
impl AsRawFd for Descriptor {
    fn as_raw_fd(&self) -> i32 {
        self.file.as_raw_fd()
    }
}
impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe { libc::fcntl(self.as_raw_fd(), libc::F_SETFL, self.flags) };
    }
}
enum Output {
    Regular(Descriptor),
    Async(AsyncFd<Descriptor>),
}
impl Output {
    fn new(fd: Descriptor) -> io::Result<Self> {
        let metadata = fd.file.metadata()?;
        // Non-terminal character sinks such as /dev/null are not pollable by
        // epoll/kqueue. Keep terminals and pipes on the cancellable async path.
        if metadata.is_file() || (metadata.file_type().is_char_device() && !fd.file.is_terminal()) {
            return Ok(Self::Regular(fd));
        }
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, fd.flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: Descriptor owns this duplicated fd, always returns that fd,
        // and closes it only when AsyncFd drops its owned Descriptor.
        Ok(Self::Async(unsafe {
            AsyncFd::register_with_interest(fd, tokio::io::Interest::WRITABLE)?
        }))
    }
    async fn line(&mut self, text: &str) -> io::Result<()> {
        let mut end = text.len().min(16 * 1024 - 32);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let truncated = end < text.len();
        let mut text = text[..end].to_owned();
        if truncated {
            text.push_str(" [truncated]");
        }
        text.push('\n');
        self.write(text.as_bytes()).await
    }
    async fn write(&mut self, text: &[u8]) -> io::Result<()> {
        match self {
            Self::Regular(fd) => fd.file.write_all(text),
            Self::Async(fd) => {
                let mut bytes = text;
                while !bytes.is_empty() {
                    let mut ready = fd.writable().await?;
                    match ready.try_io(|fd| {
                        let n = unsafe {
                            libc::write(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len())
                        };
                        if n < 0 {
                            Err(io::Error::last_os_error())
                        } else {
                            Ok(n as usize)
                        }
                    }) {
                        Ok(Ok(0)) => {
                            return Err(io::Error::new(io::ErrorKind::WriteZero, "output closed"));
                        }
                        Ok(Ok(n)) => bytes = &bytes[n..],
                        Ok(Err(e)) => return Err(e),
                        Err(_) => continue,
                    }
                }
                Ok(())
            }
        }
    }
}
pub struct Console {
    stdout: Mutex<Output>,
    stderr: Mutex<Output>,
    flags: (i32, i32, Option<i32>),
    log_level: LogLevel,
    stderr_terminal: bool,
    live: Option<LiveProgress>,
}

struct LiveProgress {
    progress: Option<Arc<Progress>>,
    remote: Arc<RemoteActivity>,
    display: Mutex<TerminalProgress>,
    shared_terminal: bool,
    paused: AtomicBool,
}

struct ProgressPause<'a>(Option<&'a AtomicBool>);
impl Drop for ProgressPause<'_> {
    fn drop(&mut self) {
        if let Some(paused) = self.0 {
            paused.store(false, Ordering::Release);
        }
    }
}

async fn clear_frame(display: &mut TerminalProgress, stderr: &mut Output) -> io::Result<()> {
    if display.drawn != 0 {
        stderr
            .write(format!("\x1b[{}F\x1b[J", display.drawn).as_bytes())
            .await?;
        display.drawn = 0;
    }
    Ok(())
}
fn output_error(error: io::Error) -> OperationError {
    OperationError::new(ErrorKind::Io, "cli-output", error.to_string())
}
impl Console {
    pub fn new(command: &str, log_level: LogLevel) -> Result<Self, OperationError> {
        // Capture both original flags before modifying either descriptor (2>&1
        // can share an open file description).
        let input_flags = unsafe { libc::fcntl(0, libc::F_GETFL) };
        let out = Descriptor::duplicate(1).map_err(output_error)?;
        let err = Descriptor::duplicate(2).map_err(output_error)?;
        let stderr_terminal = err.file.is_terminal();
        let flags = (
            out.flags,
            err.flags,
            (input_flags >= 0).then_some(input_flags),
        );
        let kind = match command {
            "cp" => Some(ProgressKind::Copy),
            "rm" => Some(ProgressKind::Remove),
            "mv" => Some(ProgressKind::Move),
            _ => None,
        };
        let live = (matches!(command, "cp" | "rm" | "mv" | "restore" | "reconcile")
            && stderr_terminal
            && log_level.allows(LogLevel::Info)
            && std::env::var_os("TERM").is_none_or(|term| term != "dumb"))
        .then(|| LiveProgress {
            progress: kind.map(|kind| Arc::new(Progress::new(kind, None))),
            remote: Arc::new(RemoteActivity::new(None)),
            display: Mutex::default(),
            shared_terminal: out.file.is_terminal()
                && out
                    .file
                    .metadata()
                    .ok()
                    .zip(err.file.metadata().ok())
                    .is_some_and(|(out, err)| out.rdev() == err.rdev()),
            paused: AtomicBool::new(false),
        });
        Ok(Self {
            stdout: Mutex::new(Output::new(out).map_err(output_error)?),
            stderr: Mutex::new(Output::new(err).map_err(output_error)?),
            flags,
            log_level,
            stderr_terminal,
            live,
        })
    }
    pub fn live_context(&self, cancel: &CancelContext) -> Option<CancelContext> {
        let live = self.live.as_ref()?;
        let cancel = cancel.clone().with_remote_activity(live.remote.clone());
        Some(match &live.progress {
            Some(progress) => cancel.with_progress(progress.clone()),
            None => cancel,
        })
    }
    pub async fn draw_progress(&self, final_frame: bool) -> Result<(), OperationError> {
        let Some(live) = &self.live else {
            return Ok(());
        };
        let mut display = live.display.lock().await;
        if live.paused.load(Ordering::Acquire) && !final_frame {
            return Ok(());
        }
        let snapshot = live.progress.as_deref().map(Progress::snapshot);
        let remote = live.remote.snapshot();
        let size = dimensions();
        if !final_frame && !display.needs_redraw(snapshot.as_ref(), remote.as_ref(), size) {
            return Ok(());
        }
        let mut stderr = self.stderr.lock().await;
        clear_frame(&mut display, &mut stderr)
            .await
            .map_err(output_error)?;
        let (archive, lines) = display.frame(snapshot, remote, size, final_frame);
        for row in archive {
            if live.shared_terminal && row.phase == FilePhase::Complete {
                self.stdout
                    .lock()
                    .await
                    .line(&row.receipt())
                    .await
                    .map_err(output_error)?;
            } else {
                stderr.line(&row.receipt()).await.map_err(output_error)?;
            }
        }
        if !lines.is_empty() {
            let mut block = lines.join("\n");
            block.push('\n');
            stderr.write(block.as_bytes()).await.map_err(output_error)?;
        }
        if !final_frame {
            display.drawn = lines.len();
        }
        Ok(())
    }

    async fn diagnostic_line(&self, text: &str) -> Result<(), OperationError> {
        if let Some(live) = &self.live {
            let mut display = live.display.lock().await;
            let mut stderr = self.stderr.lock().await;
            clear_frame(&mut display, &mut stderr)
                .await
                .map_err(output_error)?;
            stderr.line(text).await.map_err(output_error)
        } else {
            self.stderr
                .lock()
                .await
                .line(text)
                .await
                .map_err(output_error)
        }
    }

    fn pause_progress(&self) -> ProgressPause<'_> {
        let paused = self.live.as_ref().map(|live| &live.paused);
        if let Some(paused) = paused {
            paused.store(true, Ordering::Release);
        }
        ProgressPause(paused)
    }

    async fn refresh_progress(&self) {
        let _ = tokio::time::timeout(Duration::from_millis(100), self.draw_progress(false)).await;
    }
    pub fn restore_flags(&self) {
        unsafe {
            libc::fcntl(1, libc::F_SETFL, self.flags.0);
            libc::fcntl(2, libc::F_SETFL, self.flags.1);
            if let Some(flags) = self.flags.2 {
                libc::fcntl(0, libc::F_SETFL, flags);
            }
        }
    }
    pub async fn diagnostic(&self, text: &str) -> Result<(), OperationError> {
        self.log(LogLevel::Info, text).await
    }
    pub async fn result(&self, text: &str) -> Result<(), OperationError> {
        let _display = if let Some(live) = self.live.as_ref().filter(|live| live.shared_terminal) {
            let mut display = live.display.lock().await;
            let mut stderr = self.stderr.lock().await;
            clear_frame(&mut display, &mut stderr)
                .await
                .map_err(output_error)?;
            Some(display)
        } else {
            None
        };
        self.stdout
            .lock()
            .await
            .line(text)
            .await
            .map_err(output_error)
    }
    pub async fn raw(&self, text: &str) -> Result<(), OperationError> {
        self.stdout
            .lock()
            .await
            .write(text.as_bytes())
            .await
            .map_err(output_error)
    }
    pub async fn raw_stderr(&self, text: &str) -> Result<(), OperationError> {
        self.stderr
            .lock()
            .await
            .write(text.as_bytes())
            .await
            .map_err(output_error)
    }
    pub async fn log(&self, level: LogLevel, text: &str) -> Result<(), OperationError> {
        if !self.log_level.allows(level) {
            return Ok(());
        }
        self.diagnostic_line(text).await
    }
    pub async fn error(&self, error: &OperationError) {
        let message = format!(
            "error: {error}; outcome={:?}; source={:?}; destination={:?}; code={:?}; request_id={:?}; {}",
            error.outcome,
            error.context.source_uri,
            error.context.destination_uri,
            error.code,
            error.context.request_id,
            error.context.causes.join("; ")
        );
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            self.log(LogLevel::Error, &message),
        )
        .await;
    }
}
impl WarningSink for Console {
    fn warn<'a>(&'a self, warning: Warning) -> PortFuture<'a, ()> {
        Box::pin(async move {
            self.log(
                LogLevel::Warn,
                &format!(
                    "warning [{:?}] {}: {:?}: {}",
                    warning.category, warning.stage, warning.uri, warning.message
                ),
            )
            .await
        })
    }
}
async fn read_confirmation(
    cancel: &CancelContext,
    stage: &'static str,
) -> Result<Option<Vec<u8>>, OperationError> {
    let fd = Descriptor::duplicate(0).map_err(output_error)?;
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, fd.flags | libc::O_NONBLOCK) } < 0 {
        return Err(output_error(io::Error::last_os_error()));
    }
    let fd = unsafe { AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE) }
        .map_err(|e| output_error(e.into()))?;
    let mut answer = Vec::with_capacity(10);
    loop {
        let mut ready = tokio::select! {
            _=cancel.cancelled()=>{cancel.check(stage)?;unreachable!()},
            result=fd.readable()=>result.map_err(output_error)?,
        };
        match ready.try_io(|fd| {
            let mut byte = [0u8; 1];
            let n = unsafe { libc::read(fd.as_raw_fd(), byte.as_mut_ptr().cast(), 1) };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok((n, byte[0]))
            }
        }) {
            Ok(Ok((0, _))) => return Ok(None),
            Ok(Ok((_, b'\n' | b'\r'))) => return Ok(Some(answer)),
            Ok(Ok((_, byte))) => {
                // Consume exactly one complete line even when invalid,
                // keeping a bounded prefix instead of a growing input.
                if answer.len() < 10 {
                    answer.push(byte);
                }
            }
            Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
            Ok(Err(e)) => return Err(output_error(e)),
            Err(_) => continue,
        }
    }
}

impl OperationObserver for Console {
    fn copy_candidate<'a>(
        &'a self,
        source: &'a Location,
        destination: &'a Location,
        reason: CopyReason,
    ) -> PortFuture<'a, ()> {
        Box::pin(async move {
            let _pause = self.pause_progress();
            let reason = match reason {
                CopyReason::Same => "same file",
                CopyReason::MtimeUnavailable => "original modification time unavailable",
                CopyReason::ChecksumUnavailable => "comparable whole-file checksum unavailable",
            };
            self.diagnostic_line(&format!(
                "copy confirmation: {:?} -> {:?} ({reason})",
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
        Box::pin(async move {
            let _pause = self.pause_progress();
            let totals = format!("{} same, {} unknown", summary.same, summary.unknown);
            if !io::stdin().is_terminal() {
                return Err(OperationError::new(
                    ErrorKind::Io,
                    "cp-confirm",
                    format!(
                        "confirmation required ({totals}); use --on-same and --on-unknown to specify skip or overwrite for a non-interactive copy"
                    ),
                ));
            }
            self.diagnostic_line(&format!(
                "Copy confirmation ({totals}). Type overwrite or skip to apply to all listed files:"
            ))
            .await?;
            match read_confirmation(cancel, "cp-confirm").await?.as_deref() {
                Some(b"overwrite") => Ok(true),
                Some(b"skip") => Ok(false),
                _ => Err(OperationError::new(
                    ErrorKind::Io,
                    "cp-confirm",
                    "copy cancelled before transfer: expected overwrite or skip",
                )),
            }
        })
    }

    fn copy_skips(&self, skips: CopySkips) -> PortFuture<'_, ()> {
        Box::pin(async move {
            if skips.same != 0 || skips.unknown != 0 {
                self.diagnostic_line(&format!(
                    "copy skipped: {} same, {} unknown",
                    skips.same, skips.unknown
                ))
                .await?;
            }
            Ok(())
        })
    }

    fn ignored<'a>(&'a self, warning: Warning, direct: bool) -> PortFuture<'a, ()> {
        Box::pin(async move {
            self.log(
                if direct {
                    LogLevel::Warn
                } else {
                    LogLevel::Debug
                },
                &format!("ignored {:?}", warning.uri),
            )
            .await
        })
    }
    fn ignored_summary<'a>(&'a self, observed: u64) -> PortFuture<'a, ()> {
        Box::pin(async move {
            if observed > 0 {
                self.log(
                    LogLevel::Info,
                    &format!("ignore: {observed} observed exclusions"),
                )
                .await?;
            }
            Ok(())
        })
    }
    fn copied<'a>(&'a self, outcome: CopyOutcome) -> PortFuture<'a, ()> {
        Box::pin(async move {
            if !self.live.as_ref().is_some_and(|live| live.shared_terminal) {
                self.stdout
                    .lock()
                    .await
                    .line(&format!(
                        "copy {:?} -> {:?} ({} bytes)",
                        outcome.source.display(),
                        outcome.destination.display(),
                        outcome.bytes
                    ))
                    .await
                    .map_err(output_error)?;
            }
            self.refresh_progress().await;
            Ok(())
        })
    }
}

impl RestoreObserver for Console {
    fn ignored<'a>(&'a self, warning: Warning, direct: bool) -> PortFuture<'a, ()> {
        Box::pin(async move {
            self.log(
                if direct {
                    LogLevel::Warn
                } else {
                    LogLevel::Debug
                },
                &format!("ignored {:?}", warning.uri),
            )
            .await
        })
    }
    fn accepted<'a>(
        &'a self,
        location: Location,
        days: RestoreDays,
        tier: RestoreTier,
    ) -> PortFuture<'a, ()> {
        Box::pin(async move {
            self.result(&format!(
                "restore accepted {:?} days={} tier={tier:?}",
                location.display(),
                days.get()
            ))
            .await
        })
    }
    fn finished<'a>(&'a self, summary: RestoreSummary) -> PortFuture<'a, ()> {
        Box::pin(async move {
            if summary.ignored > 0 {
                self.log(
                    LogLevel::Info,
                    &format!("ignore: {} observed exclusions", summary.ignored),
                )
                .await?;
            }
            Ok(())
        })
    }
}

impl RemoveObserver for Console {
    fn ignored<'a>(&'a self, warning: Warning, direct: bool) -> PortFuture<'a, ()> {
        Box::pin(async move {
            self.log(
                if direct {
                    LogLevel::Warn
                } else {
                    LogLevel::Debug
                },
                &format!("ignored {:?}", warning.uri),
            )
            .await
        })
    }
    fn confirm<'a>(
        &'a self,
        root: Location,
        summary: ObjectPlanSummary,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, bool> {
        Box::pin(async move {
            let _pause = self.pause_progress();
            let prompt = format!(
                "remove {:?}: {} objects, {} bytes. Type yes to continue:",
                root.display(),
                summary.objects,
                summary
                    .total_bytes
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "unknown".into())
            );
            tokio::select! {
                _=cancel.cancelled()=>{cancel.check("rm-confirm")?;unreachable!()},
                result=self.diagnostic_line(&prompt)=>result?,
            }
            Ok(read_confirmation(cancel, "rm-confirm").await?.as_deref() == Some(b"yes"))
        })
    }
    fn removed<'a>(&'a self, location: Location) -> PortFuture<'a, ()> {
        Box::pin(async move {
            if !self.live.as_ref().is_some_and(|live| live.shared_terminal) {
                self.result(&format!("remove {:?}", location.display()))
                    .await?;
            }
            self.refresh_progress().await;
            Ok(())
        })
    }
    fn finished<'a>(&'a self, summary: RemoveSummary) -> PortFuture<'a, ()> {
        Box::pin(async move {
            if summary.ignored > 0 {
                self.log(
                    LogLevel::Info,
                    &format!("ignore: {} observed exclusions", summary.ignored),
                )
                .await?;
            }
            Ok(())
        })
    }
}

impl ReconcileObserver for Console {
    fn ignored<'a>(&'a self, warning: Warning, direct: bool) -> PortFuture<'a, ()> {
        Box::pin(async move {
            self.log(
                if direct {
                    LogLevel::Warn
                } else {
                    LogLevel::Debug
                },
                &format!("ignored {:?}: {}", warning.uri, warning.message),
            )
            .await
        })
    }
    fn progress<'a>(&'a self, current: Location, summary: ReconcileSummary) -> PortFuture<'a, ()> {
        Box::pin(async move {
            if self.stderr_terminal
                && self.log_level.allows(LogLevel::Info)
                && (summary.observed == 1 || summary.observed.is_multiple_of(1000))
            {
                self.diagnostic(&format!(
                    "reconcile: observed={}, ignored={}, current={:?}",
                    summary.observed,
                    summary.ignored,
                    current.display()
                ))
                .await?;
            }
            Ok(())
        })
    }
    fn finished<'a>(&'a self, summary: ReconcileSummary, _succeeded: bool) -> PortFuture<'a, ()> {
        Box::pin(async move {
            if summary.ignored > 0 {
                self.log(
                    LogLevel::Info,
                    &format!("ignore: {} observed exclusions", summary.ignored),
                )
                .await?;
            }
            Ok(())
        })
    }
}

pub(crate) async fn output_work<T>(
    future: impl std::future::Future<Output = Result<T, OperationError>>,
    cancel: &CancelContext,
) -> Result<T, OperationError> {
    tokio::pin!(future);
    tokio::select! {biased;
        result=&mut future=>result,
        _=cancel.cancelled()=>tokio::time::timeout_at(cancel.cleanup_deadline()-std::time::Duration::from_secs(3),&mut future).await.unwrap_or_else(|_|Err(OperationError::new(ErrorKind::Cancelled,"cli-output","output did not finish within cancellation budget"))),
    }
}
