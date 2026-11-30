//! Features shared by every ACP agent: credential switching, limit detection, the agent log.
//!
//! No I/O lives here, so the crate can join the goose fork's workspace unchanged: the proxy
//! in this repository and goose's ACP provider both call it.
