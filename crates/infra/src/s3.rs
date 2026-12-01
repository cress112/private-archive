mod activity;
mod copy;
mod credentials;
mod index_file;
mod remove;
mod restore;
pub use remove::S3Remover;
pub use restore::S3Restorer;
mod loader;
mod metadata;
mod progress;
#[cfg(all(test, feature = "test-fixtures"))]
mod tests;
mod upload;
use archive_domain::{
    DataClass, ErrorKind, Location, ObjectId, OperationError, OperationState, Parallelism,
    RemoteScheme,
};
use archive_sync::CancelContext;
#[cfg(feature = "test-fixtures")]
use aws_sdk_s3::config::SharedCredentialsProvider;
use aws_sdk_s3::{
    Client,
    config::{
        BehaviorVersion, Builder, IdentityCache, RequestChecksumCalculation,
        ResponseChecksumValidation, retry::RetryConfig, timeout::TimeoutConfig,
    },
};
pub use copy::{CopyPlan, S3RemoteCopy};
use credentials::S3Credentials;
pub use loader::S3Loader;
use std::{future::Future, sync::Arc, time::Duration};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
pub use upload::{S3Saver, UploadPlan};

pub(super) const API_TIMEOUT: Duration = Duration::from_secs(900);
pub(super) const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
pub type S3WriteJobs = Parallelism<4, 10>;

/// SDK clients never cross this adapter boundary. Construct only for an explicit
/// remote operation; local browsing must not construct/resolve cloud credentials.
#[derive(Clone)]
pub struct S3Store {
    client: Client,
    credentials: Arc<S3Credentials>,
    namespace: String,
    write_jobs: S3WriteJobs,
    transfer_slots: Arc<Semaphore>,
}

fn timeouts() -> TimeoutConfig {
    TimeoutConfig::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(IDLE_TIMEOUT)
        .disable_operation_timeout()
        .disable_operation_attempt_timeout()
        .build()
}

async fn standard_sdk_config(
    cancel: &CancelContext,
) -> Result<aws_types::SdkConfig, OperationError> {
    cancel.check("s3-config")?;
    let shared = tokio::select! {
        _ = cancel.cancelled() => { cancel.check("s3-config")?; unreachable!() },
        config = aws_config::defaults(BehaviorVersion::latest())
            .stalled_stream_protection(aws_sdk_s3::config::StalledStreamProtectionConfig::disabled())
            .retry_config(RetryConfig::standard().with_max_attempts(1))
            .timeout_config(timeouts())
            .request_checksum_calculation(RequestChecksumCalculation::WhenSupported)
            .response_checksum_validation(ResponseChecksumValidation::WhenSupported)
            .load() => config,
    };
    // Reject configured endpoint overrides before credentials are resolved
    // for an S3 request; the normal build cannot inject a test endpoint.
    let mut custom_endpoint = shared.endpoint_url().is_some();
    if let Some(config) = shared.service_config() {
        for service in ["S3", "STS"] {
            let key = aws_types::service_config::ServiceConfigKey::builder()
                .service_id(service)
                .env("AWS_ENDPOINT_URL")
                .profile("endpoint_url")
                .build()
                .expect("static service key");
            custom_endpoint |= config.load_config(key).is_some();
        }
    }
    if custom_endpoint {
        return Err(OperationError::new(
            ErrorKind::Input,
            "s3-config",
            "custom endpoints require the test-fixtures build",
        ));
    }
    if shared.region().is_none() {
        return Err(OperationError::new(
            ErrorKind::Input,
            "s3-config",
            "configure an AWS region through the standard SDK configuration",
        ));
    }
    Ok(shared)
}

impl S3Store {
    pub fn with_write_jobs(mut self, jobs: S3WriteJobs) -> Self {
        if self.write_jobs != jobs {
            self.write_jobs = jobs;
            self.transfer_slots = Arc::new(Semaphore::new(jobs.get()));
        }
        self
    }

