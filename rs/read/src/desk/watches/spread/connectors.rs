//! Two least-privilege, account-scoped streams. A broker sees only the
//! matched hedge terms. A supplier sees only the delivery requirement.
//! The subscription ID rotates each time the buyer changes consent.
use super::*;
use crate::desk::feed::{FeedMessage, FeedScope};
use crate::desk::proactive::push;
use sha2::digest::CtOutput;
use sqlx::Connection;

#[derive(Clone, Copy)]
enum Leg {
    Swap,
    Supply,
}

impl Leg {
    fn name(self) -> &'static str {
        match self {
            Self::Swap => "swap",
            Self::Supply => "supply",
        }
    }

    fn identity(
        path: &str,
        headers: &HeaderMap,
        options: &DeskOptions,
    ) -> Result<(Self, DeskActor), ApiError> {
        let denied = || {
            refusal(
                StatusCode::UNAUTHORIZED,
                "FEED_ACCESS",
                "A valid pricing connector is required.",
            )
        };
        let leg = match path {
            "swap" => Self::Swap,
            "supply" => Self::Supply,
            _ => return Err(denied()),
        };
        let mut auth = headers.get_all(header::AUTHORIZATION).iter();
        let raw = auth
            .next()
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(denied)?;
        if auth.next().is_some() || raw.len() != 64 || !raw.bytes().all(|v| v.is_ascii_hexdigit()) {
            return Err(denied());
        }
        let digest: String = Sha256::digest(raw.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        // Store only the SHA-256 fingerprint. Use the library's fixed-size
        // constant-time comparison without a second copy of the raw key.
        let compare = |s: &str| CtOutput::<Sha256>::new(Sha256::digest(s.as_bytes()));
        let received = compare(&digest);
        for source in &options.spread_connectors {
            let expected = match leg {
                Self::Swap => &source.swap_token_sha256,
                Self::Supply => &source.supply_token_sha256,
            };
            if received == compare(expected) {
                return Ok((
                    leg,
                    DeskActor {
                        user_id: source.user_id,
                        organization_id: source.organization_id,
                        role: DeskRole::Buyer,
                    },
                ));
            }
        }
        Err(denied())
    }
}

async fn member(conn: &mut PgConnection, actor: DeskActor) -> Result<(), ApiError> {
    let authorized: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM public.users
          WHERE id=$1 AND organization_id=$2 AND status::text='APPROVED' AND role::text='BUYER'
            AND offboarded_at IS NULL AND NOT must_change_password FOR SHARE",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(database)?;
    if authorized.is_none() {
        return Err(refusal(
            StatusCode::FORBIDDEN,
            "FEED_UNAVAILABLE",
            "The pricing connection is unavailable.",
        ));
    }
    controls(conn).await?;
    // Avoid returning private administrator notes in a service response.
    if profile::pause_reason(conn, actor.user_id, actor.organization_id)
        .await?
        .is_some()
    {
        return Err(refusal(
            StatusCode::LOCKED,
            "DESK_PAUSED",
            "The desk is paused.",
        ));
    }
    Ok(())
}

