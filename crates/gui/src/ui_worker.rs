use crate::*;
use archive_config::Paths;
use archive_domain::*;
use private_archive_gui::{
    StartupError,
    browser::{Browser, SIZE_DETAIL_ROW, details, format_size, input},
    cache::{Page, Row},
    jobs::{Job, JobId, Outcome},
    operations::Request,
    reconcile::Target,
    settings,
};
use std::{num::NonZeroU32, time::SystemTime};

fn publish_reconcile(
    weak: &slint::Weak<AppWindow>,
    shared: &Arc<Shared>,
    job: Arc<Job>,
    finished: bool,
) {
    if !finished && shared.reconcile_update_pending.swap(true, Ordering::AcqRel) {
        return;
    }
    let state = shared.clone();
    let sent = weak.upgrade_in_event_loop(move |ui| {
        if !finished {
            state
                .reconcile_update_pending
                .store(false, Ordering::Release);
        }
        if state.closing.load(Ordering::Acquire) {
            return;
        }
        let snapshot = job.snapshot();
        if !finished && snapshot.outcome.is_some() {
            return;
        }
        let counts = snapshot.counts;
        let mut failure = None;
        let mut status = match snapshot.outcome {
            Some(Outcome::Success) => format!(
                "再照合完了 · 取得 {}件 · 削除反映 {}件 · 除外 {}件",
                counts.observed, counts.removed, counts.ignored
            ),
            Some(Outcome::Cancelled(error)) => {
                let suffix = if error.outcome == OperationState::Unknown {
                    " · 成否不明"
                } else {
                    ""
                };
                format!(
                    "再照合を取り消しました · 取得済み {}件を保持{suffix}",
                    counts.observed
                )
            }
            Some(Outcome::Failed(error) | Outcome::Declined(error)) => {
                let mut message =
                    format!("再照合失敗: {error} {}", error.context.causes.join(" · "));
                if error.outcome == OperationState::Unknown {
                    message.push_str(" · 成否不明");
                }
                failure = Some(message.clone());
                message
            }
            None if snapshot.cancelling => "取消中… 取得済みの反映を保持します".into(),
            None => format!(
                "再照合中 · 取得 {}件 · 除外 {}件",
                counts.observed, counts.ignored
            ),
        };
        if !finished
            && !snapshot.cancelling
            && let Some(current) = snapshot.current
        {
            status.push_str(" · ");
            status.push_str(&current);
        }
        truncate(&mut status, 16384);
        ui.set_status(status.into());
        ui.set_diagnostics(snapshot.diagnostics.into());
        if finished {
            ui.set_reconciling(false);
            if let Some(mut message) = failure {
                truncate(&mut message, 16384);
                ui.set_error_message(message.into());
            }
        }
    });
    if !finished && sent.is_err() {
        shared
            .reconcile_update_pending
            .store(false, Ordering::Release);
    }
}

fn truncate(text: &mut String, max: usize) {
    if text.len() > max {
        let mut n = max;
        while !text.is_char_boundary(n) {
            n -= 1;
        }
        text.truncate(n);
    }
}
fn error(weak: &slint::Weak<AppWindow>, message: String) {
    let mut message = message;
    truncate(&mut message, 16384);
    let _ = weak.upgrade_in_event_loop(move |ui| {
        ui.set_error_message(message.into());
        ui.set_loading(false);
    });
}

#[derive(Clone, Copy)]
struct CursorUpdate {
    column: usize,
    keep_rows: bool,
}

