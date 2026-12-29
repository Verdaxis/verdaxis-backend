//! The proactive desk: work that starts without a user request.
//!
//! * [`booking`]: manual booking reminders, independent of market monitoring;
//! * [`reactor`]: the background worker that watches the market, runs the
//!   user's triggers and active mandates, and writes the morning briefs;
//! * [`push`]: Web Push (VAPID and the `aes128gcm` payload encryption);
//! * [`scan`]: the round-robin positions of the bounded reactor passes.
//!
//! The booking worker uses the watch switch. It can run with the market
//! reactor and push switched off. Only the opt-in intelligence worker calls a model.
pub mod booking;
pub mod intelligence;
pub mod push;
pub mod reactor;
pub mod scan;
