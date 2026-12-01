use crate::{CancelContext, CopyDisposition, CopyEngine, CopyReason, DestinationObservation};
use archive_domain::*;

pub fn same_copy_revision(planned: &ObjectMetadata, current: &ObjectMetadata) -> bool {
    planned.kind == current.kind
        && planned.size == current.size
        && planned.version_token == current.version_token
        && planned.original_mtime == current.original_mtime
        && planned.store_modified == current.store_modified
}

impl CopyEngine<'_> {
    pub(crate) async fn disposition(
        &self,
        policy: CopyPolicy,
        source: &ObjectMetadata,
        destination: &DestinationObservation,
        cancel: &CancelContext,
    ) -> Result<CopyDisposition, OperationError> {
        let DestinationObservation::Existing(destination) = destination else {
            return Ok(CopyDisposition::Transfer);
        };
        if policy.unconditional() || source.size != destination.size {
            return Ok(CopyDisposition::Transfer);
        }
        let mtime = if policy.compare == CopyMatch::Checksum {
            Some(true)
        } else {
            source
                .original_mtime
                .zip(destination.original_mtime)
                .map(|(src, dst)| src == dst)
        };
        if mtime == Some(false) {
            return Ok(CopyDisposition::Transfer);
        }
        let checksum = if policy.compare == CopyMatch::Mtime {
            Some(true)
        } else {
            self.compare_checksum(source, destination, cancel).await?
        };
        if checksum == Some(false) {
            return Ok(CopyDisposition::Transfer);
        }
        let (reason, action) = match (mtime, checksum) {
            (Some(true), Some(true)) => (CopyReason::Same, policy.on_same),
            (None, _) => (CopyReason::MtimeUnavailable, policy.on_unknown),
            (_, None) => (CopyReason::ChecksumUnavailable, policy.on_unknown),
            _ => unreachable!("inequality resolved above"),
        };
        Ok(match action {
            CopyAction::Overwrite => CopyDisposition::Transfer,
            CopyAction::Skip => CopyDisposition::Skip(reason),
            CopyAction::Ask => CopyDisposition::Confirm(reason),
        })
    }

    async fn compare_checksum(
        &self,
        source: &ObjectMetadata,
        destination: &ObjectMetadata,
        cancel: &CancelContext,
    ) -> Result<Option<bool>, OperationError> {
        fn full(metadata: &ObjectMetadata) -> Option<&Checksum> {
            metadata
                .checksum
                .as_ref()
                .filter(|c| c.scope == ChecksumScope::FullObject)
        }
        let (local, remote) = match (&source.location, &destination.location) {
            (Location::Local(_), Location::Remote(_)) => (source, destination),
            (Location::Remote(_), Location::Local(_)) => (destination, source),
            (Location::Remote(_), Location::Remote(_)) => {
                return Ok(full(source)
                    .zip(full(destination))
                    .filter(|(src, dst)| src.algorithm == dst.algorithm)
                    .map(|(src, dst)| src.value == dst.value));
            }
            (Location::Local(_), Location::Local(_)) => unreachable!("copy route is validated"),
        };
        let Some(checksum) = full(remote) else {
            return Ok(None);
        };
        Ok(self
            .local_loader
            .checksum(local, checksum, cancel)
            .await?
            .map(|computed| computed == checksum.value))
    }
}
