//! One fresh market ask covering one saved physical SPOT requirement.
//! Only explicit approval of the latest draft can arm the alert. An ask
//! meeting the target at approval is a quiet answer, never a pending wake.
use super::{
    StoredTrigger, TriggerKind,
    one_shot::{self, Approval, Opportunity},
    owned_triggers, trigger_not_found,
};
use crate::{
    ApiError, AppState,
    desk::{
        DeskActor, DeskRole, amounts,
        artifacts::{DeskArtifact, Provenance},
        audit::AuditKind,
        conflict, invalid_request,
        orchestrator::DeskRuntime,
        routes::{Gate, append_audit, authenticated, body, desk_actor, respond, user_event},
        tools::port_comparison,
        watches::offer::{self, Observation, Quote},
    },
    runtime::desk_config::DeskOptions,
};
use axum::{
    extract::{Path, Request, State},
    http::{HeaderValue, header},
    response::Response,
};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

pub(in crate::desk) use crate::desk::watches::offer::{Candidate, candidates};

pub(super) const PATH: &str = "/api/desk/triggers/from-physical-offer/{artifact_id}";
const KIND: TriggerKind = TriggerKind::PhysicalOffer;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Terms {
    pub watch_id: Uuid,
    pub revision: i32,
    pub vessel: String,
    pub market_product: String,
    pub delivery_point: String,
    pub availability_window: String,
    pub quantity_mt: String,
    pub comparator: String,
    pub target_usd_per_mt: String,
    pub expires_at: DateTime<Utc>,
    pub timezone: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notice {
    pub trigger_id: Uuid,
    pub terms: Terms,
    pub physical_offer: Quote,
}

pub(super) fn immutable() -> ApiError {
    invalid_request(
        "Start a one-time offer alert from a saved physical voyage. Cancel it before changing the target.",
    )
}

pub(in crate::desk) fn changed() -> ApiError {
    conflict(
        "PHYSICAL_OFFER_CHANGED",
        "Check this voyage and price target again before starting an alert.",
    )
}

pub(in crate::desk) fn eligible(desk: &DeskOptions, actor: DeskActor) -> bool {
    desk.physical_offer_alerts_enabled
        && desk.watches_enabled
        && desk.proactive_enabled
        && port_comparison::eligible(desk, actor)
}

fn price(comparator: &str, target: &str) -> Option<Decimal> {
    let minimum = match comparator {
        "lt" => Decimal::new(1, 2),
        "lte" => Decimal::ZERO,
        _ => return None,
    };
    amounts::parse_bounded(target, minimum, amounts::MAX_PRICE_USD)
        .filter(|n| amounts::has_cent_scale(*n))
}

impl Terms {
    fn bind(source: &Observation, comparator: &str, target: &str) -> Result<Self, ApiError> {
        let target = price(comparator, target).ok_or_else(|| {
            invalid_request("Choose a reachable offer target in USD per MT, in cents.")
        })?;
        let voyage = &source.voyage;
        Ok(Self {
            watch_id: voyage.id,
            revision: voyage.revision,
            vessel: voyage.vessel.clone(),
            market_product: source.market_product.clone(),
            delivery_point: source.delivery_point.clone(),
            availability_window: "SPOT".to_owned(),
            quantity_mt: voyage.quantity_mt.clone(),
            comparator: comparator.to_owned(),
            target_usd_per_mt: amounts::plain_text(target),
            expires_at: voyage.cutoff_at,
            timezone: voyage.timezone.clone(),
        })
    }

    fn meets(&self, offer: &Quote, now: DateTime<Utc>) -> bool {
        let Some(target) = price(&self.comparator, &self.target_usd_per_mt) else {
            return false;
        };
        let Some(ask) =
            amounts::parse_bounded(&offer.ask_usd_per_mt, Decimal::ZERO, amounts::MAX_PRICE_USD)
        else {
            return false;
        };
        let Some(size) =
            amounts::parse_bounded(&self.quantity_mt, Decimal::ZERO, amounts::MAX_QUANTITY_MT)
        else {
            return false;
        };
        self.availability_window == "SPOT"
            && offer.market_product == self.market_product
            && offer.delivery_point == self.delivery_point
            && offer.availability_window == self.availability_window
            && offer.quantity_mt == self.quantity_mt
            && amounts::parse_exact(&offer.available_mt).is_some_and(|volume| volume >= size)
            && offer.updated_at <= offer.as_of
            && offer.as_of <= now
            && offer.max_age_minutes > 0
            && offer.expires_at - offer.updated_at
                <= chrono::Duration::minutes(i64::from(offer.max_age_minutes))
            && now < offer.expires_at
            && offer.expires_at <= self.expires_at
            && (ask < target || (self.comparator == "lte" && ask == target))
    }

    async fn current(
        &self,
        conn: &mut PgConnection,
        app: &AppState,
        actor: DeskActor,
        now: DateTime<Utc>,
    ) -> Result<Option<Quote>, ApiError> {
        let source = offer::observe(conn, app, actor, self.watch_id, now).await?;
        if Self::bind(&source, &self.comparator, &self.target_usd_per_mt)? != *self {
            return Err(changed());
        }
        Ok(source.quote)
    }
}

/// Resolving a name never arms an alert. The conversation supplies just
/// the explicit target and operator, never a replacement size or deadline.
pub(in crate::desk) async fn draft(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    watch_id: Uuid,
    comparator: &str,
    target: &str,
) -> Result<Terms, ApiError> {
    if !eligible(&app.config.phase2.desk, actor) {
        return Err(unavailable());
    }
    let source = offer::observe(conn, app, actor, watch_id, Utc::now()).await?;
    Terms::bind(&source, comparator, target)
}

fn unavailable() -> ApiError {
    conflict(
        "PHYSICAL_OFFER_UNAVAILABLE",
        "Offer alerts are unavailable for this account.",
    )
}

fn receipt(trigger: &StoredTrigger) -> Value {
    let mut response = json!({"trigger":trigger.to_json()});
    if response["trigger"]["watch_status"] == "already_met" {
        response["physical_offer"] = trigger.config["decision"].clone();
    }
    response
}

pub(super) async fn save(
    State(runtime): State<DeskRuntime>,
    Path(id): Path<Uuid>,
    request: Request,
) -> Response {
    let app = runtime.app.clone();
    let headers = request.headers().clone();
    let input = body::<serde_json::Map<String, Value>>(request).await;
    let result = authenticated(
        &runtime,
        &headers,
        "POST",
        PATH,
        Gate::ActiveTrader,
        move |tx| {
            Box::pin(async move {
                if !input?.is_empty() {
                    return Err(invalid_request(
                        "Confirm the saved alert without changing its terms.",
                    ));
                }
                let actor = desk_actor(tx)?;
                save_in(tx.connection(), &app, actor, id).await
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

async fn save_in(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    id: Uuid,
) -> Result<Value, ApiError> {
    if actor.role != DeskRole::Buyer {
        return Err(trigger_not_found());
    }
    if let Some(existing) = one_shot::prior(conn, actor, id, KIND).await? {
        return Ok(receipt(&existing));
    }
    if !eligible(&app.config.phase2.desk, actor) || !one_shot::controls_ready(conn).await? {
        return Err(unavailable());
    }
    let (DeskArtifact::PhysicalOfferDraft { terms, .. }, None) =
        one_shot::saved_card(conn, actor, id, KIND).await?
    else {
        return Err(changed());
    };
    // The authenticated user lock serializes confirmations and voyage edits.
    for row in owned_triggers(conn, &actor).await? {
        if row.kind == KIND && row.config["terms"]["watch_id"] == json!(terms.watch_id) {
            return Err(conflict(
                "TRIGGER_EXISTS",
                "Cancel this voyage's existing offer alert before setting another.",
            ));
        }
    }
    let quote = terms.current(conn, app, actor, Utc::now()).await?;
    let decision_at = Utc::now();
    if decision_at >= terms.expires_at
        || quote.as_ref().is_some_and(|q| q.expires_at <= decision_at)
    {
        return Err(changed());
    }
    let mut config = json!({"terms":terms});
    let immediate = quote.filter(|q| terms.meets(q, decision_at));
    if let Some(offer) = &immediate {
        config["decision"] = json!(offer)
    }
    let stored = one_shot::insert(
        conn,
        actor,
        Approval {
            id,
            kind: KIND,
            config,
            deadline: terms.expires_at,
            decision_at,
        },
    )
    .await?;
    // A delayed receipt cannot spend a decision on a withdrawn ask.
    if let Some(physical_offer) = immediate
        && recheck(
            conn,
            app,
            actor,
            &Notice {
                trigger_id: id,
                terms: terms.clone(),
                physical_offer,
            },
        )
        .await?
        .is_none()
    {
        return Err(changed());
    }
    if Utc::now() >= terms.expires_at {
        return Err(changed());
    }
    Ok(receipt(&stored))
}

/// A change of voyage revision permanently ends any unspent alert. Retain
/// the terminal receipt so a retry cannot reactivate it on resume.
pub(in crate::desk) async fn revoke(
    conn: &mut PgConnection,
    actor: DeskActor,
    watch_id: Uuid,
) -> Result<(), ApiError> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE public.desk_proactive_triggers SET enabled=false,updated_at=clock_timestamp()
          WHERE user_id=$1 AND organization_id=$2 AND kind='physical_offer'
            AND enabled AND config->'terms'->>'watch_id'=$3 RETURNING id",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(watch_id.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(|_| ApiError::database())?;
    for id in ids {
        let event = user_event(
            &actor,
            AuditKind::TriggerUpdated,
            json!({"trigger":{"id":id,"kind":KIND,"watch_status":"inactive"},"reason":"voyage_changed"}),
        );
        append_audit(conn, event).await?;
    }
    Ok(())
}

pub(super) async fn opportunity(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    trigger: &StoredTrigger,
    now: DateTime<Utc>,
) -> Result<Option<Opportunity>, ApiError> {
    let terms: Terms =
        serde_json::from_value(trigger.config["terms"].clone()).map_err(|_| changed())?;
    if trigger.expires_at != Some(terms.expires_at) {
        return Ok(None);
    }
    let Some(physical_offer) = terms.current(conn, app, actor, now).await? else {
        return Ok(None);
    };
    if !terms.meets(&physical_offer, now.max(Utc::now())) {
        return Ok(None);
    }
    let until = physical_offer.expires_at;
    let product = app
        .policy
        .products
        .iter()
        .find(|p| p.code == terms.market_product)
        .map_or(terms.market_product.as_str(), |p| p.name.as_str());
    let summary = format!(
        "At {} UTC, one SPOT ask for {} in {} covered {} MT at USD {}/MT before delivery costs. Recheck price and timing.",
        physical_offer.as_of.format("%Y-%m-%d %H:%M:%S"),
        product,
        terms.delivery_point,
        terms.quantity_mt,
        physical_offer.ask_usd_per_mt
    );
    let card = DeskArtifact::ProactiveOpportunity {
        artifact_id: Uuid::new_v4(),
        trigger_kind: KIND.as_str().to_owned(),
        headline: "Physical offer".to_owned(),
        summary: summary.clone(),
        morning_brief: None,
        annual_availability: None,
        price_alert: None,
        savings_usd_per_mt: None,
        recommended_proposal_id: None,
        provenance: Provenance::Live,
        port_savings: None,
        physical_offer_alert: Some(Box::new(Notice {
            trigger_id: trigger.id,
            terms,
            physical_offer,
        })),
    };
    Ok(Some(Opportunity {
        until,
        summary,
        card,
    }))
}

/// The feed/audit lock or a prior push can outlive a quote. A fresh read
/// must still support the same amounts, revision and quote timestamps.
pub(in crate::desk) async fn recheck(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    notice: &Notice,
) -> Result<Option<DateTime<Utc>>, ApiError> {
    let now = Utc::now();
    if !eligible(&app.config.phase2.desk, actor) || !notice.terms.meets(&notice.physical_offer, now)
    {
        return Ok(None);
    }
    let Some(mut quote) = notice.terms.current(conn, app, actor, now).await? else {
        return Ok(None);
    };
    quote.as_of = notice.physical_offer.as_of;
    Ok(
        (quote == notice.physical_offer && quote.expires_at > Utc::now())
            .then_some(quote.expires_at),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn sample(now: DateTime<Utc>) -> (Terms, Quote) {
        let terms = Terms {
            watch_id: Uuid::new_v4(),
            revision: 1,
            vessel: "Aurora".to_owned(),
            market_product: "BIO_METHANOL".to_owned(),
            delivery_point: "Rotterdam".to_owned(),
            availability_window: "SPOT".to_owned(),
            quantity_mt: "500".to_owned(),
            comparator: "lte".to_owned(),
            target_usd_per_mt: "900".to_owned(),
            expires_at: now + Duration::days(3),
            timezone: "Europe/Amsterdam".to_owned(),
        };
        let quote = Quote {
            market_product: terms.market_product.clone(),
            delivery_point: terms.delivery_point.clone(),
            availability_window: terms.availability_window.clone(),
            quantity_mt: terms.quantity_mt.clone(),
            as_of: now,
            updated_at: now - Duration::minutes(1),
            expires_at: now + Duration::minutes(4),
            max_age_minutes: 5,
            ask_usd_per_mt: "900".to_owned(),
            available_mt: "500".to_owned(),
        };
        (terms, quote)
    }

    #[test]
    fn strict_and_inclusive_targets_never_round_or_treat_a_cent_as_free() {
        assert!(price("lt", "0.01").is_none());
        assert!(price("lte", "0.01").is_some());
        assert!(price("lte", "100000").is_some());
        for value in ["0", "-1", "1e2", "100000.01", "900.005"] {
            assert!(price("lte", value).is_none());
        }
        assert!(price("gt", "880").is_none());
        let now = Utc::now();
        let (mut terms, mut ask) = sample(now);
        assert!(terms.meets(&ask, now));
        terms.comparator = "lt".into();
        assert!(!terms.meets(&ask, now));
        ask.ask_usd_per_mt = "899.99".into();
        assert!(terms.meets(&ask, now));
        ask.ask_usd_per_mt = "900.01".into();
        terms.comparator = "lte".into();
        assert!(!terms.meets(&ask, now));
    }

    #[test]
    fn one_ask_must_cover_the_exact_saved_stem_on_the_same_spot_market() {
        let now = Utc::now();
        let (terms, ask) = sample(now);
        let mut edited = ask.clone();
        edited.available_mt = "499.99".into();
        assert!(!terms.meets(&edited, now));
        edited.available_mt = "750".into();
        assert!(terms.meets(&edited, now));
        edited.quantity_mt = "250".into();
        assert!(!terms.meets(&edited, now));
        for (field, value) in [
            ("availability_window", "2027-CAL"),
            ("delivery_point", "Houston"),
            ("market_product", "BIO_ETHANOL"),
        ] {
            let mut different = json!(ask);
            different[field] = json!(value);
            assert!(!terms.meets(&serde_json::from_value(different).unwrap(), now));
        }
    }

    #[test]
    fn neither_freshness_nor_booking_expiry_is_inclusive() {
        let now = Utc::now();
        let (mut terms, mut ask) = sample(now);
        assert!(terms.meets(&ask, ask.expires_at - Duration::microseconds(1)));
        assert!(!terms.meets(&ask, ask.expires_at));
        assert!(!terms.meets(&ask, now - Duration::microseconds(1)));
        ask.max_age_minutes = 2;
        assert!(!terms.meets(&ask, now));
        terms.expires_at = now + Duration::seconds(10);
        ask.expires_at = terms.expires_at;
        assert!(terms.meets(&ask, now));
        assert!(!terms.meets(&ask, terms.expires_at));
        ask.updated_at = now + Duration::seconds(1);
        assert!(!terms.meets(&ask, now));
    }

    #[test]
    fn draft_preserves_the_reviewed_revision_instead_of_rebinding_on_a_change() {
        let now = Utc::now();
        let (terms, _) = sample(now);
        let mut source = Observation {
            voyage: Candidate {
                id: terms.watch_id,
                revision: terms.revision,
                vessel: terms.vessel.clone(),
                port: "rotterdam".into(),
                product: "Bio Methanol".into(),
                delivery_window: "Spot".into(),
                quantity_mt: terms.quantity_mt.clone(),
                cutoff_at: terms.expires_at,
                timezone: terms.timezone.clone(),
            },
            market_product: terms.market_product.clone(),
            delivery_point: terms.delivery_point.clone(),
            quote: None,
        };
        let bound = |s: &Observation| Terms::bind(s, "lte", "900.00").unwrap();
        assert_eq!(bound(&source), terms);
        source.voyage.revision += 1;
        assert_ne!(bound(&source), terms);
        source.voyage.revision -= 1;
        source.voyage.cutoff_at += Duration::seconds(1);
        assert_ne!(bound(&source), terms);
        let draft = DeskArtifact::PhysicalOfferDraft {
            artifact_id: Uuid::new_v4(),
            terms,
        };
        let mut value = json!(draft);
        assert_eq!(value["artifact_type"], "physical_offer_draft");
        assert_eq!(
            serde_json::from_value::<DeskArtifact>(value.clone()).unwrap(),
            draft
        );
        value["terms"]["matched_long"] = json!(false);
        assert!(serde_json::from_value::<DeskArtifact>(value).is_err());
    }

    #[test]
    fn terminal_receipts_never_rearm_or_display_a_fired_decision_as_an_immediate_quote() {
        let now = Utc::now();
        let (terms, ask) = sample(now);
        let mut stored = StoredTrigger {
            id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            organization_id: Uuid::new_v4(),
            kind: KIND,
            config: json!({"terms":terms,"decision":ask}),
            enabled: false,
            cooldown_seconds: super::super::MIN_COOLDOWN_SECONDS,
            last_fired_at: None,
            expires_at: Some(terms.expires_at),
            created_at: now,
            updated_at: now,
        };
        let quiet = receipt(&stored);
        assert_eq!(quiet["trigger"]["watch_status"], "already_met");
        assert_eq!(quiet["physical_offer"], json!(ask));
        assert_eq!(quiet["trigger"]["config"], json!(terms));
        assert_eq!(quiet["trigger"]["enabled"], false);
        stored.config = json!({"terms":terms});
        assert_eq!(receipt(&stored)["trigger"]["watch_status"], "inactive");
        stored.last_fired_at = Some(now);
        let fired = receipt(&stored);
        assert_eq!(fired["trigger"]["watch_status"], "fired");
        assert!(fired.get("physical_offer").is_none());
    }
}
