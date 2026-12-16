//! Per-process error summaries and opt-in detailed diagnostics. Never retain prompts, action arguments,
//! screenshots, raw stderr or arbitrary provider-controlled strings.
use super::*;
use std::{
    collections::VecDeque,
    ffi::CString,
    sync::Mutex,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Default)]
struct Log {
    enabled: bool,
    seq: u64,
    entries: VecDeque<Entry>,
}
struct Entry {
    id: u64,
    start: Instant,
    data: Value,
}
static LOG: Mutex<Log> = Mutex::new(Log {
    enabled: false,
    seq: 0,
    entries: VecDeque::new(),
});
tokio::task_local! {static CALL:u64;}

fn update(f: impl FnOnce(&mut Value)) {
    let _ = CALL.try_with(|id| {
        if let Ok(mut log) = LOG.lock()
            && let Some(entry) = log.entries.iter_mut().find(|r| r.id == *id)
        {
            f(&mut entry.data);
        }
    });
}
pub(super) fn active() -> bool {
    CALL.try_with(|_| ()).is_ok()
}

pub(super) fn codex_call() -> bool {
    let mut codex = false;
    update(|d| codex = d["cli"] == "codex");
    codex
}
fn action(name: &str) -> &str {
    match name {
        "focus_app" | "click" | "move" | "drag" | "scroll" | "key" | "text" | "inspect"
        | "wait" | "circle" | "box" | "arrow" | "label" | "clear" | "ask_user"
        | "wait_for_user" | "completed" | "done" | "failed" | "reject" | "clarify" | "continue"
        | "answered" | "fulfilled" | "blocked" | "visible" | "guide" | "clarification" => name,
        _ => "unknown",
    }
}
fn model_name(s: &str) -> &str {
    if !s.is_empty()
        && s.len() <= 96
        && !s.starts_with("sk-")
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._:/".contains(&c))
    {
        s
    } else {
        "CLI default"
    }
}
pub(super) fn model(s: &str) {
    update(|d| d["model"] = json!(model_name(s)));
}
pub(super) fn usage(total: Option<u64>, cached: Option<u64>, output: Option<u64>) {
    update(|d| {
        d["tokens"] = json!(total);
        d["cached"] = json!(cached);
        d["output"] = json!(output);
    })
}
pub(super) fn claude(v: &Value) {
    if let Some(s) = v["model"].as_str() {
        model(s)
    }
    if let Some(s) = v["modelUsage"].as_object().and_then(|o| o.keys().next()) {
        model(s)
    }
    let u = &v["usage"];
    if let Some(input) = u["input_tokens"].as_u64() {
        let cached = u["cache_read_input_tokens"].as_u64();
        let output = u["output_tokens"].as_u64();
        let total = [
            input,
            cached.unwrap_or_default(),
            output.unwrap_or_default(),
            u["cache_creation_input_tokens"]
                .as_u64()
                .unwrap_or_default(),
        ]
        .into_iter()
        .fold(0u64, u64::saturating_add);
        usage(Some(total), cached, output)
    }
}
pub(super) fn limits(v: &Value) {
    update(|d| {
        for key in ["primary", "secondary"] {
            if let Some(n) = v[key]["usedPercent"].as_u64() {
                d[key] = json!({"percent":n,"minutes":v[key]["windowDurationMins"].as_u64(),"reset":v[key]["resetsAt"].as_u64()});
            }
        }
        if v["spendControlReached"] == true {
            d["spendControlReached"] = json!(true);
        }
        if let Some(s) = v["rateLimitReachedType"].as_str() {
            d["limitType"] = json!(safe_message(s));
        }
    })
}

