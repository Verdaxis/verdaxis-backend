//! Release-switched assistant routes, the process-lifetime model transport and
//! the voice token issuer.
use std::sync::Arc;

use axum::{Router, middleware};

use crate::{
    AppState,
    agent::{
        llm::MistralClient,
        routes::RouteState,
        turn::ModelClient,
        voice::{GeminiTokenIssuer, VoiceTokenIssuer},
    },
    auth::limits::SharedLimits,
};

use super::agent_config::AgentOptions;

pub const SWITCH: &str = "AGENT_ENABLED";
pub const VOICE_SWITCH: &str = "AGENT_VOICE_ENABLED";

pub(crate) fn startup_model(options: &AgentOptions) -> Option<Arc<dyn ModelClient>> {
    if !options.enabled {
        return None;
    }
    match MistralClient::from_environment() {
        Ok(client) => Some(Arc::new(client)),
        Err(code) => {
            tracing::warn!(error_code = ?code, "assistant routes not mounted");
            None
        }
    }
}

/// The voice issuer exists only when both switches are on and the Gemini key
/// is accepted. A missing or rejected key emits one code-only warning.
pub(crate) fn startup_voice(options: &AgentOptions) -> Option<Arc<dyn VoiceTokenIssuer>> {
    if !options.enabled || !options.voice_enabled {
        return None;
    }
    match GeminiTokenIssuer::from_environment() {
        Ok(issuer) => Some(Arc::new(issuer)),
        Err(code) => {
            tracing::warn!(error_code = ?code, "assistant voice routes not mounted");
            None
        }
    }
}

/// All assistant routes remain absent unless both startup gates succeed.
pub fn mounts(app: &AppState) -> bool {
    app.config.phase2.agent.enabled && app.agent_model.is_some() && app.phase2.is_some()
}

/// The voice routes also need the voice switch and an accepted Gemini key.
pub fn voice_mounts(app: &AppState) -> bool {
    mounts(app) && app.agent_voice.is_some()
}

pub(crate) fn routes(app: &AppState, limits: SharedLimits) -> Option<Router> {
    if !mounts(app) {
        return None;
    }
    let state = RouteState {
        app: app.clone(),
        model_client: app.agent_model.as_ref()?.clone(),
        voice_issuer: app.agent_voice.clone(),
    };
    let admin = crate::agent::routes::admin_routes(state.clone()).route_layer(
        middleware::from_fn_with_state(limits, super::offboarding::admin_quota),
    );
    Some(crate::agent::routes::user_routes(state).merge(admin))
}
