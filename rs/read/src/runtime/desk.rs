//! Release-switched desk routes, the process-lifetime desk model client, the
//! live voice model factory and the Web Push service.
use std::sync::Arc;

use axum::{Router, middleware};

use crate::{
    AppState,
    auth::limits::SharedLimits,
    desk::{
        llm::{DeskModel, mistral::MistralDeskClient},
        orchestrator::DeskRuntime,
        proactive::push::PushService,
        routes::{admin_routes, user_routes},
        voice::{VoiceRuntime, VoiceSessionFactory, gemini::GeminiLiveFactory},
    },
};

use super::desk_config::DeskOptions;

/// The desk model client exists only while `DESK_V2_ENABLED` is true and the
/// Mistral key is accepted. A missing or rejected key emits one code-only
/// warning and leaves every desk route unmounted.
pub(crate) fn startup_model(options: &DeskOptions) -> Option<Arc<dyn DeskModel>> {
    if !options.enabled {
        return None;
    }
    match MistralDeskClient::from_environment() {
        Ok(client) => Some(Arc::new(client)),
        Err(code) => {
            tracing::warn!(error_code = code.as_str(), "desk routes not mounted");
            None
        }
    }
}

/// The voice model factory exists only while `DESK_V2_ENABLED` and
/// `DESK_V2_VOICE_ENABLED` are true and `GEMINI_API_KEY` is accepted. A
/// missing or rejected key emits one code-only warning and leaves the voice
/// socket unmounted. The key is never logged.
pub(crate) fn startup_voice(options: &DeskOptions) -> Option<Arc<dyn VoiceSessionFactory>> {
    if !(options.enabled && options.voice_enabled) {
        return None;
    }
    match GeminiLiveFactory::from_environment(&options.voice_model, &options.voice_name) {
        Ok(factory) => Some(Arc::new(factory)),
        Err(code) => {
            tracing::warn!(error_code = code.as_str(), "desk voice not mounted");
            None
        }
    }
}

/// The Web Push service exists only while `DESK_V2_ENABLED` and
/// `DESK_V2_PROACTIVE_ENABLED` are true and both VAPID keys are set and
/// accepted. A rejected key pair emits one code-only warning and leaves push
/// off; the keys are never logged.
pub(crate) fn startup_push(options: &DeskOptions) -> Option<PushService> {
    if !(options.enabled && options.proactive_enabled) {
        return None;
    }
    match PushService::from_options(options) {
        Ok(service) => service,
        Err(code) => {
            tracing::warn!(error_code = code, "desk push not started");
            None
        }
    }
}

/// True when the proactive reactor and the feed stream may run: the desk is
/// mounted and `DESK_V2_PROACTIVE_ENABLED` is true.
pub fn proactive_mounts(app: &AppState) -> bool {
    mounts(app) && app.config.phase2.desk.proactive_enabled
}

/// Manual voyage requirements and booking reminders do not need the mandate reactor.
pub fn watches_mounts(app: &AppState) -> bool {
    mounts(app) && app.config.phase2.desk.watches_enabled
}

/// The desk routes are mounted only when the switch is on, the model client
/// started and the Phase 2 token settings exist.
pub fn mounts(app: &AppState) -> bool {
    app.config.phase2.desk.enabled && app.desk_model.is_some() && app.phase2.is_some()
}

/// The voice socket is mounted only with the desk, while the voice switch is
/// on and the voice model factory started.
pub fn voice_mounts(app: &AppState) -> bool {
    mounts(app) && app.config.phase2.desk.voice_enabled && app.desk_voice.is_some()
}

/// The desk user routes and the admin routes behind the shared admin quota.
pub(crate) fn routes(app: &AppState, limits: SharedLimits) -> Option<Router> {
    if !mounts(app) {
        return None;
    }
    let voice = if voice_mounts(app) {
        app.desk_voice.clone().map(VoiceRuntime::new)
    } else {
        None
    };
    let runtime = DeskRuntime {
        app: app.clone(),
        model: app.desk_model.as_ref()?.clone(),
        voice,
    };
    let admin = admin_routes(runtime.clone()).route_layer(middleware::from_fn_with_state(
        limits,
        super::offboarding::admin_quota,
    ));
    Some(user_routes(runtime).merge(admin))
}
