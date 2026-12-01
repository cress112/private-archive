use crate::*;
use archive_domain::*;
use archive_index::{IndexWrite, MetadataPatch};
use futures_util::{StreamExt, TryStreamExt, stream};
use std::{
    path::PathBuf,
    pin::pin,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio::{
    sync::{Mutex, mpsc},
    time::Instant,
};

pub type CopyJobs = Parallelism<2, 10>;
pub type CopyPreflightJobs = Parallelism<8, 32>;

pub struct CopyRequest {
    pub protected: Option<ObjectId>,
    pub source: Selection,
    pub destination: Location,
    pub cwd: PathBuf,
    pub ignore: Vec<String>,
    pub retry_count: u32,
    pub policy: CopyPolicy,
    pub jobs: CopyJobs,
    pub preflight_jobs: CopyPreflightJobs,
}

#[derive(Clone, Copy)]
struct TransferLimits {
    concurrency: usize,
    retry_count: u32,
    approve: bool,
    guard: bool,
}

struct FileRetries {
    limit: u32,
    used: u32,
    unknown: Option<OperationError>,
}

impl FileRetries {
    fn available(&self) -> bool {
        self.used < self.limit
    }

    async fn wait_for_next(
        &mut self,
        error: &OperationError,
        cancel: &CancelContext,
    ) -> Result<bool, OperationError> {
        if !self.available() || !error.context.retryable {
            return Ok(false);
        }
        let Some(until) = 1_u64
            .checked_shl(self.used)
            .and_then(|seconds| Instant::now().checked_add(Duration::from_secs(seconds)))
        else {
            return Ok(false);
        };
        if error.outcome == OperationState::Unknown {
            self.unknown = Some(error.clone());
        }
        self.used += 1;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => cancel.check("cp-retry").map(|()| false),
            _ = tokio::time::sleep_until(until) => Ok(true),
        }
    }

    fn finish_error(&self, mut error: OperationError) -> OperationError {
        if let Some(previous) = &self.unknown {
            error.outcome = OperationState::Unknown;
            error.context.causes.push(format!(
                "earlier attempt had an unknown outcome: {previous}"
            ));
        }
        error
    }
}
/// Frontends assemble these ports; this use case never resolves credentials or
/// imports a store SDK/database implementation.
pub struct CopyEngine<'a> {
    pub local_loader: &'a dyn Loader,
    pub local_saver: &'a dyn Saver,
    pub remote_loader: &'a dyn Loader,
    pub remote_saver: &'a dyn Saver,
    pub remote_copy: &'a dyn RemoteCopy,
    pub index: Result<&'a dyn IndexWrite, OperationError>,
}
struct Diagnostics<'a> {
    observer: &'a dyn OperationObserver,
    count: AtomicU64,
    ignored: AtomicU64,
    direct: bool,
    roots: [String; 2],
}
impl WarningSink for Diagnostics<'_> {
    fn warn<'a>(&'a self, warning: Warning) -> PortFuture<'a, ()> {
        Box::pin(async move {
            self.count.fetch_add(1, Ordering::Relaxed);
            if warning.category == WarningCategory::Ignored {
                self.ignored.fetch_add(1, Ordering::Relaxed);
                let direct = self.direct || self.roots.contains(&warning.uri);
                let _ = self.observer.ignored(warning, direct).await;
            } else {
                let _ = self.observer.warn(warning).await;
            }
            Ok(())
        })
    }
}
struct AttachedIndex<'a> {
    port: Option<&'a dyn IndexWrite>,
}
impl AttachedIndex<'_> {
    async fn failed(
        &mut self,
        error: OperationError,
        location: &Location,
        warnings: &dyn WarningSink,
        cancel: &CancelContext,
    ) {
        self.port = None;
        let _ = ancillary(
            cancel,
            Duration::from_secs(2),
            Duration::from_secs(3),
            warnings.warn(Warning {
                category: WarningCategory::Index,
                stage: "cp-index",
                uri: location.display(),
                code: error.code.clone(),
                message: format!("index disabled for this copy: {error}"),
            }),
        )
        .await;
    }
    async fn observed(
        &mut self,
        meta: ObjectMetadata,
        warnings: &dyn WarningSink,
        cancel: &CancelContext,
    ) {
        if !matches!(meta.location, Location::Remote(_)) {
            return;
        }
        let location = meta.location.clone();
        if let Some(port) = self.port {
            let result = async { port.apply(MetadataPatch::full(meta)?).await };
            let result = ancillary(
                cancel,
                Duration::from_secs(3),
                Duration::from_secs(3),
                result,
            )
            .await
            .unwrap_or_else(|| {
                Err(OperationError::new(
                    ErrorKind::Unavailable,
                    "cp-index",
                    "index request exceeded three seconds",
                ))
            });
            if let Err(e) = result {
                self.failed(e, &location, warnings, cancel).await;
            }
        }
    }
    async fn missing(
        &mut self,
        location: &Location,
        warnings: &dyn WarningSink,
        cancel: &CancelContext,
    ) {
        if let (Some(port), Location::Remote(id)) = (self.port, location) {
            let result = ancillary(
                cancel,
                Duration::from_secs(3),
                Duration::from_secs(3),
                port.remove(id),
            )
            .await
            .unwrap_or_else(|| {
                Err(OperationError::new(
                    ErrorKind::Unavailable,
                    "cp-index",
                    "index request exceeded three seconds",
                ))
            });
            if let Err(e) = result {
                self.failed(e, location, warnings, cancel).await;
            }
        }
    }
}
impl CopyEngine<'_> {
    fn loader(&self, location: &Location) -> &dyn Loader {
        match location {
            Location::Local(_) => self.local_loader,
            Location::Remote(_) => self.remote_loader,
        }
    }
    fn saver(&self, location: &Location) -> &dyn Saver {
        match location {
            Location::Local(_) => self.local_saver,
            Location::Remote(_) => self.remote_saver,
        }
    }
    pub async fn copy(
        &self,
        request: &CopyRequest,
        plan: &mut dyn PlanStore,
        observer: &dyn OperationObserver,
        cancel: &CancelContext,
    ) -> Result<CopySummary, OperationError> {
        self.copy_many(std::slice::from_ref(request), plan, observer, cancel)
            .await
    }

    pub async fn copy_many(
        &self,
        requests: &[CopyRequest],
        plan: &mut dyn PlanStore,
        observer: &dyn OperationObserver,
        cancel: &CancelContext,
    ) -> Result<CopySummary, OperationError> {
        let Some(request) = requests.first() else {
            return Err(OperationError::new(
                ErrorKind::Input,
                "cp-plan",
                "copy sources are required",
            ));
        };
        let diagnostics = Diagnostics {
            observer,
            count: AtomicU64::new(0),
            ignored: AtomicU64::new(0),
            direct: requests.len() == 1 && request.source.mode == SelectionMode::Exact,
            roots: [request.source.root.display(), request.destination.display()],
        };
        let mut index = AttachedIndex {
            port: self.index.as_ref().ok().copied(),
        };
        if let Err(error) = &self.index {
            index
                .failed(error.clone(), &request.source.root, &diagnostics, cancel)
                .await;
        }
        let index = Mutex::new(index);
        let mut result = self
            .execute(requests, plan, observer, &diagnostics, &index, cancel)
            .await;
        // The manifest is operation-local. Its removal never rolls back results.
        if result.is_err() {
            cancel.record_failure();
        }
        let ignored = diagnostics.ignored.load(Ordering::Relaxed);
        let _ = ancillary(
            cancel,
            Duration::from_millis(100),
            Duration::from_secs(3),
            observer.ignored_summary(ignored),
        )
        .await;
        let deadline = cancel
            .cleanup_deadline()
            .min(Instant::now() + Duration::from_secs(5));
        plan.set_cleanup_deadline(deadline);
        let cleanup = tokio::time::timeout_at(deadline, plan.discard()).await;
        if !matches!(cleanup, Ok(Ok(()))) {
            let message = match cleanup {
                Ok(Err(e)) => e.to_string(),
                _ => "manifest cleanup exceeded five seconds".into(),
            };
            if let Err(error) = &mut result {
                error
                    .context
                    .causes
                    .push(format!("manifest cleanup: {message}"));
            }
            let _ = ancillary(
                cancel,
                Duration::from_millis(100),
                Duration::ZERO,
                diagnostics.warn(Warning {
                    category: WarningCategory::Cleanup,
                    stage: "cp-manifest",
                    uri: request.source.root.display(),
                    code: None,
                    message,
                }),
            )
            .await;
        }
        result.map(|mut summary| {
            summary.warnings = diagnostics.count.load(Ordering::Relaxed);
            summary.ignored = ignored;
            summary
        })
    }
    async fn execute(
        &self,
        requests: &[CopyRequest],
        plan: &mut dyn PlanStore,
        observer: &dyn OperationObserver,
        warnings: &dyn WarningSink,
        index: &Mutex<AttachedIndex<'_>>,
        cancel: &CancelContext,
    ) -> Result<CopySummary, OperationError> {
        cancel.check("cp-plan")?;
        let mut serial = false;
        let mut total = 0;
        let mut transfers = 0;
        let mut confirmation = CopyConfirmation::default();
        let mut skips = CopySkips::default();
        let first = &requests[0];
        for request in requests {
            if request.policy != first.policy
                || request.retry_count != first.retry_count
                || request.jobs != first.jobs
                || request.preflight_jobs != first.preflight_jobs
            {
                return Err(OperationError::new(
                    ErrorKind::Input,
                    "cp-plan",
                    "batch copies must share copy policy, retry and concurrency settings",
                ));
            }
            let destination_is_directory = if matches!(request.destination, Location::Local(_))
                && request.source.mode == SelectionMode::Exact
            {
                matches!(self.local_saver.probe(&request.destination, cancel).await?,
                    DestinationObservation::Existing(meta) if meta.kind == EntryKind::Directory)
            } else {
                false
            };
            let layout = CopyLayout::new(
                request.source.clone(),
                request.destination.clone(),
                destination_is_directory,
                &request.cwd,
                &request.ignore,
            )?;
            // Preserve enumeration order if a destination can overwrite a source.
            serial |= layout.overlapping_s3_prefixes();
            let entries = self
                .prepare_plan(request, &layout, plan, index, warnings, cancel)
                .await?;
            total += entries.total;
            transfers += entries.transfers;
            confirmation.same += entries.confirmation.same;
            confirmation.unknown += entries.confirmation.unknown;
            skips.same += entries.skips.same;
            skips.unknown += entries.skips.unknown;
        }
        if total == 0 {
            cancel.plan_progress(total);
            return Err(OperationError::new(
                ErrorKind::NotFound,
                "cp-plan",
                "no targets after selection and ignore; copy could not be performed",
            ));
        }
        plan.seal(cancel).await?;
        let waiting = confirmation.same + confirmation.unknown;
        let mut approve = false;
        if waiting != 0 {
            let mut unavailable = None;
            while let Some(entry) = plan.next(cancel).await? {
                if let CopyDisposition::Confirm(reason) = entry.disposition {
                    preflight_output(
                        cancel,
                        observer.copy_candidate(
                            &entry.route.source(),
                            &entry.route.destination(),
                            reason,
                        ),
                    )
                    .await?;
                    if unavailable.is_none() {
                        unavailable = transfer_available(&entry.source_metadata).err();
                    }
                }
            }
            cancel.check("cp-confirm")?;
            approve = preflight_output(cancel, observer.confirm_copy(confirmation, cancel)).await?;
            cancel.check("cp-confirm")?;
            if approve {
                if let Some(error) = unavailable {
                    return Err(error);
                }
                transfers += waiting;
            } else {
                skips.same += confirmation.same;
                skips.unknown += confirmation.unknown;
            }
            plan.rewind().await?;
        }
        preflight_output(cancel, observer.copy_skips(skips)).await?;
        cancel.plan_progress(transfers);
        if transfers == 0 {
            return Ok(CopySummary {
                skips,
                ..CopySummary::default()
            });
        }
        let limits = TransferLimits {
            concurrency: if serial { 1 } else { first.jobs.get() },
            retry_count: first.retry_count,
            approve,
            guard: !first.policy.unconditional(),
        };
        self.transfer_plan(plan, observer, warnings, index, cancel, limits)
            .await
            .map(|mut summary| {
                summary.skips = skips;
                summary
            })
    }

    async fn prepare_plan(
        &self,
        request: &CopyRequest,
        layout: &CopyLayout,
        plan: &mut dyn PlanStore,
        index: &Mutex<AttachedIndex<'_>>,
        warnings: &dyn WarningSink,
        cancel: &CancelContext,
    ) -> Result<PreparedCounts, OperationError> {
        // Exact S3 sources have no list phase. Resolve their key directly so
        // the source HEAD participates in that file's retry budget.
        let exact_s3 = layout.source.mode == SelectionMode::Exact
            && matches!(layout.source.root, Location::Remote(_));
        let cursor = if exact_s3 {
            None
        } else {
            Some(
                self.loader(&layout.source.root)
                    .enumerate(&layout.source, layout.source_filter(), cancel)
                    .await?,
            )
        };
        let routes = stream::try_unfold(
            (cursor, exact_s3.then_some(&layout.source.root)),
            |(mut cursor, mut exact)| async move {
                loop {
                    cancel.check("cp-plan")?;
                    let candidate = if let Some(source) = exact.take() {
                        layout.resolve(source, EntryKind::File)?
                    } else if let Some(cursor) = cursor.as_mut() {
                        match cursor.next(cancel).await? {
                            None => return Ok(None),
                            Some(EnumerationItem::Skipped(warning)) => Candidate::Skip(warning),
                            Some(EnumerationItem::Entry(meta)) => {
                                layout.resolve(&meta.location, meta.kind)?
                            }
                        }
                    } else {
                        return Ok(None);
                    };
                    let warning = match candidate {
                        Candidate::Copy(route) => return Ok(Some((route, (cursor, exact)))),
                        Candidate::Skip(warning) => warning,
                        Candidate::OutsideSelection => continue,
                    };
                    let _ = ancillary(
                        cancel,
                        Duration::from_millis(100),
                        Duration::from_secs(3),
                        warnings.warn(warning),
                    )
                    .await;
                }
            },
        );
        // Leave one completed item between the observers and the disk writer.
        // The observer can refill its request window while SQLite writes.
        let (sender, mut receiver) = mpsc::channel::<ResolvedCopy>(1);
        let observe = async {
            let mut entries = pin!(
                routes
                    .map_ok(|route| self.probe_route(route, request, cancel))
                    .try_buffer_unordered(if layout.overlapping_s3_prefixes() {
                        1
                    } else {
                        request.preflight_jobs.get()
                    })
            );
            while let Some(entry) = entries.try_next().await? {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return cancel.check("cp-plan"),
                    result = sender.send(entry) => result.expect("plan writer is running"),
                }
            }
            drop(sender);
            Ok::<(), OperationError>(())
        };
        let write_plan = async {
            let mut entries = PreparedCounts::default();
            while let Some(entry) = receiver.recv().await {
                if matches!(entry.source_metadata.location, Location::Remote(_)) {
                    index
                        .lock()
                        .await
                        .observed(entry.source_metadata.clone(), warnings, cancel)
                        .await;
                }
                match &entry.destination_observation {
                    DestinationObservation::Existing(meta) => {
                        index
                            .lock()
                            .await
                            .observed(*meta.clone(), warnings, cancel)
                            .await;
                    }
                    DestinationObservation::Missing => {
                        index
                            .lock()
                            .await
                            .missing(&entry.route.destination(), warnings, cancel)
                            .await;
                    }
                }
                entries.record(entry.disposition);
                plan.append(entry, cancel).await?;
            }
            Ok::<_, OperationError>(entries)
        };
        let ((), entries) = tokio::try_join!(observe, write_plan)?;
        Ok(entries)
    }

    async fn probe_route(
        &self,
        route: CopyRoute,
        request: &CopyRequest,
        cancel: &CancelContext,
    ) -> Result<ResolvedCopy, OperationError> {
        let source = route.source();
        let destination = route.destination();
        check_protected(&source, request.protected.as_ref())
            .and_then(|_| check_protected(&destination, request.protected.as_ref()))
            .map_err(|e| route_error(e, &source, &destination))?;
        let mut retries = FileRetries {
            limit: request.retry_count,
            used: 0,
            unknown: None,
        };
        loop {
            match self
                .probe_file(&source, &destination, request.policy, cancel)
                .await
            {
                Ok((source_metadata, destination_observation, disposition)) => {
                    return Ok(ResolvedCopy {
                        route,
                        source_metadata,
                        destination_observation,
                        retries_used: retries.used,
                        disposition,
                    });
                }
                Err(error) => {
                    if !retries.wait_for_next(&error, cancel).await? {
                        return Err(route_error(error, &source, &destination));
                    }
                }
            }
        }
    }

    async fn probe_file(
        &self,
        source: &Location,
        destination: &Location,
        policy: CopyPolicy,
        cancel: &CancelContext,
    ) -> Result<(ObjectMetadata, DestinationObservation, CopyDisposition), OperationError> {
        let metadata = self.loader(source).stat(source, cancel).await?;
        if metadata.kind != EntryKind::File || metadata.size.is_none() {
            return Err(OperationError::new(
                ErrorKind::Unsupported,
                "cp-plan",
                "source is not an ordinary file with a known size",
            )
            .at(source));
        }
        let observation = self.saver(destination).probe(destination, cancel).await?;
        if let DestinationObservation::Existing(meta) = &observation
            && meta.kind != EntryKind::File
        {
            return Err(OperationError::new(
                ErrorKind::Unsupported,
                "cp-plan",
                "resolved destination is not an ordinary file",
            )
            .at(destination));
        }
        let disposition = self
            .disposition(policy, &metadata, &observation, cancel)
            .await?;
        if disposition == CopyDisposition::Transfer {
            transfer_available(&metadata)?;
        }
        Ok((metadata, observation, disposition))
    }

    async fn transfer_plan(
        &self,
        plan: &mut dyn PlanStore,
        observer: &dyn OperationObserver,
        warnings: &dyn WarningSink,
        index: &Mutex<AttachedIndex<'_>>,
        cancel: &CancelContext,
        limits: TransferLimits,
    ) -> Result<CopySummary, OperationError> {
        let work = &cancel.stop_copy_on_failure();
        let entries = stream::try_unfold(plan, |plan| async move {
            work.check("cp-transfer")?;
            while let Some(entry) = plan.next(work).await? {
                match entry.disposition {
                    CopyDisposition::Transfer => return Ok(Some((entry, plan))),
                    CopyDisposition::Confirm(_) if limits.approve => {
                        return Ok(Some((entry, plan)));
                    }
                    CopyDisposition::Skip(_) | CopyDisposition::Confirm(_) => {}
                }
            }
            Ok(None)
        });
        let mut transfers = pin!(
            entries
                .map(|entry| async move {
                    let result = match entry {
                        Ok(entry) => {
                            self.transfer_file(entry, observer, warnings, index, work, limits)
                                .await
                        }
                        Err(error) => Err(error),
                    };
                    if let Err(error) = &result {
                        work.record_error(error);
                    }
                    result
                })
                .buffer_unordered(limits.concurrency)
        );
        let mut summary = CopySummary::default();
        let mut additional_unknown = Vec::new();
        // Keep polling active transfers after a failure so adapters can settle
        // issued requests, clean up multipart state and report committed files.
        while let Some(result) = transfers.next().await {
            match result {
                Ok(bytes) => {
                    let totals = summary
                        .files
                        .checked_add(1)
                        .zip(summary.bytes.checked_add(bytes));
                    if let Some((files, bytes)) = totals {
                        summary.files = files;
                        summary.bytes = bytes;
                    } else {
                        work.record_error(&OperationError::new(
                            ErrorKind::Unsupported,
                            "cp-summary",
                            "copy counters overflowed",
                        ));
                    }
                }
                Err(error) if error.outcome == OperationState::Unknown => {
                    additional_unknown.push(error);
                }
                Err(_) => {}
            }
        }
        if let Some(mut error) = work.copy_failure() {
            for unknown in additional_unknown {
                if unknown.context.destination_uri == error.context.destination_uri {
                    if error.outcome != OperationState::Unknown {
                        error.outcome = OperationState::Unknown;
                        error.context.causes.extend(unknown.context.causes);
                    }
                } else {
                    let uri = unknown
                        .context
                        .destination_uri
                        .as_deref()
                        .unwrap_or("unknown destination");
                    error
                        .context
                        .causes
                        .push(format!("{uri}: outcome=Unknown: {unknown}"));
                }
            }
            return Err(error);
        }
        cancel.check("cp-transfer")?;
        Ok(summary)
    }

    async fn transfer_file(
        &self,
        entry: ResolvedCopy,
        observer: &dyn OperationObserver,
        warnings: &dyn WarningSink,
        index: &Mutex<AttachedIndex<'_>>,
        work: &CancelContext,
        limits: TransferLimits,
    ) -> Result<u64, OperationError> {
        let source = entry.route.source();
        let destination = entry.route.destination();
        let cancel = &work.for_copy_route(&source, &destination);
        cancel.check("cp-transfer")?;
        let file = cancel.file_progress(
            FileAction::Copy,
            &source,
            Some(&destination),
            entry.source_metadata.size,
        );
        let mut retries = FileRetries {
            limit: limits.retry_count,
            used: entry.retries_used,
            unknown: None,
        };
        let saved = loop {
            let attempt = if retries.available() {
                cancel.for_retry_attempt()
            } else {
                cancel.clone()
            }
            .observe_transfer(&file);
            match self
                .transfer_body(
                    &entry,
                    &source,
                    &destination,
                    index,
                    warnings,
                    &attempt,
                    limits.guard,
                )
                .await
            {
                Ok(saved) => break saved,
                Err(error) => {
                    if error.context.retryable && retries.available() {
                        attempt.retrying_transfer();
                    }
                    let error = match retries.wait_for_next(&error, cancel).await {
                        Ok(true) => continue,
                        Ok(false) => error,
                        Err(interrupted) => interrupted,
                    };
                    return Err(route_error(
                        retries.finish_error(error),
                        &source,
                        &destination,
                    ));
                }
            }
        };

        file.complete(Some(saved.bytes));
        // Read back a confirmed write independently of the file stop signal.
        // Index operations are serialized, and the network read holds no lock.
        let observe_destination =
            matches!(destination, Location::Remote(_)) && index.lock().await.port.is_some();
        if observe_destination {
            if let Some(observed) = saved.observed {
                index
                    .lock()
                    .await
                    .observed(*observed, warnings, cancel)
                    .await;
            } else {
                let bounded = CancelContext::new().with_deadline(
                    cancel.ancillary_deadline(Duration::from_secs(3), Duration::from_secs(3)),
                );
                let observation = self.remote_loader.stat(&destination, &bounded).await;
                let mut index = index.lock().await;
                match observation {
                    Ok(meta) => index.observed(meta, warnings, cancel).await,
                    Err(error) if index.port.is_some() => {
                        index.failed(error, &destination, warnings, cancel).await;
                    }
                    Err(_) => {}
                }
            }
        }

        let outcome = CopyOutcome {
            source,
            destination,
            bytes: saved.bytes,
            verification: saved.verification,
        };
        ancillary(
            cancel,
            Duration::from_secs(5),
            Duration::from_secs(3),
            observer.copied(outcome),
        )
        .await
        .ok_or_else(|| {
            OperationError::new(
                if cancel.is_cancelled() {
                    ErrorKind::Cancelled
                } else {
                    ErrorKind::Io
                },
                "cp-observer",
                "result delivery exceeded five seconds",
            )
        })??;
        Ok(saved.bytes)
    }

    async fn transfer_body(
        &self,
        entry: &ResolvedCopy,
        source: &Location,
        destination: &Location,
        index: &Mutex<AttachedIndex<'_>>,
        warnings: &dyn WarningSink,
        cancel: &CancelContext,
        guard: bool,
    ) -> Result<SaveOutcome, OperationError> {
        cancel.check("cp-transfer")?;
        let expected_destination = guard.then_some(&entry.destination_observation);
        if matches!(entry.route, CopyRoute::Remote { .. }) {
            return self
                .remote_copy
                .copy_checked(
                    &entry.source_metadata,
                    destination,
                    expected_destination,
                    warnings,
                    cancel,
                )
                .await;
        }
        let mut opened = self.loader(source).open(source, cancel).await?;
        if guard && !same_copy_revision(&entry.source_metadata, &opened.metadata) {
            return Err(OperationError::new(
                ErrorKind::Io,
                "cp-transfer",
                "source changed after preflight",
            )
            .at(source));
        }
        if matches!(source, Location::Remote(_)) {
            index
                .lock()
                .await
                .observed(opened.metadata.clone(), warnings, cancel)
                .await;
        }
        let mut session = self
            .saver(destination)
            .begin_checked(destination, &opened.metadata, expected_destination, cancel)
            .await?;
        stream_to_session(&mut opened.body, session.as_mut(), warnings, cancel).await
    }
}

