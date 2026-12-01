//! Slint form state and commands for the existing browser and operation manager.
use crate::*;
use private_archive_gui::{
    PreparedGui,
    input::{ListQuery, Scope, Target},
    jobs::{JobId, Outcome, ResultPage, Snapshot},
    operations::{Kind, Request},
    reconcile,
};

#[derive(Default)]
pub struct State {
    paths: RefCell<[Option<Target>; 2]>,
    marks: RefCell<Vec<FileRow>>,
    pages: RefCell<Pages>,
}

#[derive(Default)]
struct Pages {
    selected: Option<JobId>,
    serial: u64,
    offsets: Vec<u64>,
    next: Option<u64>,
}

pub enum Submission {
    List(ListQuery),
    Copy(Target, Target, Scope),
    Remove(Target, Scope),
    Restore(Vec<(Target, Scope)>, String),
    Reconcile(Target, Scope),
    Selected(selection_ui::Submission),
}

impl Submission {
    pub fn request(
        self,
        prepared: &PreparedGui,
    ) -> Result<Request, archive_domain::OperationError> {
        Ok(match self {
            Self::Copy(source, destination, scope) => {
                Request::Copy(prepared.prepare_copy(&source, &destination, scope)?)
            }
            Self::Remove(target, scope) => {
                Request::Remove(prepared.prepare_remove(&target, scope)?)
            }
            Self::Restore(rows, duration) => {
                Request::Restore(prepared.prepare_restore(&rows, &duration)?)
            }
            Self::Reconcile(target, scope) => Request::Reconcile(
                reconcile::Target::Direct(prepared.prepare_reconcile(&target, scope)?),
                None,
            ),
            Self::List(..) => unreachable!("listing is local"),
            Self::Selected(selection) => selection.request(prepared)?,
        })
    }
}

impl State {
    pub fn marked_rows(&self) -> Vec<FileRow> {
        self.marks.borrow().clone()
    }
}

fn target(uri: &str, namespace: &str) -> Result<Target, String> {
    if namespace.is_empty() {
        Ok(Target::Entered(uri.into()))
    } else {
        let mut id = ObjectId::parse_s3(uri)?;
        id.namespace = namespace.into();
        Ok(Target::Indexed(id))
    }
}

fn restore_row(row: &FileRow) -> RestoreRow {
    RestoreRow {
        uri: row.uri.clone(),
        namespace: row.namespace.clone(),
        recursive: row.kind != "object",
        depth: "".into(),
    }
}

pub fn marked(uri: &str, namespace: &str, kind: &str) -> bool {
    UI_STATE.with(|slot| {
        slot.borrow().as_ref().is_some_and(|state| {
            state.actions.marks.borrow().iter().any(|row| {
                row.uri.as_str() == uri
                    && row.namespace.as_str() == namespace
                    && row.kind.as_str() == kind
            })
        })
    })
}

pub fn clear_marks(ui: &AppWindow, state: &UiState) {
    state.actions.marks.borrow_mut().clear();
    ui.set_marked_count(0);
}

fn enqueue_form(
    ui: &AppWindow,
    sender: &mpsc::Sender<Command>,
    shared: &Shared,
    command: Command,
) -> bool {
    if shared.closing.load(Ordering::Acquire) {
        return false;
    }
    if sender.try_send(command).is_err() {
        ui.set_form_error("要求が混み合っています。もう一度実行してください".into());
        return false;
    }
    true
}

