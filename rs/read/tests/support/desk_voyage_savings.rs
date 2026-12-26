//! Isolated, scripted markets. No provider calls or real devices.
use super::super::{
    desk_coverage::{report, report_with_reply, resolve},
    desk_port_comparison::{first_card, market, quote, terms},
    desk_port_savings::{assert_decision, no_trade, paths, rules},
    desk_trigger_races::blocked_on,
};
use super::*;
use crate::desk_push_postgres::{install_recording_push, subscription_body};

fn gate(f: &mut Fixture, on: bool) {
    let desk = &mut Arc::make_mut(&mut f.state.config).phase2.desk;
    desk.port_voyage_savings_enabled = on;
    desk.coverage_holds_enabled = true;
    watches(f, true);
}

fn deadline() -> Value {
    json!({"expires_at":(Utc::now() + chrono::Duration::hours(8))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)})
}

async fn review(f: &Fixture, watch: &Value) -> Value {
    let calls = f.model.calls();
    let thread = f.thread(f.buyer).await;
    let costs = format!("{DELIVERY} {FUEL} {TIME}");
    let mut card = Value::Null;
    for text in [DETOUR, &costs, "Make the target $25,000 net savings."] {
        let (status, turn) = f
            .post_turn(
                f.buyer,
                thread,
                json!({
                    "mode":"type","text":text,"client_turn_id":Uuid::new_v4()
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{turn}");
        assert_eq!(turn["proposals"], json!([]));
        assert_eq!(
            turn["assistant_event"]["content"]["guard"]["replaced"],
            false
        );
        card = turn["artifacts"][0].clone();
    }
    assert_eq!(f.model.calls(), calls);
    assert_eq!(card["voyage_linked"], true, "{card}");
    assert_eq!(card["comparison"]["terms"], terms());
    assert_eq!(card["comparison"]["availability_window"], "SPOT");
    if f.state.config.phase2.desk.port_voyage_savings_enabled {
        assert_eq!(
            card["voyage"],
            json!({
                "vessel":watch["vessel"],"timezone":watch["timezone"],"cutoff_at":watch["cutoff_at"]
            })
        );
    } else {
        assert!(card.get("voyage").is_none());
    }
    for key in [
        "watch_id",
        "revision",
        "coverage_confirmed_at",
        "delivery_window",
        "hedge_period",
        "entry_usd_per_mt",
    ] {
        assert!(!card.to_string().contains(key), "{key}: {card}");
    }
    card
}

async fn approve(f: &Fixture, card: &Value, body: &Value, expected: StatusCode) -> Value {
    let (status, reply) = f
        .send(
            Method::POST,
            &paths(card).0,
            Some(f.buyer),
            Some(body.clone()),
        )
        .await;
    assert_eq!(status, expected, "{reply}");
    if status == StatusCode::OK {
        let row = &reply["trigger"];
        assert_eq!(row["config"], terms());
        assert_eq!(row["id"], card["artifact_id"]);
        assert_eq!(row["voyage"], card["voyage"]);
        assert!(!reply.to_string().contains("voyage_source"));
        assert!(!reply.to_string().contains("watch_id"));
    }
    reply
}

async fn stale(f: &Fixture, card: &Value, body: &Value) {
    let rejected = approve(f, card, body, StatusCode::CONFLICT).await;
    assert_eq!(rejected["detail"]["code"], "PORT_COMPARISON_CHANGED");
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn linked_savings_needs_exact_approval_and_survives_a_switch_rollback_for_cancellation() {
    let (mut f, watch, alt) = setup().await;
    let legacy = review(&f, &watch).await;
    let body = deadline();
    gate(&mut f, true);
    stale(&f, &legacy, &body).await;
    let card = review(&f, &watch).await;
    let (path, item) = paths(&card);
    assert_eq!(
        f.send(Method::POST, &path, Some(f.other_buyer), Some(body.clone()))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    approve(
        &f,
        &card,
        &json!({"expires_at":body["expires_at"],"voyage":card["voyage"]}),
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;

    // Public metadata alone cannot be used to arm a watch or to extend its scope.
    let mut other = card.clone();
    other["voyage"]["vessel"] = json!("Aurora II");
    let replace = async |value: &Value| {
        let changed = sqlx::query(
            "UPDATE public.desk_events SET artifacts=$1 WHERE artifacts->0->>'artifact_id'=$2",
        )
        .bind(json!([value]))
        .bind(card["artifact_id"].as_str().unwrap())
        .execute(&f.admin)
        .await
        .unwrap();
        assert_eq!(changed.rows_affected(), 1);
    };
    replace(&other).await;
    stale(&f, &card, &body).await;
    replace(&card).await;
    gate(&mut f, false);
    assert_eq!(
        approve(&f, &card, &body, StatusCode::CONFLICT).await["detail"]["code"],
        "PORT_SAVINGS_UNAVAILABLE"
    );
    gate(&mut f, true);
    assert!(rules(&f, f.buyer).await.is_empty());
    let saved = approve(&f, &card, &body, StatusCode::OK).await;
    assert_eq!(saved["trigger"]["watch_status"], "active");
    let other = first_card(&f, f.thread(f.buyer).await).await;
    assert_eq!(
        approve(&f, &other, &body, StatusCode::CONFLICT).await["detail"]["code"],
        "TRIGGER_EXISTS"
    );
    gate(&mut f, false);
    assert_eq!(approve(&f, &card, &body, StatusCode::OK).await, saved);
    assert_eq!(rules(&f, f.buyer).await, vec![saved["trigger"].clone()]);
    quote(&f, alt, 800).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    assert!(feed(&f, f.buyer).await.is_empty());
    assert_decision(&f, &card, Some("active")).await;
    let (status, result) = f.send(Method::DELETE, &item, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["deleted"]["voyage"], card["voyage"]);
    assert_decision(&f, &card, Some("inactive")).await;
    gate(&mut f, true);
    assert_eq!(
        approve(&f, &card, &body, StatusCode::CONFLICT).await["detail"]["code"],
        "TRIGGER_REMOVED"
    );
    no_trade(&f).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn neither_resume_nor_coverage_confirmation_can_revive_an_old_savings_approval() {
    let (mut f, watch, alt) = setup().await;
    gate(&mut f, true);
    let body = deadline();
    let prior = review(&f, &watch).await;
    let pending = review(&f, &watch).await;
    approve(&f, &prior, &body, StatusCode::OK).await;
    gate(&mut f, false);
    let paused = update(&f, &watch, "pause").await;
    let active = update(&f, &paused, "resume").await;
    gate(&mut f, true);
    assert_decision(&f, &prior, Some("inactive")).await;
    stale(&f, &pending, &body).await;
    assert_eq!(
        approve(&f, &prior, &body, StatusCode::OK).await["trigger"]["watch_status"],
        "inactive"
    );

    let mut confirmed = active.clone();
    let lift = "I lifted 200 MT of Biomethanol for Aurora.";
    for (text, expected) in [
        (
            lift,
            "This voyage’s port savings alert has ended. I’ve kept the booking reminder and paused spread checks. How much fuel do you still need, and how much of the swap is still open?",
        ),
        (
            "我已经为Aurora加注了200吨Biomethanol。",
            "本航次的港口比价提醒已结束。已保留订舱提醒，暂不计算价差。还需要多少实货，掉期还有多少未平仓？",
        ),
    ] {
        let saved = review(&f, &confirmed).await;
        let waiting = review(&f, &confirmed).await;
        approve(&f, &saved, &body, StatusCode::OK).await;
        let thread = f.thread(f.buyer).await;
        let (request, ack) = report_with_reply(&f, thread, &confirmed, text, expected).await;
        assert_decision(&f, &saved, Some("inactive")).await;
        stale(&f, &waiting, &body).await;
        confirmed = resolve(&f, &confirmed, &ack, StatusCode::OK).await;
        assert_eq!(confirmed["revision"], active["revision"]);
        stale(&f, &waiting, &body).await;
        let (status, replay) = f.post_turn(f.buyer, thread, request).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["assistant_event"]["content"]["reply"], expected);
    }
    // A new report has nothing left to revoke. Keep the ordinary question.
    let (_, ack) = report(&f, f.thread(f.buyer).await, &confirmed, lift).await;
    let confirmed = resolve(&f, &confirmed, &ack, StatusCode::OK).await;
    let fresh = review(&f, &confirmed).await;
    quote(&f, alt, 800).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    assert!(feed(&f, f.buyer).await.is_empty());
    let quiet = approve(&f, &fresh, &body, StatusCode::OK).await;
    assert_eq!(quiet["trigger"]["watch_status"], "already_met");
    assert_eq!(quiet["comparison"]["result"]["net_savings_usd"], "48000");
    update(&f, &confirmed, "stop").await;
    assert_eq!(approve(&f, &fresh, &body, StatusCode::OK).await, quiet);
    assert!(rules(&f, f.buyer).await.is_empty());
    assert!(feed(&f, f.buyer).await.is_empty());
    no_trade(&f).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn physical_savings_stops_at_booking_and_rechecks_the_stem_after_the_feed_wait() {
    let (mut f, _, alt) = market().await;
    desk_physical_booking::physical(&mut f, true);
    gate(&mut f, true);
    let cutoff = desk_physical_booking::schedule() - chrono::Duration::hours(20);
    let mut request = desk_physical_booking::request(cutoff);
    request.as_object_mut().unwrap().remove("heads_up_hours");
    request["command_id"] = json!(Uuid::new_v4());
    request["quantity_mt"] = json!("3000");
    let (status, watch) = f
        .send(
            Method::POST,
            &format!("{DESK}/watches"),
            Some(f.buyer),
            Some(request),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{watch}");
    let card = review(&f, &watch).await;
    stale(&f, &card, &deadline()).await;
    let body = json!({"expires_at":cutoff});
    quote(&f, alt, 840).await;
    let saved = approve(&f, &card, &body, StatusCode::OK).await;
    assert_eq!(saved["trigger"]["expires_at"], body["expires_at"]);
    assert_eq!(saved["trigger"]["watch_status"], "active");
    quote(&f, alt, 800).await;

    // A revision-preserving correction during a delayed feed write must
    // roll back the claim and audit. Reuse only a fully matching stem.
    let correct = async |qty: &str| {
        let updated = sqlx::query("UPDATE public.desk_requirements SET terms=terms||jsonb_build_object('quantity_mt',$1::text)
            WHERE id=(SELECT requirement_id FROM public.desk_spread_watches WHERE id=$2::text::uuid)")
            .bind(qty).bind(watch["watch_id"].as_str().unwrap()).execute(&f.admin).await.unwrap();
        assert_eq!(updated.rows_affected(), 1);
    };
    let mut admin = admin_connection().await;
    let mut holder = admin.begin().await.unwrap();
    sqlx::query("LOCK TABLE public.desk_audit_events IN SHARE MODE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let amend = async {
        blocked_on(&mut holder, "public.desk_audit_events").await;
        correct("2000").await;
        holder.commit().await.unwrap();
    };
    tokio::join!(reactor::market_pass(&f.state, Utc::now()), amend);
    reactor::market_pass(&f.state, Utc::now()).await;
    assert!(feed(&f, f.buyer).await.is_empty());
    assert_decision(&f, &card, Some("active")).await;
    correct("3000").await;
    reactor::market_pass(&f.state, Utc::now()).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    let events = feed(&f, f.buyer).await;
    assert_eq!(events.len(), 1);
    let notice = &events[0]["artifacts"][0]["port_savings"];
    assert_eq!(notice["voyage"], card["voyage"]);
    assert_eq!(notice["trigger_id"], card["artifact_id"]);
    assert_eq!(notice["expires_at"], body["expires_at"]);
    assert_eq!(notice["baseline"]["alternate_ask_usd_per_mt"], "840");
    assert_eq!(notice["comparison"]["result"]["net_savings_usd"], "48000");
    assert!(!notice.to_string().contains("watch_id"));
    assert_decision(&f, &card, Some("fired")).await;
    no_trade(&f).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_second_device_cannot_deliver_a_fired_savings_notice_after_pause_and_resume() {
    let (mut f, watch, alt) = setup().await;
    let sender = install_recording_push(&mut f.state);
    gate(&mut f, true);
    let card = review(&f, &watch).await;
    approve(&f, &card, &deadline(), StatusCode::OK).await;
    for endpoint in [
        "https://push.example.test/send/tablet",
        "https://push.example.test/send/phone",
    ] {
        let (status, body) = f
            .send(
                Method::POST,
                &format!("{DESK}/push/subscriptions"),
                Some(f.buyer),
                Some(subscription_body(endpoint)),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let release = sender.hold_next_response();
    quote(&f, alt, 800).await;
    reactor::market_pass(&f.state, Utc::now()).await;
    let sent = sender.wait_for(1).await;
    assert_eq!(sent[0].2["body"], "Review the latest update.");
    assert_eq!(sent[0].2["body_zh"], "请查看最新消息。");
    for hidden in [
        "Aurora",
        "Houston",
        "Rotterdam",
        "net_savings_usd",
        "quantity_mt",
    ] {
        assert!(!sent[0].2.to_string().contains(hidden));
    }
    let mut admin = admin_connection().await;
    let mut holder = admin.begin().await.unwrap();
    sqlx::query("LOCK TABLE public.orderbook_orders IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *holder)
        .await
        .unwrap();
    release.notify_one();
    blocked_on(&mut holder, "public.orderbook_orders").await;
    let paused = update(&f, &watch, "pause").await;
    update(&f, &paused, "resume").await;
    holder.commit().await.unwrap();
    assert_decision(&f, &card, Some("fired")).await;
    assert_eq!(feed(&f, f.buyer).await.len(), 1);
    no_trade(&f).await;
    drop(f);
    assert_eq!(sender.drained().await.len(), 1);
}
