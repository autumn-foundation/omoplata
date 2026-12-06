//! The git **wire protocol** over the local (`file://`) transport (§3 P8).
//!
//! Design doc §3 P8: *"Git interoperability is non-negotiable. omoplata reads and
//! writes the git object format **and wire protocol**."* This module implements
//! the wire protocol — real pkt-line `upload-pack` (fetch) and `receive-pack`
//! (push) clients — over the **local transport** git uses for `file://` URLs
//! and local paths: the client spawns the server-side `git upload-pack` or
//! `git receive-pack` process and speaks pkt-line over its stdio. It is the same protocol code the networked (`http`/`ssh`)
//! transports would drive; only the process/socket plumbing differs, and the
//! networked transports (not offline-testable here) are documented as future work
//! in the crate ADR.
//!
//! - [`pkt`] — the pkt-line framing codec (`write_pkt_line`/`read_pkt_line`,
//!   flush/delim/response-end handling, ref-line parsing).
//! - [`fetch`] — the `upload-pack` fetch client ([`fetch_local`]): ref
//!   advertisement, `want`/`done` negotiation, raw packfile receipt, and import
//!   through the I9 gate.
//! - [`push`] — the `receive-pack` push client ([`push_local`]): ref-update
//!   commands decided locally (fast-forward unless forced), a whole-object
//!   packfile of exactly what the remote lacks, and report-status.

pub mod fetch;
pub mod pkt;
pub mod push;

pub use fetch::{decode_wire_pack, fetch_local, WireFetch};
pub use pkt::{
    read_pkt, read_pkt_line, write_flush, write_pkt_line, PktLine, FLUSH_PKT, MAX_PAYLOAD,
};
pub use push::{
    decide_update, full_dst, objects_to_send, push_local, resolve_src, Decision, RefResult,
    RefStatus, RefUpdate, Refspec, Rejection, WirePush,
};
