//! Visible command lifecycle. Only show observed stages, sanitized failures
//! and the assistant's reply. Keep tool arguments and screen text out of labels.
use super::{REDRAW, Release};
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    Working,
    Question,
    Waiting,
    Completed,
    Failed,
    Reply,
    Error,
    Paused,
}

impl Stage {
    pub(crate) fn multiline(self) -> bool {
        matches!(
            self,
            Self::Reply | Self::Question | Self::Waiting | Self::Completed | Self::Failed
        )
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Feedback {
    pub stage: Stage,
    pub text: String,
    pub since: std::time::Instant,
}

impl Feedback {
    pub(crate) fn height(&self, width: u32) -> u32 {
        if !self.stage.multiline() {
            return 30;
        }
        let columns = (width.saturating_sub(108) / 8).max(1);
        10 + 18
            * (self.text.chars().count() as u32)
                .div_ceil(columns)
                .clamp(2, 7)
    }
}

static CURRENT: Mutex<Option<Feedback>> = Mutex::new(None);

pub(crate) fn current() -> Option<Feedback> {
    CURRENT.lock().unwrap().clone()
}

pub(crate) fn show(stage: Stage, text: &str) {
    *CURRENT.lock().unwrap() = (!text.is_empty()).then(|| Feedback {
        stage,
        text: text.to_owned(),
        since: std::time::Instant::now(),
    });
    REDRAW.store(true, Release);
}

pub(crate) fn working(text: &str) {
    show(Stage::Working, text);
}

pub(crate) fn answer(delta: &str) {
    let mut current = CURRENT.lock().unwrap();
    let line = current.get_or_insert_with(|| Feedback {
        stage: Stage::Reply,
        text: String::new(),
        since: std::time::Instant::now(),
    });
    if line.stage != Stage::Reply {
        line.stage = Stage::Reply;
        line.text.clear();
    }
    if line.text.len() < 2048 {
        line.text.extend(
            delta
                .chars()
                .take(512)
                .map(|c| if c.is_control() { ' ' } else { c }),
        );
        REDRAW.store(true, Release);
    }
}

pub(crate) fn waiting() {
    let provider = super::ACTIVE.lock().unwrap();
    let name = match provider.as_ref().and_then(|s| s.cli.as_deref()) {
        Some("codex-cli") => "Codex CLI",
        Some("claude-code") => "Claude Code",
        Some("dsh") => "DSH",
        _ => "the model",
    };
    working(&format!("Waiting for {name} to analyze the screen…"));
}

pub(crate) fn action(update: &crate::control::Update) {
    use crate::control::{Action, Update};
    let text = match update {
        Update::SemanticAction { intent, target, .. } if intent == "focus_app" => {
            return working(&format!("Focusing {target}…"));
        }
        Update::Ready(
            Action::Circle { .. }
            | Action::Box { .. }
            | Action::Label { .. }
            | Action::Arrow { .. },
        ) => "Highlighting the target…",
        Update::Ready(Action::Clear) => "Clearing annotations…",
        Update::Ready(Action::Inspect { .. }) => "Checking the current screen…",
        Update::Ready(Action::Wait(_)) => "Waiting for the screen to update…",
        Update::Ready(Action::Key { .. }) => "Sending a keyboard shortcut…",
        Update::Ready(Action::Text(_)) => "Entering text…",
        Update::Ready(Action::Click { .. }) => "Clicking the selected target…",
        Update::Ready(Action::Move { .. } | Action::Drag { .. }) => "Moving the pointer…",
        Update::Ready(Action::Scroll { .. }) => "Scrolling…",
        _ => "Applying the requested action…",
    };
    working(text);
}
