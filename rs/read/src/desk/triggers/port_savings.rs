//! A buyer can ask once about a saved comparison. The comparison ID names
//! the decision, including an immediate result. A retry can neither change
//! the deadline nor re-enable a spent or cancelled decision.
use super::{
    StoredTrigger, TriggerKind,
    one_shot::{self, Opportunity},
    owned_triggers,
};
use crate::{
    ApiError, AppState,
    auth::AuthenticatedTransaction,
    desk::{
        DeskActor, amounts,
        artifacts::{DeskArtifact, Provenance},
        audit::AuditKind,
        conflict, invalid_request,
        orchestrator::{
            DeskRuntime,
            port_voyage::{self, Source},
        },
        routes::{Gate, append_audit, authenticated, body, desk_actor, respond, user_event},
        tools::port_comparison::{self, Baseline, Evidence, Terms, Voyage},
    },
};
use axum::{
    extract::{Path, Request, State},
    http::{HeaderValue, header},
    response::Response,
};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

pub(super) const PATH: &str = "/api/desk/triggers/from-comparison/{artifact_id}";

/// The historical comparison shown to the buyer belongs to one opportunity,
/// even after the underlying offer disappears or the saved alert is removed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub trigger_id: Uuid,
    pub expires_at: DateTime<Utc>,
    pub comparison: Evidence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voyage: Option<Voyage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<Baseline>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    expires_at: String,
}

pub(super) fn immutable() -> ApiError {
    invalid_request(
        "Start a one-time alert from a saved port comparison. To change it, cancel the old alert first.",
    )
}

pub(super) fn changed() -> ApiError {
    conflict(
        "PORT_COMPARISON_CHANGED",
        "Recheck the comparison and its costs before starting an alert.",
    )
}

fn has_target(terms: &Terms) -> bool {
    terms
        .min_net_savings_usd
        .as_deref()
        .and_then(amounts::parse_exact)
        .is_some_and(|value| value > rust_decimal::Decimal::ZERO)
}

pub(super) fn enabled(app: &AppState, actor: DeskActor) -> bool {
    let desk = &app.config.phase2.desk;
    desk.proactive_enabled && port_comparison::eligible(desk, actor)
}

fn unavailable() -> ApiError {
    conflict(
        "PORT_SAVINGS_UNAVAILABLE",
        "Port alerts are unavailable for this account.",
    )
}

// Source remains private. The buyer approves the exact SPOT terms and
// booking deadline. Never derive identity from the displayed vessel name.
struct Link {
    source: Source,
    voyage: Voyage,
}

impl Link {
    fn read(config: &Value) -> Result<Option<Self>, ApiError> {
        match (config.get("voyage_source"), config.get("voyage")) {
            (None, None) => Ok(None),
            (Some(source), Some(voyage)) => Ok(Some(Self {
                source: serde_json::from_value(source.clone()).map_err(|_| changed())?,
                voyage: serde_json::from_value(voyage.clone()).map_err(|_| changed())?,
            })),
            _ => Err(changed()),
        }
    }

    async fn current(
        &self,
        conn: &mut PgConnection,
        app: &AppState,
        actor: DeskActor,
        terms: &Terms,
        deadline: DateTime<Utc>,
    ) -> Result<bool, ApiError> {
        if !app.config.phase2.desk.port_voyage_savings_configured()
            || deadline > self.voyage.cutoff_at
            || deadline <= Utc::now()
        {
            return Ok(false);
        }
        port_voyage::matches(conn, app, actor, self.source, &self.voyage, terms).await
    }
}

pub(super) fn display(config: &Value) -> Option<Voyage> {
    Link::read(config).ok().flatten().map(|link| link.voyage)
}

fn receipt(trigger: &StoredTrigger, deadline: DateTime<Utc>) -> Result<Value, ApiError> {
    if trigger.kind != TriggerKind::PortSavings || trigger.expires_at != Some(deadline) {
        return Err(conflict(
            "TRIGGER_CHANGED",
            "This comparison already has a different decision.",
        ));
    }
    let mut response = json!({"trigger":trigger.to_json()});
    if response["trigger"]["watch_status"] == "already_met" {
        response["comparison"] = trigger.config["decision"].clone();
    }
    Ok(response)
}

