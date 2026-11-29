use archive_config::{ConfigKey, Paths};
use archive_domain::*;
use archive_index::*;
use archive_infra::SqliteIndex;
use clap::Parser;
use private_archive_gui::{
    GuiArgs, PAGE_SIZE,
    browser::{Browser, details, format_size},
    cache::{Page, ROW_CACHE_BUDGET, Row, RowCache},
    input::{ListQuery, Scope, Target as ListTarget},
    settings,
};
use std::{path::Path, time::UNIX_EPOCH};
fn args() -> GuiArgs {
    GuiArgs::parse_from(["gui", "--config", "config.toml"])
}
fn paths(root: &Path) -> Paths {
    Paths {
        home: root.join("home"),
        cwd: root.into(),
    }
}
async fn seed(root: &Path, keys: &[(&str, u64)]) {
    std::fs::write(root.join("config.toml"), "[index]\nlocation = 'data.db'\n").unwrap();
    let db = SqliteIndex::open(root.join("data.db")).await.unwrap();
    for (key, size) in keys {
        let mut m = ObjectMetadata::file(
            Location::Remote(ObjectId::parse_s3(&format!("s3://bucket/{key}")).unwrap()),
            *size,
        );
        m.queried_at = Some(UNIX_EPOCH);
        db.apply(MetadataPatch::full(m).unwrap()).await.unwrap();
    }
    db.close().await.unwrap();
}
async fn browser(root: &Path) -> Browser {
    Browser::new(
        args().prepare(paths(root)).unwrap(),
        BrowseControl::default(),
    )
    .await
    .unwrap()
}
async fn names(browser: &Browser, column: usize) -> Vec<String> {
    browser.columns[column]
        .listing
        .page(0, 256)
        .await
        .unwrap()
        .entries
        .iter()
        .map(|e| format!("{}:{}", e.name(), e.kind.as_str()))
        .collect()
}
#[tokio::test]
async fn columns_keep_file_prefix_identity_and_ten_local_details() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    seed(
        root,
        &[
            ("folder", 2),
            ("folder/a", 3),
            ("folder/z", 1),
            ("folder/sub/deep", 4),
        ],
    )
    .await;
    let mut app = browser(root).await;
    app.select(0, 0, BrowseControl::default()).await.unwrap();
    assert_eq!(names(&app, 1).await, ["folder:object", "folder:directory"]);
    app.select(1, 1, BrowseControl::default()).await.unwrap();
    assert_eq!(
        names(&app, 2).await,
        ["a:object", "sub:directory", "z:object"]
    );
    assert_eq!(
        details(app.selected())[2],
        ("配下の合計サイズ".into(), "計算中".into())
    );
    assert_eq!(
        app.prepared
            .directory_size(app.selected().unwrap().id.clone(), BrowseControl::default())
            .await
            .unwrap(),
        8
    );
    app.select(2, 0, BrowseControl::default()).await.unwrap();
    let detail = details(app.selected());
    assert_eq!(detail.len(), 10);
    assert_eq!(detail[0].1, "s3://bucket/folder/a");
    assert_eq!(detail[2].1, "3 B (3 bytes)");
    assert_eq!(detail[4].1, "不明");
    app.refresh(
        None,
        Some("size-asc,name-desc".parse().unwrap()),
        BrowseControl::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        names(&app, 2).await,
        ["z:object", "a:object", "sub:directory"]
    );
    assert_eq!(app.columns[2].selected_row, Some(1));
    assert_eq!(
        app.columns[1].selected.as_ref().unwrap().kind,
        IndexEntryKind::Directory
    );
}

