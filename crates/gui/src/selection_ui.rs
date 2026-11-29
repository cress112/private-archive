//! Browser actions capture typed rows and native picker choices.
use crate::*;
use archive_domain::{Location, OperationError};
use archive_sync::{MoveRequest, Selection};
use private_archive_gui::{
    PreparedGui,
    browser::input,
    input::{Scope, Target},
    operations::Request,
};
use std::path::{Path, PathBuf};

pub const RESTORE_FORM: i32 = 5;
pub const RENAME_FORM: i32 = 6;
pub const UPLOAD_PICKER_FORM: i32 = 7;

#[derive(Default)]
pub struct State {
    restore: Vec<FileRow>,
    rename: Option<FileRow>,
    upload: Vec<PathBuf>,
}

pub enum Submission {
    Download(Vec<FileRow>, PathBuf),
    Delete(Vec<FileRow>),
    Restore(Vec<FileRow>, String),
    Upload(Vec<PathBuf>, FileRow, String),
    Rename(FileRow, String),
}

fn remote(row: &FileRow) -> Result<ObjectId, OperationError> {
    let mut id = ObjectId::parse_s3(row.uri.as_str()).map_err(input)?;
    id.namespace = row.namespace.to_string();
    Ok(id)
}

fn scope(row: &FileRow) -> Result<Scope, OperationError> {
    Scope::parse(row.kind != "object", "")
}

fn leaf(name: &str) -> Result<&str, OperationError> {
    if name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '\0']) {
        Err(input("フォルダ名またはファイル名を1つ指定してください"))
    } else {
        Ok(name)
    }
}

fn directory_key(id: &ObjectId) -> String {
    if id.key.is_empty() || id.key.ends_with('/') {
        id.key.clone()
    } else {
        format!("{}/", id.key)
    }
}

fn file_name<'a>(row: &FileRow, id: &'a ObjectId) -> &'a str {
    let key = if row.kind == "directory" {
        id.key.strip_suffix('/').unwrap_or(&id.key)
    } else {
        &id.key
    };
    key.rsplit('/').next().unwrap_or_default()
}

