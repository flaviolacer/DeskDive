//! Private MCP transport for a single bar task. The controller already owns
//! the desktop, so a second standalone MCP session would use the wrong
//! generation, approval state and observation. Bind calls to that owner instead.
use super::*;
use tokio::{
    net::UnixListener,
    sync::{mpsc, oneshot},
};

pub(super) struct Call {
    params: Value,
    pub reply: oneshot::Sender<Value>,
}
pub(super) struct Bridge {
    _dir: TempDir,
    task: tokio::task::JoinHandle<()>,
    pub calls: mpsc::Receiver<Call>,
    tools: Vec<Value>,
    rejected: usize,
    pub pending: Option<oneshot::Sender<Value>>,
    pub turn: Option<String>,
    pub revision: u64,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn catalog(actions: &[Value]) -> Vec<Value> {
    let mut tools = vec![];
    for (name, desc) in [
        (
            "desktop_act",
            "Perform exactly one action on the latest observation. Returns receipt and screen. Use focus_app with continue_task true.",
        ),
        (
            "overlay_annotate",
            "Draw one guide or clear annotations on the latest observation.",
        ),
        (
            "desktop_observe",
            "Refresh the current screen without interacting.",
        ),
        (
            "ask_user",
            "Ask for one missing detail in the bar. Never ask for passwords here.",
        ),
        (
            "wait_for_user",
            "Pause for manual input at a verified visible prompt. Never type secrets.",
        ),
    ] {
        let mut props = json!({"revision":{"type":"integer","description":"Revision from the latest observation. Never predict or reuse it."}});
        let mut required = vec!["revision"];
        match name {
            "desktop_act" | "overlay_annotate" => {
                for a in actions {
                    let key = a["name"].as_str().unwrap();
                    if matches!(
                        key,
                        "inspect" | "ask_user" | "wait_for_user" | "completed" | "failed"
                    ) {
                        continue;
                    }
                    if matches!(key, "box" | "circle" | "arrow" | "label" | "clear")
                        == (name == "overlay_annotate")
                    {
                        props[key] = a["parameters"].clone();
                        if key == "text" {
                            props[key]["properties"]["tab_after_match"] = json!({"type":"boolean","description":"For a single plain form field only. Request Tab if a fresh observation shows this new value in the same window. Never submit. Check receipts for actual actions."});
                        }
                        props[key]["description"] = a["description"].clone();
                    }
                }
            }
            "desktop_observe" => {}
            _ => {
                props["message"] = json!({"type":"string"});
                required.push("message");
            }
        }
        tools.push(json!({"name":name,"description":desc,"inputSchema":{"type":"object","properties":props,"required":required,"additionalProperties":false}}));
    }
    tools
}

// Serde ignores extra fields by default. Do not accept undeclared
// targets (such as a free-text query) or silently drop a second operation.
fn declared_fields(value: &Value, schema: &Value) -> bool {
    if schema["type"] != "object" {
        return true;
    }
    let Some(obj) = value.as_object() else {
        return false;
    };
    let required = schema["required"].as_array();
    required.is_none_or(|keys| {
        keys.iter()
            .all(|k| k.as_str().is_some_and(|key| obj.contains_key(key)))
    }) && obj.iter().all(|(key, child)| {
        schema["properties"]
            .get(key)
            .is_some_and(|s| declared_fields(child, s))
    })
}

fn decode(params: &Value, tools: &[Value]) -> Option<Decision> {
    let name = params["name"].as_str()?;
    let schema = &tools.iter().find(|t| t["name"] == name)?["inputSchema"];
    let mut args = params["arguments"].as_object()?.clone();
    args.remove("revision")?.as_u64()?;
    if name == "desktop_observe" {
        return args.is_empty().then(Decision::inspect);
    }
    if args.len() != 1 {
        return None;
    }
    let (key, value) = args.into_iter().next()?;
    schema["properties"].get(&key)?;
    if key == "message" {
        return Some(Decision {
            tool: name.into(),
            arguments: "{}".into(),
            text: value.as_str()?.into(),
        });
    }

    Some(Decision {
        tool: key,
        arguments: value.to_string(),
        text: String::new(),
    })
}

// Validate before acknowledging a proposal to the planner. A tool error
// here cannot have changed the desktop, so the same turn can safely correct
// its arguments. Execution failures and approval denials never enter this path.
fn validate(d: &Decision, tools: &[Value]) -> std::result::Result<(), &'static str> {
    if !matches!(d.tool.as_str(), "inspect" | "ask_user" | "wait_for_user") {
        let schema = tools
            .iter()
            .find_map(|t| t["inputSchema"]["properties"].get(&d.tool))
            .ok_or("invalid_operation")?;
        let args: Value = serde_json::from_str(&d.arguments).map_err(|_| "invalid_arguments")?;
        if !declared_fields(&args, schema)
            || args.get("tab_after_match").is_some_and(|v| !v.is_boolean())
        {
            return Err("invalid_fields");
        }
        if d.tool == "focus_app" {
            let focus: Focus = serde_json::from_value(args).map_err(|_| "invalid_focus")?;
            return schema["properties"]["app"]["enum"]
                .as_array()
                .filter(|names| names.iter().any(|n| n == &focus.app))
                .map(|_| ())
                .ok_or("unknown_app");
        }
    }
    match d.tool.as_str() {
        "ask_user" | "wait_for_user" => {
            if d.text.trim().is_empty() || d.text.chars().count() > 500 {
                return Err("invalid_message");
            }
        }
        _ => {
            let update = d.update().map_err(|e| match e {
                ModelError::Protocol(reason) if reason == "Invalid desktop action" => {
                    "out_of_range"
                }
                _ => "invalid_arguments",
            })?;
            use crate::control::{Action, Update};
            match update {
                Some(Update::Ready(Action::Key { chord }))
                    if chord.iter().any(|k| k.trim().is_empty()) =>
                {
                    return Err("empty_key");
                }
                Some(Update::Ready(Action::Text(t))) if t.is_empty() => return Err("empty_text"),
                _ => {}
            }
        }
    }
    Ok(())
}