#[tokio::test]
async fn folder_details_sum_visible_objects_across_pages_and_reload() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let keys: Vec<_> = (0..=MAX_PAGE_ENTRIES)
        .map(|index| format!("folder/sub/deeper/file-{index:04}"))
        .collect();
    let mut objects: Vec<_> = keys.iter().map(|key| (key.as_str(), 1)).collect();
    objects.extend([
        ("folder/large-a", i64::MAX as u64),
        ("folder/sub/large-b", i64::MAX as u64),
        ("folder/sub/ignore.tmp", 123_456),
        ("outside/file", 987_654),
    ]);
    seed(root, &objects).await;
    std::fs::write(
        root.join("config.toml"),
        "ignore = ['/folder/sub/ignore.tmp']\n[index]\nlocation = 'data.db'\n",
    )
    .unwrap();
    let mut app = browser(root).await;
    app.select(0, 0, BrowseControl::default()).await.unwrap();
    app.select(1, 0, BrowseControl::default()).await.unwrap();
    let dir_total = 2 * i64::MAX as u128 + MAX_PAGE_ENTRIES as u128 + 1;
    let folder = app.selected().unwrap().id.clone();
    let bytes = app
        .prepared
        .directory_size(folder.clone(), BrowseControl::default())
        .await
        .unwrap();
    assert_eq!(bytes, dir_total);
    assert_eq!(format_size(bytes), format!("18.45 EB ({dir_total} bytes)"));

    let db = SqliteIndex::open(root.join("data.db")).await.unwrap();
    let id = ObjectId::parse_s3("s3://bucket/folder/sub/unknown").unwrap();
    let mut unknown = ObjectMetadata::file(Location::Remote(id), 0);
    unknown.size = None;
    unknown.queried_at = Some(UNIX_EPOCH);
    db.apply(MetadataPatch::full(unknown).unwrap())
        .await
        .unwrap();
    db.close().await.unwrap();
    app.reload(&args(), BrowseControl::default()).await.unwrap();
    let error = app
        .prepared
        .directory_size(folder, BrowseControl::default())
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Integrity);
}
#[tokio::test]
async fn reload_keeps_uri_then_falls_back_to_parent_and_removes_last_bucket() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    seed(root, &[("folder/sub/a", 7), ("folder/keep", 2)]).await;
    let mut app = browser(root).await;
    app.select(0, 0, BrowseControl::default()).await.unwrap();
    app.select(1, 0, BrowseControl::default()).await.unwrap();
    app.select(2, 1, BrowseControl::default()).await.unwrap();
    app.select(3, 0, BrowseControl::default()).await.unwrap();
    app.reload(&args(), BrowseControl::default()).await.unwrap();
    assert_eq!(app.columns.len(), 4);
    assert_eq!(
        app.columns[3].selected.as_ref().unwrap().id.key,
        "folder/sub/a"
    );
    let db = SqliteIndex::open(root.join("data.db")).await.unwrap();
    db.remove(&ObjectId::parse_s3("s3://bucket/folder/sub/a").unwrap())
        .await
        .unwrap();
    db.close().await.unwrap();
    app.reload(&args(), BrowseControl::default()).await.unwrap();
    assert_eq!(app.columns.len(), 3);
    assert_eq!(app.columns[1].selected.as_ref().unwrap().id.key, "folder/");
    assert!(app.columns[2].selected.is_none());
    let db = SqliteIndex::open(root.join("data.db")).await.unwrap();
    db.remove(&ObjectId::parse_s3("s3://bucket/folder/keep").unwrap())
        .await
        .unwrap();
    db.close().await.unwrap();
    app.reload(&args(), BrowseControl::default()).await.unwrap();
    assert_eq!(app.columns.len(), 1);
    assert_eq!(app.columns[0].listing.summary().entries, 0);
}
#[tokio::test]
async fn ignore_origin_stays_at_bucket_and_location_changes_reset_navigation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    seed(
        root,
        &[
            ("folder/hidden/a", 7),
            ("folder/visible/a", 2),
            (".git/config", 1),
        ],
    )
    .await;
    std::fs::write(
        root.join("config.toml"),
        "ignore=['folder/hidden/**']\n[index]\nlocation='data.db'\n",
    )
    .unwrap();
    let mut app = browser(root).await;
    app.select(0, 0, BrowseControl::default()).await.unwrap();
    assert_eq!(names(&app, 1).await, [".git:directory", "folder:directory"]);
    app.select(1, 1, BrowseControl::default()).await.unwrap();
    assert_eq!(names(&app, 2).await, ["visible:directory"]);
    app.select(2, 0, BrowseControl::default()).await.unwrap();
    assert_eq!(names(&app, 3).await, ["a:object"]);
    std::fs::write(root.join("config.toml"), "[index]\nlocation='new.db'\n").unwrap();
    app.reload(&args(), BrowseControl::default()).await.unwrap();
    assert_eq!(app.columns.len(), 1);
    assert_eq!(app.columns[0].listing.summary().entries, 0);
    let db = SqliteIndex::open(root.join("data.db")).await.unwrap();
    assert!(
        db.get(&ObjectId::parse_s3("s3://bucket/folder/hidden/a").unwrap())
            .await
            .unwrap()
            .is_some()
    );
    db.close().await.unwrap();
}
#[test]
fn settings_use_raw_saved_values_and_validate_batches_before_atomic_save() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let p = paths(root);
    let args = args();
    let (exists, rows) = settings::read(&args, &p).unwrap();
    assert!(!exists);
    assert!(rows.iter().all(|r| r.saved.is_none()));
    assert!(!root.join("config.toml").exists());
    archive_config::init(&p, args.config.as_deref()).unwrap();
    settings::save(
        &args,
        &p,
        &[
            (ConfigKey::IndexLocation, Some("~/archive.db".into())),
            (ConfigKey::LogLevel, Some("warn".into())),
            (ConfigKey::CopyRetryCount, Some("3".into())),
        ],
    )
    .unwrap();
    let (_, rows) = settings::read(&args, &p).unwrap();
    assert_eq!(rows[0].saved.as_deref(), Some("~/archive.db"));
    let retry = rows
        .iter()
        .find(|r| r.key == ConfigKey::CopyRetryCount)
        .unwrap();
    assert_eq!(retry.saved.as_deref(), Some("3"));
    assert_eq!(retry.effective, "3");
    let before = std::fs::read(root.join("config.toml")).unwrap();
    assert!(
        settings::save(
            &args,
            &p,
            &[
                (ConfigKey::LogLevel, Some("debug".into())),
                (ConfigKey::DataClass, Some("bogus".into()))
            ]
        )
        .is_err()
    );
    assert_eq!(std::fs::read(root.join("config.toml")).unwrap(), before);
    settings::save(
        &args,
        &p,
        &[
            (ConfigKey::LogLevel, None),
            (ConfigKey::CopyRetryCount, None),
        ],
    )
    .unwrap();
    let (_, rows) = settings::read(&args, &p).unwrap();
    let log = rows.iter().find(|r| r.key == ConfigKey::LogLevel).unwrap();
    assert!(log.saved.is_none());
    assert_eq!(log.effective, "\"info\"");
    let retry = rows
        .iter()
        .find(|r| r.key == ConfigKey::CopyRetryCount)
        .unwrap();
    assert!(retry.saved.is_none());
    assert_eq!(retry.effective, "0");
    let runtime = GuiArgs::parse_from(["gui", "--config", "config.toml", "--log-level", "trace"]);
    let (_, rows) = settings::read(&runtime, &p).unwrap();
    let log = rows.iter().find(|r| r.key == ConfigKey::LogLevel).unwrap();
    assert_eq!(log.effective, "\"trace\"");
    assert!(log.saved.is_none());
}
#[test]
fn row_cache_enforces_global_budget_and_lru_across_columns() {
    let mut cache = RowCache::default();
    for column in 0..50 {
        let rows = (0..256)
            .map(|_| Row {
                name: "n".repeat(2048),
                uri: "u".repeat(2048),
                kind: "object".into(),
                namespace: "aws".into(),
                style: Default::default(),
            })
            .collect();
        cache.insert(Page {
            generation: 1,
            column,
            start: 0,
            rows,
        });
        assert!(cache.bytes() <= ROW_CACHE_BUDGET);
    }
    assert!(cache.row(1, 0, 0).is_none());
    assert!(cache.row(1, 49, 0).is_some());
    assert!(cache.row(2, 49, 0).is_none());
    cache.clear();
    assert_eq!(cache.bytes(), 0);
}