pub fn install(
    ui: &AppWindow,
    sender: &mpsc::Sender<Command>,
    shared: &Arc<Shared>,
    state: &Rc<UiState>,
) {
    let weak = ui.as_weak();
    let st = state.clone();
    ui.on_mark_row(move |column, index| {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_loading() {
            return;
        }
        let Some(row) = ui
            .get_columns()
            .row_data(column as usize)
            .and_then(|c| c.rows.row_data(index as usize))
            .filter(|row| row.loaded && matches!(row.kind.as_str(), "object" | "directory"))
        else {
            return;
        };
        let count = {
            let mut marks = st.actions.marks.borrow_mut();
            if let Some(index) = marks.iter().position(|entry| {
                entry.uri == row.uri && entry.namespace == row.namespace && entry.kind == row.kind
            }) {
                marks.remove(index);
            } else {
                marks.push(row);
            }
            marks.len()
        };
        ui.set_marked_count(count as i32);
        if let Some(model) = st.models.borrow().get(column as usize) {
            model.mark_changed(index as usize);
        }
    });

    let weak = ui.as_weak();
    let st = state.clone();
    let tx = sender.clone();
    let shared_form = shared.clone();
    ui.on_open_form(move |kind| {
        let Some(ui) = weak.upgrade() else { return };
        if !(0..=4).contains(&kind)
            || ui.get_closing()
            || ui.get_picker_busy()
            || ui.get_form_busy()
        {
            return;
        }
        *st.actions.paths.borrow_mut() = [None, None];
        ui.set_form_kind(kind);
        ui.set_form_source("".into());
        ui.set_form_destination("".into());
        ui.set_form_recursive(false);
        ui.set_form_depth("".into());
        ui.set_form_duration("".into());
        ui.set_form_error("".into());
        ui.set_form_effective("".into());
        ui.set_restore_rows(ModelRc::new(VecModel::<RestoreRow>::default()));
        if matches!(kind, 1 | 3) {
            enqueue_form(&ui, &tx, &shared_form, Command::FormSettings(kind));
        }
    });
    let weak = ui.as_weak();
    let sh = shared.clone();
    ui.on_close_form(move || {
        if let Some(ui) = weak.upgrade()
            && !ui.get_form_busy()
            && !ui.get_picker_busy()
        {
            ui.set_form_kind(-1);
            publish_jobs(&ui, &sh);
        }
    });
    let st = state.clone();
    ui.on_edit_path(move |field| {
        if let Some(path) = st.actions.paths.borrow_mut().get_mut(field as usize) {
            *path = None;
        }
    });
    let weak = ui.as_weak();
    let st = state.clone();
    ui.on_use_selection(move || {
        let Some(ui) = weak.upgrade() else { return };
        let row = ui.get_selected_item();
        if !row.loaded {
            return;
        }
        match target(row.uri.as_str(), row.namespace.as_str()) {
            Ok(target) => {
                st.actions.paths.borrow_mut()[0] = Some(target);
                ui.set_form_source(row.uri);
                ui.set_form_recursive(row.kind != "object");
                ui.set_form_depth("".into());
            }
            Err(error) => ui.set_form_error(error.into()),
        }
    });
    let weak = ui.as_weak();
    ui.on_pick_path(move |field, mode| {
        let Some(ui) = weak.upgrade() else { return };
        if !(0..=1).contains(&field)
            || ui.get_form_kind() != 1
            || ui.get_picker_busy()
            || ui.get_form_busy()
        {
            return;
        }
        let mode = match mode {
            0 => picker::Mode::File,
            1 => picker::Mode::Folder,
            2 => picker::Mode::Save,
            _ => return,
        };
        ui.set_picker_busy(true);
        let weak = ui.as_weak();
        picker::choose(mode, move |result| {
            let _ = weak.upgrade_in_event_loop(move |ui| {
                apply_picker(&ui, field as usize, mode, result);
            });
        });
    });

    let weak = ui.as_weak();
    let st = state.clone();
    ui.on_add_restore(move |marked| {
        let Some(ui) = weak.upgrade() else { return };
        let mut rows: Vec<_> = ui.get_restore_rows().iter().collect();
        if marked {
            rows.extend(st.actions.marks.borrow().iter().map(restore_row));
        } else if !ui.get_form_source().is_empty() {
            let namespace = match st.actions.paths.borrow_mut()[0].take() {
                Some(Target::Indexed(id)) => id.namespace.into(),
                _ => "".into(),
            };
            rows.push(RestoreRow {
                uri: ui.get_form_source(),
                namespace,
                recursive: ui.get_form_recursive(),
                depth: "".into(),
            });
            ui.set_form_source("".into());
            ui.set_form_recursive(false);
        }
        ui.set_restore_rows(ModelRc::new(VecModel::from(rows)));
    });
    let weak = ui.as_weak();
    ui.on_edit_restore(move |index, row| {
        if let Some(ui) = weak.upgrade()
            && ui.get_restore_rows().row_data(index as usize).is_some()
        {
            ui.get_restore_rows().set_row_data(index as usize, row);
        }
    });
    let weak = ui.as_weak();
    ui.on_move_restore(move |index, delta| {
        let Some(ui) = weak.upgrade() else { return };
        let mut rows: Vec<_> = ui.get_restore_rows().iter().collect();
        let index = index as usize;
        if index >= rows.len() {
            return;
        }
        if delta == 0 {
            rows.remove(index);
        } else if let Some(other) = index
            .checked_add_signed(delta as isize)
            .filter(|other| *other < rows.len())
        {
            rows.swap(index, other);
        }
        ui.set_restore_rows(ModelRc::new(VecModel::from(rows)));
    });
    let weak = ui.as_weak();
    let st = state.clone();
    let tx = sender.clone();
    let sh = shared.clone();
    ui.on_submit_form(move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_form_busy() || ui.get_picker_busy() || ui.get_closing() {
            return;
        }
        match submission(&ui, &st.actions) {
            Ok(request) => {
                if enqueue_form(&ui, &tx, &sh, Command::Submit(request)) {
                    ui.set_form_busy(true);
                    ui.set_form_error("".into());
                }
            }
            Err(error) => ui.set_form_error(error.into()),
        }
    });
    install_jobs(ui, sender, shared, state);
}

