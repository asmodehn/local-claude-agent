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
    /// The event this message completes, if any: the end of a prompt turn.
    pub fn observe(&mut self, direction: Direction, message: &Value) -> Option<Value> {
        let id = message.get("id")?.to_string();
        let method = message.get("method").and_then(Value::as_str);
        match (direction, method) {
            (Direction::ClientToAgent, Some("session/prompt")) => {
                let session = message["params"]["sessionId"].as_str()?;
                self.prompts.insert(id, session.to_string());
                None
            }
            (Direction::AgentToClient, None) => {
                let session = self.prompts.remove(&id)?;
                Some(match message.get("error") {
                    Some(error) => {
                        json!({"event": "turn_failed", "session": session, "error": error.get("code")})
                    }
                    None => json!({
                        "event": "turn_ended",
                        "session": session,
                        "stop_reason": message["result"]["stopReason"].as_str(),
                    }),
                })
            }
            _ => None,
        }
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
            None
        );
        assert_eq!(
            events.observe(Direction::ClientToAgent, &prompt(json!("a"), "s2")),
            None
        );
        let failed = events.observe(
            Direction::AgentToClient,
            &json!({"id": "a", "error": {"code": -32603, "message": "secret detail"}}),
        );
        assert_eq!(
            failed,
            Some(json!({"event": "turn_failed", "session": "s2", "error": -32603}))
        );
        let ended = events.observe(
            Direction::AgentToClient,
            &json!({"id": 7, "result": {"stopReason": "end_turn"}}),
        );
        assert_eq!(
            ended,
            Some(json!({"event": "turn_ended", "session": "s1", "stop_reason": "end_turn"}))
        );
        assert_eq!(
            events.observe(Direction::AgentToClient, &json!({"id": 7, "result": {}})),
            None,
            "a reply ends its turn once"
        );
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
            assert_eq!(events.observe(direction, &message), None, "{message}");
        }
    }
}
