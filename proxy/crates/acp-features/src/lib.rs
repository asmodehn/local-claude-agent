//! Features shared by every ACP agent: credential switching, limit detection, the agent log.
//!
//! No I/O lives here, so the crate can join the goose fork's workspace unchanged: the proxy
//! in this repository and goose's ACP provider both call it.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    ClientToAgent,
    AgentToClient,
}

impl Direction {
    pub fn label(self) -> &'static str {
        match self {
            Direction::ClientToAgent => "client>agent",
            Direction::AgentToClient => "agent>client",
        }
    }
}

/// The agent log's events, read off the ACP stream so that every agent logs the same ones,
/// whatever it writes on its own stderr. An event names what happened, never what was said.
#[derive(Default)]
pub struct Events {
    /// Prompt requests waiting for their reply: JSON-RPC id -> session id.
    prompts: HashMap<String, String>,
}

impl Events {
    /// The events this message completes: the end of a prompt turn, and a usage limit.
    pub fn observe(&mut self, direction: Direction, message: &Value) -> Vec<Value> {
        let method = message.get("method").and_then(Value::as_str);
        let Some(id) = message.get("id").map(Value::to_string) else {
            let params = &message["params"];
            let update = &params["update"];
            return match (direction, method, params["sessionId"].as_str()) {
                (Direction::AgentToClient, Some("session/update"), Some(session))
                    if update["sessionUpdate"] == "session_info_update" =>
                {
                    typed_usage_limit(&update["_meta"])
                        .map(|limit| limit_event(session, limit))
                        .into_iter()
                        .collect()
                }
                _ => Vec::new(),
            };
        };
        match (direction, method) {
            (Direction::ClientToAgent, Some("session/prompt")) => {
                if let Some(session) = message["params"]["sessionId"].as_str() {
                    self.prompts.insert(id, session.to_string());
                }
                Vec::new()
            }
            (Direction::AgentToClient, None) => {
                let Some(session) = self.prompts.remove(&id) else {
                    return Vec::new();
                };
                let (end, limit) = match message.get("error") {
                    Some(error) => (
                        json!({"event": "turn_failed", "session": session, "error": error.get("code")}),
                        usage_limit(error),
                    ),
                    None => (
                        json!({
                            "event": "turn_ended",
                            "session": session,
                            "stop_reason": message["result"]["stopReason"].as_str(),
                        }),
                        typed_usage_limit(&message["result"]["_meta"]),
                    ),
                };
                std::iter::once(end)
                    .chain(limit.map(|limit| limit_event(&session, limit)))
                    .collect()
            }
            _ => Vec::new(),
        }
    }
}

fn limit_event(session: &str, limit: Value) -> Value {
    json!({"event": "usage_limit", "session": session, "kind": limit["kind"], "resets_at": limit["resets_at"]})
}

/// Whether a failed turn's error says the account ran out of usage, and when it comes back if
/// the agent says so: `{"kind": <the agent's own name for it>, "resets_at": <unix seconds>}`.
/// Each agent words it its own way, all as an internal error (-32603) with typed `data`:
/// - claude-agent-acp: `errorKind` "rate_limit", with the limit's `rateLimit` when Claude Code
///   sent one: `status` "rejected" and `resetsAt`. An API key's spend limit comes with none, so
///   only a `status` still "allowed..." rules it out. "rate_limit" with no reset time is thus a
///   spend limit or a short HTTP 429 that outlasted Claude Code's retries: nothing should switch
///   credentials on it alone. Also "billing_error" and "account_on_hold".
/// - codex-acp: `codexErrorInfo` "usageLimitExceeded" (no reset time on the wire).
/// - opencode: `errorName` "provider.quota" or one of its named quotas. Its "provider.rate-limit"
///   is a short HTTP 429, like Codex's "rateLimitExceeded", so neither counts.
pub fn usage_limit(error: &Value) -> Option<Value> {
    let data = error.get("data")?;
    let field = |name: &str| data.get(name).and_then(Value::as_str);
    let allowed = data["rateLimit"]["status"]
        .as_str()
        .is_some_and(|status| status.starts_with("allowed"));
    let kind = match (
        field("errorKind"),
        field("codexErrorInfo"),
        field("errorName"),
    ) {
        (Some(kind @ "rate_limit"), _, _) if !allowed => kind,
        (Some(kind @ ("billing_error" | "account_on_hold")), _, _) => kind,
        (_, Some(kind @ "usageLimitExceeded"), _) => kind,
        (
            _,
            _,
            Some(
                kind @ ("provider.quota"
                | "provider.free-limit"
                | "provider.go-limit"
                | "provider.budget-limit"
                | "provider.model-budget-limit"
                | "provider.chatgpt-limit"
                | "provider.chatgpt-workspace-limit"),
            ),
        ) => kind,
        _ => return None,
    };
    let resets_at = data["rateLimit"]["resetsAt"].as_u64();
    Some(json!({"kind": kind, "resets_at": resets_at}))
}

