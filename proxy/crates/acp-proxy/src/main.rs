//! `acp-proxy [--log <file>] -- <agent command> [args...]`
//!
//! Starts the agent and stands between it and the ACP client: each newline-delimited message
//! is forwarded byte for byte in both directions (the agent's reply text waits for its message
//! to settle, and a draft a stop hook replaced is dropped: see `acp_features::Hold`), and one line per message is appended to the
//! log (direction, JSON-RPC method and id, size; never the content, which holds prompts and
//! code), with the events every agent logs alike: its start, each prompt turn's end and the
//! agent's exit. Without `--log`, `ACP_PROXY_LOG` names the log file; with neither, nothing is
//! logged. The agent's stderr is the proxy's stderr. The proxy ends with the agent's exit
//! code, and a SIGTERM or SIGINT it receives is passed on to the agent.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use acp_features::{Direction, Events, Hold};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Command;

const USAGE: &str = "usage: acp-proxy [--log <file>] -- <agent command> [args...]";

struct Recorder {
    file: Mutex<File>,
    events: Mutex<Events>,
}

type Log = Option<Arc<Recorder>>;

/// Appends one entry, stamped with the time and the proxy's pid (the pid the client knows).
fn write_entry(log: &Log, mut entry: serde_json::Value) {
    let Some(recorder) = log else { return };
    entry["time_ms"] = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
        .into();
    entry["pid"] = std::process::id().into();
    // One write per entry: proxies sharing the log append whole lines, never interleaved parts.
    if let Ok(mut file) = recorder.file.lock() {
        let _ = file.write_all(format!("{entry}\n").as_bytes());
    }
}

/// One log line for one message: what it is, never what it says; then the events it completes.
fn log_message(log: &Log, direction: Direction, line: &[u8]) {
    let Some(recorder) = log else { return };
    let message: Option<serde_json::Value> = serde_json::from_slice(line).ok();
    let field = |name: &str| message.as_ref().and_then(|m| m.get(name)).cloned();
    let kind = match (field("method"), field("id")) {
        (Some(_), Some(_)) => "request",
        (Some(_), None) => "notification",
        (None, Some(_)) => "response",
        (None, None) => "unparsed",
    };
    write_entry(
        log,
        serde_json::json!({
            "dir": direction.label(),
            "kind": kind,
            "method": field("method"),
            "id": field("id"),
            "error": message.as_ref().and_then(|m| m.get("error")).map(|e| e.get("code").cloned()),
            "bytes": line.len(),
            // A session update's kind and message id say how a reply streamed, not what it said.
            "update": message.as_ref().map(|m| &m["params"]["update"]["sessionUpdate"]),
            "message_id": message.as_ref().map(|m| &m["params"]["update"]["messageId"]),
        }),
    );
    let events = match (message, recorder.events.lock()) {
        (Some(message), Ok(mut events)) => events.observe(direction, &message),
        _ => Vec::new(),
    };
    for event in events {
        write_entry(log, event);
    }
}

/// Copies newline-delimited messages from `from` to `to` unchanged, logging each one; from the
/// agent, through the hold, which may delay a line or drop a replaced draft. Ends at end of
/// input; dropping `to` then closes it, so the other side sees the end too.
async fn forward(
    from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    direction: Direction,
    log: Log,
    hold: Arc<Mutex<Hold>>,
) -> std::io::Result<()> {
    let mut from = BufReader::new(from);
    let mut line = Vec::new();
    loop {
        line.clear();
        if from.read_until(b'\n', &mut line).await? == 0 {
            break;
        }
        // Logged before it is passed on, so a prompt is always seen before its reply.
        let message = line.strip_suffix(b"\n").unwrap_or(&line);
        let message = message.strip_suffix(b"\r").unwrap_or(message);
        if !message.is_empty() {
            log_message(&log, direction, message);
        }
        let parsed: Option<serde_json::Value> = serde_json::from_slice(message).ok();
        let lines = match (direction, hold.lock()) {
            (Direction::ClientToAgent, Ok(mut hold)) => {
                if let Some(parsed) = &parsed {
                    hold.from_client(parsed);
                }
                vec![line.clone()]
            }
            (Direction::AgentToClient, Ok(mut hold)) => {
                let (lines, dropped) = hold.from_agent(&line, parsed.as_ref());
                if let Some(event) = dropped {
                    write_entry(&log, event);
                }
                lines
            }
            (_, Err(_)) => vec![line.clone()],
        };
        for line in lines {
            to.write_all(&line).await?;
        }
        to.flush().await?;
    }
    if direction == Direction::AgentToClient {
        let waiting = hold.lock().map(|mut hold| hold.release_all());
        for line in waiting.unwrap_or_default() {
            to.write_all(&line).await?;
        }
    }
    to.flush().await
}

