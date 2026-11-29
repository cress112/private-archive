#![cfg(feature = "test-fixtures")]

use archive_config::Paths;
use archive_domain::OperationState;
use archive_index::BrowseControl;
use archive_sync::CancelContext;
use clap::Parser;
use private_archive_gui::{
    GuiArgs, PreparedGui,
    browser::Browser,
    input::{Scope, Target},
    jobs::{Job, Jobs, Outcome, Snapshot},
    operations::Request,
    reconcile,
};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    task::{JoinHandle, LocalSet},
};

struct Fixture {
    endpoint: String,
    seen: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}

impl Fixture {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let requests = seen.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let requests = requests.clone();
                tokio::spawn(async move { serve(stream, requests).await });
            }
        });
        Self {
            endpoint,
            seen,
            task,
        }
    }

    fn gui(&self, path: &Path, index: &str) -> (GuiArgs, PreparedGui) {
        let args = GuiArgs::parse_from([
            "gui",
            "--index-location",
            index,
            "--config",
            "absent.toml",
            "--test-endpoint",
            &self.endpoint,
        ]);
        let prepared = args
            .prepare(Paths {
                home: path.join("home"),
                cwd: path.into(),
            })
            .unwrap();
        (args, prepared)
    }

    fn count(&self, prefix: &str) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.starts_with(prefix))
            .count()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(stream: TcpStream, requests: Arc<Mutex<Vec<String>>>) {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
        return;
    }
    let request = line.trim_end().to_owned();
    let mut length = 0;
    loop {
        line.clear();
        if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        if line == "\r\n" {
            break;
        }
        if let Some((header, value)) = line.split_once(':') {
            if header.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse::<usize>().unwrap();
            }
            if header.eq_ignore_ascii_case("expect") && value.trim() == "100-continue" {
                stream
                    .get_mut()
                    .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                    .await
                    .unwrap();
            }
        }
    }
    if length > 0 {
        assert!(length <= 4096);
        stream.read_exact(&mut vec![0; length]).await.unwrap();
    }
    requests.lock().unwrap().push(request.clone());
    let response: &[u8] = match request.split_whitespace().next().unwrap() {
        "HEAD" if request.contains("/cold ") => b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nx-amz-storage-class: DEEP_ARCHIVE\r\nConnection: close\r\n\r\n",
        "HEAD" => b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\n",
        "GET" => b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata",
        "POST" if request.contains("?restore") => b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        "DELETE" if request.split_whitespace().nth(1).unwrap().split('?').next() == Some("/bucket/unknown") => b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        "DELETE" => b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
        _ => panic!("unexpected fixture request {request}"),
    };
    let _ = stream.get_mut().write_all(response).await;
}

async fn wait(jobs: &Jobs, job: &Job, ready: impl Fn(&Snapshot) -> bool) -> Snapshot {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let snapshot = job.snapshot();
            if ready(&snapshot) {
                return snapshot;
            }
            assert!(
                snapshot.outcome.is_none(),
                "unexpected completion: {snapshot:?}"
            );
            jobs.changed().await;
        }
    })
    .await
    .unwrap()
}

async fn done(jobs: &Jobs, job: &Job) -> Snapshot {
    wait(jobs, job, |snapshot| snapshot.outcome.is_some()).await
}

fn remote(key: &str) -> Target {
    Target::Entered(format!("s3://bucket/{key}").into())
}