pub(super) async fn save(
    State(runtime): State<DeskRuntime>,
    Path(id): Path<Uuid>,
    request: Request,
) -> Response {
    let app = runtime.app.clone();
    let headers = request.headers().clone();
    let input = body::<Start>(request).await;
    let result = authenticated(
        &runtime,
        &headers,
        "POST",
        PATH,
        Gate::ActiveTrader,
        move |tx| {
            Box::pin(async move {
                let actor = desk_actor(tx)?;
                if !enabled(&app, actor) {
                    return Err(unavailable());
                }
                save_in(tx, &app, actor, id, input?).await
            })
        },
    )
    .await;
    let mut response = respond(result);
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

/// The application takes a user lock before entering this transaction. Other
/// saves, cancellations and chat submissions for this owner must wait for it.
async fn save_in(
    tx: &mut AuthenticatedTransaction<'_>,
    app: &AppState,
    actor: DeskActor,
    id: Uuid,
    input: Start,
) -> Result<Value, ApiError> {
    let deadline = parse_deadline(&input.expires_at)?;
    if let Some(existing) =
        one_shot::prior(tx.connection(), actor, id, TriggerKind::PortSavings).await?
    {
        return receipt(&existing, deadline);
    }
    let (terms, observed, link) = saved_terms(tx.connection(), actor, id).await?;
    if !has_target(&terms) {
        return Err(invalid_request(
            "Choose a positive net savings target in USD before starting an alert.",
        ));
    }
    let now = Utc::now();
    if deadline <= now || deadline > now + Duration::hours(24) {
        return Err(invalid_request(
            "Choose a future alert deadline within 24 hours.",
        ));
    }
    // A slow tab must not silently add time to what the buyer reviewed.
    // Retries above are receipts for an earlier decision, never new starts.
    if observed > now || deadline - observed > Duration::hours(24) {
        return Err(changed());
    }
    if let Some(link) = &link {
        if !app.config.phase2.desk.port_voyage_savings_configured()
            || !one_shot::controls_ready(tx.connection()).await?
        {
            return Err(unavailable());
        }
        if !link
            .current(tx.connection(), app, actor, &terms, deadline)
            .await?
        {
            return Err(changed());
        }
    }
    for row in owned_triggers(tx.connection(), &actor).await? {
        if row.kind == TriggerKind::PortSavings {
            let other: Terms =
                serde_json::from_value(row.config["terms"].clone()).map_err(|_| changed())?;
            if same_route(&terms, &other) {
                return Err(conflict(
                    "TRIGGER_EXISTS",
                    "An alert already covers these ports, fuel and quantity. Cancel it before changing the costs.",
                ));
            }
        }
    }

    let comparison = port_comparison::read(tx.connection(), app, actor, Utc::now(), terms).await?;
    let decision_at = Utc::now();
    if deadline <= decision_at {
        return Err(changed());
    }
    let met = comparison.qualifies(decision_at);
    let mut config = json!({"terms":comparison.terms});
    if let Some(link) = link {
        config["voyage_source"] = json!(link.source);
        config["voyage"] = json!(link.voyage);
    }
    if met {
        // A successful comparison is already the answer. Store it once for a
        // lost HTTP reply. It never acquires a wake or an active alert slot.
        config["decision"] = json!(comparison);
    } else {
        config["baseline"] = json!(comparison.baseline(decision_at));
    }

    let trigger = one_shot::insert(
        tx.connection(),
        actor,
        one_shot::Approval {
            id,
            kind: TriggerKind::PortSavings,
            config,
            deadline,
            decision_at,
        },
    )
    .await?;
    if met
        && recheck(
            tx.connection(),
            app,
            actor,
            &comparison,
            deadline,
            &trigger.config,
        )
        .await?
        .is_none()
    {
        return Err(changed());
    }
    if deadline <= Utc::now() {
        return Err(changed());
    }
    receipt(&trigger, deadline)
}

fn parse_deadline(text: &str) -> Result<DateTime<Utc>, ApiError> {
    // PostgreSQL stores microseconds. Reject a finer request rather than
    // truncate it and make an otherwise identical retry look like an edit.
    DateTime::parse_from_rfc3339(text)
        .ok()
        .filter(|value| {
            (text.ends_with('Z') || text.ends_with("+00:00"))
                && value.timestamp_subsec_nanos().is_multiple_of(1_000)
        })
        .map(|value| value.with_timezone(&Utc))
        .ok_or_else(|| invalid_request("Specify the UTC alert deadline."))
}

fn same_route(left: &Terms, right: &Terms) -> bool {
    left.market_product == right.market_product
        && left.planned_port == right.planned_port
        && left.alternate_port == right.alternate_port
        && amounts::parse_exact(&left.quantity_mt) == amounts::parse_exact(&right.quantity_mt)
}

/// The user's click chooses one saved artifact. A correction in this thread
/// makes the earlier comparison ineligible even if its quotes are still fresh.
/// A mutable voyage also needs its original identity and displayed booking
/// deadline. Older linked comparisons lack that scope and need a fresh check.
async fn saved_terms(
    conn: &mut PgConnection,
    actor: DeskActor,
    id: Uuid,
) -> Result<(Terms, DateTime<Utc>, Option<Link>), ApiError> {
    let (
        DeskArtifact::PortComparison {
            comparison,
            voyage_linked,
            voyage,
            ..
        },
        source,
    ) = one_shot::saved_card(conn, actor, id, TriggerKind::PortSavings).await?
    else {
        return Err(changed());
    };
    if comparison.availability_window != "SPOT" {
        return Err(changed());
    }
    let link = match (voyage_linked, source, voyage) {
        (Some(true), Some(source), Some(voyage)) => Some(Link { source, voyage }),
        (None | Some(false), None, None) => None,
        _ => return Err(changed()),
    };
    Ok((comparison.terms, comparison.as_of, link))
}

pub(in crate::desk) fn validity(
    comparison: &Evidence,
    deadline: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    if now >= deadline || !comparison.qualifies(now) {
        return None;
    }
    Some(
        deadline
            .min(comparison.planned.as_ref()?.expires_at)
            .min(comparison.alternate.as_ref()?.expires_at),
    )
}

/// A second read may be later, but not cheaper, thinner, older or based
/// on a different quote. The next pass can qualify the new economics.
fn confirmed(
    original: &Evidence,
    mut fresh: Evidence,
    deadline: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    if fresh.as_of < original.as_of || fresh.as_of > now {
        return None;
    }
    fresh.as_of = original.as_of;
    if fresh != *original {
        return None;
    }
    validity(original, deadline, now)
}

pub(in crate::desk) async fn recheck(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    original: &Evidence,
    deadline: DateTime<Utc>,
    config: &Value,
) -> Result<Option<DateTime<Utc>>, ApiError> {
    let now = Utc::now();
    if !enabled(app, actor) || validity(original, deadline, now).is_none() {
        return Ok(None);
    }
    if let Some(link) = Link::read(config)?
        && !link
            .current(conn, app, actor, &original.terms, deadline)
            .await?
    {
        return Ok(None);
    }
    let fresh = port_comparison::read(conn, app, actor, now, original.terms.clone()).await?;
    Ok(confirmed(original, fresh, deadline, Utc::now()))
}

/// A watch change permanently ends its unspent alerts, including when
/// setup is switched off. Spent outcomes retain their original receipts.
pub(in crate::desk) async fn revoke(
    conn: &mut PgConnection,
    actor: DeskActor,
    watch_id: Uuid,
) -> Result<usize, ApiError> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE public.desk_proactive_triggers SET enabled=false, updated_at=clock_timestamp()
          WHERE user_id=$1 AND organization_id=$2 AND kind='port_savings'
            AND enabled AND last_fired_at IS NULL AND expires_at>clock_timestamp()
            AND config->'voyage_source'->>'watch_id'=$3 RETURNING id",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(watch_id.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(|_| ApiError::database())?;
    for id in &ids {
        let event = user_event(
            &actor,
            AuditKind::TriggerUpdated,
            json!({"trigger":{"id":id,"kind":TriggerKind::PortSavings,"watch_status":"inactive"},"reason":"voyage_changed"}),
        );
        append_audit(conn, event).await?;
    }
    Ok(ids.len())
}