fn snapshot(
    weak: &slint::Weak<AppWindow>,
    browser: &Browser,
    generation: u64,
    sender: mpsc::Sender<Command>,
    shared: Arc<Shared>,
    reveal: Option<CursorUpdate>,
) {
    let listing = browser.is_listing();
    let columns: Vec<_> = browser
        .columns
        .iter()
        .map(|c| {
            (
                c.parent
                    .as_ref()
                    .map(|e| e.name().to_string())
                    .unwrap_or_else(|| if listing { "一覧" } else { "バケット" }.into()),
                c.listing.summary().entries,
                c.selected_row,
                c.parent
                    .as_ref()
                    .map(|e| format!("{}:{}", e.id.namespace, e.id.uri()))
                    .unwrap_or_else(|| {
                        if listing {
                            "一覧".into()
                        } else {
                            String::new()
                        }
                    }),
            )
        })
        .collect();
    let selected = browser.selected();
    let detail = details(selected);
    let directory_size = selected
        .filter(|entry| entry.kind == IndexEntryKind::Directory)
        .map(|entry| {
            let control = BrowseControl::default();
            let task = browser
                .prepared
                .directory_size(entry.id.clone(), control.clone());
            (tokio::runtime::Handle::current(), control, task)
        });
    let label = browser.prepared.index_label();
    let selected = selected
        .map(|entry| ui_model::file_row(Row::from_entry(entry, SystemTime::now()), false))
        .unwrap_or_default();
    let selected_file = browser
        .columns
        .last()
        .and_then(|c| c.selected.as_ref())
        .is_some_and(|e| e.kind == IndexEntryKind::Object);
    let _ = weak.upgrade_in_event_loop(move |ui| {
        if generation != shared.generation.load(Ordering::Acquire)
            || shared.closing.load(Ordering::Acquire)
        {
            return;
        }
        UI_STATE.with(|slot| {
            if let Some(state) = slot.borrow().as_ref() {
                if ui.get_index_label().as_str() != label {
                    operation_ui::clear_marks(&ui, state);
                }
                let current = ui.get_columns();
                let mut previous: Vec<_> = current.iter().collect();
                let kept = reveal.filter(|update| update.keep_rows);
                let mut data: Vec<_> = if let Some(update) = kept {
                    previous[update.column].selected = columns[update.column]
                        .2
                        .and_then(|n| i32::try_from(n).ok())
                        .unwrap_or(-1);
                    previous
                } else {
                    state.cache.borrow_mut().clear();
                    let mut models = state.models.borrow_mut();
                    models.clear();
                    columns
                        .into_iter()
                        .enumerate()
                        .map(|(column, (title, count, selected, scope))| {
                            let model = Rc::new(ui_model::PagedModel::new(
                                generation,
                                column,
                                count.min(i32::MAX as u64) as usize,
                                state.cache.clone(),
                                sender.clone(),
                            ));
                            models.push(model.clone());
                            ColumnData {
                                title: title.into(),
                                scroll_y: previous
                                    .get(column)
                                    .filter(|c| c.scope.as_str() == scope)
                                    .map_or(0., |c| c.scroll_y),
                                width: previous.get(column).map_or(245., |c| c.width),
                                scope: scope.into(),
                                rows: ModelRc::from(model),
                                selected: selected
                                    .and_then(|n| i32::try_from(n).ok())
                                    .unwrap_or(-1),
                                count: format!("{count}件").into(),
                            }
                        })
                        .collect()
                };
                let reveal_x = reveal.and_then(|update| {
                    let column = update.column;
                    let start = data.get(..column)?.iter().map(|c| c.width).sum();
                    let total = data.iter().map(|c| c.width).sum();
                    let target = data.get_mut(column)?;
                    let row_height = ui.get_row_height();
                    target.scroll_y = ui_model::reveal_offset(
                        target.scroll_y,
                        ui.get_column_rows_height(),
                        target.selected.max(0) as f32 * row_height,
                        row_height,
                        target.rows.row_count() as f32 * row_height,
                    );
                    Some(ui_model::reveal_offset(
                        ui.get_columns_x(),
                        ui.get_columns_visible_width(),
                        start,
                        target.width,
                        total,
                    ))
                });
                if let Some(update) = kept {
                    current.set_row_data(update.column, data[update.column].clone());
                } else {
                    ui.set_columns(ModelRc::new(VecModel::from(data)));
                }
                if let Some(x) = reveal_x {
                    ui.set_columns_x(x);
                }
            }
        });
        ui.set_index_label(label.into());
        ui.set_selected_item(selected);
        ui.set_details(ModelRc::new(VecModel::from(
            detail
                .into_iter()
                .map(|(label, value)| DetailRow {
                    label: label.into(),
                    value: value.into(),
                })
                .collect::<Vec<_>>(),
        )));
        {
            let mut current = shared.directory_size.lock().unwrap();
            if let Some(previous) = current.take() {
                previous.cancel();
            }
            if let Some((runtime, control, task)) = directory_size
                && !shared.closing.load(Ordering::Acquire)
            {
                *current = Some(control.clone());
                let weak = ui.as_weak();
                runtime.spawn(async move {
                    let value = task.await.map_or_else(|_| "計算失敗".into(), format_size);
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        if control.check().is_ok() {
                            let details = ui.get_details();
                            if let Some(mut row) = details.row_data(SIZE_DETAIL_ROW) {
                                row.value = value.into();
                                details.set_row_data(SIZE_DETAIL_ROW, row);
                            }
                        }
                    });
                });
            }
        }
        ui.set_selected_file(selected_file);
        ui.set_loading(false);
        ui.set_error_message("".into());
        if !ui.get_reconciling() {
            ui.set_status("ローカルの記録".into());
        }
    });
}
fn show_settings(
    weak: &slint::Weak<AppWindow>,
    args: &GuiArgs,
    paths: &Paths,
) -> Result<(), StartupError> {
    let (exists, rows) = settings::read(args, paths)?;
    let path = archive_config::config_path(paths, args.config.as_deref())?;
    let _ = weak.upgrade_in_event_loop(move |ui| {
        ui.set_config_label(path.display().to_string().into());
        ui.set_settings_exists(exists);
        ui.set_settings(ModelRc::new(VecModel::from(
            rows.into_iter()
                .map(|r| SettingData {
                    key: r.key.as_str().into(),
                    value: r.saved.clone().unwrap_or_default().into(),
                    effective: r.effective.into(),
                    origin: r.origin.as_str().into(),
                    explicit: r.saved.is_some(),
                    dirty: false,
                })
                .collect::<Vec<_>>(),
        )));
        ui.set_settings_open(true);
    });
    Ok(())
}
pub async fn run(
    args: GuiArgs,
    weak: slint::Weak<AppWindow>,
    mut receiver: mpsc::Receiver<Command>,
    sender: mpsc::Sender<Command>,
    shared: Arc<Shared>,
    exit: Arc<AtomicU8>,
) {
    let paths = match Paths::from_env() {
        Ok(paths) => paths,
        Err(e) => {
            error(&weak, e.to_string());
            exit.store(2, Ordering::Release);
            return;
        }
    };
    let initial = args.prepare(Paths {
        home: paths.home.clone(),
        cwd: paths.cwd.clone(),
    });
    let control = BrowseControl::default();
    *shared.browse.lock().unwrap() = Some(control.clone());
    let result = match initial {
        Ok(prepared) => Browser::new(prepared, control)
            .await
            .map_err(StartupError::from),
        Err(e) => Err(e),
    };
    *shared.browse.lock().unwrap() = None;
    let mut browser = match result {
        Ok(browser) => {
            snapshot(&weak, &browser, 0, sender.clone(), shared.clone(), None);
            Some(browser)
        }
        Err(e) => {
            if !shared.closing.load(Ordering::Acquire) {
                exit.store(e.exit_code, Ordering::Release);
                error(&weak, e.message);
            }
            None
        }
    };
    let mut reconcile_job = None;
    loop {
        if shared.closing.load(Ordering::Acquire) {
            break;
        }
        tokio::select! {
            _ = shared.wake.notified() => {}
            _ = shared.jobs.changed() => {
                publish_jobs(&weak, &shared);
                if let Some(job) = reconcile_job.and_then(|id| shared.jobs.get(id)) {
                    let finished = job.is_finished();
                    if finished {
                        reconcile_job = None;
                        shared.reconcile_cancel.lock().unwrap().take();
                    }
                    publish_reconcile(&weak, &shared, job, finished);
                }
            }
            command = receiver.recv() => {
                let Some(command) = command else { break };
                CommandContext {
                    browser: &mut browser,
                    reconcile_job: &mut reconcile_job,
                    args: &args,
                    paths: &paths,
                    weak: &weak,
                    sender: &sender,
                    shared: &shared,
                    exit: &exit,
                }.handle(command).await;
            }
        }
    }
    shared.jobs.shutdown().await;
    drop(browser);
    let _ = slint::invoke_from_event_loop(|| {
        let _ = slint::quit_event_loop();
    });
}

