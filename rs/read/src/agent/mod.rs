//! Agent foundations. Route and decision-loop admission are separate concerns.
pub mod audit;
mod confirm;
pub(crate) mod draft_lock;
pub(crate) mod draft_user_limit;
pub mod llm;
pub mod routes;
pub mod tools;
pub mod turn;
pub mod voice;
mod voice_call;
