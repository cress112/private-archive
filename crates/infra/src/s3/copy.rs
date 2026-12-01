use super::{
    S3Store, sdk_error,
    upload::{mutate, storage_class, unknown},
};
use archive_domain::*;
use archive_sync::*;
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart, StorageClass};
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

const COPY_PART: u64 = 128 * 1024 * 1024;
#[derive(Debug, Clone, Copy)]
pub struct CopyPlan {
    pub size: u64,
    pub parts: u32,
}
impl CopyPlan {
    pub fn new(size: u64) -> Result<Self, OperationError> {
        let parts = size.div_ceil(COPY_PART);
        if parts > 10_000 || size > i64::MAX as u64 {
            return Err(OperationError::new(
                ErrorKind::Unsupported,
                "s3-copy-plan",
                "object exceeds fixed multipart copy capacity",
            ));
        }
        Ok(Self {
            size,
            parts: if size <= 16 * 1024 * 1024 {
                0
            } else {
                parts as u32
            },
        })
    }
    pub fn part(&self, number: u32) -> Option<(u64, u64)> {
        if number == 0 || number > self.parts {
            return None;
        }
        let start = u64::from(number - 1) * COPY_PART;
        Some((start, (self.size - start).min(COPY_PART)))
    }
}

pub struct S3RemoteCopy {
    pub(super) store: S3Store,
    pub(super) mode: CopyMode,
}

#[derive(Clone, Copy)]
pub(super) enum CopyMode {
    Copy(DataClass),
    Move,
}

impl CopyMode {
    fn storage(self, source: &ObjectMetadata) -> Result<StorageClass, OperationError> {
        Ok(match self {
            Self::Copy(class) => storage_class(class),
            Self::Move => match source.data_class.as_ref() {
                Some(StoredClass::Standard) => StorageClass::Standard,
                Some(StoredClass::Archived) => StorageClass::DeepArchive,
                Some(StoredClass::Other(class)) => StorageClass::from(class.as_str()),
                None => {
                    return Err(OperationError::new(
                        ErrorKind::Integrity,
                        "s3-move",
                        "source storage class is unknown",
                    )
                    .at(&source.location));
                }
            },
        })
    }

    fn source_match(self, source: &ObjectMetadata) -> Result<Option<String>, OperationError> {
        match self {
            Self::Copy(_) => Ok(None),
            Self::Move => source
                .version_token
                .as_ref()
                .filter(|token| !token.is_empty() && token.as_str() != "*")
                .cloned()
                .map(Some)
                .ok_or_else(|| {
                    OperationError::new(ErrorKind::Integrity, "s3-move", "source ETag is missing")
                        .at(&source.location)
                }),
        }
    }
}

// CopySource is a header, not the request URI. Encode once, including literal %,
// while preserving key separators and dot segments verbatim.
fn copy_source(id: &ObjectId) -> String {
    let mut result = String::new();
    for byte in format!("{}/{}", id.authority, id.key).bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~/".contains(&byte) {
            result.push(char::from(byte));
        } else {
            use std::fmt::Write;
            write!(result, "%{byte:02X}").unwrap();
        }
    }
    result
}

