//! Buying preferences live on the authenticated user's existing Desk profile.
use super::*;
use verdaxis_read::desk::profile::{ProcurementPreferences, procurement_preferences};

const PROFILE: &str = "/api/desk/profile";
const CAPABILITIES: &str = "/api/desk/capabilities";

pub(super) fn procurement_switch(f: &mut Fixture, enabled: bool) {
    let mut app = f.state.clone();
    let desk = &mut Arc::make_mut(&mut app.config).phase2.desk;
    desk.procurement_enabled = enabled;
    // Advisory checks are independent of the alert and mandate reactor.
    desk.proactive_enabled = false;
    let runtime = DeskRuntime {
        app,
        model: f.model.clone(),
        voice: None,
    };
    f.router = user_routes(runtime.clone()).merge(admin_routes(runtime));
}

async fn capabilities(f: &Fixture, user: Uuid) -> Value {
    let (status, body) = f.send(Method::GET, CAPABILITIES, Some(user), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn profile(f: &Fixture, user: Uuid) -> Value {
    let (status, body) = f.send(Method::GET, PROFILE, Some(user), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn save(f: &Fixture, user: Uuid, update: Value, expected: StatusCode) -> Value {
    let (status, body) = f.send(Method::PUT, PROFILE, Some(user), Some(update)).await;
    assert_eq!(status, expected, "{body}");
    body
}

fn preferences() -> Value {
    json!({"compliance_posture":{"region":"EU","procurement":{
        "allow_split":true,"max_quote_age_minutes":90,"minimum_net_split_savings_usd":"72.50",
    }}})
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn procurement_is_buyer_only_and_advisory_and_obeys_the_desk_pause() {
    let mut f = Fixture::new().await;
    assert!(
        capabilities(&f, f.buyer)
            .await
            .get("procurement_enabled")
            .is_none()
    );
    let denied = save(&f, f.buyer, preferences(), StatusCode::SERVICE_UNAVAILABLE).await;
    assert_eq!(denied["detail"]["code"], "DESK_PROCUREMENT_OFF");

    procurement_switch(&mut f, true);
    let buyer = capabilities(&f, f.buyer).await;
    assert_eq!(buyer["procurement_enabled"], true);
    assert_eq!(buyer["proactive_enabled"], false);
    assert!(
        capabilities(&f, f.supplier)
            .await
            .get("procurement_enabled")
            .is_none()
    );
    let denied = save(&f, f.supplier, preferences(), StatusCode::FORBIDDEN).await;
    assert_eq!(denied["detail"]["code"], "BUYER_REQUIRED");
    let saved = save(&f, f.buyer, preferences(), StatusCode::OK).await;
    assert_eq!(
        saved["compliance_posture"],
        preferences()["compliance_posture"]
    );
    let read = profile(&f, f.buyer).await;
    assert_eq!(read, saved);
    let prefs = procurement_preferences(&read).unwrap();
    assert!(prefs.allow_split);
    assert_eq!(prefs.max_quote_age_minutes, Some(90));
    assert_eq!(
        prefs.minimum_net_split_savings_usd,
        Some(rust_decimal::Decimal::new(7250, 2))
    );
    for user in [f.other_buyer, f.supplier] {
        assert_eq!(profile(&f, user).await["compliance_posture"], json!({}));
    }
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_proposals").await,
        0
    );
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_mandates").await,
        0
    );
    assert_eq!(f.model.calls(), 0);

    assert_eq!(f.control(true).await.0, StatusCode::OK);
    let paused = capabilities(&f, f.buyer).await;
    assert_eq!(paused["paused"], true);
    assert!(paused.get("procurement_enabled").is_none());
    let denied = save(&f, f.buyer, preferences(), StatusCode::LOCKED).await;
    assert_eq!(denied["detail"]["code"], "DESK_PAUSED");
    assert_eq!(f.control(false).await.0, StatusCode::OK);
    assert_eq!(profile(&f, f.buyer).await, saved);
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn procurement_round_trips_when_hidden_and_rejects_invalid_updates_atomically() {
    let mut f = Fixture::new().await;
    procurement_switch(&mut f, true);
    let before = save(&f, f.buyer, preferences(), StatusCode::OK).await;
    for invalid in [
        json!({"allow_split":"yes"}),
        json!({"max_quote_age_minutes":10081}),
        json!({"minimum_net_split_savings_usd":"0.001"}),
        json!({"minimum_net_split_savings_usd":12.5}),
    ] {
        let body = json!({"preferred_hubs":[POINT],"compliance_posture":{"procurement":invalid}});
        let refused = save(&f, f.buyer, body, StatusCode::UNPROCESSABLE_ENTITY).await;
        assert_eq!(refused["detail"]["code"], "INVALID_DESK_REQUEST");
    }
    assert_eq!(profile(&f, f.buyer).await, before);
    assert_eq!(
        f.count("SELECT count(*) FROM public.desk_audit_events WHERE kind='profile_updated'")
            .await,
        1
    );

    procurement_switch(&mut f, false);
    let mut echoed = preferences();
    echoed["preferred_hubs"] = json!([POINT]);
    let read = save(&f, f.buyer, echoed, StatusCode::OK).await;
    assert_eq!(read["preferred_hubs"], json!([POINT]));
    let ordinary = json!({"fleet_defaults":{"vessel_name":"Aurora"}});
    let read = save(&f, f.buyer, ordinary, StatusCode::OK).await;
    assert_eq!(read["compliance_posture"], before["compliance_posture"]);
    let legacy = json!({"compliance_posture":{"region":"UK"}});
    let read = save(&f, f.buyer, legacy, StatusCode::OK).await;
    assert_eq!(read["compliance_posture"]["region"], "UK");
    assert_eq!(
        read["compliance_posture"]["procurement"],
        before["compliance_posture"]["procurement"]
    );

    let clear = json!({"compliance_posture":{"region":"UK","procurement":{
        "allow_split":false,"max_quote_age_minutes":null,"minimum_net_split_savings_usd":null,
    }}});
    save(&f, f.buyer, clear.clone(), StatusCode::SERVICE_UNAVAILABLE).await;
    assert_eq!(profile(&f, f.buyer).await, read);
    procurement_switch(&mut f, true);
    let split_off =
        json!({"compliance_posture":{"region":"UK","procurement":{"allow_split":false}}});
    let read = save(&f, f.buyer, split_off, StatusCode::OK).await;
    let mut expected = procurement_preferences(&before).unwrap();
    expected.allow_split = false;
    assert_eq!(procurement_preferences(&read).unwrap(), expected);
    let cleared = save(&f, f.buyer, clear, StatusCode::OK).await;
    assert_eq!(
        procurement_preferences(&cleared).unwrap(),
        ProcurementPreferences::default()
    );
    assert_eq!(cleared["fleet_defaults"]["vessel_name"], "Aurora");
    assert_eq!(cleared["preferred_hubs"], json!([POINT]));
    f.assert_chain_valid().await;
}
