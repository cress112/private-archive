//! Test-only driver invokes the same public callbacks as pointer/keyboard input.
use crate::*;
use serde_json::{Value, json};
use std::{
    cell::Cell,
    path::PathBuf,
    time::{Duration, Instant},
};
struct Driver {
    actions: Vec<Value>,
    index: Cell<usize>,
    report: PathBuf,
    states: RefCell<Vec<Value>>,
    started: Instant,
    budget: Duration,
}
pub fn start(ui: &AppWindow, args: GuiArgs) {
    let Some(report) = args.test_report else {
        return;
    };
    let mut actions = args
        .test_actions
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice::<Vec<Value>>(&b).ok())
        .unwrap_or_default();
    let budget = Duration::from_millis(
        actions
            .first()
            .filter(|a| a["action"] == "budget")
            .and_then(|a| a["ms"].as_u64())
            .unwrap_or(90_000)
            .clamp(1_000, 900_000),
    );
    if actions.first().is_some_and(|a| a["action"] == "budget") {
        actions.remove(0);
    }
    actions.extend([
        json!({"action":"wait_idle"}),
        json!({"action":"snapshot","name":"final"}),
        json!({"action":"close"}),
    ]);
    let driver = Rc::new(Driver {
        actions,
        index: Cell::new(0),
        report,
        states: RefCell::new(vec![]),
        started: Instant::now(),
        budget,
    });
    later(ui.as_weak(), driver, Duration::from_millis(350));
}
fn later(weak: slint::Weak<AppWindow>, driver: Rc<Driver>, duration: Duration) {
    slint::Timer::single_shot(duration, move || step(weak, driver));
}
fn capture(ui: &AppWindow, driver: &Driver, name: &str) -> Result<(), Box<dyn std::error::Error>> {
    let image = ui.window().take_snapshot()?;
    let mut ppm = format!("P6\n{} {}\n255\n", image.width(), image.height()).into_bytes();
    for p in image.as_slice() {
        ppm.extend_from_slice(&[p.r, p.g, p.b]);
    }
    let path = if name == "final" {
        driver.report.with_extension("ppm")
    } else {
        driver.report.with_file_name(format!(
            "{}-{name}.ppm",
            driver.report.file_stem().unwrap().to_string_lossy()
        ))
    };
    std::fs::write(path, ppm)?;
    let columns:Vec<_>=ui.get_columns().iter().map(|c|{
        let rows: Vec<_> = (0..c.rows.row_count().min(256))
            .filter_map(|i| c.rows.row_data(i))
            .filter(|r| r.loaded)
            .map(|r| {
                let bg = r.storage_background;
                let fg = r.filename_color;
                json!({
                    "name": r.name.as_str(), "uri": r.uri.as_str(), "kind": r.kind.as_str(),
                    "marked": r.marked,
                    "background": [bg.red(), bg.green(), bg.blue()],
                    "filename_color": [fg.red(), fg.green(), fg.blue()],
                    "filename_weight": r.filename_weight,
                })
            })
            .collect();
        json!({"title":c.title.as_str(),"count":c.rows.row_count(),"selected":c.selected,"rows":rows,"width":c.width,"scroll_y":c.scroll_y})
    }).collect();
    let details: Vec<_> = ui
        .get_details()
        .iter()
        .map(|d| json!({"label":d.label.as_str(),"value":d.value.as_str()}))
        .collect();
    let settings:Vec<_>=ui.get_settings().iter().map(|d|json!({"key":d.key.as_str(),"value":d.value.as_str(),"effective":d.effective.as_str(),"origin":d.origin.as_str(),"explicit":d.explicit})).collect();
    let bytes = UI_STATE.with(|slot| {
        slot.borrow()
            .as_ref()
            .map_or(0, |s| s.cache.borrow().bytes())
    });
    let value = json!({"name":name,"index":ui.get_index_label().as_str(),"status":ui.get_status().as_str(),"error":ui.get_error_message().as_str(),"rows":columns.first().and_then(|c|c.get("rows")).cloned().unwrap_or(json!([])),"columns":columns,"details":details,"settings":settings,"settings_open":ui.get_settings_open(),"settings_exists":ui.get_settings_exists(),"reconciling":ui.get_reconciling(),"diagnostics":ui.get_diagnostics().as_str(),"row_cache_bytes":bytes,"width":image.width(),"height":image.height(),"window_visible":ui.window().is_visible(),"row_height":ui.get_row_height(),"columns_x":ui.get_columns_x(),"columns_visible_width":ui.get_columns_visible_width(),"columns_content_width":ui.get_columns_content_width(),"can_next":false,"can_previous":false});
    let mut value = value;
    value["elapsed_ms"] = json!(driver.started.elapsed().as_millis());
    value["loading"] = json!(ui.get_loading());
    value["form"] = json!({"kind": ui.get_form_kind(), "source": ui.get_form_source().as_str(), "destination": ui.get_form_destination().as_str(), "effective": ui.get_form_effective().as_str(), "error": ui.get_form_error().as_str(), "busy": ui.get_form_busy(), "restore": ui.get_restore_rows().iter().map(|row| json!({"uri":row.uri.as_str(), "recursive":row.recursive, "depth":row.depth.as_str()})).collect::<Vec<_>>()});
    value["jobs"] = json!(ui.get_job_rows().iter().map(|row| json!({"id":row.id.as_str(),"title":row.title.as_str(),"summary":row.summary.as_str(),"confirmation":row.confirmation.as_str(),"problem":row.problem.as_str(),"diagnostics":row.diagnostics.as_str()})).collect::<Vec<_>>());
    value["jobs_open"] = json!(ui.get_jobs_open());
    value["job_selected"] = json!(ui.get_job_selected().id.as_str());
    let selected = ui.get_job_selected();
    value["job_remote_log"] = json!(selected.remote_log.as_str());
    value["job_progress"] = json!({
        "label": selected.progress_label.as_str(),
        "fraction": selected.progress_fraction,
        "rows": selected.progress_rows.iter().map(|row| json!({
            "label": row.label.as_str(), "status": row.status.as_str(), "fraction": row.fraction,
        })).collect::<Vec<_>>(),
    });
    value["job_results"] = json!(
        ui.get_job_results()
            .iter()
            .map(|row| row.to_string())
            .collect::<Vec<_>>()
    );
    value["job_next"] = json!(ui.get_job_next());
    value["active_count"] = json!(ui.get_active_count());
    value["picker_busy"] = json!(ui.get_picker_busy());
    value["marked_actions_enabled"] = json!(ui.get_marked_actions_enabled());
    value["marked_count"] = json!(ui.get_marked_count());
    value["upload_active"] = json!(ui.get_upload_active());
    value["action_name"] = json!(ui.get_action_name().as_str());
    #[cfg(target_os = "macos")]
    {
        value["picker_visible"] = json!(picker::visible());
    }
    driver.states.borrow_mut().push(value.clone());
    std::fs::write(&driver.report, serde_json::to_vec_pretty(&value)?)?;
    std::fs::write(
        driver.report.with_extension("states.json"),
        serde_json::to_vec_pretty(&*driver.states.borrow())?,
    )?;
    Ok(())
}
fn step(weak: slint::Weak<AppWindow>, driver: Rc<Driver>) {
    let Some(ui) = weak.upgrade() else {
        return;
    };
    if driver.started.elapsed() > driver.budget {
        eprintln!("test driver timeout");
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::CloseRequested);
        return;
    }
    let index = driver.index.get();
    let Some(action) = driver.actions.get(index) else {
        return;
    };
    let kind = action["action"].as_str().unwrap_or("");
    let busy = ui.get_loading() || ui.get_reconciling();
    if matches!(
        kind,
        "edit_setting" | "reset_setting" | "save_settings" | "cancel_settings"
    ) && !ui.get_settings_open()
    {
        later(weak, driver, Duration::from_millis(20));
        return;
    }

    if kind == "wait_file" && !std::path::Path::new(action["path"].as_str().unwrap_or("")).exists()
    {
        later(weak, driver, Duration::from_millis(20));
        return;
    }
    if matches!(kind, "select_uri" | "mark_uri") {
        let column = action["column"].as_i64().unwrap_or(0) as usize;
        if let Some(c) = ui.get_columns().row_data(column) {
            let target = action["uri"].as_str().unwrap_or("");
            let target_kind = action["kind"].as_str();
            let mut found = None;
            let mut loading = false;
            for i in 0..c.rows.row_count().min(4096) {
                if let Some(r) = c.rows.row_data(i) {
                    if !r.loaded {
                        loading = true;
                    } else if r.uri.as_str() == target
                        && target_kind.is_none_or(|v| v == r.kind.as_str())
                    {
                        found = Some(i);
                        break;
                    }
                }
            }
            if let Some(row) = found {
                if kind == "mark_uri" {
                    ui.invoke_mark_row(column as i32, row as i32);
                } else {
                    ui.invoke_select_row(column as i32, row as i32);
                }
                driver.index.set(index + 1);
                later(weak, driver, Duration::from_millis(120));
                return;
            }
            if loading {
                later(weak, driver, Duration::from_millis(30));
                return;
            }
        }
        eprintln!("test selection missing: {action}");
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::CloseRequested);
        return;
    }

    if kind == "snapshot"
        && ui
            .get_columns()
            .iter()
            .any(|c| c.rows.row_count() > 0 && c.rows.row_data(0).is_some_and(|r| !r.loaded))
    {
        later(weak, driver, Duration::from_millis(25));
        return;
    }

    if (kind == "wait_idle" && busy)
        || (ui.get_loading()
            && !matches!(kind, "cancel" | "close" | "wait" | "snapshot")
            && !action["force"].as_bool().unwrap_or(false))
    {
        later(weak, driver, Duration::from_millis(20));
        return;
    }
    let n = |key: &str| action[key].as_i64().unwrap_or(0) as i32;
    if (kind == "wait_jobs"
        && (ui.get_form_busy()
            || action["active"]
                .as_i64()
                .is_some_and(|count| count != i64::from(ui.get_active_count()))
            || action["confirm"]
                .as_i64()
                .is_some_and(|count| count != i64::from(ui.get_confirmation_count()))
            || action["count"]
                .as_u64()
                .is_some_and(|count| count != ui.get_job_rows().row_count() as u64)))
        || (kind == "wait_results" && ui.get_job_results().row_count() != n("count") as usize)
        || (kind == "wait_remote_log"
            && Some(ui.get_job_selected().remote_log.as_str()) != action["value"].as_str())
        || (kind == "wait_picker_done" && ui.get_picker_busy())
        || (kind == "wait_form" && ui.get_form_busy())
        || (kind == "wait_directory_size"
            && ui
                .get_details()
                .row_data(private_archive_gui::browser::SIZE_DETAIL_ROW)
                .is_some_and(|row| row.value == "計算中"))
    {
        later(weak, driver, Duration::from_millis(20));
        return;
    }
    #[cfg(target_os = "macos")]
    if kind == "wait_picker" && !picker::visible() {
        later(weak, driver, Duration::from_millis(20));
        return;
    }
    let setting_index = || match action["key"].as_str() {
        Some(key) => ui
            .get_settings()
            .iter()
            .position(|row| row.key.as_str() == key)
            .expect("test setting key") as i32,
        None => n("index"),
    };
    match kind {
        "form" => ui.invoke_open_form(n("kind")),
        "form_values" => {
            if let Some(v) = action["source"].as_str() {
                ui.invoke_edit_path(0);
                ui.set_form_source(v.into());
            }
            if let Some(v) = action["destination"].as_str() {
                ui.invoke_edit_path(1);
                ui.set_form_destination(v.into());
            }
            if let Some(v) = action["recursive"].as_bool() {
                ui.set_form_recursive(v);
            }
            if let Some(v) = action["depth"].as_str() {
                ui.set_form_depth(v.into());
            }
            if let Some(v) = action["duration"].as_str() {
                ui.set_form_duration(v.into());
            }
        }
        "use_selection" => ui.invoke_use_selection(),
        "form_submit" => ui.invoke_submit_form(),
        "form_close" => ui.invoke_close_form(),
        "mock_picker_paths" => picker::fixture_paths(
            action["paths"]
                .as_array()
                .expect("fixture paths")
                .iter()
                .map(|path| PathBuf::from(path.as_str().expect("absolute fixture path")))
                .collect(),
        ),
        "row_action" => {
            let row = if action["selected"].as_bool() == Some(true) {
                ui.get_selected_item()
            } else {
                FileRow::default()
            };
            ui.invoke_row_action(n("kind"), row);
        }
        "selection_fields" => {
            if let Some(name) = action["name"].as_str() {
                ui.set_action_name(name.into());
            }
            if let Some(name) = action["folder"].as_str() {
                ui.set_upload_name(name.into());
            }
            if let Some(duration) = action["duration"].as_str() {
                ui.set_form_duration(duration.into());
            }
        }
        "selection_submit" => ui.invoke_submit_selection(),
        "upload_choose" => ui.invoke_choose_upload(n("mode")),
        "upload_cancel" => ui.invoke_cancel_upload(),
        "restore_add" => ui.invoke_add_restore(action["marked"].as_bool().unwrap_or(false)),
        "restore_edit" => {
            let index = n("index");
            let mut row = ui
                .get_restore_rows()
                .row_data(index as usize)
                .expect("restore test row");
            if let Some(v) = action["recursive"].as_bool() {
                row.recursive = v;
            }
            if let Some(v) = action["depth"].as_str() {
                row.depth = v.into();
            }
            ui.invoke_edit_restore(index, row);
        }
        "jobs" => ui.invoke_open_jobs(),
        "jobs_close" => ui.invoke_close_jobs(),
        "job_select" => ui.invoke_select_job(action["id"].as_str().expect("job ID").into()),
        "job_page" => ui.invoke_job_page(n("direction")),
        "job_reply" => ui.invoke_reply_job(action["approved"].as_bool().unwrap_or(false)),
        "job_cancel" => ui.invoke_cancel_job(),
        "pick" => ui.invoke_pick_path(n("field"), n("mode")),
        #[cfg(target_os = "macos")]
        "picker_cancel" => picker::cancel_fixture_panel(),
        "key" => {
            let text: slint::SharedString = match action["value"].as_str() {
                Some("tab") => slint::platform::Key::Tab.into(),
                Some("enter") => slint::platform::Key::Return.into(),
                Some("escape") => slint::platform::Key::Escape.into(),
                Some("up") => slint::platform::Key::UpArrow.into(),
                Some("down") => slint::platform::Key::DownArrow.into(),
                Some("left") => slint::platform::Key::LeftArrow.into(),
                Some("right") => slint::platform::Key::RightArrow.into(),
                _ => " ".into(),
            };
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
        }
        "wait_jobs" | "wait_results" | "wait_picker" | "wait_picker_done" | "wait_form" => {}
        "pointer_down" | "pointer_move" | "pointer_up" | "scroll" => {
            let position = slint::LogicalPosition::new(
                action["x"].as_f64().unwrap_or(0.) as f32,
                action["y"].as_f64().unwrap_or(0.) as f32,
            );
            let event = match kind {
                "pointer_down" => {
                    ui.window()
                        .dispatch_event(slint::platform::WindowEvent::WindowActiveChanged(true));
                    slint::platform::WindowEvent::PointerPressed {
                        position,
                        button: slint::platform::PointerEventButton::Left,
                    }
                }
                "pointer_up" => slint::platform::WindowEvent::PointerReleased {
                    position,
                    button: slint::platform::PointerEventButton::Left,
                },
                "scroll" => slint::platform::WindowEvent::PointerScrolled {
                    position,
                    delta_x: action["dx"].as_f64().unwrap_or(0.) as f32,
                    delta_y: action["dy"].as_f64().unwrap_or(0.) as f32,
                },
                _ => slint::platform::WindowEvent::PointerMoved { position },
            };
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::PointerMoved { position });
            ui.window().dispatch_event(event);
        }
        "click" => {
            let position = slint::LogicalPosition::new(
                action["x"].as_f64().unwrap_or(0.) as f32,
                action["y"].as_f64().unwrap_or(0.) as f32,
            );
            let button = if action["button"].as_str() == Some("right") {
                slint::platform::PointerEventButton::Right
            } else {
                slint::platform::PointerEventButton::Left
            };
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::WindowActiveChanged(true));
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::PointerMoved { position });
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::PointerPressed { position, button });
            let weak = ui.as_weak();
            slint::Timer::single_shot(Duration::from_millis(35), move || {
                if let Some(ui) = weak.upgrade() {
                    ui.window()
                        .dispatch_event(slint::platform::WindowEvent::PointerReleased {
                            position,
                            button,
                        });
                }
            });
        }
        "text" => {
            for character in action["value"].as_str().unwrap_or("").chars() {
                let text: slint::SharedString = character.to_string().into();
                ui.window()
                    .dispatch_event(slint::platform::WindowEvent::KeyPressed {
                        text: text.clone(),
                    });
                ui.window()
                    .dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
            }
        }
        "select" => ui.invoke_select_row(n("column"), n("row")),
        "top" => ui.invoke_select_top(),
        "reload" => ui.invoke_reload(),
        "reconcile" => {
            ui.set_depth(action["depth"].as_str().unwrap_or("").into());
            ui.invoke_reconcile();
        }
        "cancel" => ui.invoke_cancel_operation(),
        "settings" => ui.invoke_open_settings(),
        "create_settings" => ui.invoke_create_settings(),
        "edit_setting" => ui.invoke_edit_setting(
            setting_index(),
            action["value"].as_str().unwrap_or("").into(),
        ),
        "reset_setting" => ui.invoke_reset_setting(setting_index()),
        "save_settings" => ui.invoke_save_settings(),
        "cancel_settings" => ui.invoke_close_settings(),
        "sort" => {
            ui.invoke_open_sort();
            if let Some(terms) = action["terms"].as_array() {
                ui.set_sorts(ModelRc::new(VecModel::from(
                    terms
                        .iter()
                        .map(|v| SortData {
                            choice: v.as_i64().unwrap_or(4) as i32,
                        })
                        .collect::<Vec<_>>(),
                )));
            }
            ui.invoke_apply_sort();
        }
        "snapshot" => {
            if let Err(e) = capture(&ui, &driver, action["name"].as_str().unwrap_or("snapshot")) {
                eprintln!("test snapshot: {e}");
            }
        }
        "close" => {
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::CloseRequested);
            return;
        }
        _ => {}
    }
    let delay = action["ms"].as_u64().unwrap_or(120);
    driver.index.set(index + 1);
    later(weak, driver, Duration::from_millis(delay));
}