pub(super) async fn subscriptions(
    State(runtime): State<DeskRuntime>,
    Path(path): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (leg, actor) = match Leg::identity(&path, &headers, &runtime.app.config.phase2.desk) {
        Ok(v) => v,
        Err(e) => return private(e.into_response()),
    };
    let result = crate::run_admitted(&runtime.app, move |conn| {
        Box::pin(async move {
            let mut tx = conn
                .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE")
                .await
                .map_err(database)?;
            member(&mut tx, actor).await?;
            // At most 50 open watches per buyer. Fetch a consistent owner-bound
            // view without returning counterparty, strategy or account data.
            let items: Vec<Value> = sqlx::query_scalar(
            "SELECT jsonb_build_object('subscription_id',m.subscription_id,'cutoff_at',w.cutoff_at,
                       'quantity_mt',r.terms->>'quantity_mt')
                 || CASE WHEN $3='swap' THEN jsonb_build_object(
                       'sequence',m.swap_seq,'entry_usd_per_mt',r.terms->>'entry_usd_per_mt',
                       'hedge_period',r.terms->>'hedge_period')
                    ELSE jsonb_build_object('sequence',m.supply_seq,'vessel',r.terms->>'vessel',
                       'product',r.terms->>'product','port',r.terms->>'port',
                       'delivery_window',r.terms->>'delivery_window') END
               FROM public.desk_spread_monitors m
               JOIN public.desk_spread_watches w ON w.id=m.watch_id AND w.user_id=m.user_id
                  AND w.organization_id=m.organization_id AND w.revision=m.watch_revision
               JOIN public.desk_requirements r ON r.id=w.requirement_id
                  AND r.organization_id=w.organization_id AND r.user_id=w.user_id
              WHERE m.user_id=$1 AND m.organization_id=$2 AND m.enabled AND m.mode='firm'
                AND r.terms->'matched_long'='true'::jsonb AND NOT (r.terms ? 'objective')
                AND w.status='active' AND w.cutoff_at > clock_timestamp()
                AND (w.coverage_hold_id IS NULL OR w.coverage_confirmed_at IS NOT NULL)
              ORDER BY m.subscription_id LIMIT 50"
        ).bind(actor.user_id).bind(actor.organization_id).bind(leg.name())
          .fetch_all(&mut *tx).await.map_err(database)?;
            tx.commit().await.map_err(database)?;
            Ok(json!({"subscriptions":items}))
        })
    })
    .await;
    private(respond(result.map_err(IntoResponse::into_response)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    subscription_id: Uuid,
    sequence: i64,
    // A missing or invalid quote in a newer, routable observation invalidates
    // that leg. Never silently preserve the previous good quote on this path.
    #[serde(default, deserialize_with = "quote_map")]
    quote: Value,
}

// A duplicate charge, duplicate quote or unknown envelope attribute is a
// rejected replacement, even when a generic JSON parser would keep the last
// value. If routing is ambiguous we cannot safely touch either subscription.
#[derive(Deserialize)]
#[serde(untagged)]
enum Message {
    Full(Observation),
    Invalid {
        subscription_id: Uuid,
        sequence: i64,
    },
}

impl Message {
    fn unpack(self) -> Observation {
        match self {
            Self::Full(observation) => observation,
            Self::Invalid {
                subscription_id,
                sequence,
            } => Observation {
                subscription_id,
                sequence,
                quote: Value::Null,
            },
        }
    }
}

fn quote_map<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Value, D::Error> {
    struct Fields;
    impl<'de> serde::de::Visitor<'de> for Fields {
        type Value = Value;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("one flat pricing quote")
        }
        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> Result<Self::Value, M::Error> {
            let mut fields = serde_json::Map::new();
            while let Some((key, value)) = map.next_entry::<String, Value>()? {
                if fields.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate field"));
                }
            }
            Ok(Value::Object(fields))
        }
    }
    d.deserialize_map(Fields)
}

// A genuine invalidation fences out everything observed before receipt.
// A delayed firm update still clears the leg, but must not advance that
// fence on every retry: a continuously lagging source could never recover.
fn replacement(
    leg: Leg,
    quote: &mut Option<Value>,
    update: Value,
    watch: &Watch,
    now: DateTime<Utc>,
) -> Result<(), &'static str> {
    let mut fence = now;
    let validation = math::validate(leg.name(), &update, watch, now).and_then(|()| {
        if update["status"] == "firm"
            && let Some(old) = quote.as_ref()
        {
            let at = math::instant(&update["observed_at"])?;
            let previous_at = math::instant(&old["observed_at"])?;
            // An expired quote and its retention tombstone must give the
            // same answer. Only a still-live firm quote may be revised in place.
            if at < previous_at
                || (at == previous_at
                    && (old["status"] != "firm"
                        || math::validate(leg.name(), old, watch, now).is_err()))
            {
                fence = previous_at;
                return Err("stale");
            }
        }
        Ok(())
    });
    *quote = Some(match validation {
        Ok(()) if update["status"] == "withdrawn" => {
            json!({"status":"withdrawn","quote_id":"withdrawn","observed_at":now})
        }
        Ok(()) => update,
        Err(reason) => json!({"invalid":reason, "observed_at":fence}),
    });
    validation
}