async fn preflight_output<T>(
    cancel: &CancelContext,
    output: PortFuture<'_, T>,
) -> Result<T, OperationError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            cancel.check("cp-confirm")?;
            unreachable!("cancellation is active");
        }
        result = output => result,
    }
}

#[derive(Default)]
struct PreparedCounts {
    total: u64,
    transfers: u64,
    skips: CopySkips,
    confirmation: CopyConfirmation,
}

impl PreparedCounts {
    fn record(&mut self, disposition: CopyDisposition) {
        self.total += 1;
        match disposition {
            CopyDisposition::Transfer => self.transfers += 1,
            CopyDisposition::Skip(CopyReason::Same) => self.skips.same += 1,
            CopyDisposition::Skip(_) => self.skips.unknown += 1,
            CopyDisposition::Confirm(CopyReason::Same) => self.confirmation.same += 1,
            CopyDisposition::Confirm(_) => self.confirmation.unknown += 1,
        }
    }
}

fn transfer_available(metadata: &ObjectMetadata) -> Result<(), OperationError> {
    if matches!(
        metadata.restore_state,
        RestoreState::Archived | RestoreState::Restoring
    ) {
        return Err(OperationError::new(
            ErrorKind::Unavailable,
            "cp-plan",
            "source is archived or restoring",
        )
        .at(&metadata.location));
    }
    Ok(())
}

fn route_error(
    mut error: OperationError,
    source: &Location,
    destination: &Location,
) -> OperationError {
    error.context.source_uri = Some(source.display());
    error.context.destination_uri = Some(destination.display());
    error
}
