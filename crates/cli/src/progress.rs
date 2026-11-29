use archive_sync::{FilePhase, ProgressKind, ProgressRow, ProgressSnapshot, RemoteCall};

#[derive(Default)]
pub(crate) struct TerminalProgress {
    pub drawn: usize,
    seen: u64,
    revision: Option<u64>,
    remote: Option<RemoteCall>,
    dimensions: (usize, usize),
    rows: Vec<ProgressRow>,
}

pub(crate) fn dimensions() -> (usize, usize) {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(2, libc::TIOCGWINSZ, &mut size) } == 0
        && size.ws_col > 0
        && size.ws_row > 0
    {
        (size.ws_col as usize, size.ws_row as usize)
    } else {
        (80, 24)
    }
}

impl TerminalProgress {
    pub fn needs_redraw(
        &self,
        snapshot: Option<&ProgressSnapshot>,
        remote: Option<&RemoteCall>,
        dimensions: (usize, usize),
    ) -> bool {
        self.drawn == 0
            || self.revision != snapshot.map(|progress| progress.revision)
            || self.remote.as_ref() != remote
            || self.dimensions != dimensions
    }

    pub fn frame(
        &mut self,
        snapshot: Option<ProgressSnapshot>,
        remote: Option<RemoteCall>,
        dimensions: (usize, usize),
        final_frame: bool,
    ) -> (Vec<ProgressRow>, Vec<String>) {
        self.revision = snapshot.as_ref().map(|progress| progress.revision);
        self.remote = remote;
        self.dimensions = dimensions;
        if let Some(snapshot) = &snapshot {
            for entry in &snapshot.rows {
                match self.rows.binary_search_by_key(&entry.id, |row| row.id) {
                    Ok(index) => self.rows[index] = entry.clone(),
                    Err(index) if entry.id > self.seen => self.rows.insert(index, entry.clone()),
                    Err(_) => {}
                }
            }
            if let Some(last) = snapshot.rows.last() {
                self.seen = self.seen.max(last.id);
            }
        }
        let settled = self.rows.iter().take_while(|row| row.finished()).count();
        let mut archive: Vec<_> = self.rows.drain(..settled).collect();
        // Keep a physical screen available for all running files and the footer.
        // When the viewport fills, move already settled lines into scrollback.
        while self.rows.len() > dimensions.1.saturating_sub(3).max(2) {
            let Some(index) = self.rows.iter().position(ProgressRow::finished) else {
                break;
            };
            archive.push(self.rows.remove(index));
        }
        if final_frame {
            archive.append(&mut self.rows);
        }
        let width = dimensions.0.saturating_sub(1);
        let lines = self
            .rows
            .iter()
            .map(|row| file_line(row, width))
            .chain(
                snapshot
                    .iter()
                    .map(|progress| fit(&footer(progress, final_frame), width)),
            )
            .chain((!final_frame).then(|| {
                let label = self.remote.as_ref().map_or_else(
                    || "S3 SDK  waiting for first call".to_owned(),
                    ToString::to_string,
                );
                fit(&label, width)
            }))
            .collect();
        (archive, lines)
    }
}

fn bar(filled: usize, width: usize) -> String {
    format!("[{}{}]", "#".repeat(filled), "-".repeat(width - filled))
}

fn file_line(row: &ProgressRow, width: usize) -> String {
    if row.finished() {
        let (label, detail) = row.receipt_parts();
        return match detail {
            Some(detail) if width > detail.len() + 4 => {
                format!("{} {detail}", fit(&label, width - detail.len() - 1))
            }
            Some(detail) => fit(&detail, width),
            None => fit(&label, width),
        };
    }
    let status = match row.phase {
        FilePhase::Transferring => match row.percent() {
            Some(percent) => format!("{} {percent:>3}%", bar(percent as usize / 10, 10)),
            None => format!("{} bytes transferred", row.transferred),
        },
        FilePhase::Waiting => "waiting".into(),
        FilePhase::Verifying => "verifying".into(),
        FilePhase::Retrying => "retrying".into(),
        FilePhase::Deleting => "deleting".into(),
        FilePhase::Complete | FilePhase::Incomplete => unreachable!(),
    };
    let available = width.saturating_sub(status.len() + 1);
    if available == 0 {
        return fit(&status, width);
    }
    format!("{} {status}", fit(&format!("{:?}", row.source), available))
}

fn footer(snapshot: &ProgressSnapshot, final_frame: bool) -> String {
    let Some(total) = snapshot.total else {
        return if final_frame {
            "progress: total unavailable"
        } else {
            "progress: resolving targets"
        }
        .into();
    };
    let filled = if total == 0 {
        0
    } else {
        (u128::from(snapshot.completed.min(total)) * 10 / u128::from(total)) as usize
    };
    let copied = if snapshot.kind == ProgressKind::Move {
        format!(" · copied {}/{total}", snapshot.copied)
    } else {
        String::new()
    };
    format!(
        "progress: {}/{total} {}{copied}",
        snapshot.completed,
        bar(filled, 10)
    )
}

fn fit(line: &str, width: usize) -> String {
    // Count non-ASCII conservatively so code points such as CJK characters
    // never cause the redraw region to wrap.
    let mut used = 0;
    let mut end = 0;
    for (offset, ch) in line.char_indices() {
        used += if ch.is_ascii() { 1 } else { 2 };
        if used > width {
            if width <= 3 {
                return ".".repeat(width);
            }
            return format!("{}...", &line[..end]);
        }
        if used <= width.saturating_sub(3) {
            end = offset + ch.len_utf8();
        }
    }
    line.into()
}
