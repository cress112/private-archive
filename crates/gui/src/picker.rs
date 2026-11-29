//! Platform file chooser. Display strings never replace the selected OS path.
use std::path::PathBuf;

#[derive(Clone, Copy)]
pub enum Mode {
    File,
    Folder,
    Save,
    Items,
    Folders,
}

type Selection = Result<Vec<PathBuf>, String>;

pub fn choose(mode: Mode, ready: impl FnOnce(Result<Option<PathBuf>, String>) + Send + 'static) {
    choose_paths(mode, move |result| {
        ready(result.map(|paths| paths.into_iter().next()))
    });
}

pub fn choose_paths(mode: Mode, ready: impl FnOnce(Selection) + Send + 'static) {
    #[cfg(feature = "test-fixtures")]
    if let Some(paths) = TEST_PATHS.with(|paths| paths.take()) {
        ready(Ok(paths));
        return;
    }
    choose_native(mode, ready);
}

#[cfg(feature = "test-fixtures")]
thread_local! {
    static TEST_PATHS: std::cell::RefCell<Option<Vec<PathBuf>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(feature = "test-fixtures")]
pub fn fixture_paths(paths: Vec<PathBuf>) {
    TEST_PATHS.with(|slot| *slot.borrow_mut() = Some(paths));
}

#[cfg(target_os = "macos")]
fn choose_native(mode: Mode, ready: impl FnOnce(Selection) + Send + 'static) {
    use std::{
        ffi::{CStr, OsString, c_char, c_void},
        os::unix::ffi::OsStringExt,
    };

    type Callback = Box<dyn FnOnce(Selection) + Send>;
    unsafe extern "C" {
        fn archive_choose_paths(
            mode: i32,
            context: *mut c_void,
            complete: extern "C" fn(*mut c_void, *const *const c_char, usize, i32),
        );
    }
    extern "C" fn complete(
        context: *mut c_void,
        paths: *const *const c_char,
        len: usize,
        error: i32,
    ) {
        // AppKit calls exactly once. The URL's borrowed bytes are copied here.
        let ready = unsafe { Box::from_raw(context.cast::<Callback>()) };
        let selected = if error != 0 {
            Err("選択したパスを読み取れません".into())
        } else if len == 0 {
            Ok(Vec::new())
        } else {
            let paths = unsafe { std::slice::from_raw_parts(paths, len) };
            Ok(paths
                .iter()
                .map(|&path| {
                    let bytes = unsafe { CStr::from_ptr(path) }.to_bytes().to_vec();
                    PathBuf::from(OsString::from_vec(bytes))
                })
                .collect())
        };
        ready(selected);
    }
    let mode = match mode {
        Mode::File => 0,
        Mode::Folder => 1,
        Mode::Save => 2,
        Mode::Items => 3,
        Mode::Folders => 4,
    };
    let context = Box::into_raw(Box::new(Box::new(ready) as Callback));
    // The GUI callback invokes AppKit on the main thread.
    unsafe { archive_choose_paths(mode, context.cast(), complete) };
}

#[cfg(all(target_os = "macos", feature = "test-fixtures"))]
pub fn visible() -> bool {
    unsafe extern "C" {
        fn archive_picker_visible() -> i32;
    }
    unsafe { archive_picker_visible() != 0 }
}

#[cfg(all(target_os = "macos", feature = "test-fixtures"))]
pub fn cancel_fixture_panel() {
    unsafe extern "C" {
        fn archive_picker_cancel();
    }
    unsafe { archive_picker_cancel() }
}

#[cfg(target_os = "linux")]
fn choose_native(mode: Mode, ready: impl FnOnce(Selection) + Send + 'static) {
    std::thread::spawn(move || {
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())
            .and_then(|runtime| {
                runtime
                    .block_on(portal(mode))
                    .map_err(|error| error.to_string())
            });
        ready(result.map_err(|error| format!("OS の選択画面を開けません。{error}")));
    });
}

#[cfg(target_os = "linux")]
async fn portal(mode: Mode) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    use futures_util::StreamExt;
    use std::{
        collections::HashMap,
        sync::atomic::{AtomicU64, Ordering},
    };
    use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

    const SERVICE: &str = "org.freedesktop.portal.Desktop";
    const DESKTOP: &str = "/org/freedesktop/portal/desktop";
    const REQUEST: &str = "org.freedesktop.portal.Request";
    static NEXT_REQUEST: AtomicU64 = AtomicU64::new(0);

    let connection = zbus::Connection::session().await?;
    let peer = connection.unique_name().ok_or("missing D-Bus peer name")?;
    let peer = peer.as_str().trim_start_matches(':').replace('.', "_");
    let token = format!(
        "archive_{}_{}",
        std::process::id(),
        NEXT_REQUEST.fetch_add(1, Ordering::Relaxed)
    );
    let path = format!("{DESKTOP}/request/{peer}/{token}");
    let request = zbus::Proxy::new(&connection, SERVICE, path.as_str(), REQUEST).await?;
    // Subscribe before opening the dialog, including when the chooser responds immediately.
    let mut signals = request.receive_signal("Response").await?;
    let chooser = zbus::Proxy::new(
        &connection,
        SERVICE,
        DESKTOP,
        "org.freedesktop.portal.FileChooser",
    )
    .await?;
    let mut options = HashMap::from([("handle_token", Value::from(token.as_str()))]);
    let method = match mode {
        Mode::Save => "SaveFile",
        _ => {
            options.insert(
                "multiple",
                Value::from(matches!(mode, Mode::Items | Mode::Folders)),
            );
            options.insert(
                "directory",
                Value::from(matches!(mode, Mode::Folder | Mode::Folders)),
            );
            "OpenFile"
        }
    };
    let handle: OwnedObjectPath = chooser
        .call(method, &("", "Private Archive", options))
        .await?;
    let message = if handle.as_str() == path {
        signals.next().await
    } else {
        let request = zbus::Proxy::new(&connection, SERVICE, handle, REQUEST).await?;
        request.receive_signal("Response").await?.next().await
    }
    .ok_or("file chooser disconnected")?;
    let (status, mut values): (u32, HashMap<String, OwnedValue>) = message.body().deserialize()?;
    match status {
        1 => Ok(Vec::new()),
        0 => {
            let uris = Vec::<String>::try_from(
                values
                    .remove("uris")
                    .ok_or("file chooser returned no URL")?,
            )?;
            if uris.is_empty() {
                return Err("file chooser returned no URL".into());
            }
            uris.iter()
                .map(|uri| {
                    url::Url::parse(uri)?
                        .to_file_path()
                        .map_err(|()| "file chooser returned a nonlocal URL".into())
                })
                .collect()
        }
        _ => Err("file chooser could not complete the request".into()),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn choose_native(_mode: Mode, ready: impl FnOnce(Selection) + Send + 'static) {
    ready(Err("OS の選択画面を利用できません".into()));
}
