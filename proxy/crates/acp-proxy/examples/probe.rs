//! `cargo run --example probe -- <agent command> [args...]`
//!
//! A minimal ACP client for trying an agent, or the proxy in front of one, by hand: it
//! initializes, opens a session in the current directory, sends each line of `PROBE_PROMPTS`
//! (default: one short message) as a prompt, and prints how each turn ended with the text the
//! agent sent. It declines every permission request and file access, so the agent can only
//! answer in text.

use std::collections::HashMap;
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

type Pending = HashMap<u64, oneshot::Sender<Value>>;

/// Every message to the agent goes through one writer task, so the reader can answer the
/// agent's requests while a prompt is waiting for its reply.
struct Client {
    writer: mpsc::UnboundedSender<Value>,
    next_id: u64,
    pending: std::sync::Arc<std::sync::Mutex<Pending>>,
}

impl Client {
    async fn send(&mut self, message: Value) {
        self.writer.send(message).expect("the agent's stdin closed");
    }

    async fn call(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => match reply.get("error") {
                Some(error) => Err(format!("error {error}")),
                None => Ok(reply["result"].clone()),
            },
            Ok(Err(_)) => Err("the agent ended".into()),
            Err(_) => Err(format!("no reply in {}s", timeout.as_secs())),
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let command: Vec<String> = std::env::args().skip(1).collect();
    assert!(
        !command.is_empty(),
        "usage: probe <agent command> [args...]"
    );
    let prompts: Vec<String> = std::env::var("PROBE_PROMPTS")
        .unwrap_or_else(|_| "Reply with the single word OK.".into())
        .lines()
        .map(String::from)
        .collect();
    let mut agent = Command::new(&command[0])
        .args(&command[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("cannot start the agent");
    let stdout = agent.stdout.take().unwrap();
    let pending = std::sync::Arc::new(std::sync::Mutex::new(Pending::new()));
    let (text_tx, mut text_rx) = mpsc::unbounded_channel::<String>();
    let (writer, mut outgoing) = mpsc::unbounded_channel::<Value>();
    let mut stdin = agent.stdin.take().unwrap();
    tokio::spawn(async move {
        while let Some(message) = outgoing.recv().await {
            if stdin
                .write_all(format!("{message}\n").as_bytes())
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let answer_tx = writer.clone();

    let reader_pending = pending.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                eprintln!("probe: not JSON from the agent: {line}");
                continue;
            };
            match (
                message.get("method").and_then(Value::as_str),
                message.get("id"),
            ) {
                (Some("session/update"), None) => {
                    let update = &message["params"]["update"];
                    if update["sessionUpdate"] == "agent_message_chunk" {
                        let _ = text_tx
                            .send(update["content"]["text"].as_str().unwrap_or("").to_string());
                    }
                }
                (Some(method), Some(id)) => {
                    let result = if method == "session/request_permission" {
                        json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": {"outcome": "cancelled"}}})
                    } else {
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "the probe declines this"}})
                    };
                    eprintln!("probe: declined the agent's {method}");
                    let _ = answer_tx.send(result);
                }
                (None, Some(id)) => {
                    if let Some(tx) = id
                        .as_u64()
                        .and_then(|id| reader_pending.lock().unwrap().remove(&id))
                    {
                        let _ = tx.send(message);
                    }
                }
                _ => {}
            }
        }
    });

    let mut client = Client {
        writer,
        next_id: 0,
        pending,
    };
    let started = Instant::now();
    let step = |name: &str, outcome: &str| {
        println!("{name} -> {outcome} ({} ms)", started.elapsed().as_millis())
    };
    let short = Duration::from_secs(60);

    let init = client
        .call(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
            short,
        )
        .await;
    step(
        "initialize",
        &init
            .as_ref()
            .map(|r| format!("protocol {}", r["protocolVersion"]))
            .unwrap_or_else(|e| e.clone()),
    );
    if init.is_err() {
        std::process::exit(1);
    }
    let cwd = std::env::current_dir().unwrap();
    let session = client
        .call("session/new", json!({"cwd": cwd, "mcpServers": []}), short)
        .await;
    let session_id = match &session {
        Ok(result) => result["sessionId"].clone(),
        Err(error) => {
            step("session/new", error);
            std::process::exit(1);
        }
    };
    step("session/new", &format!("session {session_id}"));

    let mut failed = false;
    for prompt in prompts {
        while text_rx.try_recv().is_ok() {}
        let result = client
            .call(
                "session/prompt",
                json!({"sessionId": session_id, "prompt": [{"type": "text", "text": prompt}]}),
                Duration::from_secs(180),
            )
            .await;
        let mut text = String::new();
        while let Ok(chunk) = text_rx.try_recv() {
            text.push_str(&chunk);
        }
        let outcome = match result {
            Ok(result) => format!(
                "{} {:?}",
                result["stopReason"],
                text.chars().take(300).collect::<String>()
            ),
            Err(error) => {
                failed = true;
                format!("{error} {:?}", text.chars().take(300).collect::<String>())
            }
        };
        step(&format!("prompt {prompt:?}"), &outcome);
    }
    std::process::exit(if failed { 1 } else { 0 });
}