impl RemoteCopy for S3RemoteCopy {
    fn copy<'a>(
        &'a self,
        source: &'a ObjectMetadata,
        destination: &'a Location,
        warnings: &'a dyn WarningSink,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, SaveOutcome> {
        self.copy_checked(source, destination, None, warnings, cancel)
    }

    fn copy_checked<'a>(
        &'a self,
        source: &'a ObjectMetadata,
        destination: &'a Location,
        expected_destination: Option<&'a DestinationObservation>,
        warnings: &'a dyn WarningSink,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, SaveOutcome> {
        Box::pin(async move {
            let source_id = self.store.id(&source.location, true)?;
            let dest = self.store.id(destination, true)?;
            cancel.check("s3-copy")?;
            if source.kind != EntryKind::File {
                return Err(OperationError::new(
                    ErrorKind::Input,
                    "s3-copy",
                    "copy source must be a file",
                ));
            }
            let plan = CopyPlan::new(source.size.ok_or_else(|| {
                OperationError::new(ErrorKind::Input, "s3-copy", "source size is required")
            })?)?;
            let (conditions, source_match) = match self.mode {
                CopyMode::Move => (
                    super::WriteConditions::absent(),
                    self.mode.source_match(source)?,
                ),
                CopyMode::Copy(_) => (
                    super::WriteConditions::new(expected_destination)?,
                    expected_destination
                        .map(|_| super::WriteConditions::etag(source))
                        .transpose()?,
                ),
            };
            let storage = self.mode.storage(source)?;
            let encoded = copy_source(source_id);
            let result = if plan.parts == 0 {
                let _slot = self.store.transfer_slot(cancel).await?;
                mutate(
                    self.store.authenticated(cancel, |config| {
                        let encoded = &encoded;
                        let source_match = source_match.clone();
                        let storage = storage.clone();
                        let conditions = &conditions;
                        async move {
                            let output = self
                                .store
                                .client
                                .copy_object()
                                .bucket(&dest.authority)
                                .key(&dest.key)
                                .metadata_directive(aws_sdk_s3::types::MetadataDirective::Copy)
                                .copy_source(encoded)
                                .set_copy_source_if_match(source_match)
                                .set_if_match(conditions.if_match.clone())
                                .set_if_none_match(conditions.if_none_match.clone())
                                .storage_class(storage)
                                .customize()
                                .config_override(config)
                                .send()
                                .await
                                .map_err(|e| sdk_error("s3-copy", destination, e, true))?;
                            output
                                .copy_object_result()
                                .and_then(|r| r.e_tag())
                                .filter(|tag| !tag.is_empty())
                                .map(str::to_owned)
                                .ok_or_else(|| {
                                    unknown(
                                        destination,
                                        "s3-copy",
                                        "copy response has no usable result",
                                    )
                                })
                        }
                    }),
                    cancel,
                    destination,
                )
                .await
            } else {
                self.multipart(
                    plan,
                    &encoded,
                    source,
                    destination,
                    warnings,
                    cancel,
                    &conditions,
                    source_match,
                )
                .await
            };
            let copy_etag = result.map_err(|mut e| {
                e.context.source_uri = Some(source.location.display());
                e
            })?;
            // A confirmed mutation remains confirmed if cancellation arrives now.
            // Verification and diagnostic delivery after commit are bounded.
            cancel.verifying_transfer();
            let verify = CancelContext::new().with_deadline(
                cancel.ancillary_deadline(Duration::from_secs(5), Duration::from_secs(3)),
            );
            let observed = self
                .store
                .loader()
                .stat(destination, &verify)
                .await
                .map_err(|mut e| {
                    e.outcome = OperationState::Unknown;
                    e.context.source_uri = Some(source.location.display());
                    e.context.destination_uri = Some(destination.display());
                    e
                })?;
            if matches!(self.mode, CopyMode::Move)
                && observed.version_token.as_deref() != Some(&copy_etag)
            {
                let mut error = OperationError::new(
                    ErrorKind::Integrity,
                    "s3-move-verify",
                    "destination ETag differs from the confirmed copy",
                )
                .at(&source.location);
                error.outcome = OperationState::Unknown;
                error.context.destination_uri = Some(destination.display());
                return Err(error);
            }
            if observed.size != Some(plan.size) {
                let mut error = OperationError::new(
                    ErrorKind::Integrity,
                    "s3-copy-verify",
                    "destination size differs from source",
                );
                error.outcome = OperationState::Failed;
                error.context.source_uri = Some(source.location.display());
                error.context.destination_uri = Some(destination.display());
                return Err(error);
            }
            let comparable = source
                .checksum
                .as_ref()
                .zip(observed.checksum.as_ref())
                .filter(|(a, b)| {
                    a.scope == ChecksumScope::FullObject
                        && b.scope == ChecksumScope::FullObject
                        && a.algorithm == b.algorithm
                });
            let verification = if let Some((expected, actual)) = comparable {
                if expected.value != actual.value {
                    let mut error = OperationError::new(
                        ErrorKind::Integrity,
                        "s3-copy-verify",
                        "destination checksum differs from source",
                    );
                    error.outcome = OperationState::Failed;
                    error.context.source_uri = Some(source.location.display());
                    error.context.destination_uri = Some(destination.display());
                    return Err(error);
                }
                Verification::SizeAndChecksum
            } else {
                let _ = ancillary(
                    cancel,
                    Duration::from_millis(100),
                    Duration::from_secs(3),
                    warnings.warn(Warning {
                        category: WarningCategory::Verification,
                        stage: "s3-copy-verify",
                        uri: destination.display(),
                        code: None,
                        message: "size verified; comparable FULL_OBJECT checksum is unavailable"
                            .into(),
                    }),
                )
                .await;
                Verification::SizeOnly
            };
            for notice in crate::attributes::notices(source, destination) {
                let _ = ancillary(
                    cancel,
                    Duration::from_millis(100),
                    Duration::from_secs(3),
                    warnings.warn(notice),
                )
                .await;
            }
            Ok(SaveOutcome {
                observed: Some(Box::new(observed)),
                destination: destination.clone(),
                bytes: plan.size,
                verification,
            })
        })
    }
}