pub(crate) fn apply_picker(
    ui: &AppWindow,
    field: usize,
    mode: picker::Mode,
    result: Result<Option<std::path::PathBuf>, String>,
) {
    ui.set_picker_busy(false);
    if ui.get_closing() {
        return;
    }
    match result {
        Ok(Some(path)) => {
            let display = path.to_string_lossy().into_owned();
            UI_STATE.with(|slot| {
                if let Some(state) = slot.borrow().as_ref() {
                    state.actions.paths.borrow_mut()[field] =
                        Some(Target::Entered(path.into_os_string()));
                }
            });
            if field == 0 {
                ui.set_form_source(display.into());
                ui.set_form_recursive(matches!(mode, picker::Mode::Folder));
                ui.set_form_depth("".into());
            } else {
                ui.set_form_destination(display.into());
            }
            ui.set_form_error("".into());
        }
        Ok(None) => {}
        Err(error) => ui.set_form_error(error.into()),
    }
}

fn submission(ui: &AppWindow, state: &State) -> Result<Submission, String> {
    let entered = ui.get_form_source();
    let paths = state.paths.borrow();
    let source = || {
        paths[0]
            .clone()
            .unwrap_or_else(|| Target::Entered(entered.as_str().into()))
    };
    let scope = || {
        Scope::parse(ui.get_form_recursive(), ui.get_form_depth().as_str())
            .map_err(|error| error.message)
    };
    Ok(match ui.get_form_kind() {
        0 => Submission::List(ListQuery {
            target: (!entered.is_empty()).then(source),
            scope: scope()?,
        }),
        1 => Submission::Copy(
            source(),
            paths[1]
                .clone()
                .unwrap_or_else(|| Target::Entered(ui.get_form_destination().as_str().into())),
            scope()?,
        ),
        2 => Submission::Remove(source(), scope()?),
        3 => {
            let rows = ui
                .get_restore_rows()
                .iter()
                .map(|row| {
                    Ok((
                        target(row.uri.as_str(), row.namespace.as_str())?,
                        Scope::parse(row.recursive, row.depth.as_str())
                            .map_err(|error| error.message)?,
                    ))
                })
                .collect::<Result<_, String>>()?;
            Submission::Restore(rows, ui.get_form_duration().to_string())
        }
        4 => Submission::Reconcile(source(), scope()?),
        _ => return Err("操作フォームを開いてください".into()),
    })
}

fn progress_row(row: &archive_sync::ProgressRow) -> JobProgressRow {
    use archive_sync::FilePhase;
    if row.finished() {
        let (label, detail) = row.receipt_parts();
        return JobProgressRow {
            label: label.into(),
            status: detail.unwrap_or_default().into(),
            ..Default::default()
        };
    }
    let percent = row.percent();
    let status = match row.phase {
        FilePhase::Waiting => "応答待ち".into(),
        FilePhase::Transferring => percent.map_or_else(
            || format!("{} bytes", row.transferred),
            |percent| format!("{percent}%"),
        ),
        FilePhase::Verifying => "検証中".into(),
        FilePhase::Retrying => "再試行待ち".into(),
        FilePhase::Deleting => "削除中".into(),
        FilePhase::Complete | FilePhase::Incomplete => unreachable!(),
    };
    JobProgressRow {
        label: row.source.as_str().into(),
        status: status.into(),
        has_bar: percent.is_some(),
        fraction: percent.unwrap_or_default() as f32 / 100.,
    }
}

