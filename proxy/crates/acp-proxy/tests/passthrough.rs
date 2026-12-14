//! The proxy forwards every message unchanged and logs one line per message without its
//! content. `cat` stands in for the agent: it sends each client message straight back, so
//! every line crosses the proxy in both directions.
#![cfg(unix)]

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn proxy() -> Command {
    Command::new(env!("CARGO_BIN_EXE_acp-proxy"))
}

fn read_log(path: &PathBuf) -> Vec<serde_json::Value> {
    let log = std::fs::read_to_string(path).unwrap();
    let _ = std::fs::remove_file(path);
    log.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn temp_log(name: &str) -> PathBuf {
    let path =
        std::env::temp_dir().join(format!("acp-proxy-test-{}-{name}.log", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

#[test]
fn forwards_unchanged_and_logs_both_directions() {
    let log = temp_log("forward");
    let long_text = "x".repeat(200_000);
    let messages = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}"#
            .to_string(),
        r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","messageId":"m-1","content":{"type":"text","text":"café — résumé Ω"}}}}"#
            .to_string(),
        r#"{"jsonrpc":"2.0","id":"a-7","result":{"secret":"do-not-log-me"}}"#.to_string(),
        r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"boom"}}"#.to_string(),
        "not json at all".to_string(),
        format!(
            r#"{{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{{"text":"{long_text}"}}}}"#
        ),
    ];
    let input: String = messages.iter().map(|m| format!("{m}\n")).collect();

    let mut child = proxy()
        .args(["--log", log.to_str().unwrap(), "--", "cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let mut output = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    writer.join().unwrap().unwrap();
    assert!(child.wait().unwrap().success());

    let expected: String = messages.iter().map(|m| format!("{m}\n")).collect();
    assert!(output == expected, "the messages came back changed");

    let path = log;
    let log = std::fs::read_to_string(&path).unwrap();
    let entries = read_log(&path);
    let events: Vec<_> = entries.iter().filter_map(|e| e["event"].as_str()).collect();
    assert_eq!(events, ["agent_started", "agent_exited"], "{log}");
    assert!(entries[0]["agent_pid"].is_u64());
    let entries: Vec<_> = entries
        .into_iter()
        .filter(|e| e["event"].is_null())
        .collect();
    assert_eq!(
        entries.len(),
        2 * messages.len(),
        "one log line per message and direction:\n{log}"
    );
    for direction in ["client>agent", "agent>client"] {
        let seen: Vec<_> = entries.iter().filter(|e| e["dir"] == direction).collect();
        let kinds: Vec<_> = seen.iter().map(|e| e["kind"].as_str().unwrap()).collect();
        assert_eq!(
            kinds,
            [
                "request",
                "notification",
                "response",
                "response",
                "unparsed",
                "request"
            ],
            "{direction}"
        );
        assert_eq!(seen[0]["method"], "initialize");
        assert_eq!(seen[1]["method"], "session/update");
        assert_eq!(seen[1]["update"], "agent_message_chunk");
        assert_eq!(seen[1]["message_id"], "m-1");
        assert_eq!(seen[2]["id"], "a-7");
        assert_eq!(seen[3]["error"], -32603);
        assert_eq!(seen[5]["bytes"], messages[5].len());
    }
    assert!(
        !log.contains("do-not-log-me") && !log.contains("xxxx") && !log.contains("caf"),
        "the log holds message content:\n{log}"
    );
}

#[test]
fn logs_each_prompt_turn_and_the_agent_exit_as_events_without_content() {
    let log = temp_log("events");
    // The agent fails the first prompt at a usage limit and ends the second, as a real one would.
    let agent = r#"read a; echo '{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"secret detail","data":{"codexErrorInfo":"usageLimitExceeded"}}}'
read b; echo '{"jsonrpc":"2.0","id":2,"result":{"stopReason":"end_turn"}}'; exit 4"#;
    let prompt = |id: u32| {
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"session/prompt","params":{{"sessionId":"s-{id}","prompt":[{{"type":"text","text":"secret prompt"}}]}}}}"#
        )
    };
    let mut child = proxy()
        .args(["--log", log.to_str().unwrap(), "--", "sh", "-c", agent])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{}\n{}", prompt(1), prompt(2)).unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(4));

    let events: Vec<_> = read_log(&log)
        .into_iter()
        .filter(|e| !e["event"].is_null())
        .collect();
    let text = format!("{events:?}");
    assert!(!text.contains("secret"), "{text}");
    let pick = |e: &serde_json::Value| {
        serde_json::json!([
            e["event"],
            e["session"],
            e["error"],
            e["stop_reason"],
            e["code"]
        ])
    };
    let events: Vec<_> = events.iter().map(pick).collect();
    assert_eq!(
        events,
        [
            serde_json::json!(["agent_started", null, null, null, null]),
            serde_json::json!(["turn_failed", "s-1", -32603, null, null]),
            serde_json::json!(["usage_limit", "s-1", null, null, null]),
            serde_json::json!(["turn_ended", "s-2", null, "end_turn", null]),
            serde_json::json!(["agent_exited", null, null, null, 4]),
        ]
    );
}

#[test]
fn a_draft_a_stop_hook_replaced_is_not_sent_and_held_text_is_sent_at_the_end() {
    let log = temp_log("hold");
    // A turn: a draft, its rewrite under a new message id, then text left waiting when the
    // agent ends without replying to the prompt.
    let chunk = |id: &str, text: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s","update":{{"sessionUpdate":"agent_message_chunk","messageId":"{id}","content":{{"type":"text","text":"{text}"}}}}}}}}"#
        )
    };
    let agent = format!(
        "read a; echo '{}'; echo '{}'; echo '{}'",
        chunk("m1", "draft"),
        chunk("m2", "rewrite"),
        chunk("m2", "more")
    );
    let mut child = proxy()
        .args(["--log", log.to_str().unwrap(), "--", "sh", "-c", &agent])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{{"sessionId":"s","prompt":[]}}}}"#
    )
    .unwrap();
    let mut output = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert!(!output.contains("draft"), "{output}");
    assert!(
        output.contains("rewrite") && output.contains("more"),
        "{output}"
    );
    let dropped: Vec<_> = read_log(&log)
        .into_iter()
        .filter(|e| e["event"] == "draft_dropped")
        .collect();
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0]["message_id"], "m1");
}

#[test]
fn ends_with_the_agent_exit_code_and_passes_its_stderr() {
    let output = proxy()
        .args(["--", "sh", "-c", "echo agent-said-this >&2; exit 3"])
        .stdin(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(String::from_utf8_lossy(&output.stderr), "agent-said-this\n");
}

#[test]
fn ends_when_the_agent_ends_though_the_client_stays_connected() {
    let mut child = proxy()
        .args(["--", "sh", "-c", "echo bye"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let _client_stays = child.stdin.take();
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the proxy outlived its agent"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut output = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    assert_eq!(output, "bye\n");
}

#[test]
fn passes_sigterm_to_the_agent() {
    let marker = temp_log("sigterm-marker");
    let script = format!(
        "trap 'echo got-term > {}; exit 0' TERM; while :; do sleep 0.05; done",
        marker.display()
    );
    let mut child = proxy()
        .args(["--", "sh", "-c", &script])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the proxy did not end after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        status.code(),
        Some(0),
        "the proxy ends with the agent's code"
    );
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "got-term\n");
    let _ = std::fs::remove_file(&marker);
}

#[test]
fn refuses_a_missing_agent_command() {
    let output = proxy().args(["--log", "x"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("usage: acp-proxy"));
}