#[tokio::test]
async fn invalid_new_location_drops_the_old_selection_and_can_be_recovered() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    seed(root, &[("p/a", 3)]).await;
    let mut app = browser(root).await;
    app.select(0, 0, BrowseControl::default()).await.unwrap();
    let bad = b"bad database bytes";
    std::fs::write(root.join("bad.db"), bad).unwrap();
    std::fs::write(root.join("config.toml"), "[index]\nlocation='bad.db'\n").unwrap();
    assert!(app.reload(&args(), BrowseControl::default()).await.is_err());
    assert!(app.columns.is_empty());
    assert_eq!(std::fs::read(root.join("bad.db")).unwrap(), bad);
    std::fs::write(root.join("config.toml"), "[index]\nlocation='data.db'\n").unwrap();
    app.reload(&args(), BrowseControl::default()).await.unwrap();
    assert_eq!(app.columns.len(), 1);
    assert_eq!(app.columns[0].listing.summary().entries, 1);
}

fn list_query(uri: &str, recursive: bool, depth: &str) -> ListQuery {
    ListQuery {
        target: Some(ListTarget::Entered(uri.into())),
        scope: Scope::parse(recursive, depth).unwrap(),
    }
}

#[tokio::test]
async fn listing_matches_exact_and_prefix_queries_and_returns_to_hierarchy() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    seed(root, &[("folder", 2), ("folder/file", 3)]).await;
    let mut app = browser(root).await;
    app.show_listing(ListQuery::default(), BrowseControl::default())
        .await
        .unwrap();
    assert_eq!(names(&app, 0).await, ["bucket:root"]);
    app.show_listing(
        list_query("s3://bucket/folder", false, ""),
        BrowseControl::default(),
    )
    .await
    .unwrap();
    assert!(app.is_listing());
    assert_eq!(names(&app, 0).await, ["folder:object"]);
    app.select(0, 0, BrowseControl::default()).await.unwrap();
    let detail = details(app.selected());
    assert_eq!(detail.len(), 10);
    assert_eq!(detail[2].1, "2 B (2 bytes)");

    app.show_listing(
        list_query("s3://bucket/folder/", false, ""),
        BrowseControl::default(),
    )
    .await
    .unwrap();
    assert_eq!(names(&app, 0).await, ["folder:directory"]);
    app.select(0, 0, BrowseControl::default()).await.unwrap();
    assert_eq!(app.columns.len(), 1);
    assert_eq!(details(app.selected())[2].1, "計算中");
    app.show_listing(
        list_query("s3://bucket/missing", false, ""),
        BrowseControl::default(),
    )
    .await
    .unwrap();
    assert_eq!(app.columns[0].listing.summary().entries, 0);
    assert!(app.selected().is_none());

    app.top(BrowseControl::default()).await.unwrap();
    assert!(!app.is_listing());
    app.select(0, 0, BrowseControl::default()).await.unwrap();
    assert_eq!(names(&app, 1).await, ["folder:object", "folder:directory"]);
}

