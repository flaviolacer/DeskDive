//! A task owns the planner and drops it on cancellation, error or completion.
//! Backoff keeps this session alive and retries only an unfinished inference.
use super::*;
mod bridge;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};

pub(super) enum Planner {
    Once,
    Live(Box<Session>),
}
pub(super) struct Session {
    stream: Option<Stream>,
    dir: TempDir,
    home: TempDir,
    id: Option<String>,
    turns: usize,
    context_tokens: u64,
    bridge: Option<bridge::Bridge>,
    model: Option<String>,
}
impl Planner {
    pub(super) fn new(cli: &Cli) -> Result<Self> {
        let home = tempfile::tempdir().map_err(|_| unavailable())?;
        if cli.kind == Kind::Codex {
            // The app server has no --ignore-user-config. Keep user MCP servers,
            // hooks, plugins and transcripts outside this isolated instance.
            let auth = env::var_os("CODEX_HOME")
                .map(PathBuf::from)
                .or_else(|| env::home_dir().map(|d| d.join(".codex")))
                .map(|d| d.join("auth.json"));
            let Some(auth) = auth.filter(|p| p.is_absolute() && p.is_file()) else {
                // Preserve login methods that cannot be isolated this way.
                return Ok(Self::Once);
            };
            std::os::unix::fs::symlink(auth, home.path().join("auth.json"))
                .map_err(|_| unavailable())?;
        }
        Ok(Self::Live(Box::new(Session {
            stream: None,
            dir: tempfile::tempdir().map_err(|_| unavailable())?,
            home,
            id: None,
            turns: 0,
            context_tokens: 0,
            bridge: None,
            model: None,
        })))
    }
    pub(super) fn attach(&mut self, cli: &Cli, actions: &[Value]) -> Result<bool> {
        if let Self::Live(s) = self
            && cli.kind == Kind::Codex
        {
            s.bridge = Some(bridge::Bridge::new(s.home.path(), actions)?);
            return Ok(true);
        }
        Ok(false)
    }
    pub(super) fn conserve(&self) -> bool {
        matches!(self,Self::Live(s) if s.context_tokens>=120_000)
    }
    pub(super) fn started(&self) -> bool {
        matches!(self,Self::Live(s) if s.turns>0)
    }
    pub(super) async fn decide(
        &mut self,
        cli: &Cli,
        prompt: &str,
        screen: Option<String>,
    ) -> Result<Decision> {
        let Self::Live(s) = self else {
            return cli.decide(prompt, screen).await;
        };
        let mut cmd = cli.command(s.dir.path());
        let start = std::time::Instant::now();
        let decision = match cli.kind {
            Kind::Dsh => {
                // headless is one process per turn. Keep only the task's private store.
                cmd.env("DSH_HOME", s.home.path());
                cli.dsh_command(s.dir.path(), &mut cmd)?;
                cmd.arg("--json");
                if let Some(id) = &s.id {
                    cmd.arg("--session-id").arg(id);
                }
                cmd.arg("-");
                let raw = run(
                    cmd,
                    Cli::dsh_input(prompt.as_bytes().to_vec(), screen).await?,
                )
                .await?;
                let event: Value = serde_json::from_str(
                    raw.lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .ok_or_else(invalid)?,
                )
                .map_err(|_| invalid())?;
                diagnostics::provider_error(&event["reason"]["error"]);
                let id = event["sessionId"].as_str().ok_or_else(invalid)?;
                if event["type"] != "final"
                    || id.is_empty()
                    || id.starts_with('-')
                    || id.len() > 256
                    || s.id.as_ref().is_some_and(|old| old != id)
                {
                    return Err(invalid());
                }
                s.id = Some(id.to_owned());
                if event["reason"]["kind"] == "error" {
                    let e = &event["reason"]["error"];
                    return Err(retry::provider_failure(
                        e,
                        e["message"].as_str().unwrap_or_default(),
                    ));
                }
                parse(cli.kind, event["text"].as_str().ok_or_else(invalid)?)?
            }
            Kind::Claude => {
                if s.stream.is_none() {
                    cli.claude_command(&mut cmd);
                    s.stream = Some(Stream::spawn(cmd)?);
                }
                let stream = s.stream.as_mut().ok_or_else(invalid)?;
                stream.write(&Cli::claude_input(prompt, screen)).await?;
                loop {
                    let v = stream.next().await?;
                    if diagnostics::active() {
                        diagnostics::claude(&v);
                    }
                    if v["type"] == "result" {
                        if v["is_error"] == true {
                            return Err(retry::provider_failure(
                                &v,
                                v["result"].as_str().unwrap_or_default(),
                            ));
                        }
                        break parse(cli.kind, &v.to_string())?;
                    }
                }
            }
            Kind::Codex => s.codex(cli, cmd, prompt, screen).await?,
        };
        s.turns += 1;
        if metrics() {
            eprintln!(
                "dd-metric planner step={} ms={}",
                s.turns,
                start.elapsed().as_millis()
            );
        }
        Ok(decision)
    }
}
pub(super) fn metrics() -> bool {
    env::var_os("DESKDIVE_CLI_METRICS").is_some()
}

