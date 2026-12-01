//! Explicit remote operations composed from the same adapters as the CLI.
use crate::{GuiArgs, PreparedGui, browser::input, reconcile};
use archive_domain::*;
use archive_infra::{DiskObjects, DiskPlan, LocalLoader, LocalSaver, ManagedIndex, S3Store};
use archive_sync::*;
use std::{num::NonZeroU32, time::Duration};

pub enum Request {
    Copy(CopyRequest),
    CopyBatch(Vec<CopyRequest>),
    Remove(RemoveRequest),
    RemoveBatch(RemoveRequest, Vec<Selection>),
    Restore(RestoreRequest),
    Move(MoveRequest),
    Reconcile(reconcile::Target, Option<NonZeroU32>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Copy,
    Remove,
    Restore,
    Move,
    Reconcile,
}

impl Request {
    pub fn kind(&self) -> Kind {
        match self {
            Self::Copy(_) | Self::CopyBatch(_) => Kind::Copy,
            Self::Remove(_) | Self::RemoveBatch(..) => Kind::Remove,
            Self::Restore(_) => Kind::Restore,
            Self::Move(_) => Kind::Move,
            Self::Reconcile(..) => Kind::Reconcile,
        }
    }

    pub(crate) fn subject(&self) -> String {
        match self {
            Self::Copy(request) => format!(
                "{} → {}",
                request.source.root.display(),
                request.destination.display()
            ),
            Self::CopyBatch(requests) => requests.first().map_or_else(String::new, |request| {
                batch_subject(
                    format!(
                        "{} → {}",
                        request.source.root.display(),
                        request.destination.display()
                    ),
                    requests.len() - 1,
                )
            }),
            Self::Remove(request) => request.selection.root.display(),
            Self::RemoveBatch(request, additional) => {
                batch_subject(request.selection.root.display(), additional.len())
            }
            Self::Restore(request) => match request.selections.as_slice() {
                [selection] => selection.root.display(),
                [first, remaining @ ..] => {
                    format!("{} ほか{}件", first.root.display(), remaining.len())
                }
                [] => String::new(),
            },
            Self::Reconcile(reconcile::Target::Direct(request), _) => {
                request.selection.root.display()
            }
            Self::Reconcile(reconcile::Target::Selected(entry), _) => entry.uri(),
            Self::Reconcile(..) => "既知のバケット".into(),
            Self::Move(request) => format!(
                "{} → {}",
                request.source.root.display(),
                request.destination.display()
            ),
        }
    }
}

fn batch_subject(first: String, remaining: usize) -> String {
    if remaining == 0 {
        first
    } else {
        format!("{first} ほか {remaining} 件")
    }
}

impl Request {
    fn copies(&self) -> &[CopyRequest] {
        match self {
            Self::Copy(request) => std::slice::from_ref(request),
            Self::CopyBatch(requests) => requests,
            Self::Remove(_)
            | Self::RemoveBatch(..)
            | Self::Restore(_)
            | Self::Move(_)
            | Self::Reconcile(..) => &[],
        }
    }
}

#[derive(Debug)]
pub enum Summary {
    Copy(CopySummary),
    Remove(RemoveSummary),
    Restore(RestoreSummary),
    Move(MoveSummary),
    Reconcile(ReconcileSummary),
}

pub trait Observer: MoveObserver + RestoreObserver + ReconcileObserver {}
impl<T: MoveObserver + RestoreObserver + ReconcileObserver> Observer for T {}

pub(crate) async fn store(
    args: &GuiArgs,
    prepared: &PreparedGui,
    cancel: &CancelContext,
) -> Result<S3Store, OperationError> {
    cancel.check("gui-operation")?;
    #[cfg(feature = "test-fixtures")]
    let store = match &args.test_endpoint {
        Some(endpoint) => S3Store::for_test_operation(endpoint, cancel)?,
        None => S3Store::from_env(cancel).await?,
    };
    #[cfg(not(feature = "test-fixtures"))]
    let store = {
        let _ = args;
        S3Store::from_env(cancel).await?
    };
    if store.namespace() != prepared.namespace {
        return Err(input("操作対象は現在の接続先の記録ではありません"));
    }
    Ok(store.with_write_jobs(prepared.s3_write_jobs))
}

pub async fn execute(
    args: &GuiArgs,
    prepared: &PreparedGui,
    request: Request,
    observer: &dyn Observer,
    cancel: &CancelContext,
) -> Result<Summary, OperationError> {
    cancel.check("gui-operation")?;
    if let Request::Reconcile(target, depth) = request {
        return reconcile::execute(args, prepared, target, depth, observer, cancel)
            .await
            .map(Summary::Reconcile);
    }
    for copy in request.copies() {
        if matches!(copy.source.root, Location::Local(_)) {
            LocalLoader.stat(&copy.source.root, cancel).await?;
        }
    }
    let store = store(args, prepared, cancel).await?;
    let index_location = &prepared.settings.index_location.value;
    let opened = ManagedIndex::open(&prepared.paths.home, index_location, &store, cancel).await;
    if let Ok(index) = &opened {
        for issue in index.issues() {
            warn_index(observer, index_location, issue, cancel).await;
        }
    }
    let index = opened
        .as_ref()
        .map(ManagedIndex::index)
        .map_err(Clone::clone);
    let loader = store.loader();
    let result = async {
        match request {
            request @ (Request::Copy(_) | Request::CopyBatch(_)) => {
                let mut plan = DiskPlan::new().await?;
                let class = prepared.settings.data_class.value;
                CopyEngine {
                    local_loader: &LocalLoader,
                    local_saver: &LocalSaver,
                    remote_loader: &loader,
                    remote_saver: &store.saver(class),
                    remote_copy: &store.copier(class),
                    index,
                }
                .copy_many(request.copies(), &mut plan, observer, cancel)
                .await
                .map(Summary::Copy)
            }
            request @ (Request::Remove(_) | Request::RemoveBatch(..)) => {
                let (mut request, additional) = match request {
                    Request::Remove(request) => (request, Vec::new()),
                    Request::RemoveBatch(request, additional) => (request, additional),
                    _ => unreachable!(),
                };
                request.auto_approve = false;
                let mut plan = DiskObjects::new().await?;
                RemoveEngine {
                    loader: &loader,
                    remote: &store.remover(),
                    index,
                }
                .remove_many(&request, &additional, &mut plan, observer, cancel)
                .await
                .map(Summary::Remove)
            }
            Request::Restore(request) => {
                let mut plan = DiskObjects::new().await?;
                RestoreEngine {
                    loader: &loader,
                    remote: &store.restorer(),
                    index,
                }
                .restore(&request, &mut plan, observer, cancel)
                .await
                .map(Summary::Restore)
            }
            Request::Move(request) => {
                let mut plan = DiskObjects::new().await?;
                MoveEngine {
                    loader: &loader,
                    remote: &store,
                    index,
                }
                .move_objects(&request, &mut plan, observer, cancel)
                .await
                .map(Summary::Move)
            }
            Request::Reconcile(..) => unreachable!(),
        }
    }
    .await;
    if result.is_err() {
        cancel.record_failure();
    }
    if let Ok(index) = opened {
        for issue in index.finish(cancel).await {
            warn_index(observer, index_location, &issue, cancel).await;
        }
    }
    result
}

async fn warn_index(
    observer: &dyn Observer,
    location: &Location,
    issue: &OperationError,
    cancel: &CancelContext,
) {
    let _ = ancillary(
        cancel,
        Duration::from_millis(100),
        Duration::ZERO,
        observer.warn(Warning {
            category: WarningCategory::Index,
            stage: issue.stage,
            uri: location.display(),
            code: issue.code.clone(),
            message: format!(
                "{issue} {:?} {}",
                issue.outcome,
                issue.context.causes.join(" · ")
            ),
        }),
    )
    .await;
}