#[tokio::test]
async fn recursive_listing_sorts_across_pages_and_preserves_selection_on_reload() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let same_size: Vec<_> = (0..=PAGE_SIZE).map(|n| format!("p/file-{n:04}")).collect();
    let mut keys: Vec<_> = same_size.iter().map(|key| (key.as_str(), 10)).collect();
    keys.extend([
        ("p/last", 20),
        ("p/skip.tmp", 1),
        ("p/sub/deep", 1),
        ("prefix/a", 1),
    ]);
    seed(root, &keys).await;
    std::fs::write(
        root.join("config.toml"),
        "ignore=['*.tmp']\n[index]\nlocation='data.db'\n",
    )
    .unwrap();
    let mut app = browser(root).await;
    app.show_listing(
        list_query("s3://bucket/p", true, "1"),
        BrowseControl::default(),
    )
    .await
    .unwrap();
    app.select(0, 0, BrowseControl::default()).await.unwrap();
    let selected = app.selected().unwrap().id.clone();
    app.refresh(
        None,
        Some("size-asc,name-desc".parse().unwrap()),
        BrowseControl::default(),
    )
    .await
    .unwrap();
    assert_eq!(app.columns[0].selected_row, Some(PAGE_SIZE as u64));
    let listing = &app.columns[0].listing;
    assert_eq!(listing.summary().entries, PAGE_SIZE as u64 + 2);
    let first = listing.page(0, PAGE_SIZE).await.unwrap();
    assert_eq!(first.entries.len(), PAGE_SIZE);
    assert_eq!(first.entries[0].name(), "file-0256");
    let second = listing.page(first.next.unwrap(), PAGE_SIZE).await.unwrap();
    assert_eq!(
        second
            .entries
            .iter()
            .map(IndexEntry::name)
            .collect::<Vec<_>>(),
        ["file-0000", "last"]
    );
    assert!(second.next.is_none());

    let db = SqliteIndex::open(root.join("data.db")).await.unwrap();
    let mut updated = ObjectMetadata::file(Location::Remote(selected.clone()), 1);
    updated.queried_at = Some(UNIX_EPOCH);
    db.apply(MetadataPatch::full(updated).unwrap())
        .await
        .unwrap();
    assert_eq!(details(app.selected())[2].1, "10 B (10 bytes)");
    app.reload(&args(), BrowseControl::default()).await.unwrap();
    assert_eq!(app.selected().unwrap().id, selected);
    assert_eq!(app.columns[0].selected_row, Some(0));
    assert_eq!(details(app.selected())[2].1, "1 B (1 bytes)");

    db.remove(&selected).await.unwrap();
    db.close().await.unwrap();
    app.reload(&args(), BrowseControl::default()).await.unwrap();
    assert!(app.selected().is_none());
    assert_eq!(
        app.columns[0].listing.summary().entries,
        PAGE_SIZE as u64 + 1
    );

    let corrupt = b"invalid SQLite bytes";
    std::fs::write(root.join("bad.db"), corrupt).unwrap();
    std::fs::write(root.join("config.toml"), "[index]\nlocation='bad.db'\n").unwrap();
    assert!(app.reload(&args(), BrowseControl::default()).await.is_err());
    assert!(app.columns.is_empty());
    assert_eq!(std::fs::read(root.join("bad.db")).unwrap(), corrupt);
}