pub(super) async fn opportunity(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    trigger: &StoredTrigger,
    now: DateTime<Utc>,
) -> Result<Option<Opportunity>, ApiError> {
    let Some(deadline) = trigger.expires_at else {
        return Ok(None);
    };
    let terms: Terms =
        serde_json::from_value(trigger.config["terms"].clone()).map_err(|_| changed())?;
    if !has_target(&terms) {
        return Ok(None);
    }
    let link = Link::read(&trigger.config)?;
    if let Some(link) = &link
        && !link.current(conn, app, actor, &terms, deadline).await?
    {
        return Ok(None);
    }
    let comparison = port_comparison::read(conn, app, actor, now.max(Utc::now()), terms).await?;
    let fired = now.max(Utc::now());
    let Some(until) = validity(&comparison, deadline, fired) else {
        return Ok(None);
    };
    let Some(result) = &comparison.result else {
        return Ok(None);
    };
    let summary = format!(
        "At {} UTC, {} was USD {} cheaper than {} for {} MT after your costs. Recheck both offers before deciding.",
        comparison.as_of.format("%Y-%m-%d %H:%M:%S"),
        comparison.terms.alternate_port,
        result.net_savings_usd,
        comparison.terms.planned_port,
        comparison.terms.quantity_mt
    );
    let card = DeskArtifact::ProactiveOpportunity {
        artifact_id: Uuid::new_v4(),
        trigger_kind: trigger.kind.as_str().to_owned(),
        headline: "Port comparison".to_owned(),
        summary: summary.clone(),
        morning_brief: None,
        physical_offer_alert: None,
        annual_availability: None,
        price_alert: None,
        savings_usd_per_mt: None,
        recommended_proposal_id: None,
        provenance: Provenance::Live,
        port_savings: Some(Box::new(Notice {
            trigger_id: trigger.id,
            expires_at: deadline,
            voyage: link.map(|saved| saved.voyage),
            baseline: Baseline::verified(
                &trigger.config["baseline"],
                trigger.created_at,
                &comparison,
                &app.policy,
            ),
            comparison,
        })),
    };
    Ok(Some(Opportunity {
        until,
        summary,
        card,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::triggers::{MIN_COOLDOWN_SECONDS, one_shot::project};

    #[test]
    fn a_partial_voyage_binding_never_becomes_a_standalone_alert() {
        let voyage = json!({"vessel":"Aurora","timezone":"Asia/Singapore","cutoff_at":"2027-01-01T12:00:00Z"});
        let source = json!({"watch_id":Uuid::new_v4(),"revision":3});
        let config = json!({"voyage_source":source,"voyage":voyage});
        assert_eq!(json!(display(&config)), voyage);
        assert!(Link::read(&json!({"terms":{}})).unwrap().is_none());
        for broken in [
            json!({"voyage":voyage}),
            json!({"voyage_source":source}),
            json!({"voyage":voyage,"voyage_source":null}),
            json!({"voyage":{"vessel":"Aurora"},"voyage_source":source}),
            json!({"voyage":voyage,"voyage_source":{"revision":3}}),
        ] {
            assert!(Link::read(&broken).is_err());
            assert_eq!(display(&broken), None);
        }
    }

    #[test]
    fn one_shot_requires_an_unambiguous_exact_deadline() {
        let expected = parse_deadline("2027-01-01T00:00:00.123000Z").unwrap();
        assert_eq!(
            parse_deadline("2027-01-01T00:00:00.123+00:00").unwrap(),
            expected
        );
        for bad in [
            "2027-02-29T00:00:00Z",
            "2027-01-01T00:00:00.1230001Z",
            "2027-01-01T00:00:00",
            "2027-01-01T08:00:00+08:00",
        ] {
            assert!(parse_deadline(bad).is_err(), "{bad}");
        }
        assert!(
            serde_json::from_value::<Start>(json!({"expires_at":expected,"config":{}})).is_err()
        );
    }

    #[test]
    fn the_deadline_excludes_its_boundary_and_cannot_change_a_terminal_receipt() {
        let now = Utc::now();
        let mut row = StoredTrigger {
            id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            organization_id: Uuid::new_v4(),
            kind: TriggerKind::PortSavings,
            config: json!({"terms":{"quantity_mt":"500"}}),
            enabled: true,
            cooldown_seconds: MIN_COOLDOWN_SECONDS,
            last_fired_at: None,
            expires_at: Some(now),
            created_at: now - Duration::minutes(5),
            updated_at: now,
        };
        let mut view = Value::Null;
        project(&row, &mut view, now - Duration::microseconds(1));
        assert_eq!(view["watch_status"], "active");
        project(&row, &mut view, now);
        assert_eq!(view["watch_status"], "expired");
        assert_eq!(view["enabled"], false);
        row.enabled = false;
        row.config["decision"] = json!({"as_of":row.created_at});
        let saved = receipt(&row, now).unwrap();
        assert_eq!(saved["trigger"]["watch_status"], "already_met");
        assert_eq!(saved["comparison"], row.config["decision"]);
        assert_eq!(saved["trigger"]["config"], row.config["terms"]);
        assert!(receipt(&row, now + Duration::seconds(1)).is_err());
        row.config = json!({"terms":{"quantity_mt":"500"}});
        row.last_fired_at = Some(row.created_at);
        assert_eq!(row.to_json()["watch_status"], "fired");
        assert!(receipt(&row, now).unwrap().get("comparison").is_none());
    }

    #[test]
    fn a_second_qualifying_pair_cannot_spend_the_alert_on_stale_evidence() {
        let now = Utc::now();
        let until = now + Duration::minutes(2);
        let ask = |price: &str| {
            json!({"ask_usd_per_mt":price,"available_mt":"600",
            "updated_at":now,"expires_at":until})
        };
        let saved:Evidence=serde_json::from_value(json!({
            "terms":{"market_product":"BIO_METHANOL","planned_port":"Rotterdam","alternate_port":"Houston",
                "quantity_mt":"500","planned_delivery_usd_per_mt":"0","alternate_delivery_usd_per_mt":"0",
                "extra_fuel_usd":"0","extra_port_fees_usd":"0","extra_hours":"0","hourly_cost_usd":"0",
                "min_net_savings_usd":"40000"},
            "availability_window":"SPOT","as_of":now,"max_age_minutes":15,
            "planned":ask("1000"),"alternate":ask("900"),
            "result":{"planned_delivered_usd_per_mt":"1000","alternate_delivered_usd_per_mt":"900",
                "planned_total_usd":"500000","alternate_total_usd":"450000","time_cost_usd":"0",
                "deviation_cost_usd":"0","net_savings_usd":"50000","meets_target":true,
                "max_alternate_ask_usd_per_mt":"920"}
        })).unwrap();
        let later = now + Duration::seconds(1);
        let mut fresh = Evidence {
            as_of: later,
            ..saved.clone()
        };
        assert_eq!(confirmed(&saved, fresh.clone(), until, later), Some(until));
        assert_eq!(confirmed(&saved, fresh.clone(), until, until), None);
        fresh.planned.as_mut().unwrap().available_mt = "599".into();
        assert!(fresh.qualifies(later));
        assert_eq!(confirmed(&saved, fresh.clone(), until, later), None);
        fresh.planned = saved.planned.clone();
        fresh.alternate.as_mut().unwrap().updated_at = later;
        assert_eq!(confirmed(&saved, fresh.clone(), until, later), None);
        fresh.alternate = None;
        fresh.result = None;
        assert_eq!(confirmed(&saved, fresh, until, later), None);
    }
}
