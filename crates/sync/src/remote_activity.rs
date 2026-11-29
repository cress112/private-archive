use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex},
};
use tokio::sync::Notify;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteCall {
    api: Arc<str>,
    target: Arc<str>,
    active: bool,
}

impl fmt::Display for RemoteCall {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = if self.active {
            "S3 SDK"
        } else {
            "S3 SDK（直近）"
        };
        write!(formatter, "{label}  {}", self.api)?;
        if !self.target.is_empty() {
            write!(formatter, "  {}", self.target)?;
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
struct State {
    sequence: u64,
    active: BTreeMap<u64, RemoteCall>,
    last: Option<RemoteCall>,
}

#[derive(Debug)]
pub struct RemoteActivity {
    state: Mutex<State>,
    changes: Option<Arc<Notify>>,
}

impl RemoteActivity {
    pub fn new(changes: Option<Arc<Notify>>) -> Self {
        Self {
            state: Mutex::default(),
            changes,
        }
    }

    pub fn snapshot(&self) -> Option<RemoteCall> {
        let state = self.state.lock().unwrap();
        state
            .active
            .last_key_value()
            .map(|(_, call)| call.clone())
            .or_else(|| state.last.clone())
    }

    pub fn start(self: &Arc<Self>, api: &str, target: &str) -> RemoteCallGuard {
        let target = if target.chars().any(char::is_control) {
            format!("{target:?}")
        } else {
            target.to_owned()
        };
        let mut state = self.state.lock().unwrap();
        state.sequence += 1;
        let sequence = state.sequence;
        let call = RemoteCall {
            api: api.into(),
            target: target.into(),
            active: true,
        };
        state.last = Some(RemoteCall {
            active: false,
            ..call.clone()
        });
        state.active.insert(sequence, call);
        self.notify();
        RemoteCallGuard {
            activity: self.clone(),
            sequence,
        }
    }

    fn notify(&self) {
        if let Some(changes) = &self.changes {
            changes.notify_one();
        }
    }
}

#[must_use = "hold the guard for the duration of the SDK call"]
#[derive(Debug)]
pub struct RemoteCallGuard {
    activity: Arc<RemoteActivity>,
    sequence: u64,
}

impl Drop for RemoteCallGuard {
    fn drop(&mut self) {
        let mut state = self.activity.state.lock().unwrap();
        let visible = state.active.last_key_value().map(|(sequence, _)| *sequence);
        state.active.remove(&self.sequence);
        if visible == Some(self.sequence) {
            self.activity.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_active_call_is_followed_by_last_started_call() {
        let activity = Arc::new(RemoteActivity::new(None));
        let first = activity.start("HeadObject", "s3://bucket/a");
        let second = activity.start("UploadPart", "s3://bucket/b");
        assert_eq!(
            activity.snapshot().unwrap().to_string(),
            "S3 SDK  UploadPart  s3://bucket/b"
        );
        drop(second);
        assert_eq!(
            activity.snapshot().unwrap().to_string(),
            "S3 SDK  HeadObject  s3://bucket/a"
        );
        drop(first);
        assert_eq!(
            activity.snapshot().unwrap().to_string(),
            "S3 SDK（直近）  UploadPart  s3://bucket/b"
        );
    }
}
