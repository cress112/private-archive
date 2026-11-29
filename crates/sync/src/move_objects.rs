use crate::*;
use archive_domain::*;
use archive_index::{IndexWrite, MetadataPatch};
use std::{path::PathBuf, time::Duration};

pub struct MoveRequest {
    pub source: Selection,
    pub destination: Location,
    pub cwd: PathBuf,
    pub ignore: Vec<String>,
    pub protected: Option<ObjectId>,
}

impl MoveRequest {
    pub fn validate(&self) -> Result<(), OperationError> {
        let (Location::Remote(source), Location::Remote(destination)) =
            (&self.source.root, &self.destination)
        else {
            return Err(error(ErrorKind::Input, "mv requires two remote URIs"));
        };
        if source.scheme != destination.scheme
            || source.namespace != destination.namespace
            || source.scheme != RemoteScheme::S3
        {
            return Err(error(
                ErrorKind::Input,
                "mv requires the same supported remote store",
            ));
        }
        if source.key.is_empty() {
            return Err(error(
                ErrorKind::Input,
                "mv requires an object or folder below the bucket",
            ));
        }
        if source.authority == destination.authority {
            match self.source.mode {
                SelectionMode::Exact if self.source.root == self.destination => {
                    return Err(error(
                        ErrorKind::Input,
                        "source and destination are the same object",
                    ));
                }
                SelectionMode::Descendants => {
                    let source = crate::selection::prefix(&source.key);
                    let destination = crate::selection::prefix(&destination.key);
                    if source.starts_with(&destination) || destination.starts_with(&source) {
                        return Err(error(
                            ErrorKind::Input,
                            "source and destination folders overlap",
                        ));
                    }
                }
                SelectionMode::Exact => {}
            }
        }
        Ok(())
    }
}

/// A move-specific adapter guards both ends of the remote mutation.
pub trait RemoteMove: Send + Sync {
    fn copy_new<'a>(
        &'a self,
        source: &'a ObjectMetadata,
        destination: &'a Location,
        warnings: &'a dyn WarningSink,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, SaveOutcome>;
    fn remove_original<'a>(
        &'a self,
        source: &'a ObjectMetadata,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, ()>;
}

pub trait MoveObserver: OperationObserver + RemoveObserver {}
impl<T: OperationObserver + RemoveObserver> MoveObserver for T {}

#[derive(Debug, Default, Clone, Copy)]
pub struct MoveSummary {
    pub copied: u64,
    pub removed: u64,
    pub bytes: u64,
    pub ignored: u64,
}

pub struct MoveEngine<'a> {
    pub loader: &'a dyn Loader,
    pub remote: &'a dyn RemoteMove,
    pub index: Result<&'a dyn IndexWrite, OperationError>,
}

fn error(kind: ErrorKind, message: impl Into<String>) -> OperationError {
    OperationError::new(kind, "mv", message)
}

