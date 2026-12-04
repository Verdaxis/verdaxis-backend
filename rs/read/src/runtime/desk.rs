//! Release-switched desk routes and the process-lifetime desk model client.
use std::sync::Arc;

use axum::{Router, middleware};

use crate::{
    AppState,
    auth::limits::SharedLimits,
    desk::{
        llm::{DeskModel, mistral::MistralDeskClient},
        orchestrator::DeskRuntime,
        routes::{admin_routes, user_routes},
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

/// The desk routes are mounted only when the switch is on, the model client
/// started and the Phase 2 token settings exist.
pub fn mounts(app: &AppState) -> bool {
    app.config.phase2.desk.enabled && app.desk_model.is_some() && app.phase2.is_some()
}

/// The desk user routes and the admin routes behind the shared admin quota.
pub(crate) fn routes(app: &AppState, limits: SharedLimits) -> Option<Router> {
    if !mounts(app) {
        return None;
    }
    let runtime = DeskRuntime {
        app: app.clone(),
        model: app.desk_model.as_ref()?.clone(),
    };
    let admin = admin_routes(runtime.clone()).route_layer(middleware::from_fn_with_state(
        limits,
        super::offboarding::admin_quota,
    ));
    Some(user_routes(runtime).merge(admin))
}