struct Stream {
    _child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    stderr: tokio::task::JoinHandle<std::io::Result<Vec<u8>>>,
    seq: u64,
    line: Vec<u8>,
}
impl Stream {
    fn spawn(mut cmd: Command) -> Result<Self> {
        let mut child = cmd
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| unavailable())?;
        Ok(Self {
            input: child.stdin.take().ok_or_else(invalid)?,
            output: BufReader::new(child.stdout.take().ok_or_else(invalid)?),
            stderr: tokio::spawn(diagnostic_tail(child.stderr.take().ok_or_else(invalid)?)),
            _child: child,
            seq: 0,
            line: Vec::new(),
        })
    }
    async fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.input
            .write_all(bytes)
            .await
            .map_err(|_| unavailable())?;
        self.input.flush().await.map_err(|_| unavailable())
    }
    async fn send(&mut self, v: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&v).map_err(|_| invalid())?;
        bytes.push(b'\n');
        self.write(&bytes).await
    }
    async fn next(&mut self) -> Result<Value> {
        // A pending MCP call may win select! after a partial read.
        let n = (&mut self.output)
            .take(MAX_BYTES + 1 - self.line.len() as u64)
            .read_until(b'\n', &mut self.line)
            .await
            .map_err(|_| unavailable())?;
        let line = std::mem::take(&mut self.line);
        if n == 0 {
            let tail = (&mut self.stderr)
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or_default();
            return Err(cli_failure(&tail));
        }
        if line.len() as u64 > MAX_BYTES {
            return Err(invalid());
        }
        serde_json::from_slice(&line).map_err(|_| invalid())
    }
    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        self.seq += 1;
        self.send(json!({"jsonrpc":"2.0","id":self.seq,"method":method,"params":params}))
            .await?;
        loop {
            let v = self.next().await?;
            if v.get("method").is_some() {
                if v.get("id").is_some() {
                    return Err(invalid());
                }
                continue;
            }
            if v["id"] != self.seq {
                return Err(invalid());
            }
            if let Some(err) = v.get("error") {
                return Err(retry::provider_failure(
                    err,
                    err["message"].as_str().unwrap_or_default(),
                ));
            }
            return v.get("result").cloned().ok_or_else(invalid);
        }
    }
}