impl MoveEngine<'_> {
    pub async fn move_objects(
        &self,
        request: &MoveRequest,
        plan: &mut dyn ObjectPlan,
        observer: &dyn MoveObserver,
        cancel: &CancelContext,
    ) -> Result<MoveSummary, OperationError> {
        let mut summary = MoveSummary::default();
        let result = self
            .run(request, plan, observer, cancel, &mut summary)
            .await;
        if result.is_err() {
            cancel.record_failure();
        }
        let cleanup = ancillary(
            cancel,
            Duration::from_secs(5),
            Duration::ZERO,
            plan.discard(),
        )
        .await;
        match result {
            Ok(()) => {
                cleanup.ok_or_else(|| error(ErrorKind::Io, "manifest cleanup timed out"))??;
                Ok(summary)
            }
            Err(mut error) => {
                error.context.causes.push(format!(
                    "copied={}, removed={}, ignored={}",
                    summary.copied, summary.removed, summary.ignored,
                ));
                Err(error)
            }
        }
    }

    async fn run(
        &self,
        request: &MoveRequest,
        plan: &mut dyn ObjectPlan,
        observer: &dyn MoveObserver,
        cancel: &CancelContext,
        summary: &mut MoveSummary,
    ) -> Result<(), OperationError> {
        request.validate()?;
        let layout = CopyLayout::new(
            request.source.clone(),
            request.destination.clone(),
            false,
            &request.cwd,
            &request.ignore,
        )?;
        self.preflight(request, &layout, plan, observer, cancel, summary)
            .await?;
        let targets = plan.seal(cancel).await?;
        cancel.plan_progress(targets.objects);
        if targets.objects == 0 {
            return Err(error(
                ErrorKind::NotFound,
                "no targets after selection and ignore",
            ));
        }
        let mut index = self.index.as_ref().ok().copied();
        if let Err(issue) = &self.index {
            index_warning(observer, &request.source.root, issue, cancel).await;
        }
        while let Some(entry) = plan.next(cancel).await? {
            cancel.check("mv-copy")?;
            let source = entry.metadata;
            let destination = planned_destination(&layout, &source)?;
            let file = cancel.file_progress(
                FileAction::Copy,
                &source.location,
                Some(&destination),
                source.size,
            );
            let transfer = cancel.clone().observe_transfer(&file);
            let saved = self
                .remote
                .copy_new(&source, &destination, observer, &transfer)
                .await?;
            summary.copied += 1;
            summary.bytes = summary.bytes.saturating_add(saved.bytes);
            let observed = saved.observed.ok_or_else(|| {
                error(
                    ErrorKind::Integrity,
                    "copy has no confirmed destination observation",
                )
                .at(&destination)
            })?;
            file.complete(Some(saved.bytes));
            if let Some(port) = index {
                let result = async { port.apply(MetadataPatch::full(*observed)?).await };
                observe_index(&mut index, observer, &destination, cancel, result).await;
            }
            ancillary(
                cancel,
                Duration::from_secs(5),
                Duration::from_secs(3),
                observer.copied(CopyOutcome {
                    source: source.location,
                    destination,
                    bytes: saved.bytes,
                    verification: saved.verification,
                }),
            )
            .await
            .ok_or_else(|| error(ErrorKind::Io, "result delivery timed out"))??;
        }
        plan.rewind(cancel).await?;
        while let Some(entry) = plan.next(cancel).await? {
            cancel.check("mv-delete")?;
            let source = entry.metadata;
            let Location::Remote(id) = &source.location else {
                return Err(error(
                    ErrorKind::Integrity,
                    "move manifest contains a local source",
                ));
            };
            let destination = planned_destination(&layout, &source)?;
            let file = cancel.file_progress(
                FileAction::FinishMove,
                &source.location,
                Some(&destination),
                source.size,
            );
            self.remote.remove_original(&source, cancel).await?;
            file.complete(source.size);
            summary.removed += 1;
            if let Some(port) = index {
                observe_index(
                    &mut index,
                    observer,
                    &source.location,
                    cancel,
                    port.remove(id),
                )
                .await;
            }
            ancillary(
                cancel,
                Duration::from_secs(5),
                Duration::from_secs(3),
                observer.removed(source.location),
            )
            .await
            .ok_or_else(|| error(ErrorKind::Io, "result delivery timed out"))??;
        }
        Ok(())
    }

    async fn preflight(
        &self,
        request: &MoveRequest,
        layout: &CopyLayout,
        plan: &mut dyn ObjectPlan,
        observer: &dyn MoveObserver,
        cancel: &CancelContext,
        summary: &mut MoveSummary,
    ) -> Result<(), OperationError> {
        let direct = request.source.mode == SelectionMode::Exact;
        let mut cursor = self
            .loader
            .enumerate(&request.source, layout.source_filter(), cancel)
            .await?;
        let mut conflict = None;
        while let Some(item) = cursor.next(cancel).await? {
            cancel.check("mv-preflight")?;
            let source = match item {
                EnumerationItem::Entry(source) if direct => *source,
                EnumerationItem::Entry(source) => {
                    self.loader.stat(&source.location, cancel).await?
                }
                EnumerationItem::Skipped(warning)
                    if warning.category == WarningCategory::Ignored =>
                {
                    summary.ignored += 1;
                    OperationObserver::ignored(observer, warning, direct).await?;
                    continue;
                }
                EnumerationItem::Skipped(_) => {
                    return Err(error(
                        ErrorKind::Integrity,
                        "store skipped a requested object",
                    ));
                }
            };
            let destination = match layout.resolve(&source.location, source.kind)? {
                Candidate::Copy(route) => route.destination(),
                Candidate::Skip(warning) => {
                    summary.ignored += 1;
                    OperationObserver::ignored(
                        observer,
                        warning,
                        request.source.mode == SelectionMode::Exact,
                    )
                    .await?;
                    continue;
                }
                Candidate::OutsideSelection => {
                    return Err(error(
                        ErrorKind::Integrity,
                        "store returned an object outside scope",
                    )
                    .at(&source.location));
                }
            };
            check_protected(&source.location, request.protected.as_ref())?;
            check_protected(&destination, request.protected.as_ref())?;
            if source.location == destination {
                return Err(error(
                    ErrorKind::Input,
                    "source and destination are the same object",
                )
                .at(&destination));
            }
            match self.loader.stat(&destination, cancel).await {
                Ok(_) => {
                    let uri = destination.display();
                    observer
                        .warn(Warning {
                            category: WarningCategory::Conflict,
                            stage: "mv-preflight",
                            uri: uri.clone(),
                            code: None,
                            message: "destination already exists".into(),
                        })
                        .await?;
                    conflict.get_or_insert_with(|| {
                        let mut error =
                            error(ErrorKind::Io, format!("destination already exists: {uri}"));
                        error.context.destination_uri = Some(uri);
                        error
                    });
                    continue;
                }
                Err(error) if error.kind == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            if source.size.is_none()
                || source.version_token.as_deref().is_none_or(str::is_empty)
                || source.version_token.as_deref() == Some("*")
            {
                return Err(error(
                    ErrorKind::Integrity,
                    "source has no size or usable version token",
                )
                .at(&source.location));
            }
            if matches!(
                source.restore_state,
                RestoreState::Archived | RestoreState::Restoring
            ) || matches!(source.restore_state, RestoreState::Restored { until: Some(until) } if until <= std::time::SystemTime::now())
            {
                return Err(error(
                    ErrorKind::Unavailable,
                    "restore the archived source before moving it",
                )
                .at(&source.location));
            }
            plan.append(
                0,
                PlannedObject {
                    metadata: source,
                    full_observation: true,
                },
                cancel,
            )
            .await?;
        }
        if let Some(conflict) = conflict {
            return Err(conflict);
        }
        Ok(())
    }
}

