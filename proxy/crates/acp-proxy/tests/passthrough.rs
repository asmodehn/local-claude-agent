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
        r#"{"jsonrpc":"2.0","method":"_jetbrains/extension","params":{"text":"café — résumé Ω"}}"#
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

    let log = std::fs::read_to_string(&log).unwrap();
    let entries: Vec<serde_json::Value> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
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
        assert_eq!(seen[1]["method"], "_jetbrains/extension");
        assert_eq!(seen[2]["id"], "a-7");
        assert_eq!(seen[3]["error"], -32603);
        assert_eq!(seen[5]["bytes"], messages[5].len());
    }
    assert!(
        !log.contains("do-not-log-me") && !log.contains("xxxx"),
        "the log holds message content:\n{log}"
    );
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
}

#[test]
fn refuses_a_missing_agent_command() {
    let output = proxy().args(["--log", "x"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("usage: acp-proxy"));
}