impl S3RemoteCopy {
    async fn multipart(
        &self,
        plan: CopyPlan,
        encoded: &str,
        source: &ObjectMetadata,
        destination: &Location,
        warnings: &dyn WarningSink,
        cancel: &CancelContext,
        conditions: &super::WriteConditions,
        source_match: Option<String>,
    ) -> Result<String, OperationError> {
        let dest = self.store.id(destination, true)?;
        let storage = self.mode.storage(source)?;
        let created = mutate(
            self.store.authenticated(cancel, |config| {
                let storage = storage.clone();
                async move {
                    self.store
                        .client
                        .create_multipart_upload()
                        .set_metadata(Some(crate::attributes::encode(source)))
                        .bucket(&dest.authority)
                        .key(&dest.key)
                        .storage_class(storage)
                        .customize()
                        .config_override(config)
                        .send()
                        .await
                        .map_err(|e| sdk_error("s3-copy-create", destination, e, true))
                }
            }),
            cancel,
            destination,
        )
        .await?;
        let upload = created
            .upload_id()
            .filter(|s| !s.is_empty() && s.len() <= 4096)
            .ok_or_else(|| {
                unknown(
                    destination,
                    "s3-copy-create",
                    "upload ID unavailable; incomplete upload may remain for Lifecycle cleanup",
                )
            })?;
        let mut inflight = crate::parts::PartScheduler::new(self.store.write_jobs);
        let failed = std::sync::Arc::new(std::sync::Mutex::new(None::<Instant>));
        let result = async {
            let mut next = 1;
            let mut completed = Vec::with_capacity(plan.parts as usize);
            let mut metadata_bytes = 0;
            loop {
                cancel.check("s3-copy-part")?;
                // Drain completions before scheduling replacements. The shared
                // failure flag prevents a completed failure being overtaken.
                while next <= plan.parts
                    && inflight.has_capacity()
                    && failed.lock().unwrap().is_none()
                {
                    cancel.check("s3-copy-part")?;
                    let (offset, len) = plan.part(next).unwrap();
                    let number = next;
                    let store = self.store.clone();
                    let part_destination = destination.clone();
                    let encoded = encoded.to_owned();
                    let upload = upload.to_owned();
                    let failed = failed.clone();
                    let source_match = source_match.clone();
                    let operation = cancel.clone();
                    let ready = inflight
                        .schedule(
                            async move {
                                let _slot = store.transfer_slot(&operation).await?;
                                let dest = store.id(&part_destination, true)?;
                                let request = store.authenticated(&operation, |config| {
                                    let (store, upload, encoded, part_destination) =
                                        (&store, &upload, &encoded, &part_destination);
                                    let source_match = source_match.clone();
                                    async move {
                                        let output = store
                                            .client
                                            .upload_part_copy()
                                            .bucket(&dest.authority)
                                            .key(&dest.key)
                                            .upload_id(upload)
                                            .part_number(number as i32)
                                            .copy_source(encoded)
                                            .set_copy_source_if_match(source_match)
                                            .copy_source_range(format!(
                                                "bytes={offset}-{}",
                                                offset + len - 1
                                            ))
                                            .customize()
                                            .config_override(config)
                                            .send()
                                            .await
                                            .map_err(|e| {
                                                sdk_error("s3-copy-part", part_destination, e, true)
                                            })?;
                                        let part = output.copy_part_result().ok_or_else(|| {
                                            unknown(
                                                part_destination,
                                                "s3-copy-part",
                                                "copy part response has no result",
                                            )
                                        })?;
                                        let etag = part
                                            .e_tag()
                                            .filter(|s| !s.is_empty())
                                            .ok_or_else(|| {
                                                unknown(
                                                    part_destination,
                                                    "s3-copy-part",
                                                    "copy part response has no ETag",
                                                )
                                            })?;
                                        Ok(CompletedPart::builder()
                                            .part_number(number as i32)
                                            .e_tag(etag)
                                            .build())
                                    }
                                });
                                let result = tokio::time::timeout(super::API_TIMEOUT, request)
                                    .await
                                    .unwrap_or_else(|_| {
                                        Err(unknown(
                                            &part_destination,
                                            "s3-copy-part",
                                            "copy part timed out",
                                        )
                                        .retryable())
                                    });
                                if result.is_ok() {
                                    operation.transfer_bytes(len);
                                }
                                if let Err(error) = &result {
                                    failed.lock().unwrap().get_or_insert_with(Instant::now);
                                    operation.record_error(error);
                                }
                                result
                            },
                            cancel,
                        )
                        .await?;
                    for result in ready {
                        let part = result.map_err(|_| {
                            unknown(destination, "s3-copy-part", "part task terminated")
                        })??;
                        metadata_bytes +=
                            std::mem::size_of::<CompletedPart>() + part.e_tag().map_or(0, str::len);
                        if metadata_bytes > 4 * 1024 * 1024 {
                            return Err(OperationError::new(
                                ErrorKind::Integrity,
                                "s3-copy-part",
                                "completed metadata exceeds 4MiB",
                            ));
                        }
                        completed.push(part);
                    }
                    next += 1;
                }
                if inflight.is_empty() {
                    break;
                }
                let result = tokio::select! { biased;
                    _ = cancel.cancelled() => { cancel.check("s3-copy-part")?; unreachable!() },
                    result = inflight.join_next() => result.unwrap(),
                };
                let part = result.map_err(|_| {
                    unknown(
                        destination,
                        "s3-copy-part",
                        "copy task terminated without a response",
                    )
                })??;
                metadata_bytes +=
                    std::mem::size_of::<CompletedPart>() + part.e_tag().map_or(0, str::len);
                if metadata_bytes > 4 * 1024 * 1024 {
                    return Err(OperationError::new(
                        ErrorKind::Integrity,
                        "s3-copy-part",
                        "completed metadata exceeds 4MiB",
                    ));
                }
                completed.push(part);
            }
            cancel.check("s3-copy-complete")?;
            cancel.verifying_transfer();
            inflight.validate_complete(plan.parts, completed.len())?;
            if completed.len() != plan.parts as usize {
                return Err(unknown(
                    destination,
                    "s3-copy-part",
                    "not all copy parts completed",
                ));
            }
            completed.sort_by_key(|p| p.part_number());
            let parts = CompletedMultipartUpload::builder()
                .set_parts(Some(completed))
                .build();
            mutate(
                self.store.authenticated(cancel, |config| {
                    let parts = parts.clone();
                    async move {
                        let output = self
                            .store
                            .client
                            .complete_multipart_upload()
                            .bucket(&dest.authority)
                            .key(&dest.key)
                            .upload_id(upload)
                            .mpu_object_size(plan.size as i64)
                            .multipart_upload(parts)
                            .set_if_match(conditions.if_match.clone())
                            .set_if_none_match(conditions.if_none_match.clone())
                            .customize()
                            .config_override(config)
                            .send()
                            .await
                            .map_err(|e| sdk_error("s3-copy-complete", destination, e, true))?;
                        output
                            .e_tag()
                            .filter(|tag| !tag.is_empty())
                            .map(str::to_owned)
                            .ok_or_else(|| {
                                unknown(
                                    destination,
                                    "s3-copy-complete",
                                    "Complete response has no ETag",
                                )
                            })
                    }
                }),
                cancel,
                destination,
            )
            .await
        }
        .await;
        if let Err(error) = &result {
            cancel.record_error(error);
            let stopped = failed
                .lock()
                .unwrap()
                .iter()
                .copied()
                .chain(cancel.stopped_at())
                .min()
                .unwrap_or_else(Instant::now);
            let mut unconfirmed = false;
            while !inflight.is_empty() {
                if timeout_at(stopped + Duration::from_secs(30), inflight.join_next())
                    .await
                    .is_err()
                {
                    unconfirmed = true;
                    inflight.abort_all();
                    while inflight.join_next().await.is_some() {}
                    break;
                }
            }
            let deadline =
                (Instant::now() + Duration::from_secs(15)).min(stopped + Duration::from_secs(45));
            let cleanup_cancel = CancelContext::new().with_deadline(deadline);
            let cleanup = timeout_at(
                deadline,
                self.store
                    .authenticated(&cleanup_cancel, |config| async move {
                        self.store
                            .client
                            .abort_multipart_upload()
                            .bucket(&dest.authority)
                            .key(&dest.key)
                            .upload_id(upload)
                            .customize()
                            .config_override(config)
                            .send()
                            .await
                            .map_err(|e| sdk_error("s3-copy-abort", destination, e, true))
                    }),
            )
            .await;
            if unconfirmed || !matches!(cleanup, Ok(Ok(_))) {
                let message = match cleanup {
                    Ok(Err(e)) => e.to_string(),
                    _ => "part or Abort response could not be confirmed".into(),
                };
                let _ = timeout_at(
                    (Instant::now() + Duration::from_millis(100))
                        .min(stopped + Duration::from_secs(50)),
                    warnings.warn(Warning {
                        category: WarningCategory::Cleanup,
                        stage: "s3-copy-abort",
                        uri: destination.display(),
                        code: None,
                        message,
                    }),
                )
                .await;
            }
        }
        result
    }
}

impl RemoteMove for S3Store {
    fn copy_new<'a>(
        &'a self,
        source: &'a ObjectMetadata,
        destination: &'a Location,
        warnings: &'a dyn WarningSink,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, SaveOutcome> {
        Box::pin(async move {
            S3RemoteCopy {
                store: self.clone(),
                mode: CopyMode::Move,
            }
            .copy(source, destination, warnings, cancel)
            .await
        })
    }

    fn remove_original<'a>(
        &'a self,
        source: &'a ObjectMetadata,
        cancel: &'a CancelContext,
    ) -> PortFuture<'a, ()> {
        Box::pin(async move {
            let id = self.id(&source.location, true)?;
            self.remover()
                .remove_matching(id, CopyMode::Move.source_match(source)?, cancel)
                .await
        })
    }
}
