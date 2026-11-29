use std::cell::RefCell;

// Keep ownership of the selection on X11 after the menu callback returns.
thread_local! {
    static CLIPBOARD: RefCell<Option<arboard::Clipboard>> = const { RefCell::new(None) };
}

pub fn copy(text: &str) -> Result<(), String> {
    CLIPBOARD.with(|clipboard| {
        let mut clipboard = clipboard.borrow_mut();
        if clipboard.is_none() {
            *clipboard = Some(arboard::Clipboard::new().map_err(|error| error.to_string())?);
        }
        clipboard
            .as_mut()
            .unwrap()
            .set_text(text)
            .map_err(|error| format!("クリップボードにコピーできません。{error}"))
    })
}
