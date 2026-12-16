//! Private MCP transport for a single bar task. The controller already owns
//! the desktop, so a second standalone MCP session would use the wrong
//! generation, approval state and observation. Bind calls to that owner instead.
use super::*;
use tokio::{
    net::UnixListener,
    sync::{mpsc, oneshot},
};

pub(super) struct Call {
    pub revision: u64,
    pub decision: Decision,
    pub reply: oneshot::Sender<Value>,
}
pub(super) struct Bridge {
    _dir: TempDir,
    task: tokio::task::JoinHandle<()>,
    pub calls: mpsc::Receiver<Call>,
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
    if !value.is_object() {
        return None;
    }
    Some(Decision {
        tool: key,
        arguments: value.to_string(),
        text: String::new(),
    })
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
                if seen.len() >= 128 || !seen.insert(id.clone()) {
                    Err(
                        json!({"code":-32602,"message":"Duplicate or invalid action. Supply exactly one operation."}),
                    )
                } else if let Some(decision) = decode(&v["params"], &tools) {
                    let (reply, rx) = oneshot::channel();
                    tx.send(Call {
                        revision: v["params"]["arguments"]["revision"].as_u64()?,
                        decision,
                        reply,
                    })
                    .await
                    .ok()?;
                    Ok(rx.await.ok()?)
                } else {
                    Err(
                        json!({"code":-32602,"message":"Supply exactly one allowed operation and revision."}),
                    )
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
        let task = tokio::spawn(async move {
            serve(listener, tools, tx).await;
        });
        Ok(Self {
            _dir: dir,
            task,
            calls,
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
        assert_eq!(call.revision, 1);
        assert_eq!(call.decision.tool, "inspect");
        call.reply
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
