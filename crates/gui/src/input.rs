//! Prepare GUI inputs using the existing domain types without opening a store.
use crate::{PreparedGui, browser::input};
use archive_domain::{Location, ObjectId, OperationError, RemoteScheme};
use archive_index::{BrowseProjection, BrowseRequest, BrowseTarget, IndexScope, SortSpec};
use archive_sync::{CopyRequest, ReconcileRequest, RemoveRequest, RestoreRequest, Selection};
use std::{ffi::OsString, num::NonZeroU32, path::Path};

#[derive(Debug, Clone)]
pub enum Target {
    Entered(OsString),
    Indexed(ObjectId),
}

impl Target {
    fn resolve(&self, gui: &PreparedGui) -> Result<Location, OperationError> {
        match self {
            Self::Entered(raw) => match Location::parse(raw, &gui.paths.cwd).map_err(input)? {
                Location::Remote(mut id) => {
                    id.namespace.clone_from(&gui.namespace);
                    Ok(Location::Remote(id))
                }
                local if Path::new(raw).is_absolute() => Ok(local),
                _ => Err(input("ローカルパスは絶対パスで指定してください")),
            },
            Self::Indexed(id) if id.namespace == gui.namespace && id.scheme == RemoteScheme::S3 => {
                Ok(Location::Remote(id.clone()))
            }
            Self::Indexed(_) => Err(input("選択対象は現在の接続先の記録ではありません")),
        }
    }

    fn remote(&self, gui: &PreparedGui) -> Result<ObjectId, OperationError> {
        match self.resolve(gui)? {
            Location::Remote(id) => Ok(id),
            Location::Local(_) => Err(input("S3 URI を指定してください")),
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Scope {
    recursive: bool,
    max_depth: Option<NonZeroU32>,
}

impl Scope {
    pub fn parse(recursive: bool, depth: &str) -> Result<Self, OperationError> {
        let depth = depth.trim();
        let max_depth = if depth.is_empty() {
            None
        } else {
            if !recursive {
                return Err(input("深さを指定するには再帰を有効にしてください"));
            }
            Some(
                depth
                    .parse::<NonZeroU32>()
                    .map_err(|_| input("深さには1以上の整数を指定してください"))?,
            )
        };
        Ok(Self {
            recursive,
            max_depth,
        })
    }

    fn selection(self, root: Location, cwd: &Path) -> Result<Selection, OperationError> {
        if !self.recursive && matches!(&root, Location::Remote(id) if id.key.is_empty()) {
            return Err(input(
                "単一対象には S3 のオブジェクトキーを指定してください",
            ));
        }
        Selection::new(root, self.recursive, self.max_depth, cwd)
    }
}

#[derive(Debug, Default, Clone)]
pub struct ListQuery {
    pub target: Option<Target>,
    pub scope: Scope,
}

impl PreparedGui {
    pub fn prepare_list(
        &self,
        query: &ListQuery,
        sort: SortSpec,
    ) -> Result<BrowseRequest, OperationError> {
        let ignore = self.settings.ignore.value.clone();
        let scope = query.scope;
        let target = match &query.target {
            Some(target) => BrowseTarget::Scope(IndexScope {
                root: target.remote(self)?,
                recursive: scope.recursive,
                max_depth: scope.max_depth,
                ignore,
            }),
            None if scope.recursive => return Err(input("再帰一覧には S3 URI が必要です")),
            None => BrowseTarget::Roots { ignore },
        };
        Ok(BrowseRequest {
            target,
            projection: if scope.recursive {
                BrowseProjection::Objects
            } else {
                BrowseProjection::Exact
            },
            sort,
        })
    }

    pub fn prepare_copy(
        &self,
        source: &Target,
        destination: &Target,
        scope: Scope,
    ) -> Result<CopyRequest, OperationError> {
        let source = source.resolve(self)?;
        let destination = destination.resolve(self)?;
        if matches!(
            (&source, &destination),
            (Location::Local(_), Location::Local(_))
        ) {
            return Err(input("コピーの元または宛先に S3 URI を指定してください"));
        }
        Ok(CopyRequest {
            source: scope.selection(source, &self.paths.cwd)?,
            destination,
            cwd: self.paths.cwd.clone(),
            ignore: self.settings.ignore.value.clone(),
            protected: self.protected_index(),
            retry_count: self.settings.copy_retry_count.value,
            policy: self.settings.copy_policy(),
            jobs: self.copy_jobs,
            preflight_jobs: self.preflight_jobs,
        })
    }

    pub fn prepare_remove(
        &self,
        target: &Target,
        scope: Scope,
    ) -> Result<RemoveRequest, OperationError> {
        Ok(RemoveRequest {
            selection: self.remote_selection(target, scope)?,
            ignore: self.settings.ignore.value.clone(),
            protected: self.protected_index(),
            auto_approve: false,
        })
    }

    pub fn prepare_restore(
        &self,
        targets: &[(Target, Scope)],
        duration: &str,
    ) -> Result<RestoreRequest, OperationError> {
        let days = duration.parse().map_err(input)?;
        if targets.is_empty() {
            return Err(input("復元する S3 URI を1件以上指定してください"));
        }
        let selections = targets
            .iter()
            .map(|(target, scope)| self.remote_selection(target, *scope))
            .collect::<Result<_, _>>()?;
        Ok(RestoreRequest {
            selections,
            ignore: self.settings.ignore.value.clone(),
            protected: self.protected_index(),
            days,
            tier: self.settings.restore_tier.value,
        })
    }

    pub fn prepare_reconcile(
        &self,
        target: &Target,
        scope: Scope,
    ) -> Result<ReconcileRequest, OperationError> {
        Ok(ReconcileRequest {
            selection: self.remote_selection(target, scope)?,
            ignore: self.settings.ignore.value.clone(),
        })
    }

    fn remote_selection(&self, target: &Target, scope: Scope) -> Result<Selection, OperationError> {
        scope.selection(Location::Remote(target.remote(self)?), &self.paths.cwd)
    }

    #[doc(hidden)]
    pub fn protected_index(&self) -> Option<ObjectId> {
        let Location::Remote(id) = &self.settings.index_location.value else {
            return None;
        };
        let mut id = id.clone();
        id.namespace.clone_from(&self.namespace);
        Some(id)
    }
}