fn publish_jobs(weak: &slint::Weak<AppWindow>, shared: &Arc<Shared>) {
    if shared.jobs_update_pending.swap(true, Ordering::AcqRel) {
        return;
    }
    let state = shared.clone();
    if weak
        .upgrade_in_event_loop(move |ui| {
            state.jobs_update_pending.store(false, Ordering::Release);
            if !state.closing.load(Ordering::Acquire) {
                operation_ui::publish_jobs(&ui, &state);
            }
        })
        .is_err()
    {
        shared.jobs_update_pending.store(false, Ordering::Release);
    }
}

fn finish_form(
    weak: &slint::Weak<AppWindow>,
    shared: &Arc<Shared>,
    result: Result<(), StartupError>,
) {
    let state = shared.clone();
    let _ = weak.upgrade_in_event_loop(move |ui| {
        ui.set_form_busy(false);
        match result {
            Ok(()) => {
                ui.set_form_kind(-1);
                if ui.get_upload_active() {
                    UI_STATE.with(|slot| {
                        if let Some(state) = slot.borrow().as_ref() {
                            selection_ui::reset_upload(&ui, state);
                        }
                    });
                }
                operation_ui::publish_jobs(&ui, &state);
            }
            Err(error) => ui.set_form_error(error.message.into()),
        }
    });
}

