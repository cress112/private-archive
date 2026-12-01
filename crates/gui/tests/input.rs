use archive_config::Paths;
use archive_domain::{Location, ObjectId, RestoreTier};
use archive_index::{BrowseProjection, BrowseTarget, SortSpec};
use archive_sync::SelectionMode;
use clap::Parser;
use private_archive_gui::{
    GuiArgs, PreparedGui,
    input::{ListQuery, Scope, Target},
};
use std::{ffi::OsString, os::unix::ffi::OsStringExt, path::Path};

fn prepared(root: &Path) -> PreparedGui {
    let mut prepared = GuiArgs::parse_from([
        "gui",
        "--index-location",
        "s3://bucket/index.db",
        "--ignore",
        "*.tmp",
        "--retry-count",
        "3",
        "--copy-jobs",
        "3",
        "--preflight-jobs",
        "6",
        "--restore-tier",
        "Standard",
    ])
    .prepare(Paths {
        home: root.join("home"),
        cwd: root.into(),
    })
    .unwrap();
    prepared.namespace = "fixture".into();
    prepared
}

fn entered(value: &str) -> Target {
    Target::Entered(value.into())
}

#[test]
fn copy_directions_keep_os_path_bytes_and_opaque_s3_keys() {
    let temp = tempfile::tempdir().unwrap();
    let gui = prepared(temp.path());
    let os_path = temp.path().join(OsString::from_vec(vec![b'a', 0xff]));
    let local = Target::Entered(os_path.clone().into_os_string());
    let key = "literal/%2F//../object ";
    let remote = entered(&format!("s3://bucket/{key}"));
    let mut id = ObjectId::parse_s3("s3://bucket/destination").unwrap();
    id.namespace = gui.namespace.clone();
    let selected = Target::Indexed(id.clone());
    let exact = Scope::default();

    let upload = gui.prepare_copy(&local, &remote, exact).unwrap();
    assert_eq!(upload.source.root, Location::Local(os_path.clone()));
    assert!(
        matches!(upload.destination, Location::Remote(id) if id.key == key && id.namespace == "fixture")
    );
    assert_eq!(upload.ignore, ["*.tmp"]);
    assert_eq!(upload.retry_count, 3);
    assert_eq!((upload.jobs.get(), upload.preflight_jobs.get()), (3, 6));
    assert!(
        matches!(upload.protected, Some(id) if id.key == "index.db" && id.namespace == "fixture")
    );

    let download = gui.prepare_copy(&remote, &local, exact).unwrap();
    assert!(matches!(download.source.root, Location::Remote(id) if id.key == key));
    assert_eq!(download.destination, Location::Local(os_path));
    let copy = gui.prepare_copy(&remote, &selected, exact).unwrap();
    assert_eq!(copy.destination, Location::Remote(id));
    assert!(gui.prepare_copy(&local, &local, exact).is_err());
    assert!(
        gui.prepare_copy(&entered("relative"), &remote, exact)
            .is_err()
    );
    assert!(
        gui.prepare_copy(&entered("s3://bucket"), &local, exact)
            .is_err()
    );
    assert!(!gui.settings.config_path.exists());
}

#[test]
fn scopes_and_restore_input_validate_before_any_store_access() {
    let temp = tempfile::tempdir().unwrap();
    let gui = prepared(temp.path());
    assert!(Scope::parse(false, "2").is_err());
    for invalid in ["0", "-1", "4294967296", "1.5"] {
        assert!(Scope::parse(true, invalid).is_err());
    }
    let exact = Scope::default();
    let recursive = Scope::parse(true, "2").unwrap();
    let bucket = entered("s3://bucket");
    let file = entered("s3://bucket/first");
    let prefixed = entered("s3://bucket/second");
    let foreign = Target::Indexed(ObjectId::parse_s3("s3://bucket/first").unwrap());
    assert!(gui.prepare_remove(&bucket, exact).is_err());
    assert!(gui.prepare_remove(&foreign, exact).is_err());
    assert!(
        gui.prepare_remove(&entered("https://bucket/key"), exact)
            .is_err()
    );
    assert!(gui.prepare_reconcile(&bucket, exact).is_err());
    assert!(gui.prepare_reconcile(&entered("/tmp/file"), exact).is_err());
    let remove = gui.prepare_remove(&bucket, recursive).unwrap();
    assert!(!remove.auto_approve);
    assert_eq!(remove.ignore, ["*.tmp"]);
    let reconcile = gui
        .prepare_reconcile(&prefixed, Scope::parse(true, "").unwrap())
        .unwrap();
    assert_eq!(reconcile.selection.mode, SelectionMode::Descendants);
    assert!(reconcile.selection.max_depth.is_none());

    let target_list = [(file.clone(), exact), (prefixed, recursive), (file, exact)];
    assert!(gui.prepare_restore(&[], "1w").is_err());
    assert!(gui.prepare_restore(&[(bucket, exact)], "1w").is_err());
    for invalid in ["0d", "1h", "1000000000w"] {
        assert!(gui.prepare_restore(&target_list, invalid).is_err());
    }
    let restore = gui.prepare_restore(&target_list, "1w").unwrap();
    assert_eq!(restore.days.get(), 7);
    assert_eq!(restore.tier, RestoreTier::Standard);
    assert_eq!(restore.selections.len(), 3);
    assert_eq!(restore.selections[0].root, restore.selections[2].root);
    assert!(matches!(&restore.selections[1].root, Location::Remote(id) if id.key == "second/"));
    assert_eq!(restore.selections[1].max_depth.unwrap().get(), 2);
    assert_eq!(restore.ignore, ["*.tmp"]);
}

#[test]
fn list_requests_map_roots_exact_and_recursive_to_the_existing_query() {
    let temp = tempfile::tempdir().unwrap();
    let gui = prepared(temp.path());
    let roots = gui
        .prepare_list(&ListQuery::default(), SortSpec::default())
        .unwrap();
    assert!(matches!(roots.target, BrowseTarget::Roots { ignore } if ignore == ["*.tmp"]));
    let mut query = ListQuery {
        target: Some(entered("s3://bucket")),
        scope: Scope::default(),
    };
    let exact = gui.prepare_list(&query, SortSpec::default()).unwrap();
    assert!(matches!(exact.projection, BrowseProjection::Exact));
    assert!(matches!(exact.target, BrowseTarget::Scope(scope) if scope.root.key.is_empty()));

    query.scope = Scope::parse(true, "1").unwrap();
    assert!("size-asc,size-desc".parse::<SortSpec>().is_err());
    let recursive = gui
        .prepare_list(&query, "size-asc,name-desc".parse().unwrap())
        .unwrap();
    assert!(matches!(recursive.projection, BrowseProjection::Objects));
    assert!(
        matches!(recursive.target, BrowseTarget::Scope(scope) if scope.recursive && scope.max_depth.unwrap().get() == 1)
    );
    assert_eq!(recursive.sort.terms().len(), 2);
    query.target = None;
    assert!(gui.prepare_list(&query, SortSpec::default()).is_err());
}
