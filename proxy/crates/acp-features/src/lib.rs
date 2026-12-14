//! Features shared by every ACP agent: credential switching, limit detection, the agent log.
//!
//! No I/O lives here, so the crate can join the goose fork's workspace unchanged: the proxy
//! in this repository and goose's ACP provider both call it.

use std::collections::HashMap;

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
