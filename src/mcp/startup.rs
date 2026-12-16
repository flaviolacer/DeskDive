//! Codex opens short-lived stdio connections to enumerate MCP servers. They
//! have the same clientInfo as a conversation, so service discovery without
//! starting a desktop session until a tool is called or the connection lasts.
use super::*;
use tokio::io::AsyncReadExt;
use tokio::time::{Duration, Instant, timeout_at};

use std::sync::atomic::{AtomicBool, Ordering};
static MCP: AtomicBool = AtomicBool::new(false);
pub(crate) fn is_mcp() -> bool {
    MCP.load(Ordering::Relaxed)
}

const GRACE: Duration = Duration::from_secs(3);

pub async fn desktop_input() -> Result<Option<impl AsyncBufRead + Unpin>, McpError> {
    MCP.store(true, Ordering::Relaxed);
    discover(BufReader::new(io::stdin()), io::stdout()).await
}

async fn discover(
    mut reader: impl AsyncBufRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
) -> Result<Option<impl AsyncBufRead + Unpin>, McpError> {
    let mut deadline = Instant::now() + GRACE;
    let mut initialized = false;
    let mut line = Vec::new();
    loop {
        // read_until preserves a partial request if the deadline wins.
        let Ok(n) = timeout_at(deadline, reader.read_until(b'\n', &mut line)).await else {
            break;
        };
        if n? == 0 {
            return Ok(None);
        }
        let Ok(request) = serde_json::from_slice::<Value>(&line) else {
            break;
        };
        match request["method"].as_str() {
            Some("server/discover") => {}
            Some("initialize")
                if !initialized
                    && request["params"]["clientInfo"]["name"] == "codex-mcp-client" =>
            {
                initialized = true;
                deadline = Instant::now() + GRACE;
            }
            Some("tools/call") => break,
            _ if !initialized => break,
            _ => {}
        }
        if let Some(reply) = frame(None, Packet::Request(request)).await {
            write_reply(&mut writer, reply).await?;
        }
        line.clear();
    }
    // Replay the triggering request exactly once, including any buffered suffix.
    Ok(Some(std::io::Cursor::new(line).chain(reader)))
}

#[cfg(test)]
mod tests {
    use super::*;
    const INIT: &[u8] = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"clientInfo\":{\"name\":\"codex-mcp-client\"}}}\n";
    const CALL: &[u8] = b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"session_status\"}}\n";

    #[tokio::test]
    async fn probe_ends_without_desktop() {
        let input = [
            INIT,
            b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
        ]
        .concat();
        let mut output = vec![];
        assert!(
            discover(input.as_slice(), &mut output)
                .await
                .unwrap()
                .is_none()
        );
        let replies: Vec<Value> = serde_json::Deserializer::from_slice(&output)
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0]["result"]["serverInfo"]["name"], "deskdive");
        assert!(replies[1]["result"]["tools"].is_array());
    }

    #[tokio::test(start_paused = true)]
    async fn first_call_and_other_clients_pass_through_immediately() {
        for init in [
            INIT,
            b"{\"method\":\"initialize\",\"params\":{\"clientInfo\":{\"name\":\"other\"}}}\n",
        ] {
            let start = Instant::now();
            let input = [init, CALL, CALL].concat();
            let mut rest = discover(input.as_slice(), io::sink())
                .await
                .unwrap()
                .unwrap();
            let mut bytes = vec![];
            rest.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(
                bytes,
                if init == INIT {
                    CALL.repeat(2)
                } else {
                    input.clone()
                }
            );
            assert_eq!(Instant::now(), start);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn persistent_connection_keeps_partial_request_at_deadline() {
        let (mut client, server) = io::duplex(1024);
        client.write_all(INIT).await.unwrap();
        client.write_all(&CALL[..10]).await.unwrap();
        let start = Instant::now();
        let mut rest = discover(BufReader::new(server), io::sink())
            .await
            .unwrap()
            .unwrap();
        assert!(start.elapsed() >= GRACE);
        client.write_all(&CALL[10..]).await.unwrap();
        let mut bytes = vec![];
        rest.read_until(b'\n', &mut bytes).await.unwrap();
        assert_eq!(bytes, CALL);
    }
}