fn row(snapshot: Snapshot) -> JobRow {
    let name = match snapshot.kind {
        Kind::Copy => "コピー",
        Kind::Move => "名前変更",
        Kind::Remove => "削除",
        Kind::Restore => "復元要求",
        Kind::Reconcile => "再照合",
    };
    let mut problem = String::new();
    let copy_confirmation = snapshot
        .confirmation
        .as_ref()
        .is_some_and(|view| view.copy.is_some());
    let confirmation = snapshot
        .confirmation
        .map(|view| {
            if let Some(copy) = view.copy {
                return format!(
                    "コピー前の確認 · 同一 {}件 · 判定不能 {}件。確認対象の全件に適用します。",
                    copy.same, copy.unknown
                );
            }
            format!(
                "{} · {}件 · 合計 {}。削除を承認しますか？",
                view.uri,
                view.objects,
                view.bytes
                    .map_or_else(|| "不明".into(), |bytes| format!("{bytes} bytes"))
            )
        })
        .unwrap_or_default();
    let status = match &snapshot.outcome {
        None if snapshot.cancelling => "取消中",
        None if !confirmation.is_empty() => "確認待ち",
        None => "実行中",
        Some(Outcome::Success) => "完了",
        Some(Outcome::Declined(_)) => "拒否",
        Some(Outcome::Cancelled(error)) => {
            if error.outcome == archive_domain::OperationState::Unknown {
                problem = format!("成否不明 · {error}");
            }
            "取消済み"
        }
        Some(Outcome::Failed(error)) => {
            problem = format!(
                "{error} {} {} {}",
                error.code.as_deref().unwrap_or(""),
                error
                    .context
                    .destination_uri
                    .as_deref()
                    .or(error.context.source_uri.as_deref())
                    .unwrap_or(""),
                error.context.causes.join(" · ")
            );
            if error.outcome == archive_domain::OperationState::Unknown {
                problem.insert_str(0, "成否不明 · ");
            }
            "失敗"
        }
    };
    let counts = snapshot.counts;
    let result = match snapshot.kind {
        Kind::Copy => {
            let mut result = format!("コピー {}件 · {} bytes", counts.copied, counts.bytes);
            if counts.copy_skips.same != 0 || counts.copy_skips.unknown != 0 {
                result.push_str(&format!(
                    " · スキップ 同一 {}件 / 判定不能 {}件",
                    counts.copy_skips.same, counts.copy_skips.unknown
                ));
            }
            result
        }
        Kind::Move => format!("コピー {}件 · 元を削除 {}件", counts.copied, counts.removed),
        Kind::Remove => format!("削除 {}件", counts.removed),
        Kind::Restore => format!("復元受付 {}件", counts.accepted),
        Kind::Reconcile => format!("取得 {}件 · 削除反映 {}件", counts.observed, counts.removed),
    };
    let (progress_label, progress_fraction, files, active_files) =
        if let Some(progress) = snapshot.progress {
            let (label, fraction) = progress.total.map_or_else(
                || {
                    (
                        if snapshot.outcome.is_some() {
                            "progress: 対象未確定"
                        } else {
                            "progress: 対象確認中"
                        }
                        .into(),
                        0.,
                    )
                },
                |total| {
                    let mut label = format!("progress: {}/{total}", progress.completed);
                    if progress.kind == archive_sync::ProgressKind::Move {
                        label.push_str(&format!(" · コピー済み {}/{total}", progress.copied));
                    }
                    (
                        label,
                        if total == 0 {
                            0.
                        } else {
                            progress.completed as f32 / total as f32
                        },
                    )
                },
            );
            let active_files = progress
                .rows
                .iter()
                .filter(|row| !row.finished())
                .map(progress_row)
                .collect::<Vec<_>>();
            // Leave room for every running file. The paged result log retains
            // the older receipts.
            let mut skip = progress
                .rows
                .iter()
                .filter(|row| row.finished())
                .count()
                .saturating_sub(6);
            let files = progress
                .rows
                .iter()
                .filter_map(|row| {
                    if row.finished() && skip != 0 {
                        skip -= 1;
                        None
                    } else {
                        Some(progress_row(row))
                    }
                })
                .collect::<Vec<_>>();
            (label, fraction, files, active_files)
        } else {
            (String::new(), 0., vec![], vec![])
        };
    let remote_log = if snapshot.outcome.is_none() {
        snapshot
            .remote_call
            .as_ref()
            .map_or_else(|| "S3 SDK  呼び出し待ち".to_owned(), ToString::to_string)
    } else {
        String::new()
    };
    JobRow {
        id: snapshot.id.to_string().into(),
        title: format!("#{} {name} · {status}", snapshot.id).into(),
        subject: snapshot.subject.into(),
        summary: format!(
            "{status} · {result} · 除外 {}件 · 警告 {}件",
            counts.ignored, counts.warnings
        )
        .into(),
        confirmation: confirmation.into(),
        copy_confirmation,
        problem: problem.into(),
        diagnostics: snapshot.diagnostics.into(),
        cancellable: snapshot.outcome.is_none() && !snapshot.cancelling,
        finished: snapshot.outcome.is_some(),
        progress_label: progress_label.into(),
        progress_fraction,
        progress_rows: ModelRc::new(VecModel::from(files)),
        active_files: ModelRc::new(VecModel::from(active_files)),
        remote_log: remote_log.into(),
    }
}