/// The same for a client that declares JetBrains' `sessionFailure` capability, from a `_meta`:
/// claude-agent-acp and codex-acp then end the failed turn normally and put the failure in the
/// reply's `_meta.jetbrains.air.sessionFailure` (or in a `session_info_update` when no turn
/// is running), with a category, a severity and the actions offered, and no reset time. In
/// both adapters' tables only `quota_exhausted` is a `limit` with no action (a rate limit
/// offers `retry`, a full context or budget `new_session`); a warning has no action either,
/// so the severity must be `error`. An API key's spend limit is missed here: its text matches
/// none of the SDK's usage-limit prefixes, so Claude reports it as a rate limit.
pub fn typed_usage_limit(meta: &Value) -> Option<Value> {
    let failure = &meta["jetbrains"]["air"]["sessionFailure"];
    let no_action = failure["actions"].as_array().is_some_and(Vec::is_empty);
    (failure["category"] == "limit" && failure["severity"] == "error" && no_action)
        .then(|| json!({"kind": "quota_exhausted", "resets_at": null}))
}

/// Holds an agent's reply text while its prompt turn runs, so a draft that a stop hook (an
/// agent-side check that refuses a reply and makes the agent write it again) replaced never
/// reaches the client. A hook's block has no message of its own on the wire; what shows it is
/// the agent's next message: a text message with a new `messageId`, with no tool call since the
/// last one (measured with claude-agent-acp 0.113.0 and a Stop hook, 2026-12-02).
///
/// - During a turn, a session's updates wait in order; thinking goes on live.
/// - A text message with a new id drops the waiting text of the earlier one: the replaced draft.
/// - What ends a message (any update but text, thinking, usage and the session's title, mode,
///   options or commands; a request such as a permission request; the turn's reply) sends
///   everything waiting first, then itself. Outside a turn nothing waits.
/// - A subagent's updates pass straight through: they neither end nor replace the main
///   conversation's message.
/// - Text without a `messageId` is never dropped, nor any text of a turn after the client sent
///   that session something during it (a steering message, another prompt).
///
/// Cost: text appears at the next tool call or the turn's end, not as it streams. Misses: a
/// rewrite that starts with a tool call releases its draft first, a background task's tool
/// update in the middle of a draft releases the part before it, and nothing is held outside a
/// prompt turn (work the agent starts itself, such as answering a background task). Possible false drop,
/// not seen: Claude Code continuing a reply cut by its output token limit writes the rest as
/// a new message, so the first part would be dropped.
type Waiting = Vec<(Vec<u8>, Option<String>)>;

#[derive(Default)]
pub struct Hold {
    /// Prompt requests waiting for their reply: JSON-RPC id -> session id.
    turns: HashMap<String, String>,
    /// Per session: the waiting lines, each with its text message id when it is text.
    waiting: HashMap<String, Waiting>,
    /// Sessions the client sent something during their turn: nothing of theirs is dropped
    /// until the turn's reply.
    steered: HashSet<String>,
}

