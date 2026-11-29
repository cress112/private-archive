use archive_sync::{RemoteActivity, RemoteCallGuard};
use aws_sdk_s3::config::{Builder, Intercept, endpoint::Params};
use aws_smithy_runtime_api::{
    box_error::BoxError,
    client::{
        endpoint::EndpointResolverParams,
        interceptors::context::BeforeTransmitInterceptorContextRef, orchestrator::Metadata,
        runtime_components::RuntimeComponents,
    },
};
use aws_smithy_types::config_bag::{ConfigBag, Storable, StoreReplace};
use percent_encoding::percent_decode_str;
use std::sync::Arc;

pub(super) fn attach(builder: Builder, activity: Option<&Arc<RemoteActivity>>) -> Builder {
    match activity {
        Some(activity) => builder.interceptor(ActivityInterceptor(activity.clone())),
        None => builder,
    }
}

#[derive(Debug)]
struct ActivityInterceptor(Arc<RemoteActivity>);

#[derive(Debug)]
struct InFlight {
    _guard: RemoteCallGuard,
}

impl Storable for InFlight {
    type Storer = StoreReplace<Self>;
}

impl Intercept for ActivityInterceptor {
    fn name(&self) -> &'static str {
        "ArchiveRemoteActivity"
    }

    fn read_after_serialization(
        &self,
        context: &BeforeTransmitInterceptorContextRef<'_>,
        _components: &RuntimeComponents,
        cfg: &mut ConfigBag,
    ) -> Result<(), BoxError> {
        if let Some(metadata) = cfg.load::<Metadata>() {
            let target = cfg
                .load::<EndpointResolverParams>()
                .and_then(|params| params.get::<Params>())
                .and_then(|params| target_uri(params, context.request().uri()));
            let guard = self
                .0
                .start(metadata.name(), target.as_deref().unwrap_or_default());
            // The SDK owns this state for the lifetime of the call, including cancellation.
            cfg.interceptor_state()
                .store_put(InFlight { _guard: guard });
        }
        Ok(())
    }
}

fn target_uri(params: &Params, request_uri: &str) -> Option<String> {
    let bucket = params.bucket()?;
    if let Some(key) = params.key().or_else(|| params.prefix()) {
        return Some(format!("s3://{bucket}/{key}"));
    }
    // At this stage the SDK has serialized only the key into the path. The
    // endpoint has yet to add the host or a path-style bucket component.
    let path = request_uri.split('?').next()?.strip_prefix('/')?;
    let key = percent_decode_str(path).decode_utf8_lossy();
    Some(format!("s3://{bucket}/{key}"))
}