    pub fn index_files(
        &self,
        location: &Location,
        cache: std::path::PathBuf,
    ) -> Result<Box<dyn archive_sync::IndexFileStore>, OperationError> {
        self.id(location, true)?;
        Ok(Box::new(index_file::S3IndexFiles::new(
            self.clone(),
            location.clone(),
            cache,
        )))
    }
    pub fn namespace(&self) -> &str {
        &self.namespace
    }
    pub async fn from_env(cancel: &CancelContext) -> Result<Self, OperationError> {
        let shared = standard_sdk_config(cancel).await?;
        let provider = shared.credentials_provider().ok_or_else(|| {
            OperationError::new(
                ErrorKind::Input,
                "s3-config",
                "no AWS credential provider configured",
            )
        })?;
        let mut builder = Builder::from(&shared);
        builder.set_endpoint_url(None);
        let client = Client::from_conf(
            activity::attach(builder, cancel.remote_activity())
                .identity_cache(IdentityCache::no_cache())
                .retry_config(RetryConfig::standard().with_max_attempts(1))
                .timeout_config(timeouts())
                .stalled_stream_protection(
                    aws_sdk_s3::config::StalledStreamProtectionConfig::disabled(),
                )
                .request_checksum_calculation(RequestChecksumCalculation::WhenSupported)
                .response_checksum_validation(ResponseChecksumValidation::WhenSupported)
                .build(),
        );
        let write_jobs = S3WriteJobs::default();
        Ok(Self {
            client,
            credentials: Arc::new(S3Credentials::new(provider)),
            namespace: "aws".into(),
            write_jobs,
            transfer_slots: Arc::new(Semaphore::new(write_jobs.get())),
        })
    }

    /// Recover only from an explicit S3 rejection. Callers rebuild the same
    /// request and body and keep the existing timeout and cancellation budget.
    async fn authenticated<T, F>(
        &self,
        cancel: &CancelContext,
        request: impl Fn(Builder) -> F,
    ) -> Result<T, OperationError>
    where
        F: Future<Output = Result<T, OperationError>>,
    {
        let credentials = self.credentials.load(cancel, None).await?;
        cancel.check("s3-credentials")?;
        let mut error =
            match request(Builder::new().credentials_provider((*credentials).clone())).await {
                Ok(result) => return Ok(result),
                Err(error)
                    if error.code.as_deref() == Some("ExpiredToken")
                        && error.outcome == OperationState::Failed =>
                {
                    error
                }
                Err(error) => return Err(error),
            };
        let renewed = match self.credentials.load(cancel, Some(&credentials)).await {
            Ok(renewed) => renewed,
            Err(refresh_error) => {
                error.context.causes.push(refresh_error.to_string());
                return Err(error);
            }
        };
        cancel.check("s3-credentials")?;
        request(Builder::new().credentials_provider((*renewed).clone())).await
    }