impl Hold {
    /// A message from the client: a prompt starts a turn. Anything the client sends a session
    /// during its turn (a steering message, another prompt) stops all dropping in it until the
    /// turn's reply: the agent's next message may answer it, and is no rewrite.
    pub fn from_client(&mut self, message: &Value) {
        if let Some(session) = message["params"]["sessionId"].as_str() {
            if self.turns.values().any(|s| s == session) {
                self.steered.insert(session.to_string());
                for (_, text) in self.waiting.entry(session.to_string()).or_default() {
                    *text = None;
                }
            }
        }
        if message["method"] == "session/prompt" {
            if let (Some(id), Some(session)) =
                (message.get("id"), message["params"]["sessionId"].as_str())
            {
                self.turns.insert(id.to_string(), session.to_string());
            }
        }
    }

    /// A line from the agent: the lines to send the client now, in order, and the event of a
    /// draft dropped, if one was.
    pub fn from_agent(
        &mut self,
        line: &[u8],
        message: Option<&Value>,
    ) -> (Vec<Vec<u8>>, Option<Value>) {
        let Some(message) = message else {
            return (vec![line.to_vec()], None);
        };
        let reply_to = message
            .get("id")
            .filter(|_| message.get("method").is_none());
        if let Some(session) = reply_to.and_then(|id| self.turns.remove(&id.to_string())) {
            if !self.turns.values().any(|s| *s == session) {
                self.steered.remove(&session);
            }
            return (self.release(&session, line), None);
        }
        let Some(session) = message["params"]["sessionId"].as_str() else {
            return (vec![line.to_vec()], None);
        };
        if !self.turns.values().any(|s| s == session) {
            return (self.release(session, line), None);
        }
        if message["method"] != "session/update" {
            // A request (a permission request) ends the message; a notification (a session list
            // change) says nothing about it.
            return if message.get("id").is_some() {
                (self.release(session, line), None)
            } else {
                (vec![line.to_vec()], None)
            };
        }
        let update = &message["params"]["update"];
        if !update["_meta"]["claudeCode"]["parentToolUseId"].is_null() {
            // A subagent's update (claude-agent-acp stamps them): another conversation, which
            // neither ends nor replaces the main one's message.
            return (vec![line.to_vec()], None);
        }
        let waiting = self.waiting.entry(session.to_string()).or_default();
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => {
                let id = update["messageId"]
                    .as_str()
                    .filter(|_| !self.steered.contains(session))
                    .map(String::from);
                let draft = waiting
                    .iter()
                    .find_map(|(_, text)| text.clone().filter(|_| id.is_some() && *text != id));
                if draft.is_some() {
                    waiting.retain(|(_, text)| text.is_none() || *text == id);
                }
                waiting.push((line.to_vec(), id));
                let event = draft.map(|draft| {
                    json!({"event": "draft_dropped", "session": session, "message_id": draft})
                });
                (Vec::new(), event)
            }
            // Thinking streams live: it is never a draft the user is shown twice.
            Some("agent_thought_chunk") => (vec![line.to_vec()], None),
            // What says nothing about the agent's work (usage, the session's title, mode,
            // options or commands) waits in order: delayed, never lost, and it does not end the
            // message.
            Some(
                "usage_update"
                | "session_info_update"
                | "current_mode_update"
                | "config_option_update"
                | "available_commands_update",
            ) => {
                waiting.push((line.to_vec(), None));
                (Vec::new(), None)
            }
            // Anything else ends the message: a tool call, a plan, a subagent or background task
            // started (an Agent call reaches a client with native subagent sessions as
            // `subagent_spawned`, not as a tool call), and any kind not listed here, so an
            // unknown kind shows a draft rather than drops an answer.
            _ => (self.release(session, line), None),
        }
    }

    /// Everything still waiting, when the agent's output ends.
    pub fn release_all(&mut self) -> Vec<Vec<u8>> {
        self.waiting
            .drain()
            .flat_map(|(_, lines)| lines.into_iter().map(|(line, _)| line))
            .collect()
    }

    fn release(&mut self, session: &str, line: &[u8]) -> Vec<Vec<u8>> {
        let waiting = self.waiting.remove(session).unwrap_or_default();
        waiting
            .into_iter()
            .map(|(line, _)| line)
            .chain(std::iter::once(line.to_vec()))
            .collect()
    }
}