pub(super) async fn deliver(
    State(runtime): State<DeskRuntime>,
    Path(path): Path<String>,
    request: Request,
) -> Response {
    let (leg, actor) =
        match Leg::identity(&path, request.headers(), &runtime.app.config.phase2.desk) {
            Ok(value) => value,
            Err(e) => return private(e.into_response()),
        };
    let update = match body::<Message>(request).await.map(Message::unpack) {
        Ok(value) if value.sequence > 0 && value.sequence <= 9_007_199_254_740_991 => value,
        Ok(_) => {
            return private(
                invalid_request("Use a positive sequence within the safe integer range.")
                    .into_response(),
            );
        }
        Err(e) => return private(e.into_response()),
    };
    // Admission owns the work even when a client disconnects before its
    // receipt. Publish after commit in that task, so a retry never needs to
    // re-run the crossing just to reach a connected buyer.
    let app = runtime.app.clone();
    let result = crate::run_admitted(&runtime.app, move |conn| {
        Box::pin(async move {
            let (receipt, message) = apply(conn, &app, actor, leg, update).await?;
            if let Some(message) = message {
                app.desk_feed.publish(FeedScope::of(&actor), message);
            }
            Ok(receipt)
        })
    })
    .await;
    private(respond(result.map_err(IntoResponse::into_response)))
}

fn missing() -> ApiError {
    not_found(
        "SUBSCRIPTION_NOT_FOUND",
        "The pricing subscription is unavailable.",
    )
}

// Compare the two normalized views at one database instant. A replacement
// can change the delivery economics while leaving the net spread unchanged.
// Heartbeats and extensions at the same price can wait for the regular poll.
fn pair_changed(before: &Value, after: &Value) -> bool {
    before["state"] != after["state"]
        || [
            "physical_ask_usd_per_mt",
            "exit_bid_usd_per_mt",
            "delivery_usd_per_mt",
            "other_costs_usd_per_mt",
            "broker_fees_usd_per_mt",
        ]
        .iter()
        .any(|field| before[*field] != after[*field])
        || matches!(
            (math::instant(&before["valid_until"]), math::instant(&after["valid_until"])),
            (Ok(old), Ok(new)) if new < old
        )
}