fn hint(name: &str) -> &'static str {
    match name {
        "click" | "move" | "drag" | "scroll" => {
            "Use target.point with x and y normalized to [0,1] from the full image's top left. Drag requires from.point and to.point. Click requires button left/right/middle and count 1..255. Scroll requires integer delta."
        }
        "key" => "Supply chord as a nonempty array of nonempty key names.",
        "text" => "Supply text as an object containing a nonempty text string.",
        "wait" => "Supply ms as nonnegative integer milliseconds.",
        "focus_app" => "Use an exact app name from the published enum and a boolean continue_task.",
        "ask_user" | "wait_for_user" => {
            "Supply message as 1 to 500 characters. Never request secrets in the bar."
        }
        "circle" | "arrow" | "label" | "box" => {
            "Use normalized [0,1] points and positive sizes. Box bounds use integer desktop pixels."
        }
        _ => {
            "Use one listed tool with exactly one allowed operation and the current integer revision. desktop_observe takes only revision."
        }
    }
}

impl Bridge {
    pub(super) fn accept(&mut self, call: Call) -> Result<Option<Decision>> {
        let decision = decode(&call.params, &self.tools);
        let reason = if call.params["arguments"]["revision"].as_u64() != Some(self.revision) {
            "stale_or_missing_revision"
        } else if let Some(d) = &decision {
            match validate(d, &self.tools) {
                Ok(()) => {
                    self.rejected = 0;
                    self.pending = Some(call.reply);
                    return Ok(decision);
                }
                Err(code) => code,
            }
        } else {
            "invalid_operation"
        };
        crate::settings::feedback::working("Codex is correcting a rejected action…");
        self.rejected += 1;
        let name = decision.as_ref().map_or("unknown", |d| d.tool.as_str());
        diagnostics::rejection(name, reason, self.rejected);
        if self.rejected > 3 {
            return Err(ModelError::Protocol("MCP correction limit".into()));
        }
        let message = format!(
            "Rejected {name} ({reason}) before execution. No action taken. Correct only this call. {} Use revision {}. If uncertain request desktop_observe. Never replay previous actions.",
            hint(name),
            self.revision
        );
        call.reply
            .send(json!({"isError":true,"content":[{"type":"text","text":message}]}))
            .map_err(|_| unavailable())?;
        crate::settings::feedback::working("Correcting an invalid tool request…");
        Ok(None)
    }
}

