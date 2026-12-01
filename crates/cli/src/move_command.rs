use crate::{
    PreparedMove,
    output::Console,
    run::{protected_index, warn_index},
};
use archive_domain::OperationError;
use archive_infra::{DiskObjects, ManagedIndex, S3Store};
use archive_sync::{CancelContext, MoveEngine, MoveSummary};

pub async fn execute(prepared: PreparedMove) -> u8 {
    let session =
        match crate::session::Session::start("mv", prepared.settings.log_level.value).await {
            Ok(session) => session,
            Err(_) => return 1,
        };
    let result = run(prepared, session.console.as_ref(), &session.cancel).await;
    session.finish(result).await
}

async fn run(
    mut prepared: PreparedMove,
    console: &Console,
    cancel: &CancelContext,
) -> Result<MoveSummary, OperationError> {
    #[cfg(feature = "test-fixtures")]
    let store = match prepared.test_endpoint.as_deref() {
        Some(endpoint) => S3Store::for_test_operation(endpoint, cancel)?,
        None => S3Store::from_env(cancel).await?,
    };
    #[cfg(not(feature = "test-fixtures"))]
    let store = S3Store::from_env(cancel).await?;
    let store = store.with_write_jobs(prepared.s3_write_jobs);
    prepared.request.protected = protected_index(&prepared.settings, &store);
    let location = &prepared.settings.index_location.value;
    let mut plan = DiskObjects::new().await?;
    let opened = ManagedIndex::open(&prepared.paths.home, location, &store, cancel).await;
    if let Ok(index) = &opened {
        for issue in index.issues() {
            warn_index(console, cancel, issue, location).await;
        }
    }
    let result = MoveEngine {
        loader: &store.loader(),
        remote: &store,
        index: opened
            .as_ref()
            .map(ManagedIndex::index)
            .map_err(Clone::clone),
    }
    .move_objects(&prepared.request, &mut plan, console, cancel)
    .await;
    if let Ok(index) = opened {
        for issue in index.finish(cancel).await {
            warn_index(console, cancel, &issue, location).await;
        }
    }
    result
}