async fn apply(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    leg: Leg,
    update: Observation,
) -> Result<(Value, Option<FeedMessage>), ApiError> {
    let mut tx = conn
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE")
        .await
        .map_err(database)?;
    member(&mut tx, actor).await?;
    let mut row:Monitor = sqlx::query_as(
        "SELECT m.watch_id,m.subscription_id,m.watch_revision,m.enabled,m.version,
                m.swap_seq,m.supply_seq,m.swap_quote,m.supply_quote,m.latched,m.episode,m.mode,m.reference_terms,m.reference_until
           FROM public.desk_spread_monitors m
           JOIN public.desk_spread_watches w ON w.id=m.watch_id AND w.user_id=m.user_id
             AND w.organization_id=m.organization_id AND w.revision=m.watch_revision
          WHERE m.subscription_id=$1 AND m.user_id=$2 AND m.organization_id=$3
            AND m.enabled AND m.mode='firm' AND w.status='active' AND w.cutoff_at > clock_timestamp()
            AND (w.coverage_hold_id IS NULL OR w.coverage_confirmed_at IS NOT NULL)
          FOR UPDATE OF m FOR SHARE OF w"
    ).bind(update.subscription_id).bind(actor.user_id).bind(actor.organization_id)
     .fetch_optional(&mut *tx).await.map_err(database)?.ok_or_else(missing)?;
    let watch = load(&mut tx, actor, row.watch_id).await?;
    let now = db_now(&mut tx).await?;
    if watch.status != "active"
        || watch.terms.physical()
        || watch.terms.cutoff_at <= now
        || row.watch_revision != watch.revision
    {
        return Err(missing());
    }
    let sequence = match leg {
        Leg::Swap => row.swap_seq,
        Leg::Supply => row.supply_seq,
    };
    if update.sequence <= sequence {
        // A lost receipt, parallel delivery or reconnect changes nothing.
        return Ok((json!({"accepted":false,"sequence":sequence}), None));
    }
    // Compare both sides of the replacement under the monitor lock and at
    // the same instant. A latch alone cannot distinguish outside from waiting.
    let before = row.prices(&watch, now);
    let quote = match leg {
        Leg::Swap => {
            row.swap_seq = update.sequence;
            &mut row.swap_quote
        }
        Leg::Supply => {
            row.supply_seq = update.sequence;
            &mut row.supply_quote
        }
    };
    let validation = replacement(leg, quote, update.quote, &watch, now);
    let after = row.prices(&watch, now);
    let watch_id = row.watch_id;
    let message = if after["state"] == "waiting" {
        (before["state"] != "waiting").then_some(FeedMessage::SpreadUnavailable { watch_id })
    } else {
        // A crossing card already wakes the visible watch. A suppressed
        // crossing still needs to update the buyer's open comparison.
        alerts::evaluate(
            &mut tx,
            actor,
            &watch,
            &mut row,
            now,
            alerts::Prices::Firm(&after),
        )
        .await?
        .map(|event| FeedMessage::ProactiveCard { event })
        .or_else(|| {
            pair_changed(&before, &after).then_some(FeedMessage::SpreadChanged { watch_id })
        })
    };
    let purge_at = retention::deadline(&row, watch.terms.cutoff_at);
    sqlx::query(
        "UPDATE public.desk_spread_monitors SET swap_seq=$2,supply_seq=$3,
                swap_quote=$4,supply_quote=$5,latched=$6,episode=$7,purge_at=$10,updated_at=clock_timestamp()
          WHERE subscription_id=$1 AND user_id=$8 AND organization_id=$9",
    )
    .bind(row.subscription_id)
    .bind(row.swap_seq)
    .bind(row.supply_seq)
    .bind(row.swap_quote)
    .bind(row.supply_quote)
    .bind(row.latched)
    .bind(row.episode)
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(purge_at)
    .execute(&mut *tx)
    .await
    .map_err(database)?;
    tx.commit().await.map_err(database)?;
    if let Some(FeedMessage::ProactiveCard { event }) = &message
        && let Ok(until) = math::instant(&after["valid_until"])
    {
        push::dispatch_watch(app, actor, event, until);
    }
    // No information about the other side, target or crossing leaves the server.
    let mut receipt = json!({"accepted":validation.is_ok(),"sequence":update.sequence});
    if let Err(reason) = validation {
        receipt["reason"] = json!(reason);
    }
    Ok((receipt, message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repricing_distinguishes_changed_costs_and_shorter_validity_from_heartbeats() {
        let prior = json!({
            "state":"inside", "valid_until":"2042-01-08T08:00:03.000001Z",
            "physical_ask_usd_per_mt":"2068", "exit_bid_usd_per_mt":"2060",
            "other_costs_usd_per_mt":"2", "broker_fees_usd_per_mt":"1",
            "delivery_usd_per_mt":"18", "spread_usd_per_mt":"28"
        });
        let mut next = prior.clone();
        assert!(pair_changed(&json!({"state":"waiting"}), &next));
        assert!(!pair_changed(&prior, &next));
        next["observed_at"] = json!("2042-01-08T08:00:02Z");
        next["valid_until"] = json!("2042-01-08T08:00:04Z");
        assert!(!pair_changed(&prior, &next));
        for field in [
            "physical_ask_usd_per_mt",
            "exit_bid_usd_per_mt",
            "other_costs_usd_per_mt",
            "broker_fees_usd_per_mt",
            "delivery_usd_per_mt",
        ] {
            let mut moved = next.clone();
            moved[field] = json!("3");
            assert!(pair_changed(&prior, &moved), "{field}");
        }
        let mut offset = next.clone();
        offset["physical_ask_usd_per_mt"] = json!("2060");
        offset["delivery_usd_per_mt"] = json!("26");
        assert!(pair_changed(&prior, &offset));
        // Compare instants, not the lexical order of optional fractions.
        next["valid_until"] = json!("2042-01-08T08:00:03Z");
        assert!(pair_changed(&prior, &next));
    }

    #[test]
    fn ambiguous_prices_invalidate_one_leg_but_ambiguous_routes_cannot_mutate_any() {
        let id = Uuid::new_v4();
        let read = |fields: &str| {
            let s = format!(r#"{{"subscription_id":"{id}","sequence":7,{fields}}}"#);
            serde_json::from_str::<Message>(&s).map(Message::unpack)
        };
        for malformed in [
            r#""quote":{"ask":"5","ask":"6"}"#,
            r#""quote":{},"quote":{}"#,
            r#""quote":[] "#,
            r#""quote":{},"new_field":true"#,
            r#""quote":{"delivery_usd_per_mt":"5","delivery_usd_per_m\u0074":"6"}"#,
        ] {
            let update = read(malformed).unwrap();
            assert_eq!(update.subscription_id, id);
            assert_eq!(update.sequence, 7);
            assert!(update.quote.is_null());
        }
        assert!(read(r#""sequence":8,"quote":{}"#).is_err());
        assert!(read(&format!(r#""subscription_id":"{id}","quote":{{}}"#)).is_err());
        let q = read(r#""quote":{"status":"withdrawn"}"#).unwrap().quote;
        assert_eq!(q["status"], "withdrawn");
    }

    fn bid(w: &Watch, now: DateTime<Utc>) -> Value {
        json!({
            "status":"firm","quote_id":"private","unit":"USD/MT",
            "observed_at":now,"valid_until":now+Duration::seconds(60),
            "quantity_mt":w.terms.quantity_mt,"side":"bid","open_long":true,"prior_fixings":false,
            "entry_usd_per_mt":w.terms.hedge().unwrap().entry_usd_per_mt,"hedge_period":w.terms.hedge().unwrap().hedge_period,
            "exit_bid_usd_per_mt":"2052","broker_fees_included":true,"broker_fees_usd_per_mt":"0"
        })
    }

    #[test]
    fn a_new_sequence_cannot_restore_an_observation_from_before_withdrawal() {
        let w = crate::desk::watches::tests::watch();
        let now = w.terms.cutoff_at - Duration::hours(1);
        let mut current = bid(&w, now);
        let tick = Duration::microseconds(1);
        let previous = current.clone();
        for old in [
            json!({"status":"withdrawn","observed_at":now}),
            json!({"invalid":"invalid","observed_at":now}),
            json!({"invalid":"stale","observed_at":now}),
            previous,
        ] {
            for delta in [-tick, Duration::zero(), tick] {
                current["observed_at"] = json!(now + delta);
                let valid =
                    delta > Duration::zero() || (delta.is_zero() && old["status"] == "firm");
                let expected = if valid { Ok(()) } else { Err("stale") };
                assert_eq!(
                    replacement(
                        Leg::Swap,
                        &mut Some(old.clone()),
                        current.clone(),
                        &w,
                        now + tick
                    ),
                    expected
                );
            }
        }
    }

    #[test]
    fn delayed_ticks_catch_up_after_withdrawal_or_malformed_update() {
        let w = crate::desk::watches::tests::watch();
        let t = w.terms.cutoff_at - Duration::hours(1);
        let second = Duration::seconds(1);
        for (notice, status) in [
            (
                json!({"status":"withdrawn","quote_id":"private","observed_at":t-second}),
                Ok(()),
            ),
            (Value::Null, Err("invalid")),
        ] {
            let mut quote = Some(bid(&w, t - second));
            assert_eq!(replacement(Leg::Swap, &mut quote, notice, &w, t), status);
            assert_eq!(quote.as_ref().unwrap()["observed_at"], json!(t));
            // At 1 Hz with a two-second lag, the first two ticks are
            // on the wrong side of the fence, the third is current.
            for offset in [1, 2, 3] {
                let now = t + Duration::seconds(offset);
                let tick = bid(&w, now - Duration::seconds(2));
                let result = replacement(Leg::Swap, &mut quote, tick.clone(), &w, now);
                if offset < 3 {
                    assert_eq!(result, Err("stale"));
                    assert_eq!(quote, Some(json!({"invalid":"stale","observed_at":t})));
                } else {
                    assert_eq!(result, Ok(()));
                    assert_eq!(quote, Some(tick));
                }
            }
        }
    }

    #[test]
    fn extending_an_expired_bid_needs_a_new_observation_even_before_retention_runs() {
        let w = crate::desk::watches::tests::watch();
        let t = w.terms.cutoff_at - Duration::hours(1);
        let now = t + Duration::seconds(3);
        let mut expired = bid(&w, t);
        expired["valid_until"] = json!(now);
        let purged = json!({"invalid":"stale","observed_at":t});
        for old in [expired, purged.clone()] {
            let mut quote = Some(old);
            assert_eq!(
                replacement(Leg::Swap, &mut quote, bid(&w, t), &w, now),
                Err("stale")
            );
            assert_eq!(quote, Some(purged.clone()));
            assert_eq!(
                replacement(
                    Leg::Swap,
                    &mut quote,
                    bid(&w, t + Duration::seconds(1)),
                    &w,
                    now
                ),
                Ok(())
            );
        }
    }
}