async fn serve(listener: UnixListener, tools: Vec<Value>, tx: mpsc::Sender<Call>) -> Option<()> {
    let (socket, _) = listener.accept().await.ok()?;
    drop(listener);
    let (r, mut w) = socket.into_split();
    let mut reader = BufReader::new(r);
    let mut seen = std::collections::HashSet::new();
    loop {
        let mut line = vec![];
        let n = (&mut reader)
            .take(65537)
            .read_until(b'\n', &mut line)
            .await
            .ok()?;
        if n == 0 || n > 65536 {
            return None;
        }
        let v: Value = serde_json::from_slice(&line).ok()?;
        if v["jsonrpc"] != "2.0" {
            return None;
        }
        let Some(id) = v.get("id") else { continue };
        if !(id.is_string() || id.is_number()) {
            return None;
        }

        let result = match v["method"].as_str()? {
            "tools/list" => Ok(json!({"tools":tools})),
            "tools/call" => {
                if id.as_str().is_some_and(|s| s.len() > 128) || !seen.insert(id.clone()) {
                    diagnostics::rejection("unknown", "duplicate_request", 0);
                    Err(
                        json!({"code":-32602,"message":"Duplicate or invalid action. Supply exactly one operation."}),
                    )
                } else {
                    let (reply, rx) = oneshot::channel();
                    tx.send(Call {
                        params: v["params"].clone(),
                        reply,
                    })
                    .await
                    .ok()?;
                    Ok(rx.await.ok()?)
                }
            }
            method => {
                crate::mcp::dispatch(None, method, v.get("params").cloned().unwrap_or(json!({})))
                    .await
            }
        };
        let mut response = json!({"jsonrpc":"2.0","id":id});
        match result {
            Ok(r) => response["result"] = r,
            Err(e) => response["error"] = e,
        }
        crate::mcp::write_reply(&mut w, response).await.ok()?;
    }
}