fn planned_destination(
    layout: &CopyLayout,
    source: &ObjectMetadata,
) -> Result<Location, OperationError> {
    match layout.resolve(&source.location, source.kind)? {
        Candidate::Copy(route) => Ok(route.destination()),
        Candidate::OutsideSelection | Candidate::Skip(_) => Err(error(
            ErrorKind::Integrity,
            "move manifest contains an excluded source",
        )
        .at(&source.location)),
    }
}

async fn observe_index(
    index: &mut Option<&dyn IndexWrite>,
    observer: &dyn MoveObserver,
    location: &Location,
    cancel: &CancelContext,
    action: impl Future<Output = Result<(), OperationError>>,
) {
    let result = ancillary(
        cancel,
        Duration::from_secs(3),
        Duration::from_secs(3),
        action,
    )
    .await
    .unwrap_or_else(|| Err(error(ErrorKind::Unavailable, "index update timed out")));
    if let Err(issue) = result {
        *index = None;
        index_warning(observer, location, &issue, cancel).await;
    }
}

async fn index_warning(
    observer: &dyn MoveObserver,
    location: &Location,
    issue: &OperationError,
    cancel: &CancelContext,
) {
    let _ = ancillary(
        cancel,
        Duration::from_millis(100),
        Duration::from_secs(3),
        observer.warn(Warning {
            category: WarningCategory::Index,
            stage: "mv-index",
            uri: location.display(),
            code: issue.code.clone(),
            message: format!("index disabled for this move: {issue}"),
        }),
    )
    .await;
}