// Keep only known provider vocabulary. Regex replacement of bearer tokens
// alone would still leak user input echoed in arbitrary error messages.
fn safe_message(raw: &str) -> String {
    let mut result = Vec::new();
    let mut hidden = false;
    for word in raw.split_whitespace().take(160) {
        let w = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '%' && c != '_');
        let lower = w.to_ascii_lowercase();
        const TERMS:&str = "error warning you you've have hit your the a an is has been not available for on this please
plan upgrade to continue or and with at in of per try again later reset resets retry after
retry-after seconds minutes hours minute hour week day am pm utc today tomorrow usage limit
limits rate quota reached exceeded exhausted insufficient credits workspace owner member tokens
requests too many capacity model overloaded high demand temporary temporarily unavailable
connection failed timeout context window maximum length input output invalid request
unauthorized forbidden authentication required server internal status http api codex chatgpt
weekly monthly daily billing budget spending balance unexpected stream disconnected before
response completed 400 401 403 408 413 429 500 502 503 504 usagelimitexceeded
sessionbudgetexceeded contextwindowexceeded serveroverloaded httpconnectionfailed
responsestreamconnectionfailed internalservererror badrequest ratelimitexceeded
rate_limit_reached rate_limit_exceeded usage_limit_reached insufficient_quota
workspace_owner_credits_depleted workspace_member_credits_depleted
workspace_owner_usage_limit_reached workspace_member_usage_limit_reached missing_credential
overloaded_error rate_limit_error api_error invalid_request_error authentication_error
permission_error model_not_found responsetoomanyfailedattempts responsestreamdisconnected
activeturnnotsteerable sandboxerror threadrollbackfailed other retrying request failed code
returned";
        let known = TERMS.split_ascii_whitespace().any(|term| term == lower);
        if known {
            result.push(w);
            hidden = false
        } else if !hidden {
            result.push("[…]");
            hidden = true
        }
    }
    result.join(" ")
}
pub(super) fn error(raw: &str) {
    update(|d| {
        let safe = safe_message(raw);
        if !safe.is_empty() && safe != "[…]" {
            d["detail"] = json!(safe)
        }
    })
}
pub(super) fn provider_error(e: &Value) {
    let info = &e["codexErrorInfo"];
    update(|d| {
        if let Some(code) = info
            .as_str()
            .or_else(|| info.as_object()?.keys().next().map(String::as_str))
            .or_else(|| e["code"].as_str())
        {
            d["code"] = json!(safe_message(code));
            if let Some(n) = info[code]["httpStatusCode"].as_u64() {
                d["http"] = json!(n);
            }
        }
        if let Some(n) = e["code"].as_i64() {
            d["rpc"] = json!(n)
        }
        if let Some(s) = e["additionalDetails"].as_str() {
            d["extra"] = json!(safe_message(s));
        }
    });
    if let Some(s) = e["message"].as_str() {
        error(s)
    }
}

// Error-only records deliberately use static labels and allowlisted action
// names. Do not enable verbose capture or retain raw model/provider output.
impl Log {
    fn summary(&mut self, mut data: Value) {
        self.seq += 1;
        if self.entries.len() >= 100 {
            self.entries.pop_front();
        }
        data["id"] = json!(self.seq);
        data["at"] = json!(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
        );
        self.entries.push_back(Entry {
            id: self.seq,
            start: Instant::now(),
            data,
        });
    }
}
pub(super) fn rejection(name: &str, code: &'static str, attempt: usize) {
    let action = action(name);
    if let Ok(mut log) = LOG.lock() {
        log.summary(json!({"stage":"MCP validation","cli":"codex","action":action,"code":code,"attempt":attempt,"status":"Rejected before execution"}));
    }
    if env::var_os("DESKDIVE_CLI_METRICS").is_some() {
        eprintln!("dd-metric rejected action={action} code={code} attempt={attempt}");
    }
}

struct Call(u64);
impl Drop for Call {
    fn drop(&mut self) {
        if let Ok(mut log) = LOG.lock()
            && let Some(e) = log.entries.iter_mut().find(|r| r.id == self.0)
        {
            e.data["ms"] = json!(e.start.elapsed().as_millis());
            if e.data["status"] == "running" {
                e.data["status"] = json!("interrupted")
            }
            if env::var_os("DESKDIVE_CLI_METRICS").is_some() {
                eprintln!("dd-metric diagnostic {}", e.data);
            }
        }
    }
}
pub(super) async fn trace(
    cli: &Cli,
    stage: &'static str,
    proposal: Option<&str>,
    f: impl Future<Output = Result<Decision>>,
) -> Result<Decision> {
    let id=LOG.lock().ok().filter(|l|l.enabled).map(|mut log|{
        log.seq+=1;
        let id=log.seq;
        if log.entries.len()>=100 {log.entries.pop_front();}
        let mut data=json!({"id":id,"at":SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),"stage":stage,"cli":cli.kind.name(),"model":model_name(&cli.model),"status":"running"});
        data["attempt"]=json!(retry::attempt_number());
        if let Some(name)=proposal{data["proposal"]=json!(action(name))}
        log.entries.push_back(Entry{id,start:Instant::now(),data});
        id
    });
    let Some(id) = id else {
        let result = f.await;
        if let Err(e) = &result
            && let Ok(mut log) = LOG.lock()
        {
            log.summary(json!({"stage":stage,"cli":cli.kind.name(),"status":crate::settings::error_hint(e),"attempt":retry::attempt_number()}));
        }
        return result;
    };
    let _guard = Call(id);
    CALL.scope(id, async {
        let result = f.await;
        update(|d| match &result {
            Ok(v) => {
                d["action"] = json!(action(&v.tool));
                d["status"] = json!("ok");
            }
            Err(err) => d["status"] = json!(crate::settings::error_hint(err)),
        });
        result
    })
    .await
}