fn selected(rows: Vec<FileRow>) -> Result<Vec<(FileRow, ObjectId)>, OperationError> {
    let rows = rows
        .into_iter()
        .map(|row| {
            let id = remote(&row)?;
            if id.key.is_empty() || !matches!(row.kind.as_str(), "object" | "directory") {
                return Err(input("ファイルまたはフォルダを選択してください"));
            }
            Ok((row, id))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if rows.is_empty() {
        return Err(input("操作する項目を選択してください"));
    }
    Ok(rows
        .iter()
        .filter(|(_, id)| {
            !rows.iter().any(|(parent_row, parent)| {
                if parent_row.kind != "directory"
                    || parent.namespace != id.namespace
                    || parent.scheme != id.scheme
                    || parent.authority != id.authority
                {
                    return false;
                }
                id.key
                    .strip_prefix(&directory_key(parent))
                    .is_some_and(|suffix| !suffix.is_empty())
            })
        })
        .cloned()
        .collect())
}

impl Submission {
    pub fn request(self, prepared: &PreparedGui) -> Result<Request, OperationError> {
        match self {
            Self::Download(rows, folder) => {
                let copies = selected(rows)?
                    .into_iter()
                    .map(|(row, id)| {
                        let destination = if row.kind == "directory" {
                            folder.join(leaf(file_name(&row, &id))?)
                        } else {
                            folder.clone()
                        };
                        prepared.prepare_copy(
                            &Target::Indexed(id),
                            &Target::Entered(destination.into_os_string()),
                            scope(&row)?,
                        )
                    })
                    .collect::<Result<_, _>>()?;
                Ok(Request::CopyBatch(copies))
            }
            Self::Delete(rows) => {
                let mut requests = selected(rows)?
                    .into_iter()
                    .map(|(row, id)| prepared.prepare_remove(&Target::Indexed(id), scope(&row)?));
                let Some(first) = requests.next() else {
                    return Err(input("削除する項目を選択してください"));
                };
                Ok(Request::RemoveBatch(
                    first?,
                    requests
                        .map(|request| request.map(|r| r.selection))
                        .collect::<Result<_, _>>()?,
                ))
            }
            Self::Restore(rows, duration) => {
                let targets = selected(rows)?
                    .into_iter()
                    .map(|(row, id)| Ok((Target::Indexed(id), scope(&row)?)))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Request::Restore(
                    prepared.prepare_restore(&targets, &duration)?,
                ))
            }
            Self::Upload(paths, row, new_folder) => {
                let id = remote(&row)?;
                let mut prefix = directory_key(&id);
                if !new_folder.is_empty() {
                    let path = new_folder.strip_suffix('/').unwrap_or(&new_folder);
                    if path.split('/').any(|part| leaf(part).is_err()) {
                        return Err(input(
                            "新しいフォルダには / 区切りの相対パスを入力してください",
                        ));
                    }
                    prefix.push_str(path);
                    prefix.push('/');
                }
                let copies = paths
                    .into_iter()
                    .map(|path| {
                        let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
                            OperationError::io(
                                "upload-source",
                                &Location::Local(path.clone()),
                                error,
                            )
                        })?;
                        let name = path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .ok_or_else(|| input("選択した名前を S3 キーに変換できません"))?;
                        let recursive = metadata.is_dir();
                        let key = format!("{prefix}{name}");
                        prepared.prepare_copy(
                            &Target::Entered(path.into_os_string()),
                            &Target::Indexed(id.with_key(key)),
                            Scope::parse(recursive, "")?,
                        )
                    })
                    .collect::<Result<_, _>>()?;
                Ok(Request::CopyBatch(copies))
            }
            Self::Rename(row, name) => {
                let id = remote(&row)?;
                let folder = row.kind == "directory";
                let key = if folder {
                    id.key.strip_suffix('/').unwrap_or(&id.key)
                } else {
                    &id.key
                };
                let parent = key
                    .rsplit_once('/')
                    .map_or("", |(parent, _)| &key[..parent.len() + 1]);
                let destination = id.with_key(format!(
                    "{parent}{}{suffix}",
                    leaf(&name)?,
                    suffix = if folder { "/" } else { "" }
                ));
                let source = Location::Remote(id);
                let request = MoveRequest {
                    source: Selection::new(source, folder, None, &prepared.paths.cwd)?,
                    destination: Location::Remote(destination),
                    cwd: prepared.paths.cwd.clone(),
                    ignore: prepared.settings.ignore.value.clone(),
                    protected: prepared.protected_index(),
                };
                if !matches!(&request.destination, Location::Remote(id) if id.namespace == prepared.namespace)
                {
                    return Err(input("選択対象は現在の接続先の記録ではありません"));
                }
                request.validate()?;
                Ok(Request::Move(request))
            }
        }
    }
}

fn send(ui: &AppWindow, tx: &mpsc::Sender<Command>, submission: Submission) {
    if !ui.get_form_busy() && !ui.get_closing() {
        match tx.try_send(Command::Submit(operation_ui::Submission::Selected(
            submission,
        ))) {
            Ok(()) => {
                ui.set_form_busy(true);
                ui.set_form_error("".into());
            }
            Err(_) => ui.set_form_error("要求が混み合っています。もう一度実行してください".into()),
        }
    }
}