fn parse_args(args: &[String]) -> Result<(Option<String>, &[String]), String> {
    let mut log = None;
    let mut rest = args;
    loop {
        match rest {
            [flag, file, tail @ ..] if flag == "--log" => {
                log = Some(file.clone());
                rest = tail;
            }
            [dashes, command @ ..] if dashes == "--" && !command.is_empty() => {
                return Ok((log, command));
            }
            _ => return Err(USAGE.to_string()),
        }
    }
}

fn open_log(path: Option<String>) -> std::io::Result<Log> {
    let Some(path) = path.or_else(|| {
        std::env::var("ACP_PROXY_LOG")
            .ok()
            .filter(|p| !p.is_empty())
    }) else {
        return Ok(None);
    };
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    Ok(Some(Arc::new(Recorder {
        file: Mutex::new(options.open(path)?),
        events: Mutex::new(Events::default()),
    })))
}

#[cfg(unix)]
async fn termination_signal() -> i32 {
    use tokio::signal::unix::{signal, SignalKind};
    let (Ok(mut term), Ok(mut int)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = term.recv() => libc::SIGTERM,
        _ = int.recv() => libc::SIGINT,
    }
}

#[cfg(not(unix))]
async fn termination_signal() -> i32 {
    std::future::pending().await
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return 128 + signal;
    }
    1
}

fn main() {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("acp-proxy: {error}");
            std::process::exit(1);
        }
    };
    let code = runtime.block_on(run());
    // Exit while the runtime is still alive: dropping it waits for the blocking read of our
    // stdin, which lasts as long as the client keeps it open.
    std::process::exit(code);
}

async fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (log_path, command) = match parse_args(&args) {
        Ok(parsed) => parsed,
        Err(usage) => {
            eprintln!("{usage}");
            return 2;
        }
    };
    let log = match open_log(log_path) {
        Ok(log) => log,
        Err(error) => {
            eprintln!("acp-proxy: cannot open the log: {error}");
            return 2;
        }
    };
    let mut agent = match Command::new(&command[0])
        .args(&command[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(agent) => agent,
        Err(error) => {
            eprintln!("acp-proxy: cannot start {}: {error}", command[0]);
            return 127;
        }
    };
    let (Some(agent_in), Some(agent_out)) = (agent.stdin.take(), agent.stdout.take()) else {
        unreachable!("both pipes were requested");
    };
    write_entry(&log, acp_features::agent_started(agent.id()));
    // The client side ends when the client closes our stdin; the agent then sees its own stdin
    // close. Nothing waits on it: a client still connected must not keep a dead agent's proxy up.
    let hold = Arc::new(Mutex::new(Hold::default()));
    tokio::spawn(forward(
        tokio::io::stdin(),
        agent_in,
        Direction::ClientToAgent,
        log.clone(),
        hold.clone(),
    ));
    let to_client = tokio::spawn(forward(
        agent_out,
        tokio::io::stdout(),
        Direction::AgentToClient,
        log.clone(),
        hold,
    ));

    let status = loop {
        tokio::select! {
            status = agent.wait() => break status,
            signal = termination_signal() => {
                #[cfg(unix)]
                if let Some(pid) = agent.id() {
                    // SAFETY: kill(2) on our own child's pid, which `agent.wait()` has not reaped yet.
                    unsafe { libc::kill(pid as libc::pid_t, signal) };
                }
                #[cfg(not(unix))]
                let _ = (signal, agent.start_kill());
            }
        }
    };
    // Everything the agent wrote before it exited still reaches the client.
    let _ = to_client.await;
    let code = match status {
        Ok(status) => exit_code(status),
        Err(error) => {
            eprintln!("acp-proxy: lost the agent: {error}");
            1
        }
    };
    write_entry(&log, acp_features::agent_exited(code));
    code
}
