use archive_domain::{ErrorKind, OperationError};
use archive_sync::CancelContext;
use aws_sdk_s3::config::{Credentials, ProvideCredentials, SharedCredentialsProvider};
use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::sync::Mutex;

const REFRESH_BEFORE_EXPIRY: Duration = Duration::from_secs(120);

pub(super) struct S3Credentials {
    provider: SharedCredentialsProvider,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    current: Option<Arc<Credentials>>,
    refresh_error: Option<OperationError>,
}

impl S3Credentials {
    pub(super) fn new(provider: SharedCredentialsProvider) -> Self {
        Self {
            provider,
            state: Mutex::new(State::default()),
        }
    }

    pub(super) async fn load(
        &self,
        cancel: &CancelContext,
        rejected: Option<&Arc<Credentials>>,
    ) -> Result<Arc<Credentials>, OperationError> {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                cancel.check("s3-credentials")?;
                unreachable!("a stop signal must have a cause")
            }
            result = self.load_locked(rejected) => result,
        }
    }

    async fn load_locked(
        &self,
        rejected: Option<&Arc<Credentials>>,
    ) -> Result<Arc<Credentials>, OperationError> {
        // One provider call is shared by parallel requests. An Arc identifies
        // the credentials actually supplied for signing each request.
        let mut state = self.state.lock().await;
        if let Some(error) = &state.refresh_error {
            return Err(error.clone());
        }
        if let Some(current) = &state.current {
            let now = SystemTime::now();
            let reusable = match rejected {
                Some(previous) => {
                    !same_identity(previous, current)
                        && current.expiry().is_none_or(|expiry| expiry > now)
                }
                None => current
                    .expiry()
                    .is_none_or(|expiry| expiry > now + REFRESH_BEFORE_EXPIRY),
            };
            if reusable {
                return Ok(current.clone());
            }
        }

        let result = async {
            let credentials = self.provider.provide_credentials().await.map_err(|_| {
                // An external provider's error text can contain sensitive input.
                credential_error("the AWS credential provider could not supply credentials")
            })?;
            if credentials.expiry().is_some_and(|expiry| expiry <= SystemTime::now()) {
                return Err(credential_error("the AWS credential provider returned expired credentials"));
            }
            if rejected.is_some_and(|previous| same_identity(previous, &credentials)) {
                return Err(credential_error(
                    "the AWS credential provider returned the rejected identity; use a renewable credential source",
                ));
            }
            Ok(Arc::new(credentials))
        }.await;
        match &result {
            Ok(credentials) => state.current = Some(credentials.clone()),
            Err(error) if rejected.is_some() => state.refresh_error = Some(error.clone()),
            Err(_) => {}
        }
        result
    }
}

fn same_identity(left: &Credentials, right: &Credentials) -> bool {
    left.access_key_id() == right.access_key_id() && left.session_token() == right.session_token()
}

fn credential_error(message: &str) -> OperationError {
    OperationError::new(ErrorKind::Unavailable, "s3-credentials", message)
}