    async fn transfer_slot(
        &self,
        cancel: &CancelContext,
    ) -> Result<OwnedSemaphorePermit, OperationError> {
        cancel.check("s3-transfer")?;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                cancel.check("s3-transfer")?;
                unreachable!("a stop signal must have a cause")
            }
            permit = self.transfer_slots.clone().acquire_owned() => {
                Ok(permit.expect("the transfer semaphore is never closed"))
            }
        }
    }

    pub fn loader(&self) -> S3Loader {
        S3Loader {
            store: self.clone(),
        }
    }
    pub fn restorer(&self) -> S3Restorer {
        S3Restorer {
            store: self.clone(),
        }
    }
    pub fn remover(&self) -> S3Remover {
        S3Remover {
            store: self.clone(),
        }
    }
    pub fn saver(&self, class: DataClass) -> S3Saver {
        S3Saver {
            store: self.clone(),
            class,
        }
    }
    pub fn copier(&self, class: DataClass) -> S3RemoteCopy {
        S3RemoteCopy {
            store: self.clone(),
            mode: copy::CopyMode::Copy(class),
        }
    }
    pub fn object(&self, bucket: &str, key: &str) -> Result<Location, OperationError> {
        let mut id = ObjectId::parse_s3(&format!("s3://{bucket}/{key}"))
            .map_err(|e| OperationError::new(ErrorKind::Input, "s3-location", e))?;
        id.namespace = self.namespace.clone();
        Ok(Location::Remote(id))
    }

    /// No env/profile reads: fixed dummy credentials, loopback HTTP endpoint,
    /// path-style access and a namespace isolated from real AWS observations.
    #[cfg(feature = "test-fixtures")]
    pub fn fixture_namespace(endpoint: &str) -> Result<String, OperationError> {
        let authority = endpoint.strip_prefix("http://").ok_or_else(|| {
            OperationError::new(
                ErrorKind::Input,
                "s3-fixture",
                "expected a loopback HTTP endpoint",
            )
        })?;
        let address: std::net::SocketAddr = authority.parse().map_err(|_| {
            OperationError::new(
                ErrorKind::Input,
                "s3-fixture",
                "expected an IP address and port",
            )
        })?;
        if !address.ip().is_loopback() {
            return Err(OperationError::new(
                ErrorKind::Input,
                "s3-fixture",
                "fixture endpoint must be loopback",
            ));
        }
        Ok(format!("test:{endpoint}"))
    }

    #[cfg(feature = "test-fixtures")]
    pub fn for_test(endpoint: &str) -> Result<Self, OperationError> {
        Self::fixture(endpoint, None)
    }

    #[cfg(feature = "test-fixtures")]
    pub fn for_test_operation(
        endpoint: &str,
        cancel: &CancelContext,
    ) -> Result<Self, OperationError> {
        Self::fixture(endpoint, Some(cancel))
    }

    #[cfg(feature = "test-fixtures")]
    fn fixture(endpoint: &str, cancel: Option<&CancelContext>) -> Result<Self, OperationError> {
        let namespace = Self::fixture_namespace(endpoint)?;
        let provider = SharedCredentialsProvider::new(aws_sdk_s3::config::Credentials::new(
            "private-archive-test",
            "private-archive-test-secret",
            None,
            None,
            "fixture",
        ));
        let config = activity::attach(
            Builder::new(),
            cancel.and_then(CancelContext::remote_activity),
        )
        .behavior_version(BehaviorVersion::latest())
        .region(aws_sdk_s3::config::Region::new("us-east-1"))
        .credentials_provider(provider.clone())
        .identity_cache(IdentityCache::no_cache())
        .endpoint_url(endpoint)
        .force_path_style(true)
        .retry_config(RetryConfig::standard().with_max_attempts(1))
        .timeout_config(timeouts())
        .stalled_stream_protection(aws_sdk_s3::config::StalledStreamProtectionConfig::disabled())
        .request_checksum_calculation(RequestChecksumCalculation::WhenSupported)
        .response_checksum_validation(ResponseChecksumValidation::WhenSupported)
        .build();
        let write_jobs = S3WriteJobs::default();
        Ok(Self {
            client: Client::from_conf(config),
            credentials: Arc::new(S3Credentials::new(provider)),
            namespace,
            write_jobs,
            transfer_slots: Arc::new(Semaphore::new(write_jobs.get())),
        })
    }

    fn id<'a>(&self, location: &'a Location, object: bool) -> Result<&'a ObjectId, OperationError> {
        match location {
            Location::Remote(id)
                if id.namespace == self.namespace
                    && id.scheme == RemoteScheme::S3
                    && (!object || !id.key.is_empty()) =>
            {
                Ok(id)
            }
            _ => Err(OperationError::new(
                ErrorKind::Input,
                "s3-location",
                "wrong store namespace or missing object key",
            )
            .at(location)),
        }
    }
}

pub(super) async fn read_request<T>(
    future: impl Future<Output = Result<T, OperationError>>,
    cancel: &CancelContext,
) -> Result<T, OperationError> {
    cancel.check("s3-read")?;
    tokio::select! {
        biased;
        _ = cancel.cancelled() => { cancel.check("s3-read")?; unreachable!() },
        result = tokio::time::timeout(API_TIMEOUT, future) => result.unwrap_or_else(|_| Err(OperationError::new(ErrorKind::Unavailable, "s3-read", "API operation timed out").retryable())),
    }
}

#[derive(Default)]
struct WriteConditions {
    if_match: Option<String>,
    if_none_match: Option<String>,
}

impl WriteConditions {
    fn new(
        observation: Option<&archive_sync::DestinationObservation>,
    ) -> Result<Self, OperationError> {
        use archive_sync::DestinationObservation;
        match observation {
            None => Ok(Self::default()),
            Some(DestinationObservation::Missing) => Ok(Self::absent()),
            Some(DestinationObservation::Existing(metadata)) => Ok(Self {
                if_match: Some(Self::etag(metadata)?),
                if_none_match: None,
            }),
        }
    }
    fn absent() -> Self {
        Self {
            if_match: None,
            if_none_match: Some("*".into()),
        }
    }
    fn etag(metadata: &archive_domain::ObjectMetadata) -> Result<String, OperationError> {
        metadata
            .version_token
            .as_ref()
            .filter(|value| !value.is_empty() && value.as_str() != "*")
            .cloned()
            .ok_or_else(|| {
                OperationError::new(
                    ErrorKind::Integrity,
                    "cp-precondition",
                    "S3 object has no usable ETag",
                )
                .at(&metadata.location)
            })
    }
}