pub fn publish_jobs(ui: &AppWindow, shared: &Shared) {
    if ui.get_closing() {
        return;
    }
    let snapshots = shared.jobs.snapshots();
    ui.set_active_count(
        snapshots
            .iter()
            .filter(|snapshot| snapshot.outcome.is_none())
            .count() as i32,
    );
    ui.set_confirmation_count(
        snapshots
            .iter()
            .filter(|snapshot| snapshot.confirmation.is_some())
            .count() as i32,
    );
    let rows: Vec<_> = snapshots.into_iter().rev().map(row).collect();
    let previous = ui.get_job_selected();
    let pending = rows
        .iter()
        .rev()
        .find(|row| !row.confirmation.is_empty())
        .map(|row| row.id.clone());
    let fallback = pending
        .clone()
        .or_else(|| rows.first().map(|row| row.id.clone()));
    let select = if !ui.get_jobs_open()
        && pending.is_some()
        && ui.get_form_kind() < 0
        && !ui.get_settings_open()
        && !ui.get_sort_open()
    {
        ui.set_jobs_open(true);
        ui.invoke_focus_jobs();
        pending
    } else if ui.get_jobs_open() && previous.id.is_empty() {
        fallback
    } else {
        None
    };
    if let Some(row) = rows.iter().find(|row| row.id == previous.id) {
        ui.set_job_selected(row.clone());
        if ui.get_jobs_open() && row.copy_confirmation && !previous.copy_confirmation {
            ui.set_job_results(ModelRc::new(VecModel::<slint::SharedString>::default()));
            ui.invoke_job_page(0);
        } else if ui.get_jobs_open() && row.finished && !previous.finished {
            ui.invoke_job_page(0);
        }
    }
    ui.set_job_rows(ModelRc::new(VecModel::from(rows)));
    if let Some(id) = select {
        ui.invoke_select_job(id);
    }
}

