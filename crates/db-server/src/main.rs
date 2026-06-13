//! `db-server` — network daemon wrapping `db-engine`.
//!
//! Phase 0 placeholder. Later phases add: an async (`tokio`) session layer, auth,
//! and a wire protocol. The pragmatic option is to speak the PostgreSQL wire
//! protocol (`pgwire`) for instant ecosystem leverage, reserving custom-protocol
//! effort for the voice/messaging app where it differentiates.

fn main() {
    println!("db-server: Phase 0 scaffold — session layer & wire protocol not yet implemented.");
}
