//! The proactive desk: work that starts without a user request.
//!
//! * [`reactor`]: the background worker that watches the market, runs the
//!   user's triggers and active mandates, and writes the morning briefs;
//! * [`push`]: Web Push (VAPID and the `aes128gcm` payload encryption);
//! * [`scan`]: the round-robin positions of the bounded reactor passes.
//!
//! Both run only while `DESK_V2_ENABLED` and `DESK_V2_PROACTIVE_ENABLED` are
//! true. Every rule is deterministic: SQL and exact decimals decide when a
//! card is due, and no model call is made by this module.
pub mod push;
pub mod reactor;
pub mod scan;
