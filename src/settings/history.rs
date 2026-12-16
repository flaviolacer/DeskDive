//! One HUD per process. Only explicitly selected CLI bar turns enter this store.
//! The transcript for a new CLI invocation is independent of the recall list.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    ffi::{CStr, CString, c_char},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    provider: String,
    command: String,
    answer: String,
    status: String,
}
#[derive(Serialize, Deserialize)]
#[serde(default)]
struct Archive {
    limit: usize,
    memory: bool,
    persist: bool,
    entries: VecDeque<Entry>,
}
impl Default for Archive {
    fn default() -> Self {
        Self {
            limit: 100,
            memory: true,
            persist: false,
            entries: VecDeque::new(),
        }
    }
}
#[derive(Default)]
struct Store {
    archive: Archive,
    recent: VecDeque<Value>,
    last: Option<Instant>,
    pending: Option<Turn>,
    path: Option<PathBuf>,
    error: bool,
}
struct Turn {
    session: String,
    generation: u64,
    entry: Entry,
    steps: Vec<Value>,
    view: Value,
}
static STORE: LazyLock<Mutex<Store>> = LazyLock::new(|| Mutex::new(Store::default()));
static REUSE: Mutex<Option<String>> = Mutex::new(None);
const IDLE: Duration = Duration::from_secs(15 * 60);

pub(crate) fn sensitive(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "password",
        "passphrase",
        "senha",
        "secret",
        "api_key",
        "api key",
        "apikey",
        "token",
        "bearer ",
        "private key",
        "sk-",
        "ghp_",
        "github_pat_",
        "access_key",
    ]
    .iter()
    .any(|s| lower.contains(s))
        || text.split_whitespace().any(|s| {
            (s.contains("://") && (s.contains('@') || s.contains('?')))
                || s.len() >= 28
                    && s.chars().any(|c| c.is_ascii_digit())
                    && s.chars().any(|c| c.is_ascii_alphabetic())
        })
}
impl Store {
    fn load(path: PathBuf) -> Self {
        let mut store = Self {
            path: Some(path.clone()),
            ..Default::default()
        };
        if !path.exists() {
            return store;
        }
        let archive = std::fs::symlink_metadata(&path)
            .ok()
            .filter(|m| m.is_file() && m.len() <= 4_000_000)
            .and_then(|_| std::fs::read(path).ok())
            .and_then(|data| serde_json::from_slice::<Archive>(&data).ok());
        if let Some(mut archive) = archive {
            archive.limit = archive.limit.min(100);
            archive
                .entries
                .truncate(if archive.persist { archive.limit } else { 0 });
            store.archive = archive;
        } else {
            store.error = true;
            store.archive.limit = 0;
            store.archive.memory = false;
        }
        store
    }
    fn write(&self, path: &Path) -> std::io::Result<()> {
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        let a = &self.archive;
        let entries = a
            .entries
            .iter()
            .filter(|e| a.persist && !sensitive(&e.command) && !sensitive(&e.answer))
            .collect::<Vec<_>>();
        serde_json::to_writer(
            &mut file,
            &json!({"limit":a.limit,"memory":a.memory,"persist":a.persist,"entries":entries}),
        )?;
        file.persist(path)?;
        Ok(())
    }
    fn save(&mut self) {
        if let Some(path) = &self.path {
            self.error = self.write(path).is_err();
        }
    }
    fn reset(&mut self) {
        self.last = None;
        self.recent.clear();
        self.pending = None;
    }
    fn expire(&mut self, now: Instant) {
        if self.last.is_some_and(|t| now.duration_since(t) >= IDLE) {
            self.reset();
        }
    }
    fn finish(&mut self, status: &str, now: Instant) {
        let Some(mut turn) = self.pending.take() else {
            return;
        };
        let e = &mut turn.entry;
        e.status = status.into();
        if e.command.len() > 8192
            || e.answer.len() > 16384
            || sensitive(&e.command)
            || sensitive(&e.answer)
        {
            self.reset();
            return;
        }
        if self.archive.memory && status == "Answered" {
            self.recent.push_back(json!({
                "provider":e.provider,
                "user":e.command.chars().take(1600).collect::<String>(),
                "assistant":e.answer.chars().take(2000).collect::<String>(),
                "actions":turn.steps,
                "lastView":turn.view
            }));
            if self.recent.len() > 10 {
                self.recent.pop_front();
            }
            self.last = Some(now);
        }
        if self.archive.limit > 0 {
            self.archive.entries.push_front(turn.entry);
            self.archive.entries.truncate(self.archive.limit);
            if self.archive.persist {
                self.save();
            }
        }
    }
}

