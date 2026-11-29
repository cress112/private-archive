use super::{S3Store, sdk_error, upload::mutate};
use archive_domain::*;
use archive_sync::*;
pub struct S3Remover {
    pub(super) store: S3Store,
}
impl RemoteRemove for S3Remover {
    fn remove<'a>(&'a self, id: &'a ObjectId, cancel: &'a CancelContext) -> PortFuture<'a, ()> {
        Box::pin(self.remove_matching(id, None, cancel))
    }
}

impl S3Remover {
    pub(super) async fn remove_matching(
        &self,
        id: &ObjectId,
        etag: Option<String>,
        cancel: &CancelContext,
    ) -> Result<(), OperationError> {
        let location = &Location::Remote(id.clone());
        let id = self.store.id(location, true)?;
        mutate(
            self.store.authenticated(cancel, |config| {
                let etag = etag.clone();
                async move {
                    self.store
                        .client
                        .delete_object()
                        .bucket(&id.authority)
                        .key(&id.key)
                        .set_if_match(etag)
                        .customize()
                        .config_override(config)
                        .send()
                        .await
                        .map_err(|e| sdk_error("s3-delete", location, e, true))
                }
            }),
            cancel,
            location,
        )
        .await?;
        Ok(())
    }
}