#[tokio::test]
async fn copy_preflight_precedes_store_and_corrupt_index_only_warns_for_data_operations() {
    LocalSet::new()
        .run_until(async {
            let server = Fixture::start().await;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path();
            std::fs::write(path.join("bad.db"), b"broken index").unwrap();
            let jobs = Jobs::default();
            let (args, gui) = server.gui(path, "bad.db");
            let missing = Target::Entered(path.join("missing").into());
            let request = gui
                .prepare_copy(&missing, &remote("file"), Scope::default())
                .unwrap();
            let job = jobs
                .start(args, gui, Request::Copy(request), CancelContext::new())
                .unwrap();
            assert!(matches!(
                done(&jobs, &job).await.outcome,
                Some(Outcome::Failed(_))
            ));
            assert!(server.seen.lock().unwrap().is_empty());

            let (args, gui) = server.gui(path, "bad.db");
            let local = Target::Entered(path.join("received").into());
            let request = gui
                .prepare_copy(&remote("file"), &local, Scope::default())
                .unwrap();
            let job = jobs
                .start(args, gui, Request::Copy(request), CancelContext::new())
                .unwrap();
            let result = done(&jobs, &job).await;
            assert!(
                matches!(result.outcome, Some(Outcome::Success)),
                "{result:?}"
            );
            assert_eq!(result.counts.copied, 1);
            assert!(result.counts.warnings > 0);
            assert!(job.page(0).await.unwrap().rows[0].contains("4 bytes"));
            assert_eq!(std::fs::read(path.join("received")).unwrap(), b"data");
            assert_eq!(std::fs::read(path.join("bad.db")).unwrap(), b"broken index");

            let (args, gui) = server.gui(path, "bad.db");
            let request = gui
                .prepare_reconcile(&remote("file"), Scope::default())
                .unwrap();
            let head = server.count("HEAD ");
            let job = jobs
                .start(
                    args,
                    gui,
                    Request::Reconcile(reconcile::Target::Direct(request), None),
                    CancelContext::new(),
                )
                .unwrap();
            assert!(matches!(
                done(&jobs, &job).await.outcome,
                Some(Outcome::Failed(_))
            ));
            assert_eq!(server.count("HEAD "), head);
            jobs.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn reconcile_direct_and_restore_share_the_index_without_refreshing_the_browser() {
    LocalSet::new()
        .run_until(async {
            let server = Fixture::start().await;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path();
            let jobs = Jobs::default();
            let (args, gui) = server.gui(path, "index.db");
            let mut browser = Browser::new(gui, BrowseControl::default()).await.unwrap();
            assert_eq!(browser.columns[0].listing.summary().entries, 0);
            let (_, gui) = server.gui(path, "index.db");
            let request = gui
                .prepare_reconcile(&remote("cold"), Scope::default())
                .unwrap();
            let job = jobs
                .start(
                    args.clone(),
                    gui,
                    Request::Reconcile(reconcile::Target::Direct(request), None),
                    CancelContext::new(),
                )
                .unwrap();
            let result = done(&jobs, &job).await;
            assert!(
                matches!(result.outcome, Some(Outcome::Success)),
                "{result:?}"
            );
            assert_eq!(result.counts.observed, 1);
            assert_eq!(browser.columns[0].listing.summary().entries, 0);
            browser
                .reload(&args, BrowseControl::default())
                .await
                .unwrap();
            assert_eq!(browser.columns[0].listing.summary().entries, 1);

            let (_, gui) = server.gui(path, "index.db");
            let request = gui
                .prepare_restore(&[(remote("cold"), Scope::default())], "7d")
                .unwrap();
            let job = jobs
                .start(
                    args.clone(),
                    gui,
                    Request::Restore(request),
                    CancelContext::new(),
                )
                .unwrap();
            std::fs::write(path.join("absent.toml"), "[restore]\ntier='Standard'\n").unwrap();
            let result = done(&jobs, &job).await;
            assert!(
                matches!(result.outcome, Some(Outcome::Success)),
                "{result:?}"
            );
            assert_eq!(result.counts.accepted, 1);
            assert_eq!(server.count("POST /bucket/cold?restore"), 1);
            assert!(job.page(0).await.unwrap().rows[0].contains("7日 · Bulk"));

            let (_, gui) = server.gui(path, "index.db");
            let request = gui
                .prepare_restore(&[(remote("cold"), Scope::default())], "1d")
                .unwrap();
            let job = jobs
                .start(args, gui, Request::Restore(request), CancelContext::new())
                .unwrap();
            assert!(matches!(
                done(&jobs, &job).await.outcome,
                Some(Outcome::Success)
            ));
            assert!(job.page(0).await.unwrap().rows[0].contains("1日 · Standard"));
            assert_eq!(server.count("POST /bucket/cold?restore"), 2);
            jobs.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn overlapping_deletes_keep_confirmation_and_cancellation_per_job() {
    LocalSet::new().run_until(async {
        let server = Fixture::start().await;
        let dir = tempfile::tempdir().unwrap();
        let jobs = Jobs::default();
        let start = |key| {
            let (args, gui) = server.gui(dir.path(), "index.db");
            let request = gui.prepare_remove(&remote(key), Scope::default()).unwrap();
            jobs.start(args, gui, Request::Remove(request), CancelContext::new())
        };
        let first = start("same").unwrap();
        let second = start("same").unwrap();
        for job in [&first, &second] {
            let request = wait(&jobs, job, |view| view.confirmation.is_some()).await.confirmation.unwrap();
            assert_eq!((request.uri.as_str(), request.objects, request.bytes), ("s3://bucket/same", 1, Some(4)));
        }
        assert!(start("other").is_err());
        assert!(!jobs.reply(999, true));
        assert!(jobs.reply(first.id(), false));
        assert!(!jobs.reply(first.id(), true));
        assert!(matches!(done(&jobs, &first).await.outcome, Some(Outcome::Declined(_))));
        assert_eq!(server.count("DELETE "), 0);
        let cancelled = start("cancelled").unwrap();
        wait(&jobs, &cancelled, |view| view.confirmation.is_some()).await;
        jobs.cancel(cancelled.id());
        assert!(!jobs.reply(cancelled.id(), true));
        assert!(matches!(done(&jobs, &cancelled).await.outcome, Some(Outcome::Cancelled(_))));
        assert!(second.snapshot().confirmation.is_some());
        assert!(jobs.reply(second.id(), true));
        let result = done(&jobs, &second).await;
        assert!(matches!(result.outcome, Some(Outcome::Success)), "{result:?}");
        assert_eq!(result.counts.removed, 1);
        assert_eq!(server.count("DELETE "), 1);

        let unknown = start("unknown").unwrap();
        wait(&jobs, &unknown, |view| view.confirmation.is_some()).await;
        assert!(jobs.reply(unknown.id(), true));
        let result = done(&jobs, &unknown).await;
        assert!(matches!(&result.outcome, Some(Outcome::Failed(error)) if error.outcome == OperationState::Unknown), "{result:?}");
        assert_eq!(result.counts.removed, 0);
        assert!(unknown.page(0).await.unwrap().rows.is_empty());

        let closing = start("closing").unwrap();
        wait(&jobs, &closing, |view| view.confirmation.is_some()).await;
        let before = server.count("DELETE ");
        jobs.close();
        assert!(!jobs.reply(closing.id(), true));
        assert!(matches!(done(&jobs, &closing).await.outcome, Some(Outcome::Cancelled(_))));
        assert_eq!(server.count("DELETE "), before);
        jobs.shutdown().await;
    }).await;
}
