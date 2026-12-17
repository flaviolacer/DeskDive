//! macOS HUD settings. The MCP transport, CLI prompts and explicit TOML profiles
//! never inherit the model or monitor selected for a typed HUD command.
use crate::{
    desktop::CaptureRequest,
    models::{Brain, ProfileConfig, brain},
};
use std::{
    ffi::{CStr, c_char},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::*},
    },
};

pub(crate) mod feedback;
pub(crate) mod history;
struct Selection {
    cli: Option<String>,
    brain: Arc<dyn Brain>,
    model: String,
    monitor: Option<String>,
    language: String,
}
static ACTIVE: Mutex<Option<Selection>> = Mutex::new(None);

static OPEN: AtomicBool = AtomicBool::new(false);
static ENABLED: AtomicBool = AtomicBool::new(false);
static DEFAULT: AtomicBool = AtomicBool::new(false);
static REDRAW: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn dd_settings_show();
    fn dd_history_show();
    fn dd_settings_restore() -> bool;
}

pub fn enable(default: bool) {
    history::restore();
    ENABLED.store(true, Release);
    // Startup may probe a saved CLI using its own bounded async runtime.
    if std::thread::spawn(|| unsafe { dd_settings_restore() })
        .join()
        .unwrap_or(false)
    {
        DEFAULT.store(default, Release);
    } else {
        notice("Check Brain settings");
    }
}
pub(crate) fn enabled() -> bool {
    ENABLED.load(Acquire)
}
pub(crate) fn open() -> bool {
    OPEN.load(Acquire)
}
pub(crate) fn redraw() -> bool {
    REDRAW.swap(false, AcqRel)
}
pub(crate) fn show_history() {
    if enabled() && !OPEN.swap(true, AcqRel) {
        unsafe { dd_history_show() }
    }
}
pub(crate) fn show() {
    if enabled() && !OPEN.swap(true, AcqRel) {
        unsafe { dd_settings_show() }
    }
}

#[unsafe(no_mangle)]
extern "C" fn dd_settings_closed() {
    OPEN.store(false, Release);
    REDRAW.store(true, Release);
}

#[derive(serde::Deserialize)]
struct Profile {
    #[serde(default)]
    effort: String,
    adapter: String,
    model: String,
    endpoint: String,
    monitor: String,
    language: String,
}

fn build(p: Profile, key: Option<&str>) -> Option<Selection> {
    if let Some(kind) = brain::cli::Kind::parse(&p.adapter) {
        if key.is_some() || !p.endpoint.is_empty() {
            return None;
        }
        // Legacy max_steps is deliberately ignored when restoring a profile.
        let cli = brain::cli::Cli::new(kind, &p.model, &p.effort).ok()?;
        return Some(Selection {
            cli: Some(p.adapter.clone()),
            brain: Arc::new(cli),
            model: if p.model == "CLI default" {
                p.adapter
            } else {
                p.model
            },
            monitor: (!p.monitor.is_empty()).then_some(p.monitor),
            language: p.language,
        });
    }
    let url = url::Url::parse(&p.endpoint).ok()?;
    if !(url.scheme() == "https"
        || (url.scheme() == "http"
            && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))))
        || p.model.trim().is_empty()
        || !matches!(
            p.adapter.as_str(),
            "anthropic" | "openai-compat" | "ollama" | "deepseek-chat"
        )
    {
        return None;
    }
    let config = ProfileConfig {
        adapter: p.adapter,
        model: Some(p.model.clone()),
        endpoint: Some(p.endpoint),
        api_key_env: None,
        thinking: None,
        reasoning_effort: None,
    };
    Some(Selection {
        cli: None,
        brain: brain::build(&config, key).ok()?,
        model: p.model,
        monitor: (!p.monitor.is_empty()).then_some(p.monitor),
        language: p.language,
    })
}