pub(super) fn sdk_error<E>(
    stage: &'static str,
    location: &Location,
    error: aws_sdk_s3::error::SdkError<E>,
    mutation: bool,
) -> OperationError
where
    E: aws_sdk_s3::error::ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    use aws_sdk_s3::error::SdkError;
    let status = error.raw_response().map(|r| r.status().as_u16());
    let service = error.as_service_error();
    let code = service.and_then(|e| e.code()).map(str::to_owned);
    let precondition = mutation
        && matches!(
            stage,
            "s3-put" | "s3-complete" | "s3-copy" | "s3-copy-complete" | "s3-copy-part"
        )
        && matches!(status, Some(409 | 412));
    let kind = match status {
        Some(404) => ErrorKind::NotFound,
        Some(401 | 403) => ErrorKind::Permission,
        _ if precondition => ErrorKind::Io,
        Some(500..=599) => ErrorKind::Unavailable,
        _ if matches!(code.as_deref(), Some("BadDigest" | "InvalidDigest")) => ErrorKind::Integrity,
        _ if matches!(error, SdkError::ConstructionFailure(_)) => ErrorKind::Input,
        _ => ErrorKind::Unavailable,
    };
    let mut result = OperationError::new(
        kind,
        stage,
        if precondition {
            "S3 write precondition failed because an object changed after preflight".into()
        } else {
            match service.and_then(|e| e.message()) {
                Some(message) => safe_message(message),
                None => match &error {
                    SdkError::TimeoutError(_) => "SDK request timed out".into(),
                    SdkError::DispatchFailure(_) => "SDK connection or transport failed".into(),
                    SdkError::ConstructionFailure(_) => {
                        "SDK request could not be constructed".into()
                    }
                    _ => "SDK response could not be validated or parsed".into(),
                },
            }
        },
    );
    result.context.retryable = kind == ErrorKind::Unavailable
        && (matches!(status, Some(408 | 429 | 500 | 502 | 503 | 504))
            || matches!(
                code.as_deref(),
                Some(
                    "RequestTimeout"
                        | "RequestTimeoutException"
                        | "SlowDown"
                        | "Throttling"
                        | "ThrottlingException"
                        | "InternalError"
                        | "ServiceUnavailable"
                )
            )
            || matches!(&error, SdkError::TimeoutError(_))
            || matches!(&error, SdkError::DispatchFailure(failure) if !failure.is_user()));
    if mutation {
        result.context.destination_uri = Some(location.display());
    } else {
        result.context.source_uri = Some(location.display());
    }
    result.outcome = if matches!(error, SdkError::ConstructionFailure(_)) {
        OperationState::NotStarted
    } else if mutation && (service.is_none() || status.is_some_and(|s| s >= 500)) {
        OperationState::Unknown
    } else {
        OperationState::Failed
    };
    result.code = code;
    result.context.request_id = error
        .raw_response()
        .and_then(|r| r.headers().get("x-amz-request-id"))
        .map(str::to_owned);
    if let Some(status) = status {
        result.context.causes.push(format!("HTTP {status}"));
    }
    let mut cause = std::error::Error::source(&error);
    for _ in 0..4 {
        let Some(source) = cause else {
            break;
        };
        result.context.causes.push(
            safe_message(&source.to_string())
                .chars()
                .take(512)
                .collect(),
        );
        cause = source.source();
    }
    // Do not format SDK Debug/raw requests: they may contain signed URLs or
    // Authorization headers. The service code/status/request ID remain available.
    result
}

fn safe_message(message: &str) -> String {
    if message.contains("http://")
        || message.contains("https://")
        || message.to_ascii_lowercase().contains("authorization")
        || message.contains("X-Amz-")
    {
        "service returned a diagnostic containing request credentials or URLs (redacted)".into()
    } else {
        message.chars().take(2048).collect()
    }
}