impl Session {
    async fn codex(
        &mut self,
        cli: &Cli,
        mut cmd: Command,
        prompt: &str,
        screen: Option<String>,
    ) -> Result<Decision> {
        if self.stream.is_none() {
            cmd.env("CODEX_HOME", self.home.path()).args([
                "app-server",
                "-c",
                "web_search=\"disabled\"",
            ]);
            for flag in [
                "apps",
                "plugins",
                "hooks",
                "shell_tool",
                "multi_agent",
                "browser_use",
            ] {
                cmd.args(["--disable", flag]);
            }
            let mut stream = Stream::spawn(cmd)?;
            stream
                .rpc(
                    "initialize",
                    json!({"clientInfo":{"name":"deskdive","version":env!("CARGO_PKG_VERSION")}}),
                )
                .await?;
            stream
                .send(json!({"jsonrpc":"2.0","method":"initialized","params":{}}))
                .await?;
            let mut params = json!({"ephemeral":true,"cwd":self.dir.path(),"sandbox":"read-only","approvalPolicy":"never"});
            if !cli.model.is_empty() {
                params["model"] = json!(cli.model)
            }
            let result = stream.rpc("thread/start", params).await?;
            self.model = result["model"].as_str().map(str::to_owned);
            self.id = Some(
                result["thread"]["id"]
                    .as_str()
                    .ok_or_else(invalid)?
                    .to_owned(),
            );
            self.stream = Some(stream);
        }
        if let Some(model) = &self.model {
            diagnostics::model(model)
        }
        let stream = self.stream.as_mut().ok_or_else(invalid)?;
        let thread = self.id.as_deref().ok_or_else(invalid)?;
        let mut answer = None;
        let mut prompt = prompt.to_owned();
        let mut screen = screen;
        let mut resumed = None;
        if let Some(b) = &mut self.bridge {
            b.revision += 1;
            prompt = format!("{}\nCurrent observation revision = {}", prompt, b.revision);
            if let Some(reply) = b.pending.take() {
                let mut content = vec![json!({"type":"text","text":prompt})];
                if let Some(jpeg) = screen.take() {
                    content.push(json!({"type":"image","mimeType":"image/jpeg","data":jpeg}));
                }
                reply
                    .send(json!({"content":content,"isError":false}))
                    .map_err(|_| invalid())?;
                resumed = Some(b.turn.clone().ok_or_else(invalid)?);
            }
        }
        let turn = if let Some(id) = resumed {
            id
        } else {
            let mut input = vec![json!({"type":"text","text":prompt,"text_elements":[]})];
            if let Some(image) = screen {
                input.push(json!({"type":"image","url":format!("data:image/jpeg;base64,{image}")}));
            }
            let mut schema = decision_schema();
            if self.bridge.is_some() {
                schema["properties"]["tool"]["enum"] = json!(["completed", "failed", "done"]);
                schema["properties"]["arguments"]["enum"] = json!(["{}"]);
            }
            let mut params = json!({"threadId":thread,"input":input,"outputSchema":schema});
            if !cli.effort.is_empty() {
                params["effort"] = json!(cli.effort)
            }
            let started = stream.rpc("turn/start", params).await?;
            let id = started["turn"]["id"]
                .as_str()
                .ok_or_else(invalid)?
                .to_owned();
            if let Some(b) = &mut self.bridge {
                b.turn = Some(id.clone());
                if metrics() {
                    eprintln!("dd-metric native turn started");
                }
            }
            id
        };
        loop {
            let v = if let Some(b) = &mut self.bridge {
                tokio::select! {
                    event=stream.next()=>event?,
                    call=b.calls.recv()=>{
                        let Some(decision) = b.accept(call.ok_or_else(unavailable)?)? else {
                            continue;
                        };
                        if metrics() {
                            eprintln!("dd-metric mcp revision={} action={}", b.revision, decision.tool);
                        }
                        return Ok(decision);
                    }
                }
            } else {
                stream.next().await?
            };

            if v.get("id").is_some() {
                return Err(invalid());
            }
            let p = &v["params"];
            if v["method"] == "account/rateLimits/updated" {
                diagnostics::limits(&p["rateLimits"]);
            }
            if p["threadId"] != thread {
                continue;
            }
            match v["method"].as_str() {
                Some("item/started" | "item/completed")
                    if p["turnId"] == turn && p["item"]["type"] == "contextCompaction" =>
                {
                    crate::settings::feedback::working(if v["method"] == "item/started" {
                        "Codex is compacting context…"
                    } else {
                        "Codex is thinking…"
                    });
                }
                Some("error") if p["turnId"] == turn => diagnostics::provider_error(&p["error"]),
                Some("thread/tokenUsage/updated") if p["turnId"] == turn => {
                    let u = &p["tokenUsage"]["last"];
                    self.context_tokens = u["totalTokens"].as_u64().unwrap_or_default();
                    diagnostics::usage(
                        u["totalTokens"].as_u64(),
                        u["cachedInputTokens"].as_u64(),
                        u["outputTokens"].as_u64(),
                    );
                    if !metrics() {
                        continue;
                    }
                    eprintln!(
                        "dd-metric usage total={} cached={} output={}",
                        u["totalTokens"].as_u64().unwrap_or_default(),
                        u["cachedInputTokens"].as_u64().unwrap_or_default(),
                        u["outputTokens"].as_u64().unwrap_or_default()
                    );
                }
                Some("item/completed")
                    if p["turnId"] == turn && p["item"]["type"] == "agentMessage" =>
                {
                    answer = p["item"]["text"].as_str().map(str::to_owned);
                }
                Some("turn/completed") if p["turn"]["id"] == turn => {
                    if p["turn"]["status"] != "completed" {
                        let error = &p["turn"]["error"];
                        return Err(retry::provider_failure(
                            error,
                            error["message"].as_str().unwrap_or_default(),
                        ));
                    }
                    let final_reply = parse(Kind::Codex, &answer.ok_or_else(invalid)?)?;
                    if self.bridge.is_some()
                        && !matches!(final_reply.tool.as_str(), "completed" | "done" | "failed")
                    {
                        return Err(invalid());
                    }
                    return Ok(final_reply);
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "Uses a local Codex login and two synthetic text turns"]
    async fn codex_keeps_one_ephemeral_thread() {
        let cli = Cli::new(Kind::Codex, "CLI default", "").unwrap();
        let mut planner = Planner::new(&cli).unwrap();
        let word = uuid::Uuid::new_v4().to_string();
        planner
            .decide(
                &cli,
                &format!("{FORMAT} Remember the code {word} for my next question. Reply OK."),
                None,
            )
            .await
            .unwrap();
        assert!(planner.started());
        let result = planner
            .decide(
                &cli,
                "What code did I give you? Return just the exact code in text with tool done.",
                None,
            )
            .await
            .unwrap();
        assert_eq!(result.text, word);
    }

    fn mock(kind: Kind, dir: &Path, script: &str) -> Cli {
        let binary = dir.join("mock");
        std::fs::write(&binary, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        Cli {
            kind,
            binary,
            bundled: false,
            model: String::new(),
            effort: String::new(),
        }
    }

    #[tokio::test]
    async fn claude_stream_keeps_process_and_dsh_resumes_only_its_own_session() {
        let dir = tempfile::tempdir().unwrap();
        for (kind, script) in [
            (
                Kind::Claude,
                r#"
case "$*" in *--no-session-persistence*stream-json*) ;; *) exit 1;; esac
i=0
while IFS= read -r line; do
 i=$((i+1))
 if test "$i" = 1; then
   echo '{"type":"result","is_error":true,"status":429,"result":"slow down"}'
   continue
 fi
 echo '{"type":"system"}'
 printf '{"type":"result","is_error":false,"result":"{\\"tool\\":\\"done\\",\\"arguments\\":\\"{}\\",\\"text\\":\\"%s\\"}"}\n' "$i"
done"#,
            ),
            (
                Kind::Dsh,
                r#"
cat >/dev/null
case "$*" in *--permission-mode*read-only*never*--json*) ;; *) exit 1;; esac
if test -f "$DSH_HOME/started"; then
 case "$*" in *'--session-id session-test'*) i=2;; *) exit 2;; esac
else
 touch "$DSH_HOME/started"
 echo '{"type":"final","sessionId":"session-test","reason":{"kind":"error","error":{"status":429,"message":"slow down"}}}'
 exit 1
fi
printf '{"type":"final","sessionId":"session-test","text":"{\\"tool\\":\\"done\\",\\"arguments\\":\\"{}\\",\\"text\\":\\"%s\\"}"}\n' "$i"
"#,
            ),
        ] {
            let cli = mock(kind, dir.path(), script);
            for _ in 0..2 {
                let mut planner = Planner::new(&cli).unwrap();
                let error = planner.decide(&cli, "first", None).await.err().unwrap();
                assert!(retry::throttled(&error));
                for i in 2..=3 {
                    let decision =
                        timeout(Duration::from_secs(3), planner.decide(&cli, "step", None))
                            .await
                            .unwrap()
                            .unwrap();
                    let expected = if kind == Kind::Dsh { 2 } else { i };
                    assert_eq!(decision.text, expected.to_string());
                }
            }
        }
    }
    #[tokio::test]
    async fn codex_reuses_one_thread_and_ignores_stale_items() {
        let tmp = tempfile::tempdir().unwrap();
        let cli = mock(
            Kind::Codex,
            tmp.path(),
            r#"
test "$1" = app-server
read -r line
echo '{"id":1,"result":{}}'
read -r line
read -r line
case "$line" in *'"ephemeral":true'*'"sandbox":"read-only"'*) ;; *) exit 1;; esac
echo '{"id":2,"result":{"thread":{"id":"test"}}}'
for i in 3 4 5; do
 IFS= read -r line
 case "$line" in *'"threadId":"test"'*) ;; *) exit 2;; esac
 printf '{"id":%s,"result":{"turn":{"id":"t%s"}}}\n' "$i" "$i"
 if test "$i" = 4; then
    echo '{"method":"turn/completed","params":{"threadId":"test","turn":{"id":"t4","status":"failed","error":{"codexErrorInfo":{"responseTooManyFailedAttempts":{"httpStatusCode":429}}}}}}'
    continue
 fi
 printf '{"method":"item/completed","params":{"threadId":"test","turnId":"t%s","item":{"type":"agentMessage","text":"{\\"tool\\":\\"done\\",\\"text\\":\\"%s\\",\\"arguments\\":\\"{}\\"}"}}}\n' "$i" "$i"
 echo '{"method":"item/completed","params":{"threadId":"test","turnId":"old","item":{"type":"agentMessage","text":"invalid"}}}'
 printf '{"method":"turn/completed","params":{"threadId":"test","turn":{"id":"t%s","status":"completed"}}}\n' "$i"
done"#,
        );
        let mut planner = Planner::Live(Box::new(Session {
            stream: None,
            dir: tempfile::tempdir().unwrap(),
            home: tempfile::tempdir().unwrap(),
            id: None,
            turns: 0,
            context_tokens: 0,
            bridge: None,
            model: None,
        }));
        for i in 3..=5 {
            let result = timeout(Duration::from_secs(3), planner.decide(&cli, "test", None))
                .await
                .unwrap();
            if i == 4 {
                assert!(retry::throttled(&result.err().unwrap()));
            } else {
                assert_eq!(result.unwrap().text, i.to_string());
            }
        }
    }
}