pub fn install(ui: &AppWindow, tx: &mpsc::Sender<Command>, state: &Rc<UiState>) {
    let weak = ui.as_weak();
    let st = state.clone();
    let tx_action = tx.clone();
    ui.on_row_action(move |action, row| {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_closing() || ui.get_picker_busy() || ui.get_form_busy() {
            return;
        }
        let rows = if row.loaded {
            vec![row]
        } else {
            st.actions.marked_rows()
        };
        if rows.is_empty() {
            return;
        }
        ui.set_form_error("".into());
        match action {
            0 => choose(&ui, picker::Mode::Folder, Some(rows), tx_action.clone()),
            1 => send(&ui, &tx_action, Submission::Delete(rows)),
            2 => {
                ui.set_form_duration("".into());
                ui.set_form_source(target_labels(&rows).into());
                st.selection.borrow_mut().restore = rows;
                ui.set_form_kind(RESTORE_FORM);
            }
            3 => {
                let row = rows.into_iter().next().unwrap();
                if let Ok(id) = remote(&row) {
                    ui.set_form_source(row.uri.clone());
                    ui.set_action_name(file_name(&row, &id).into());
                    st.selection.borrow_mut().rename = Some(row);
                    ui.set_form_kind(RENAME_FORM);
                }
            }
            4 => match crate::clipboard::copy(rows[0].uri.as_str()) {
                Ok(()) => ui.set_status("URI をコピーしました".into()),
                Err(error) => ui.set_form_error(error.into()),
            },
            _ => {}
        }
    });

    let weak = ui.as_weak();
    let tx_open = tx.clone();
    ui.on_choose_upload(move |mode| {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_closing() || ui.get_picker_busy() || ui.get_form_busy() {
            return;
        }
        ui.set_form_error("".into());
        if cfg!(target_os = "linux") && mode == 0 {
            ui.set_form_kind(UPLOAD_PICKER_FORM);
            return;
        }
        choose(
            &ui,
            if mode == 2 {
                picker::Mode::Folders
            } else {
                picker::Mode::Items
            },
            None,
            tx_open.clone(),
        );
    });

    let weak = ui.as_weak();
    let st = state.clone();
    ui.on_cancel_upload(move || {
        if let Some(ui) = weak.upgrade() {
            reset_upload(&ui, &st);
        }
    });

    let weak = ui.as_weak();
    let st = state.clone();
    let tx_submit = tx.clone();
    ui.on_submit_selection(move || {
        let Some(ui) = weak.upgrade() else { return };
        let selection = st.selection.borrow();
        let submission = match ui.get_form_kind() {
            RESTORE_FORM => {
                Submission::Restore(selection.restore.clone(), ui.get_form_duration().into())
            }
            RENAME_FORM => {
                let Some(row) = selection.rename.clone() else {
                    return;
                };
                Submission::Rename(row, ui.get_action_name().into())
            }
            _ if ui.get_upload_active() && !selection.upload.is_empty() => {
                let row = ui.get_selected_item();
                if !row.loaded || row.kind == "object" {
                    return;
                }
                Submission::Upload(selection.upload.clone(), row, ui.get_upload_name().into())
            }
            _ => return,
        };
        send(&ui, &tx_submit, submission);
    });
}

fn target_labels(rows: &[FileRow]) -> String {
    let mut labels = rows
        .iter()
        .take(5)
        .map(|row| row.uri.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if rows.len() > 5 {
        labels.push_str(&format!("\nほか {} 件", rows.len() - 5));
    }
    labels
}

fn choose(
    ui: &AppWindow,
    mode: picker::Mode,
    rows: Option<Vec<FileRow>>,
    tx: mpsc::Sender<Command>,
) {
    ui.set_picker_busy(true);
    let weak = ui.as_weak();
    picker::choose_paths(mode, move |result| {
        let _ = weak.upgrade_in_event_loop(move |ui| finish_picker(&ui, rows, &tx, result));
    });
}

pub fn finish_picker(
    ui: &AppWindow,
    rows: Option<Vec<FileRow>>,
    tx: &mpsc::Sender<Command>,
    result: Result<Vec<PathBuf>, String>,
) {
    ui.set_picker_busy(false);
    if ui.get_closing() {
        return;
    }
    match result {
        Ok(paths) if paths.is_empty() => {}
        Ok(paths) => {
            if let Some(rows) = rows {
                if let Some(folder) = paths.into_iter().next() {
                    send(ui, tx, Submission::Download(rows, folder));
                }
            } else {
                UI_STATE.with(|slot| {
                    if let Some(state) = slot.borrow().as_ref() {
                        begin_upload(ui, state, paths);
                    }
                });
            }
        }
        Err(error) => ui.set_form_error(error.into()),
    }
}

fn begin_upload(ui: &AppWindow, state: &UiState, paths: Vec<PathBuf>) {
    ui.set_form_kind(-1);
    let labels = paths
        .iter()
        .take(3)
        .filter_map(|path| Path::file_name(path))
        .map(|name| name.to_string_lossy())
        .collect::<Vec<_>>()
        .join("、");
    ui.set_upload_label(format!("{} 項目 · {labels}", paths.len()).into());
    ui.set_upload_name("".into());
    ui.set_upload_active(true);
    state.selection.borrow_mut().upload = paths;
}

pub fn reset_upload(ui: &AppWindow, state: &UiState) {
    state.selection.borrow_mut().upload.clear();
    ui.set_upload_active(false);
    ui.set_upload_name("".into());
}