pub fn agent_started(agent_pid: Option<u32>) -> Value {
    json!({"event": "agent_started", "agent_pid": agent_pid})
}

pub fn agent_exited(code: i32) -> Value {
    json!({"event": "agent_exited", "code": code})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(id: Value, session: &str) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt",
               "params": {"sessionId": session, "prompt": [{"type": "text", "text": "secret prompt"}]}})
    }

    #[test]
    fn a_prompt_reply_ends_or_fails_its_session_turn() {
        let mut events = Events::default();
        assert_eq!(
            events.observe(Direction::ClientToAgent, &prompt(json!(7), "s1")),
            Vec::<Value>::new()
        );
        assert_eq!(
            events.observe(Direction::ClientToAgent, &prompt(json!("a"), "s2")),
            Vec::<Value>::new()
        );
        let failed = events.observe(
            Direction::AgentToClient,
            &json!({"id": "a", "error": {"code": -32603, "message": "secret detail"}}),
        );
        assert_eq!(
            failed,
            [json!({"event": "turn_failed", "session": "s2", "error": -32603})]
        );
        let ended = events.observe(
            Direction::AgentToClient,
            &json!({"id": 7, "result": {"stopReason": "end_turn"}}),
        );
        assert_eq!(
            ended,
            [json!({"event": "turn_ended", "session": "s1", "stop_reason": "end_turn"})]
        );
        assert_eq!(
            events.observe(Direction::AgentToClient, &json!({"id": 7, "result": {}})),
            Vec::<Value>::new(),
            "a reply ends its turn once"
        );
    }

    fn error(data: Value) -> Value {
        json!({"code": -32603, "message": "Internal error", "data": data})
    }

    #[test]
    fn each_agents_usage_limit_is_named_with_its_reset_time_when_given() {
        // claude-agent-acp: the rateLimit info as Claude Code sends it at a limit.
        let claude = error(json!({"errorKind": "rate_limit", "rateLimit": {
            "status": "rejected", "resetsAt": 1796220000u64, "rateLimitType": "five_hour"}}));
        assert_eq!(
            usage_limit(&claude),
            Some(json!({"kind": "rate_limit", "resets_at": 1796220000u64}))
        );
        let cases = [
            (json!({"errorKind": "billing_error"}), "billing_error"),
            (json!({"errorKind": "account_on_hold"}), "account_on_hold"),
            // An API key's spend limit: HTTP 429 "You have reached your API usage limits".
            (json!({"errorKind": "rate_limit"}), "rate_limit"),
            (
                json!({"message": "out of credits", "codexErrorInfo": "usageLimitExceeded"}),
                "usageLimitExceeded",
            ),
            (
                json!({"service": "session", "errorName": "provider.quota"}),
                "provider.quota",
            ),
            (
                json!({"errorName": "provider.chatgpt-limit"}),
                "provider.chatgpt-limit",
            ),
        ];
        for (data, kind) in cases {
            assert_eq!(
                usage_limit(&error(data)),
                Some(json!({"kind": kind, "resets_at": null})),
                "{kind}"
            );
        }
    }

    #[test]
    fn other_errors_are_no_usage_limit() {
        let others = [
            json!({"code": -32603, "message": "Internal error"}),
            error(json!({"errorKind": "overloaded"})),
            error(
                json!({"errorKind": "rate_limit", "rateLimit": {"status": "allowed", "resetsAt": 1}}),
            ),
            error(json!({"errorKind": "rate_limit", "rateLimit": {"status": "allowed_warning"}})),
            error(json!({"codexErrorInfo": "rateLimitExceeded"})),
            error(json!({"codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 429}}})),
            error(json!({"errorName": "provider.rate-limit"})),
            error(json!({"errorName": "provider.auth"})),
        ];
        for other in others {
            assert_eq!(usage_limit(&other), None, "{other}");
        }
    }

    fn failure_meta(category: &str, severity: &str, actions: Value) -> Value {
        json!({"jetbrains": {"air": {"version": 1, "sessionFailure": {
            "id": "x", "revision": 1, "category": category, "severity": severity,
            "title": "secret title", "actions": actions}}}})
    }

    fn info_update(meta: Value) -> Value {
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1",
            "update": {"sessionUpdate": "session_info_update", "_meta": meta}}})
    }

    #[test]
    fn a_usage_limit_is_logged_in_each_shape_an_agent_reports_it() {
        let mut events = Events::default();
        let limit = |kind: &str, resets_at: Value| json!({"event": "usage_limit", "session": "s1", "kind": kind, "resets_at": resets_at});
        // To a client declaring sessionFailure, a failed turn ends normally with the failure.
        events.observe(Direction::ClientToAgent, &prompt(json!(1), "s1"));
        let reply = json!({"id": 1, "result": {"stopReason": "end_turn",
            "_meta": failure_meta("limit", "error", json!([]))}});
        assert_eq!(
            events.observe(Direction::AgentToClient, &reply),
            [
                json!({"event": "turn_ended", "session": "s1", "stop_reason": "end_turn"}),
                limit("quota_exhausted", Value::Null),
            ]
        );
        // With no turn running, the failure comes as a session update.
        assert_eq!(
            events.observe(
                Direction::AgentToClient,
                &info_update(failure_meta("limit", "error", json!([])))
            ),
            [limit("quota_exhausted", Value::Null)]
        );
        // To any other client, the turn fails with the error.
        events.observe(Direction::ClientToAgent, &prompt(json!(2), "s1"));
        let reply = json!({"id": 2, "error": error(json!({"errorKind": "rate_limit",
            "rateLimit": {"status": "rejected", "resetsAt": 1796220000u64}}))});
        assert_eq!(
            events.observe(Direction::AgentToClient, &reply),
            [
                json!({"event": "turn_failed", "session": "s1", "error": -32603}),
                limit("rate_limit", json!(1796220000u64)),
            ]
        );
    }

    #[test]
    fn other_typed_failures_are_no_usage_limit() {
        for (category, severity, actions) in [
            ("limit", "error", json!(["retry"])),
            ("limit", "error", json!(["new_session"])),
            ("limit", "warning", json!([])),
            ("request", "error", json!([])),
        ] {
            assert_eq!(
                typed_usage_limit(&failure_meta(category, severity, actions)),
                None
            );
        }
        assert_eq!(typed_usage_limit(&Value::Null), None);
    }

    fn chunk(kind: &str, message_id: Option<&str>) -> Value {
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1",
            "update": {"sessionUpdate": kind, "messageId": message_id,
                       "content": {"type": "text", "text": "words"}}}})
    }

    /// Feeds the agent's messages through a hold, returning what the client receives as
    /// (update kind or reply, message id) pairs, and the number of drafts dropped.
    fn client_sees(hold: &mut Hold, agent: &[Value]) -> (Vec<(String, Value)>, usize) {
        let mut seen = Vec::new();
        let mut dropped = 0;
        for message in agent {
            let line = message.to_string().into_bytes();
            let (lines, event) = hold.from_agent(&line, Some(message));
            dropped += usize::from(event.is_some());
            for line in lines {
                let sent: Value = serde_json::from_slice(&line).unwrap();
                let update = &sent["params"]["update"];
                let kind = update["sessionUpdate"]
                    .as_str()
                    .or(sent["method"].as_str())
                    .unwrap_or("reply");
                seen.push((kind.to_string(), update["messageId"].clone()));
            }
        }
        (seen, dropped)
    }

    fn pair(kind: &str, id: Option<&str>) -> (String, Value) {
        (kind.to_string(), json!(id))
    }

    #[test]
    fn a_draft_replaced_in_its_turn_never_reaches_the_client() {
        let mut hold = Hold::default();
        hold.from_client(&prompt(json!(1), "s1"));
        let (seen, dropped) = client_sees(
            &mut hold,
            &[
                chunk("agent_thought_chunk", None),
                chunk("agent_message_chunk", Some("draft")),
                chunk("session_info_update", None),
                chunk("agent_message_chunk", Some("draft")),
                chunk("usage_update", None),
                chunk("agent_message_chunk", Some("rewrite")),
                json!({"jsonrpc": "2.0", "id": 1, "result": {"stopReason": "end_turn"}}),
            ],
        );
        assert_eq!(dropped, 1);
        assert_eq!(
            seen,
            [
                pair("agent_thought_chunk", None),
                pair("session_info_update", None),
                pair("usage_update", None),
                pair("agent_message_chunk", Some("rewrite")),
                pair("reply", None),
            ],
            "thinking goes on live; a title update in the draft releases nothing"
        );
    }

    #[test]
    fn text_before_a_tool_call_or_outside_a_turn_is_kept() {
        let mut hold = Hold::default();
        // Outside a turn nothing waits.
        let (seen, _) = client_sees(&mut hold, &[chunk("agent_message_chunk", Some("a"))]);
        assert_eq!(seen, [pair("agent_message_chunk", Some("a"))]);
        hold.from_client(&prompt(json!(1), "s1"));
        let permission = json!({"jsonrpc": "2.0", "id": 7, "method": "session/request_permission",
            "params": {"sessionId": "s1"}});
        let (seen, dropped) = client_sees(
            &mut hold,
            &[
                chunk("agent_message_chunk", Some("narration")),
                chunk("tool_call", None),
                chunk("agent_message_chunk", Some("more")),
                permission,
                chunk("agent_message_chunk", None),
                chunk("agent_message_chunk", Some("answer")),
                json!({"jsonrpc": "2.0", "id": 1, "result": {"stopReason": "end_turn"}}),
            ],
        );
        assert_eq!(dropped, 0, "text without a message id is never dropped");
        assert_eq!(
            seen,
            [
                pair("agent_message_chunk", Some("narration")),
                pair("tool_call", None),
                pair("agent_message_chunk", Some("more")),
                pair("session/request_permission", None),
                pair("agent_message_chunk", None),
                pair("agent_message_chunk", Some("answer")),
                pair("reply", None),
            ]
        );
    }

    #[test]
    fn a_subagent_started_or_an_unknown_kind_ends_the_message() {
        // Seen in PyCharm, 2026-12-02: text, then an Agent call announced as
        // `subagent_spawned` with no tool call, then the next message.
        for kind in [
            "subagent_spawned",
            "async_task_spawned",
            "kind_from_the_future",
        ] {
            let mut hold = Hold::default();
            hold.from_client(&prompt(json!(1), "s1"));
            let (seen, dropped) = client_sees(
                &mut hold,
                &[
                    chunk("agent_message_chunk", Some("narration")),
                    chunk("usage_update", None),
                    chunk(kind, None),
                    chunk("agent_message_chunk", Some("answer")),
                    json!({"jsonrpc": "2.0", "id": 1, "result": {"stopReason": "end_turn"}}),
                ],
            );
            assert_eq!(dropped, 0, "{kind}");
            assert_eq!(seen.len(), 5, "{kind}: {seen:?}");
        }
    }

    #[test]
    fn text_waiting_when_the_client_steers_is_kept() {
        let mut hold = Hold::default();
        hold.from_client(&prompt(json!(1), "s1"));
        client_sees(&mut hold, &[chunk("agent_message_chunk", Some("answer"))]);
        hold.from_client(
            &json!({"jsonrpc": "2.0", "id": 2, "method": "_session/steering",
            "params": {"sessionId": "s1"}}),
        );
        let (seen, dropped) = client_sees(
            &mut hold,
            &[
                chunk("agent_message_chunk", Some("reply-to-steer")),
                json!({"jsonrpc": "2.0", "id": 1, "result": {"stopReason": "end_turn"}}),
            ],
        );
        assert_eq!(dropped, 0);
        assert_eq!(
            seen,
            [
                pair("agent_message_chunk", Some("answer")),
                pair("agent_message_chunk", Some("reply-to-steer")),
                pair("reply", None),
            ]
        );
    }

    #[test]
    fn a_steer_before_or_inside_the_answer_drops_nothing_until_the_turn_ends() {
        let steer = json!({"jsonrpc": "2.0", "id": 9, "method": "_session/steering",
            "params": {"sessionId": "s1"}});
        let end =
            |id: u64| json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}});
        // Before any text: the answer streams with its id afterwards.
        let mut hold = Hold::default();
        hold.from_client(&prompt(json!(1), "s1"));
        hold.from_client(&steer);
        let (seen, dropped) = client_sees(
            &mut hold,
            &[
                chunk("agent_message_chunk", Some("answer")),
                chunk("agent_message_chunk", Some("reply-to-steer")),
                end(1),
            ],
        );
        assert_eq!((seen.len(), dropped), (3, 0));
        // Between two chunks of one message.
        let mut hold = Hold::default();
        hold.from_client(&prompt(json!(1), "s1"));
        client_sees(&mut hold, &[chunk("agent_message_chunk", Some("answer"))]);
        hold.from_client(&steer);
        let (seen, dropped) = client_sees(
            &mut hold,
            &[
                chunk("agent_message_chunk", Some("answer")),
                chunk("agent_message_chunk", Some("reply-to-steer")),
                end(1),
            ],
        );
        assert_eq!((seen.len(), dropped), (4, 0), "{seen:?}");
        // The next turn drops again.
        hold.from_client(&prompt(json!(2), "s1"));
        let (_, dropped) = client_sees(
            &mut hold,
            &[
                chunk("agent_message_chunk", Some("draft")),
                chunk("agent_message_chunk", Some("rewrite")),
                end(2),
            ],
        );
        assert_eq!(dropped, 1);
    }

    #[test]
    fn a_subagent_or_a_list_change_neither_releases_nor_replaces_the_answer() {
        let mut hold = Hold::default();
        hold.from_client(&prompt(json!(1), "s1"));
        let mut subagent = chunk("agent_message_chunk", Some("toolu_1"));
        subagent["params"]["update"]["_meta"] =
            json!({"claudeCode": {"parentToolUseId": "toolu_1"}});
        let list_change = json!({"jsonrpc": "2.0", "method": "_session/list/changes",
            "params": {"sessionId": "s1"}});
        let (seen, dropped) = client_sees(
            &mut hold,
            &[
                chunk("agent_message_chunk", Some("answer")),
                subagent,
                list_change,
                chunk("agent_message_chunk", Some("answer")),
                json!({"jsonrpc": "2.0", "id": 1, "result": {"stopReason": "end_turn"}}),
            ],
        );
        assert_eq!(dropped, 0);
        assert_eq!(
            seen,
            [
                pair("agent_message_chunk", Some("toolu_1")),
                pair("_session/list/changes", None),
                pair("agent_message_chunk", Some("answer")),
                pair("agent_message_chunk", Some("answer")),
                pair("reply", None),
            ]
        );
    }

    #[test]
    fn what_waits_when_the_agent_ends_is_still_sent() {
        let mut hold = Hold::default();
        hold.from_client(&prompt(json!(1), "s1"));
        let (seen, _) = client_sees(&mut hold, &[chunk("agent_message_chunk", Some("a"))]);
        assert!(seen.is_empty());
        assert_eq!(hold.release_all().len(), 1);
    }

    #[test]
    fn other_messages_make_no_event() {
        let mut events = Events::default();
        let others = [
            (
                Direction::ClientToAgent,
                json!({"id": 1, "method": "session/new", "params": {}}),
            ),
            (
                Direction::AgentToClient,
                json!({"id": 1, "result": {"sessionId": "s"}}),
            ),
            (
                Direction::AgentToClient,
                json!({"method": "session/update", "params": {}}),
            ),
            // The agent's own requests reuse the client's id space: a reply to one is no turn.
            (
                Direction::AgentToClient,
                json!({"id": 9, "method": "session/request_permission"}),
            ),
            (Direction::ClientToAgent, json!({"id": 9, "result": {}})),
        ];
        for (direction, message) in others {
            assert_eq!(
                events.observe(direction, &message),
                Vec::<Value>::new(),
                "{message}"
            );
        }
    }
}