#[cfg(feature = "test-fixtures")]
#[tokio::test]
async fn scoped_listing_of_an_s3_index_only_reads_the_local_copy() {
    let temp = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let args = GuiArgs::parse_from([
        "gui",
        "--config",
        "config.toml",
        "--index-location",
        "s3://bucket/index.db",
        "--test-endpoint",
        &endpoint,
    ]);
    let prepared = args.prepare(paths(temp.path())).unwrap();
    let path = archive_infra::prepare_index_path(
        &prepared.paths.home,
        &prepared.settings.index_location.value,
        &prepared.namespace,
    )
    .unwrap();
    let db = SqliteIndex::open(path).await.unwrap();
    let mut id = ObjectId::parse_s3("s3://bucket/folder/entry").unwrap();
    id.namespace.clone_from(&prepared.namespace);
    let mut metadata = ObjectMetadata::file(Location::Remote(id), 17);
    metadata.queried_at = Some(UNIX_EPOCH);
    db.apply(MetadataPatch::full(metadata).unwrap())
        .await
        .unwrap();
    db.close().await.unwrap();
    let mut app = Browser::new(prepared, BrowseControl::default())
        .await
        .unwrap();
    app.show_listing(
        list_query("s3://bucket/folder/", true, ""),
        BrowseControl::default(),
    )
    .await
    .unwrap();
    assert_eq!(names(&app, 0).await, ["entry:object"]);
    app.reload(&args, BrowseControl::default()).await.unwrap();
    assert_eq!(names(&app, 0).await, ["entry:object"]);
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[cfg(feature = "test-fixtures")]
#[tokio::test]
async fn top_empty_foreign_namespace_and_precancel_make_zero_store_requests() {
    use archive_sync::CancelContext;
    use private_archive_gui::reconcile::{self, Target};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let args = GuiArgs::parse_from([
        "gui",
        "--config",
        root.join("config").to_str().unwrap(),
        "--index-location",
        root.join("db").to_str().unwrap(),
        "--test-endpoint",
        &endpoint,
    ]);
    let prepared = args.prepare(paths(root)).unwrap();
    let cancel = CancelContext::new();
    cancel.cancel();
    assert_eq!(
        reconcile::execute(&args, &prepared, Target::Top, None, &(), &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
    assert!(!root.join("db").exists());
    assert_eq!(
        reconcile::execute(
            &args,
            &prepared,
            Target::Top,
            None,
            &(),
            &CancelContext::new()
        )
        .await
        .unwrap_err()
        .kind,
        ErrorKind::Input
    );
    let entry = IndexEntry {
        id: ObjectId::parse_s3("s3://bucket/key").unwrap(),
        kind: IndexEntryKind::Object,
        metadata: None,
    };
    assert_eq!(
        reconcile::execute(
            &args,
            &prepared,
            Target::Selected(Box::new(entry)),
            None,
            &(),
            &CancelContext::new()
        )
        .await
        .unwrap_err()
        .kind,
        ErrorKind::Input
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}