// Both pointers borrow NUL-terminated strings for this call only.
#[unsafe(no_mangle)]
unsafe extern "C" fn dd_settings_apply(
    json: *const c_char,
    key: *const c_char,
    commit: bool,
) -> bool {
    let value = if json.is_null() {
        None
    } else {
        let Ok(profile) = serde_json::from_slice(unsafe { CStr::from_ptr(json) }.to_bytes()) else {
            return false;
        };
        let key = if key.is_null() {
            None
        } else {
            unsafe { CStr::from_ptr(key) }.to_str().ok()
        };
        let Some(value) = build(profile, key) else {
            return false;
        };
        Some(value)
    };
    if commit {
        *ACTIVE.lock().unwrap() = value;
        notice("");
        REDRAW.store(true, Release);
    }
    true
}
pub(crate) fn uses_cli() -> bool {
    ACTIVE
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|s| s.cli.is_some())
}
pub(crate) fn configured() -> bool {
    DEFAULT.load(Acquire) || ACTIVE.lock().unwrap().is_some()
}
pub(crate) fn hint() -> Option<String> {
    if !enabled() {
        return None;
    }
    if let Some(s) = ACTIVE.lock().unwrap().as_ref() {
        return Some(format!("Ask {}…", s.model));
    }
    (!DEFAULT.load(Acquire)).then(|| "Set up Brain in Settings".to_string())
}
// Never show raw model output, command text, provider errors or credentials.
pub(crate) fn error_hint(error: &crate::models::ModelError) -> &'static str {
    use crate::models::ModelError::*;
    match error {
        Config(_) | MissingEnv { .. } => "Check Brain settings",
        DeadlineExceeded => "Model timed out",
        Cancelled => "Request cancelled",
        Transport(reason) if reason == "CLI process failed" => "CLI exited with an error",
        Transport(reason) if reason == "CLI HTTP 429" => "CLI HTTP 429 · Too many requests",
        Transport(reason) if reason == "CLI rate limit" => "CLI rate limit reached",
        Transport(reason) if reason == "CLI usage limit" => "CLI usage limit reached",
        Transport(reason) if reason == "CLI connection failed" => "CLI connection failed",
        Transport(reason) if reason == "CLI model unavailable" => "Check the selected CLI model",
        Transport(_) => "Model connection failed",
        Unavailable(reason) => match reason.as_str() {
            "CLI login required" => "CLI login required",
            "Missing DeepSeek key" => "Missing DeepSeek key",
            _ => "Model unavailable · check settings",
        },
        Protocol(reason) => match reason.as_str() {
            "MCP correction limit" => "Repeated invalid MCP actions · check Diagnostics",
            "Invalid CLI reply" => "Invalid CLI reply",
            "Action ran · capture failed" => "Action ran · capture failed",
            "Target not found" => "Target not found",
            "Desktop action failed" => "Desktop action failed",
            "Repeated action blocked" => "Repeated action blocked",
            "Screen changed · try again" => "Screen changed · try again",
            "Desktop action rejected" => "Desktop action rejected",
            "Invalid desktop action" | "Malformed model event" => "Invalid action from model",
            _ => "Invalid model reply",
        },
    }
}

pub(crate) fn progress_question() -> &'static str {
    if ACTIVE
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|s| s.language == "pt")
    {
        "Não consegui confirmar o avanço. O que devo verificar ou mudar agora? Não inclua senhas nem códigos."
    } else {
        "I couldn't verify progress. What should I check or change next? Leave out passwords and codes."
    }
}

pub(crate) fn notice(s: &str) {
    feedback::show(feedback::Stage::Error, s);
}
pub(crate) fn answer(delta: &str) {
    feedback::answer(delta);
}

pub(crate) fn brain() -> Option<Arc<dyn Brain>> {
    ACTIVE.lock().unwrap().as_ref().map(|s| s.brain.clone())
}
pub(crate) fn begin(session: &str, generation: u64, text: &str) {
    if let Some(cli) = ACTIVE.lock().unwrap().as_ref().and_then(|s| s.cli.as_ref()) {
        history::begin(session, generation, cli, text);
    }
}
pub(crate) fn prepare(text: &mut String, request: &mut CaptureRequest) {
    if let Some(s) = ACTIVE.lock().unwrap().as_ref() {
        request.monitor_id = s.monitor.clone();
        match s.language.as_str() {
            "pt" => text.push_str("\nResponda em português."),
            "en" => text.push_str("\nRespond in English."),
            _ => {}
        }
    }
}

static SHOW: AtomicBool = AtomicBool::new(false);
static APP: AtomicBool = AtomicBool::new(false);
static QUIT: tokio::sync::Notify = tokio::sync::Notify::const_new();
pub fn start_app() {
    SHOW.store(true, Release);
    APP.store(true, Release);
}
pub(crate) fn take_show_request() -> bool {
    SHOW.swap(false, AcqRel)
}
pub fn is_app() -> bool {
    APP.load(Acquire)
}
pub async fn app_quit() {
    QUIT.notified().await;
}

#[unsafe(no_mangle)]
extern "C" fn dd_menu_action(tag: isize) {
    match tag {
        1 => show(),
        2 => show_history(),
        3 => QUIT.notify_one(),
        4 => SHOW.store(true, Release),
        _ => (),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn profile(endpoint: &str) -> Profile {
        Profile {
            effort: String::new(),
            endpoint: endpoint.into(),
            adapter: "openai-compat".into(),
            model: "test".into(),
            monitor: "1".into(),
            language: "pt".into(),
        }
    }
    #[test]
    fn custom_endpoint_rejects_plaintext_remote_or_embedded_credentials() {
        for value in [
            "http://example.org",
            "https://user:password@example.org",
            "https://example.org?key=value",
            "file:///tmp/socket",
        ] {
            assert!(build(profile(value), None).is_none());
        }
        assert!(build(profile("http://127.0.0.1:11434/v1"), None).is_some());
    }
    #[test]
    fn a_bad_profile_cannot_replace_the_current_model() {
        let ok=c"{\"adapter\":\"ollama\",\"model\":\"test\",\"language\":\"pt\",\"monitor\":\"1\",\"endpoint\":\"http://localhost:11434\"}";
        unsafe {
            assert!(dd_settings_apply(ok.as_ptr(), std::ptr::null(), true));
            assert!(!dd_settings_apply(c"{}".as_ptr(), std::ptr::null(), true));
        }
        let mut text = "test".to_string();
        let mut request = CaptureRequest::default();
        prepare(&mut text, &mut request);
        assert_eq!(request.monitor_id.as_deref(), Some("1"));
        assert!(text.ends_with("Responda em português."));
        assert!(brain().is_some());
        assert!(unsafe { dd_settings_apply(std::ptr::null(), std::ptr::null(), true) });
        assert!(brain().is_none());
    }
}