fn install_jobs(
    ui: &AppWindow,
    sender: &mpsc::Sender<Command>,
    shared: &Arc<Shared>,
    state: &Rc<UiState>,
) {
    let weak = ui.as_weak();
    let sh = shared.clone();
    ui.on_open_jobs(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_jobs_open(true);
            ui.invoke_focus_jobs();
            publish_jobs(&ui, &sh);
        }
    });
    let weak = ui.as_weak();
    let sh = shared.clone();
    ui.on_close_jobs(move || {
        if let Some(ui) = weak.upgrade() {
            let selected = ui.get_job_selected();
            if !selected.confirmation.is_empty()
                && let Ok(id) = selected.id.parse()
            {
                if selected.copy_confirmation {
                    sh.jobs.cancel(id);
                } else {
                    sh.jobs.reply(id, false);
                }
            }
            ui.set_jobs_open(false);
            ui.set_job_selected(JobRow::default());
        }
    });
    let weak = ui.as_weak();
    let sh = shared.clone();
    ui.on_reply_job(move |approved| {
        if let Some(ui) = weak.upgrade()
            && let Ok(id) = ui.get_job_selected().id.parse()
        {
            sh.jobs.reply(id, approved);
            publish_jobs(&ui, &sh);
        }
    });
    let weak = ui.as_weak();
    let sh = shared.clone();
    ui.on_cancel_job(move || {
        if let Some(ui) = weak.upgrade()
            && let Ok(id) = ui.get_job_selected().id.parse()
        {
            sh.jobs.cancel(id);
        }
    });
    let weak = ui.as_weak();
    let tx = sender.clone();
    let st = state.clone();
    ui.on_select_job(move |id| {
        let Some(ui) = weak.upgrade() else { return };
        if let Some(selected) = ui.get_job_rows().iter().find(|row| row.id == id)
            && let Ok(id) = id.parse()
        {
            ui.set_job_selected(selected);
            ui.set_job_results(ModelRc::new(VecModel::<slint::SharedString>::default()));
            let mut pages = st.actions.pages.borrow_mut();
            pages.selected = Some(id);
            pages.offsets = vec![0];
            pages.next = None;
            request_page(&ui, &tx, &mut pages);
        }
    });
    let weak = ui.as_weak();
    let tx = sender.clone();
    let st = state.clone();
    ui.on_job_page(move |direction| {
        let Some(ui) = weak.upgrade() else { return };
        let mut pages = st.actions.pages.borrow_mut();
        if direction < 0 && pages.offsets.len() > 1 {
            pages.offsets.pop();
        } else if direction > 0 {
            if let Some(next) = pages.next {
                pages.offsets.push(next);
            } else {
                return;
            }
        }
        request_page(&ui, &tx, &mut pages);
    });
}

fn request_page(ui: &AppWindow, sender: &mpsc::Sender<Command>, pages: &mut Pages) {
    if let Some(id) = pages.selected {
        pages.serial += 1;
        pages.next = None;
        ui.set_job_next(false);
        ui.set_job_previous(false);
        if sender
            .try_send(Command::JobPage(
                id,
                *pages.offsets.last().unwrap_or(&0),
                pages.serial,
            ))
            .is_err()
        {
            ui.set_job_results(ModelRc::new(VecModel::from(vec![
                slint::SharedString::from("要求が混み合っています。明細を再読込してください"),
            ])));
        }
    }
}

pub fn show_page(
    ui: &AppWindow,
    id: JobId,
    serial: u64,
    result: Result<ResultPage, archive_domain::OperationError>,
) {
    UI_STATE.with(|slot| {
        let state = slot.borrow();
        let Some(state) = state.as_ref() else { return };
        let mut pages = state.actions.pages.borrow_mut();
        if pages.selected != Some(id) || serial != pages.serial || !ui.get_jobs_open() {
            return;
        }
        let rows = match result {
            Ok(page) => {
                pages.next = page.more.then_some(page.next);
                page.rows
            }
            Err(error) => vec![error.to_string()],
        };
        ui.set_job_next(pages.next.is_some());
        ui.set_job_previous(pages.offsets.len() > 1);
        ui.set_job_results(ModelRc::new(VecModel::from(
            rows.into_iter()
                .map(Into::<slint::SharedString>::into)
                .collect::<Vec<_>>(),
        )));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use private_archive_gui::jobs::{Confirmation, Counts};

    #[test]
    fn deletion_confirmation_shows_an_unknown_total() {
        let selected = row(Snapshot {
            id: 1,
            kind: Kind::Remove,
            subject: "s3://bucket/p/".into(),
            counts: Counts::default(),
            confirmation: Some(Confirmation {
                uri: "s3://bucket/p/".into(),
                objects: 2,
                bytes: None,
                copy: None,
            }),
            current: None,
            progress: None,
            remote_call: None,
            cancelling: false,
            outcome: None,
            diagnostics: String::new(),
        });
        assert!(
            selected
                .confirmation
                .contains("s3://bucket/p/ · 2件 · 合計 不明")
        );
    }
}