pub(crate) fn restore() {
    if let Some(home) = std::env::home_dir() {
        *STORE.lock().unwrap() = Store::load(home.join(".config/deskdive/history.json"));
    }
}
pub(crate) fn begin(session: &str, generation: u64, provider: &str, command: &str) {
    let mut s = STORE.lock().unwrap();
    s.expire(Instant::now());
    if !s.archive.memory && s.archive.limit == 0 {
        return;
    }
    s.pending = Some(Turn {
        session: session.into(),
        generation,
        entry: Entry {
            provider: provider.into(),
            command: command.into(),
            answer: String::new(),
            status: String::new(),
        },
        steps: vec![],
        view: Value::Null,
    });
}
fn matches(t: &Turn, ctx: &crate::models::Ctx) -> bool {
    t.session == ctx.session_id && t.generation == ctx.generation_id
}
pub(crate) fn context(ctx: &crate::models::Ctx) -> Value {
    let mut s = STORE.lock().unwrap();
    if s.pending.as_ref().is_some_and(|t| matches(t, ctx)) && s.archive.memory {
        return json!(s.recent);
    }
    if s.pending.is_none() {
        s.expire(Instant::now());
    }
    json!([])
}
pub(crate) fn observe(ctx: &crate::models::Ctx, view: Value) {
    if let Some(t) = STORE
        .lock()
        .unwrap()
        .pending
        .as_mut()
        .filter(|t| matches(t, ctx))
    {
        t.view = view;
    }
}
pub(crate) fn receipt(ctx: &crate::models::Ctx, tool: &str, status: &str) {
    if let Some(t) = STORE
        .lock()
        .unwrap()
        .pending
        .as_mut()
        .filter(|t| matches(t, ctx))
    {
        t.steps
            .push(json!({"tool":tool,"status":status,"view":t.view}));
    }
}
pub(crate) fn answer(text: &str) {
    if let Some(t) = &mut STORE.lock().unwrap().pending {
        t.entry.answer.push_str(text);
    }
}
pub(crate) fn finish(status: &str) {
    STORE.lock().unwrap().finish(status, Instant::now());
}
pub(crate) fn command(index: usize) -> Option<String> {
    STORE
        .lock()
        .unwrap()
        .archive
        .entries
        .get(index)
        .map(|e| e.command.clone())
}
pub(crate) fn take_reuse() -> Option<String> {
    REUSE.lock().unwrap().take()
}
#[unsafe(no_mangle)]
extern "C" fn dd_history_json() -> *mut c_char {
    let mut s = STORE.lock().unwrap();
    s.expire(Instant::now());
    let a = &s.archive;
    CString::new(json!({"entries":a.entries,"limit":a.limit,"memory":a.memory,"persist":a.persist,"error":s.error,"count":s.recent.len()}).to_string()).unwrap().into_raw()
}
#[unsafe(no_mangle)]
unsafe extern "C" fn dd_history_free(value: *mut c_char) {
    if !value.is_null() {
        drop(unsafe { CString::from_raw(value) });
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn dd_history_reuse(value: *const c_char) {
    if !value.is_null() {
        *REUSE.lock().unwrap() = Some(
            unsafe { CStr::from_ptr(value) }
                .to_string_lossy()
                .into_owned(),
        );
    }
}
#[unsafe(no_mangle)]
extern "C" fn dd_history_config(
    limit: usize,
    memory: bool,
    persist: bool,
    clear: bool,
    reset: bool,
) {
    let mut s = STORE.lock().unwrap();
    if clear || reset || !memory {
        s.reset();
        super::notice("");
    }
    if clear {
        s.archive.entries.clear();
    }
    s.archive.limit = limit.min(100);
    let limit = s.archive.limit;
    s.archive.entries.truncate(limit);
    s.archive.memory = memory;
    s.archive.persist = persist && limit > 0;
    s.save();
    super::REDRAW.store(true, std::sync::atomic::Ordering::Release);
}

#[cfg(test)]
pub(crate) fn reset_test_context() {
    // Tests use only the default in-memory store, never the user's profile.
    assert!(STORE.lock().unwrap().path.is_none());
    dd_history_config(100, true, false, false, true);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn turn(s: &mut Store, command: &str, status: &str, time: Instant) {
        s.pending = Some(Turn {
            session: "local".into(),
            generation: 2,
            entry: Entry {
                provider: "test".into(),
                command: command.into(),
                answer: "Qual janela?".into(),
                status: String::new(),
            },
            steps: vec![json!({"tool":"focus_app","status":"confirmed"})],
            view: json!({"window":"43","app":"Notes","monitor":"1"}),
        });
        s.finish(status, time);
    }
    #[test]
    fn memory_expires_separately_from_recall() {
        let mut s = Store::default();
        let now = Instant::now();
        for i in 0..110 {
            turn(&mut s, &i.to_string(), "Answered", now);
        }
        assert_eq!(s.archive.entries.len(), 100);
        assert_eq!(s.archive.entries[0].command, "109");
        assert_eq!(s.recent.len(), 10);
        assert_eq!(s.recent[0]["user"], "100");
        assert_eq!(s.recent[9]["actions"][0]["status"], "confirmed");
        assert_eq!(s.recent[9]["lastView"]["monitor"], "1");
        turn(&mut s, "cancel", "Interrupted", now);
        assert_eq!(s.recent[9]["user"], "109");
        s.expire(now + IDLE - Duration::from_secs(1));
        assert_eq!(s.recent.len(), 10);
        s.expire(now + IDLE);
        assert!(s.recent.is_empty());
        assert_eq!(s.archive.entries.len(), 100);
    }
    #[test]
    fn disk_requires_opt_in_and_never_restores_model_context() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/history.json");
        let mut s = Store::load(path.clone());
        turn(&mut s, "Olá", "Answered", Instant::now());
        assert!(!path.exists());
        s.archive.persist = true;
        s.save();
        assert!(!s.error);
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
        let mut saved = Store::load(path.clone());
        assert!(saved.recent.is_empty());
        assert_eq!(saved.archive.entries[0].command, "Olá");
        let data = std::fs::read_to_string(&path).unwrap();
        assert!(!data.contains("focus_app") && !data.contains("monitor"));
        saved.archive.persist = false;
        saved.save();
        assert!(!std::fs::read_to_string(path).unwrap().contains("Olá"));
    }
    #[test]
    fn filters_sensitive_entries_and_respects_switches() {
        let mut s = Store::default();
        let now = Instant::now();
        for text in [
            "minha senha é exemplo",
            "Bearer EXAMPLE",
            "token=test",
            "https://user:pass@example.org",
        ] {
            turn(&mut s, text, "Answered", now);
        }
        assert!(s.archive.entries.is_empty() && s.recent.is_empty());
        s.archive.limit = 0;
        turn(&mut s, "número 4", "Answered", now);
        assert_eq!(s.recent.len(), 1);
        assert!(s.archive.entries.is_empty());
        s.reset();
        s.archive.memory = false;
        s.archive.limit = 10;
        turn(&mut s, "número 5", "Answered", now);
        assert!(s.recent.is_empty());
        assert_eq!(s.archive.entries.len(), 1);
    }
}