impl Bridge {
    pub fn new(home: &Path, actions: &[Value]) -> Result<Self> {
        // Short path for sockaddr_un. Only the current user can reach the socket.
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .map_err(|_| unavailable())?;
        let path = dir.path().join("mcp");
        let listener = UnixListener::bind(&path).map_err(|_| unavailable())?;
        // macOS nc only relays stdio to this private socket. No TCP listener,
        // global config changes, shell interpolation or recursive DeskDive launch.
        // The only tools in this ephemeral server enqueue proposals. The
        // controller applies the same approval/recheck rules as bar input.
        let config = format!(
            r#"[mcp_servers.deskdive]
command = "/usr/bin/nc"
args = ["-U", "{}"]
required = true
default_tools_approval_mode = "approve"
tool_timeout_sec = 300
"#,
            path.display()
        );
        std::fs::write(home.join("config.toml"), config).map_err(|_| unavailable())?;
        let (tx, calls) = mpsc::channel(1);
        let tools = catalog(actions);
        let published = tools.clone();
        let task = tokio::spawn(async move {
            serve(listener, published, tx).await;
        });
        Ok(Self {
            _dir: dir,
            task,
            calls,
            tools,
            rejected: 0,
            pending: None,
            turn: None,
            revision: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn field_followup_is_boolean_and_cannot_inject_keys() {
        let tools = catalog(&tools::declarations_with_targets(false));
        for flag in [
            json!(true),
            json!(false),
            json!("Enter"),
            json!(["Cmd", "s"]),
        ] {
            let d=decode(&json!({"name":"desktop_act","arguments":{"revision":1,"text":{"text":"title","tab_after_match":flag}}}),&tools).unwrap();
            assert_eq!(validate(&d, &tools).is_ok(), flag.is_boolean());
        }
    }

    #[test]
    fn only_scoped_single_actions() {
        let tools = catalog(
            &tools::declarations_with_targets(false)
                .into_iter()
                .filter(|a| a["name"] == "key")
                .collect::<Vec<_>>(),
        );
        let call = |tool: &str, args: Value| decode(&json!({"name":tool,"arguments":args}), &tools);
        let key = json!({"chord":["Cmd","a"]});
        assert_eq!(
            call("desktop_act", json!({"revision":1,"key":key}))
                .unwrap()
                .tool,
            "key"
        );
        assert!(call("desktop_act", json!({"key":key})).is_none());
        assert!(call("desktop_act", json!({"revision":1,"key":key,"move":{}})).is_none());
        assert!(call("overlay_annotate", json!({"revision":1,"key":key})).is_none());
        assert!(call("session_resume", json!({"revision":1})).is_none());
        assert!(call("desktop_act", json!({"revision":1,"confirm":{}})).is_none());
    }

    #[tokio::test]
    #[ignore = "Local Codex login and synthetic pixels only"]
    async fn native_mcp_image() {
        let cli = Cli::new(Kind::Codex, "CLI default", "low").unwrap();
        let mut p = Planner::new(&cli).unwrap();
        assert!(p.attach(&cli, &[]).unwrap());
        let q = "Test deskdive MCP. First call desktop_observe with revision 1. Then report the dominant color of the tool result image as a single English word in text, tool done. If no image is visible, reply missing. Do not use other tools.";
        let d = p.decide(&cli, q, None).await.unwrap();
        assert_eq!(d.tool, "inspect", "{}", d.text);
        let screen = media::jpeg(
            std::sync::Arc::new(image::RgbaImage::from_pixel(
                1440,
                930,
                image::Rgba([255, 0, 0, 255]),
            )),
            1440,
        )
        .await
        .unwrap();
        let response = p
            .decide(&cli, "Current screen", Some(screen))
            .await
            .unwrap();
        assert_eq!(response.text.trim().to_lowercase(), "red");
    }
    #[tokio::test]
    #[ignore = "Local Codex login and synthetic MCP observation"]
    async fn live_native_mcp() {
        let cli = Cli::new(Kind::Codex, "CLI default", "low").unwrap();
        let mut p = Planner::new(&cli).unwrap();
        assert!(p.attach(&cli, &[]).unwrap());
        let q = "Test the deskdive MCP. First call desktop_observe with revision 1, then report the code from the result as your entire text with tool done. Do not use other tools.";
        let d = p.decide(&cli, q, None).await.unwrap();
        assert_eq!(d.tool, "inspect", "{}", d.text);
        let code = uuid::Uuid::new_v4().to_string();
        let response = p.decide(&cli, &format!("code {code}"), None).await.unwrap();
        assert_eq!(response.text, code);
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;
    fn call(args: Value) -> (Call, oneshot::Receiver<Value>) {
        let (reply, rx) = oneshot::channel();
        (
            Call {
                params: json!({"name":"desktop_act","arguments":args}),
                reply,
            },
            rx,
        )
    }

    #[tokio::test]
    async fn malformed_and_stale_calls_can_be_corrected_without_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let mut b = Bridge::new(dir.path(), &tools::declarations_with_targets(false)).unwrap();
        b.revision = 7;
        let click = |x: f64| json!({"target":{"point":{"x":x,"y":0.4}},"button":"left","count":1});
        for args in [
            json!({"revision":6,"click":click(0.4)}),
            json!({"revision":7,"click":click(300.0)}),
            json!({"revision":7,"click":{"target":{"query":"private-value"},"button":"left","count":1}}),
        ] {
            let (request, rx) = call(args);
            assert!(b.accept(request).unwrap().is_none());
            let result = rx.await.unwrap();
            assert_eq!(result["isError"], true);
            assert!(!result.to_string().contains("private-value"));
            assert!(result.to_string().contains("revision 7"));
            assert!(b.pending.is_none());
        }
        let (request, _rx) = call(json!({"revision":7,"click":click(0.4)}));
        let corrected = b.accept(request).unwrap().unwrap();
        assert_eq!(corrected.tool, "click");
        assert!(corrected.update().unwrap().is_some());
        assert_eq!(b.rejected, 0);
        assert_eq!(b.revision, 7);
    }

    #[tokio::test]
    async fn repeated_invalid_calls_stop_before_any_action() {
        let dir = tempfile::tempdir().unwrap();
        let mut b = Bridge::new(dir.path(), &tools::declarations_with_targets(false)).unwrap();
        b.revision = 3;
        for i in 1..=4 {
            let (request, _rx) = call(json!({"revision":3,"key":{"chord":[]}}));
            let result = b.accept(request);
            if i == 4 {
                assert!(matches!(result,Err(ModelError::Protocol(s)) if s=="MCP correction limit"));
            } else {
                assert!(result.unwrap().is_none());
            }
            assert!(b.pending.is_none());
        }
    }

    #[tokio::test]
    #[ignore = "Local Codex login and mock receipt. No desktop connected."]
    async fn codex_corrects_mcp_call_in_one_turn() {
        let cli = Cli::new(Kind::Codex, "CLI default", "low").unwrap();
        let mut p = Planner::new(&cli).unwrap();
        assert!(
            p.attach(&cli, &tools::declarations_with_targets(false))
                .unwrap()
        );
        let prompt = "Protocol integration test with a fake desktop. Intentionally test the rejection path. First call desktop_observe using revision 0, an intentionally stale revision. On the tool error correct it with the current revision. Report only the returned code as text with tool done. No other tools.";
        let d = p.decide(&cli, prompt, None).await.unwrap();
        assert_eq!(d.tool, "inspect");
        let Planner::Live(s) = &p else { panic!() };
        let turn = s.bridge.as_ref().unwrap().turn.clone();
        let code = uuid::Uuid::new_v4().to_string();
        let response = p.decide(&cli, &format!("code {code}"), None).await.unwrap();
        assert_eq!(response.text, code);
        let Planner::Live(s) = &p else { panic!() };
        assert_eq!(turn, s.bridge.as_ref().unwrap().turn);
    }

    #[tokio::test]
    async fn receipt_precedes_next_call_and_duplicates_never_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let mut bridge = Bridge::new(dir.path(), &[]).unwrap();
        let socket = tokio::net::UnixStream::connect(bridge._dir.path().join("mcp"))
            .await
            .unwrap();
        let (r, mut w) = socket.into_split();
        let mut lines = BufReader::new(r).lines();
        let line = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_observe","arguments":{"revision":1}}}"#;
        w.write_all(format!("{line}\n{line}\n").as_bytes())
            .await
            .unwrap();
        let call = bridge.calls.recv().await.unwrap();
        bridge.revision = 1;
        assert_eq!(bridge.accept(call).unwrap().unwrap().tool, "inspect");
        bridge
            .pending
            .take()
            .unwrap()
            .send(json!({"content":[{"type":"text","text":"observed"}]}))
            .unwrap();
        assert!(
            lines
                .next_line()
                .await
                .unwrap()
                .unwrap()
                .contains("observed")
        );
        assert!(lines.next_line().await.unwrap().unwrap().contains("-32602"));
        assert!(bridge.calls.try_recv().is_err());
        drop(bridge);
        assert!(lines.next_line().await.unwrap().is_none());
    }
}
