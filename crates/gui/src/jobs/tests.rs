use super::*;
use tokio::task::LocalSet;

#[tokio::test]
async fn first_cancel_preserves_success_confirmed_during_shutdown() {
    LocalSet::new()
        .run_until(async {
            let jobs = Jobs::default();
            let job = jobs
                .spawn(
                    Kind::Copy,
                    String::new(),
                    LogLevel::Info,
                    CancelContext::new(),
                    |job| async move {
                        job.cancel();
                        job.record(
                            |counts| {
                                counts.copied = 1;
                                counts.bytes = 4;
                            },
                            "confirmed".into(),
                        )
                        .await;
                        Ok(Summary::Copy(CopySummary {
                            skips: Default::default(),
                            files: 1,
                            bytes: 4,
                            ..CopySummary::default()
                        }))
                    },
                )
                .unwrap();
            jobs.changed().await;
            tokio::time::timeout(Duration::from_secs(5), async {
                while !job.is_finished() {
                    jobs.changed().await;
                }
            })
            .await
            .unwrap();
            let snapshot = job.snapshot();
            assert!(matches!(snapshot.outcome, Some(Outcome::Cancelled(_))));
            assert_eq!((snapshot.counts.copied, snapshot.counts.bytes), (1, 4));
            assert_eq!(job.page(0).await.unwrap().rows, ["confirmed"]);
            jobs.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn concurrent_callbacks_keep_all_confirmed_rows_on_disk_after_failure() {
    LocalSet::new().run_until(async {
        let jobs = Jobs::default();
        let job = jobs.spawn(Kind::Copy, String::new(), LogLevel::Error, CancelContext::new(), |job| async move {
            let record_half = |prefix| {
                let job = job.clone();
                async move {
                    for row in 0..70 {
                        job.record(|counts| counts.copied += 1, format!("{prefix}{row:02}")).await;
                    }
                }
            };
            tokio::join!(record_half("a"), record_half("b"));
            let mut error = OperationError::new(ErrorKind::Unavailable, "fixture-copy", "lost response");
            error.outcome = OperationState::Unknown;
            Err(error)
        }).unwrap();

        tokio::time::timeout(Duration::from_secs(15), async {
            while !job.is_finished() {
                jobs.changed().await;
            }
        }).await.unwrap();
        let snapshot = job.snapshot();
        assert!(matches!(snapshot.outcome, Some(Outcome::Failed(error)) if error.outcome == OperationState::Unknown));
        assert_eq!(snapshot.counts.copied, 140);
        let first = job.page(0).await.unwrap();
        let second = job.page(first.next).await.unwrap();
        let third = job.page(second.next).await.unwrap();
        assert_eq!((first.rows.len(), second.rows.len(), third.rows.len()), (64, 64, 12));
        assert!(job.page(third.next).await.unwrap().rows.is_empty());
        let mut rows: Vec<_> = first.rows.into_iter().chain(second.rows).chain(third.rows).collect();
        rows.sort();
        let expected: Vec<_> = ["a", "b"].into_iter().flat_map(|p| (0..70).map(move |n| format!("{p}{n:02}"))).collect();
        assert_eq!(rows, expected);
        jobs.shutdown().await;
    }).await;
}

#[tokio::test]
async fn closing_cancels_all_jobs_without_extending_an_earlier_stop() {
    LocalSet::new()
        .run_until(async {
            let jobs = Jobs::default();
            let run = |job: Arc<Job>| async move {
                job.cancel.cancelled().await;
                job.cancel.check("test-close")?;
                unreachable!()
            };
            let first = jobs
                .spawn(
                    Kind::Copy,
                    String::new(),
                    LogLevel::Info,
                    CancelContext::new().with_deadline(Instant::now() - Duration::from_secs(5)),
                    run,
                )
                .unwrap();
            let first_stop = first.cancel.cleanup_deadline();
            let second = jobs
                .spawn(
                    Kind::Remove,
                    String::new(),
                    LogLevel::Info,
                    CancelContext::new(),
                    run,
                )
                .unwrap();
            let closing_started = Instant::now();
            let deadline = jobs.close();
            assert!(
                deadline <= closing_started + Duration::from_secs(50) + Duration::from_millis(100)
            );
            assert_eq!(first.cancel.cleanup_deadline(), first_stop);
            assert!(second.cancel.is_cancelled());
            assert_eq!(jobs.close(), deadline);
            assert!(
                jobs.spawn(
                    Kind::Reconcile,
                    String::new(),
                    LogLevel::Info,
                    CancelContext::new(),
                    run
                )
                .is_err()
            );
            tokio::time::timeout(Duration::from_secs(1), jobs.shutdown())
                .await
                .unwrap();
            assert!(first.is_finished());
            assert!(second.is_finished());
        })
        .await;
}