#[unsafe(no_mangle)]
extern "C" fn dd_diagnostics(mode: i32) -> *mut c_char {
    let Ok(mut log) = LOG.lock() else {
        return std::ptr::null_mut();
    };
    match mode {
        1 => log.enabled = true,
        0 => {
            log.enabled = false;
            log.entries.clear()
        }
        2 => log.entries.clear(),
        _ => {}
    }
    let data = json!({"enabled":log.enabled,"rows":log.entries.iter().rev().map(|e|&e.data).collect::<Vec<_>>()});
    CString::new(data.to_string()).unwrap().into_raw()
}

// JSON mode reports usage separately from the response. Only inspect the
// envelope, never record assistant output or tool arguments.
pub(super) fn exec_result(bytes: &[u8], ok: bool) -> Option<Result<String>> {
    let mut answer = None;
    let mut failure = None;
    for line in bytes.split(|b| *b == b'\n') {
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        match v["type"].as_str() {
            Some("item.completed") if v["item"]["type"] == "agent_message" => {
                answer = v["item"]["text"].as_str().map(str::to_owned)
            }
            Some("turn.completed") => {
                let u = &v["usage"];
                let output = u["output_tokens"].as_u64();
                usage(
                    u["input_tokens"]
                        .as_u64()
                        .map(|i| i.saturating_add(output.unwrap_or_default())),
                    u["cached_input_tokens"].as_u64(),
                    output,
                )
            }
            Some("error" | "turn.failed") => {
                let e = if v["error"].is_object() {
                    &v["error"]
                } else {
                    &v
                };
                provider_error(e);
                if let Some(msg) = e["message"].as_str() {
                    failure = Some(retry::provider_failure(e, msg))
                }
            }
            _ => {}
        }
    }
    if ok { answer.map(Ok) } else { failure.map(Err) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn automatic_errors_are_bounded_and_redacted() {
        let mut log = Log::default();
        assert!(!log.enabled);
        for _ in 0..105 {
            let err = ModelError::Transport("private-input".into());
            log.summary(json!({"action":action("private-input"),"status":crate::settings::error_hint(&err)}));
        }
        assert_eq!(log.entries.len(), 100);
        assert_eq!(log.entries.front().unwrap().id, 6);
        assert!(
            log.entries
                .iter()
                .all(|row| !row.data.to_string().contains("private-input"))
        );
    }

    #[test]
    fn distinguishes_retries_from_quota() {
        let msg = "exceeded retry limit, last status: 429 Too Many Requests";
        let wire = json!({"type":"turn.failed","error":{"message":msg}}).to_string();
        let err = exec_result(wire.as_bytes(), false).unwrap().unwrap_err();
        assert_eq!(
            crate::settings::error_hint(&err),
            "CLI HTTP 429 · Too many requests"
        );
        assert_eq!(
            safe_message("responseTooManyFailedAttempts"),
            "responseTooManyFailedAttempts"
        );
    }
    #[test]
    fn keep_provider_codes_without_echoing_input() {
        let text = safe_message(
            "ERROR 429 Too Many Requests: usage_limit_reached ssh name@10.1.2.3 sk-secret /Users/example Authorization: Bearer xyz",
        );
        assert_eq!(text, "ERROR 429 Too Many Requests usage_limit_reached […]");
        assert_eq!(action("secret"), "unknown");
    }
}