struct CommandContext<'a> {
    browser: &'a mut Option<Browser>,
    reconcile_job: &'a mut Option<JobId>,
    args: &'a GuiArgs,
    paths: &'a Paths,
    weak: &'a slint::Weak<AppWindow>,
    sender: &'a mpsc::Sender<Command>,
    shared: &'a Arc<Shared>,
    exit: &'a Arc<AtomicU8>,
}
impl CommandContext<'_> {
    async fn handle(self, command: Command) {
        let Self {
            browser,
            reconcile_job,
            args,
            paths,
            weak,
            sender,
            shared,
            exit,
        } = self;
        match command {
            Command::FormSettings(kind) => {
                let prepared = args.prepare(Paths {
                    home: paths.home.clone(),
                    cwd: paths.cwd.clone(),
                });
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    if ui.get_form_kind() != kind {
                        return;
                    }
                    match prepared {
                        Ok(prepared) => {
                            let setting = if kind == 1 {
                                format!(
                                    "保存クラス {:?} · リトライ {}回",
                                    prepared.settings.data_class.value,
                                    prepared.settings.copy_retry_count.value
                                )
                            } else {
                                format!("復元方式 {:?}", prepared.settings.restore_tier.value)
                            };
                            ui.set_form_effective(setting.into());
                        }
                        Err(error) => ui.set_form_error(error.message.into()),
                    }
                });
            }
            Command::Submit(operation_ui::Submission::List(query)) => {
                let g = shared.advance();
                let control = BrowseControl::default();
                *shared.browse.lock().unwrap() = Some(control.clone());
                let result: Result<(), StartupError> = async {
                    if browser.is_none() {
                        *browser = Some(
                            Browser::new(
                                args.prepare(Paths {
                                    home: paths.home.clone(),
                                    cwd: paths.cwd.clone(),
                                })?,
                                control.clone(),
                            )
                            .await?,
                        );
                    }
                    browser
                        .as_mut()
                        .unwrap()
                        .show_listing(query, control)
                        .await?;
                    Ok(())
                }
                .await;
                *shared.browse.lock().unwrap() = None;
                if let Some(browser) = browser.as_ref() {
                    snapshot(weak, browser, g, sender.clone(), shared.clone(), None);
                }
                if result.is_ok() {
                    exit.store(0, Ordering::Release);
                }
                finish_form(weak, shared, result);
            }
            Command::Submit(submission) => {
                let result: Result<(), StartupError> = (|| {
                    let prepared = args.prepare(Paths {
                        home: paths.home.clone(),
                        cwd: paths.cwd.clone(),
                    })?;
                    let request = submission.request(&prepared)?;
                    shared
                        .jobs
                        .start(args.clone(), prepared, request, CancelContext::new())?;
                    Ok(())
                })();
                finish_form(weak, shared, result);
            }
            Command::JobPage(id, cursor, serial) => {
                if let Some(job) = shared.jobs.get(id) {
                    let result = job.page(cursor).await;
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        operation_ui::show_page(&ui, id, serial, result)
                    });
                }
            }
            Command::Page(g, column, start) => {
                if g != shared.generation.load(Ordering::Acquire) {
                    return;
                }
                if let Some(listing) = browser
                    .as_ref()
                    .and_then(|b| b.columns.get(column))
                    .map(|c| c.listing.clone())
                {
                    match listing.page(start as u64, 256).await {
                        Ok(page) => {
                            let now = SystemTime::now();
                            let page = Page {
                                generation: g,
                                column,
                                start,
                                rows: page
                                    .entries
                                    .iter()
                                    .map(|entry| Row::from_entry(entry, now))
                                    .collect(),
                            };
                            let s = shared.clone();
                            let _ = weak.upgrade_in_event_loop(move |_| {
                                if g == s.generation.load(Ordering::Acquire) {
                                    UI_STATE.with(|slot| {
                                        if let Some(state) = slot.borrow().as_ref()
                                            && let Some(model) = state.models.borrow().get(column)
                                            && model.generation == g
                                        {
                                            model.received(page);
                                        }
                                    });
                                }
                            });
                        }
                        Err(e) => error(weak, e.to_string()),
                    }
                }
            }
            Command::Reconcile(depth) => {
                if reconcile_job.is_some() {
                    return;
                }
                let result = (|| -> Result<_, StartupError> {
                    let browser = browser
                        .as_ref()
                        .ok_or_else(|| input("インデックスを読み込めません"))?;
                    let target = match browser.selected() {
                        Some(entry) => Target::Selected(Box::new(entry.clone())),
                        None => Target::Top,
                    };
                    let exact = matches!(&target, Target::Selected(entry) if entry.kind == IndexEntryKind::Object);
                    let depth = if exact || depth.trim().is_empty() {
                        None
                    } else {
                        Some(
                            depth
                                .trim()
                                .parse::<NonZeroU32>()
                                .map_err(|_| input("深さには1以上の整数を指定してください"))?,
                        )
                    };
                    let prepared = args.prepare(Paths {
                        home: paths.home.clone(),
                        cwd: paths.cwd.clone(),
                    })?;
                    let cancel = shared
                        .reconcile_cancel
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or_default();
                    Ok(shared.jobs.start(
                        args.clone(),
                        prepared,
                        Request::Reconcile(target, depth),
                        cancel,
                    )?)
                })();
                match result {
                    Ok(job) => *reconcile_job = Some(job.id()),
                    Err(e) => {
                        shared.reconcile_cancel.lock().unwrap().take();
                        error(weak, e.message);
                        let _ = weak.upgrade_in_event_loop(|ui| {
                            ui.set_reconciling(false);
                            ui.set_status("再照合失敗".into());
                        });
                    }
                }
            }
            Command::Settings => {
                if let Err(e) = show_settings(weak, args, paths) {
                    error(weak, e.message);
                }
            }
            Command::CreateSettings => match archive_config::init(paths, args.config.as_deref()) {
                Ok(_) => {
                    if let Err(e) = show_settings(weak, args, paths) {
                        error(weak, e.message);
                    }
                }
                Err(e) => error(weak, e.to_string()),
            },
            Command::SaveSettings(rows) => {
                if let Err(e) = settings::save(args, paths, &rows) {
                    error(weak, e.message);
                    return;
                }
                let _ = weak.upgrade_in_event_loop(|ui| ui.set_settings_open(false));
                let g = shared.advance();
                let control = BrowseControl::default();
                *shared.browse.lock().unwrap() = Some(control.clone());
                let result: Result<(), StartupError> = async {
                    if let Some(browser) = browser.as_mut() {
                        browser.reload(args, control).await?;
                    } else {
                        *browser = Some(
                            Browser::new(
                                args.prepare(Paths {
                                    home: paths.home.clone(),
                                    cwd: paths.cwd.clone(),
                                })?,
                                control,
                            )
                            .await?,
                        );
                    }
                    Ok(())
                }
                .await;
                *shared.browse.lock().unwrap() = None;
                match result {
                    Ok(()) => {
                        exit.store(0, Ordering::Release);
                        snapshot(
                            weak,
                            browser.as_ref().unwrap(),
                            g,
                            sender.clone(),
                            shared.clone(),
                            None,
                        );
                    }
                    Err(e) => {
                        if let Some(browser) = browser.as_ref()
                            && browser.columns.is_empty()
                        {
                            snapshot(weak, browser, g, sender.clone(), shared.clone(), None);
                        }
                        error(weak, e.message)
                    }
                }
            }
            command => {
                let (g, reveal) = match &command {
                    Command::Navigate(g, cursor, keep_rows) => (
                        *g,
                        Some(CursorUpdate {
                            column: cursor.column(),
                            keep_rows: *keep_rows,
                        }),
                    ),
                    Command::Select(g, ..)
                    | Command::Top(g)
                    | Command::Reload(g)
                    | Command::Sort(g, _) => (*g, None),
                    _ => unreachable!(),
                };
                if g != shared.generation.load(Ordering::Acquire) {
                    return;
                }
                let control = BrowseControl::default();
                *shared.browse.lock().unwrap() = Some(control.clone());
                let result: Result<(), StartupError> = async {
                    if browser.is_none() {
                        *browser = Some(
                            Browser::new(
                                args.prepare(Paths {
                                    home: paths.home.clone(),
                                    cwd: paths.cwd.clone(),
                                })?,
                                control.clone(),
                            )
                            .await?,
                        );
                    }
                    let browser = browser.as_mut().unwrap();
                    match command {
                        Command::Select(_, column, id, kind) => {
                            let listing = browser
                                .columns
                                .get(column)
                                .ok_or_else(|| input("column no longer exists"))?
                                .listing
                                .clone();
                            let row = listing.position(&id, kind).await?.ok_or_else(|| {
                                input("選択対象がありません。ローカル再読込を実行してください。")
                            })?;
                            browser.select(column, row, control).await?;
                        }
                        Command::Navigate(_, cursor, keep_rows) => match cursor {
                            ui_model::CursorMove::Select { column, row } if keep_rows => {
                                browser.select_listed_file(column, row, control).await?;
                            }
                            ui_model::CursorMove::Select { column, row } => {
                                browser.select(column, row, control).await?;
                            }
                            ui_model::CursorMove::Parent { column } => {
                                browser.select_parent(column)?;
                            }
                        },
                        Command::Top(_) => browser.top(control).await?,
                        Command::Reload(_) => browser.reload(args, control).await?,
                        Command::Sort(_, sort) => {
                            browser.refresh(None, Some(sort), control).await?
                        }
                        _ => unreachable!(),
                    }
                    Ok(())
                }
                .await;
                *shared.browse.lock().unwrap() = None;
                if g == shared.generation.load(Ordering::Acquire) {
                    match result {
                        Ok(()) => {
                            exit.store(0, Ordering::Release);
                            snapshot(
                                weak,
                                browser.as_ref().unwrap(),
                                g,
                                sender.clone(),
                                shared.clone(),
                                reveal,
                            );
                        }
                        Err(e) => error(weak, e.message),
                    }
                }
            }
        }
    }
}
