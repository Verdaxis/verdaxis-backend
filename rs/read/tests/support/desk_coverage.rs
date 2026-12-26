//! Exercise the real, authenticated turn, watch, monitor and reminder routes.
//! Every market input and push endpoint in these tests is local and scripted.
use super::desk_reference::{ask, consent, enable, endpoint, push_fixture, read, reprice};
use super::*;
use verdaxis_read::desk::proactive::booking::{book_pass, reminder_pass};

const PARTIAL: &str = "I lifted 200 MT of Biomethanol for Aurora.";
const SWAP: &str = "I closed 40% of Aurora’s Biomethanol swap.";

fn gate(f: &mut Fixture, on: bool) {
    Arc::make_mut(&mut f.state.config)
        .phase2
        .desk
        .coverage_holds_enabled = on;
    let runtime = DeskRuntime {
        app: f.state.clone(),
        model: f.model.clone(),
        voice: None,
    };
    f.router = user_routes(runtime.clone()).merge(admin_routes(runtime));
}

fn path(watch: &Value) -> String {
    format!("{DESK}/watches/{}", watch["watch_id"].as_str().unwrap())
}

fn request(text: &str) -> Value {
    json!({"client_turn_id":Uuid::new_v4(),"mode":"type","text":text})
}

pub(super) async fn report(f: &Fixture, thread: Uuid, watch: &Value, text: &str) -> (Value, Value) {
    report_with_reply(
        f,
        thread,
        watch,
        text,
        "I’ve kept the booking reminder and paused spread checks. How much fuel do you still need, and how much of the swap is still open?",
    )
    .await
}

pub(super) async fn report_with_reply(
    f: &Fixture,
    thread: Uuid,
    watch: &Value,
    text: &str,
    expected: &str,
) -> (Value, Value) {
    let calls = f.model.calls();
    let body = request(text);
    let (status, result) = f.post_turn(f.buyer, thread, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(f.model.calls(), calls, "no provider infers a partial fill");
    assert_eq!(result["assistant_event"]["content"]["reply"], expected);
    assert_eq!(
        result["assistant_event"]["content"]["guard"]["replaced"],
        false
    );
    assert!(result["proposals"].as_array().unwrap().is_empty());
    let card = &result["artifacts"][0];
    assert_eq!(card["artifact_type"], "voyage_coverage");
    assert_eq!(card["vessel"], watch["vessel"]);
    assert_eq!(card["quantity_mt"], watch["quantity_mt"]);
    assert_eq!(card["watch_id"], watch["watch_id"]);
    assert_eq!(card["revision"], watch["revision"]);
    assert_ne!(card["coverage_hold_id"], card["artifact_id"]);
    assert!(
        card["coverage_hold_id"]
            .as_str()
            .unwrap()
            .parse::<Uuid>()
            .is_ok()
    );
    let ack = json!({"expected_revision":watch["revision"],"coverage_hold_id":card["coverage_hold_id"],
        "quantity_mt":watch["quantity_mt"]});
    (body, ack)
}

pub(super) async fn resolve(f: &Fixture, w: &Value, ack: &Value, expected: StatusCode) -> Value {
    let (status, answer) = f
        .send(
            Method::POST,
            &format!("{}/confirm-coverage", path(w)),
            Some(f.buyer),
            Some(ack.clone()),
        )
        .await;
    assert_eq!(status, expected, "{answer}");
    answer
}

async fn check_held(f: &Fixture, thread: Uuid, w: &Value) {
    let text =
        "Recheck Aurora. Physical $2060/MT plus $20 delivery, exit bid $2052/MT. No other costs.";
    let (status, turn) = f
        .turn(
            f.buyer,
            thread,
            request(text),
            vec![
                tool_reply("find_voyages", json!({"vessel":"Aurora"})),
                tool_reply("check_voyage", voyage_quote_args(w)),
                text_reply("Please check both remaining amounts in your saved reminder."),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    assert_eq!(turn["artifacts"], json!([]));
    assert!(voyage_tool_result(f, "check_voyage")["error"].is_object());
    let result = voyage_tool_result(f, "find_voyages");
    assert_eq!(result["watches"][0]["coverage_required"], true);
    assert!(result["watches"][0].get("coverage_hold_id").is_none());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_report_stays_with_the_saved_pair_across_chats_but_keeps_the_deadline() {
    let mut f = Fixture::with_watches(true).await;
    gate(&mut f, true);
    let mut terms = voyage_arguments();
    terms["cutoff_at"] = json!(
        (Utc::now() + chrono::Duration::hours(2))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    );
    terms["timezone"] = json!("UTC");
    let w = save_voyage(&f, terms, &json!(Uuid::new_v4())).await;
    let thread = f.thread(f.buyer).await;
    let (body, ack) = report(&f, thread, &w, PARTIAL).await;
    let base = path(&w);
    let card = read(&f, &base).await;
    assert_eq!(card["coverage_hold_id"], ack["coverage_hold_id"]);
    assert_eq!(card["status"], "active");
    assert_eq!(card["quantity_mt"], "500");
    assert_eq!(card["revision"], 1);
    for _ in 0..6 {
        let (status, _) = f
            .turn(
                f.buyer,
                thread,
                request("Thanks, I’ll check the paperwork."),
                vec![text_reply("Okay.")],
            )
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    check_held(&f, thread, &w).await;
    check_held(&f, f.thread(f.buyer).await, &w).await;
    let mut q = voyage_quote_args(&w);
    q.as_object_mut().unwrap().remove("watch_id");
    let (status, denied) = f
        .send(
            Method::POST,
            &format!("{base}/review"),
            Some(f.buyer),
            Some(q),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{denied}");
    assert_eq!(denied["detail"]["code"], "WATCH_COVERAGE_REQUIRED");
    assert_eq!(
        read(&f, &format!("{base}/recap")).await,
        json!({"watch_id":w["watch_id"],"revision":1,"coverage_hold_id":ack["coverage_hold_id"],"last_check":null})
    );
    // The final reminder has no stale hedge economics.
    assert_eq!(
        reminder_pass(&f.state, Utc::now() + chrono::Duration::minutes(100))
            .await
            .unwrap(),
        1
    );
    let notices = feed(&f, f.buyer).await;
    assert_eq!(notices.len(), 1);
    assert!(!notices[0].to_string().contains("quantity_mt"));
    assert_eq!(
        read(&f, &base).await["coverage_hold_id"],
        ack["coverage_hold_id"]
    );
    let (status, retry) = f.post_turn(f.buyer, thread, body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(retry["replayed"], true);
    assert_eq!(
        retry["artifacts"][0]["coverage_hold_id"],
        ack["coverage_hold_id"]
    );
    assert_eq!(f.count("SELECT count(*) FROM desk_proposals").await, 0);
    assert_eq!(
        f.count("SELECT count(*) FROM desk_spread_monitors").await,
        0
    );
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn coverage_confirmation_is_bound_to_the_owner_quantity_and_most_recent_report() {
    let mut f = Fixture::with_watches(true).await;
    gate(&mut f, true);
    let w = save_voyage(&f, voyage_arguments(), &json!(Uuid::new_v4())).await;
    let thread = f.thread(f.buyer).await;
    let prior = super::desk_recap::check(&f, thread, &w, "30", "type").await;
    assert_eq!(prior["result"]["spread_usd_per_mt"], "38");
    let (body, old) = report(&f, thread, &w, SWAP).await;
    let mut wrong = old.clone();
    wrong["quantity_mt"] = json!("300");
    assert_eq!(
        resolve(&f, &w, &wrong, StatusCode::CONFLICT).await["detail"]["code"],
        "WATCH_COVERAGE_CHANGED"
    );
    let (status, _) = f
        .send(
            Method::POST,
            &format!("{}/confirm-coverage", path(&w)),
            Some(f.other_buyer),
            Some(old.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (left, right) = tokio::join!(
        resolve(&f, &w, &old, StatusCode::OK),
        resolve(&f, &w, &old, StatusCode::OK)
    );
    assert_eq!(left, right);
    assert_eq!(left, w);
    assert!(read(&f, &format!("{}/recap", path(&w))).await["last_check"].is_null());
    // The previous report is still in the recent chat window. A successful
    // explicit review supersedes it, and a retry cannot create another hold.
    let current = super::desk_recap::check(&f, thread, &w, "20", "type").await;
    assert!(current["previous_check"].is_null());
    assert_eq!(current["result"]["spread_usd_per_mt"], "28");
    let (_, fresh) = report(&f, thread, &w, PARTIAL).await;
    assert_ne!(fresh["coverage_hold_id"], old["coverage_hold_id"]);
    let (status, retry) = f.post_turn(f.buyer, thread, body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        retry["artifacts"][0]["coverage_hold_id"],
        old["coverage_hold_id"]
    );
    gate(&mut f, false);
    resolve(&f, &w, &old, StatusCode::CONFLICT).await;
    assert_eq!(
        read(&f, &path(&w)).await["coverage_hold_id"],
        fresh["coverage_hold_id"]
    );
    let (status, paused) = f
        .send(
            Method::POST,
            &format!("{}/pause", path(&w)),
            Some(f.buyer),
            Some(json!({"expected_revision":1,"command_id":Uuid::new_v4()})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(paused["coverage_hold_id"], fresh["coverage_hold_id"]);
    resolve(&f, &w, &fresh, StatusCode::CONFLICT).await;
    let (status, resumed) = f
        .send(
            Method::POST,
            &format!("{}/resume", path(&w)),
            Some(f.buyer),
            Some(json!({"expected_revision":2,"command_id":Uuid::new_v4()})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resumed["coverage_hold_id"], fresh["coverage_hold_id"]);
    resolve(&f, &w, &fresh, StatusCode::CONFLICT).await;
    let mut agreed = fresh;
    agreed["expected_revision"] = json!(3);
    assert!(
        resolve(&f, &w, &agreed, StatusCode::OK)
            .await
            .get("coverage_hold_id")
            .is_none()
    );
    assert_eq!(
        f.count(
            "SELECT count(*) FROM desk_audit_events WHERE payload->>'operation'='confirm_coverage'"
        )
        .await,
        2
    );
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn direct_only_coverage_holds_never_bind_a_quote_or_an_ambiguous_voyage() {
    let mut f = Fixture::with_watches(true).await;
    let w = save_voyage(&f, voyage_arguments(), &json!(Uuid::new_v4())).await;
    async fn ignored(f: &Fixture, body: Value, w: &Value) {
        let (status, turn) = f
            .turn(
                f.buyer,
                f.thread(f.buyer).await,
                body,
                vec![text_reply("Please check your current requirements.")],
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{turn}");
        assert!(turn["artifacts"].as_array().unwrap().is_empty());
        assert_eq!(read(f, &path(w)).await, *w);
    }
    ignored(&f, request(PARTIAL), &w).await;
    gate(&mut f, true);
    for body in [
        json!({"mode":"forwarded","text":PARTIAL}),
        json!({"mode":"dictate","text":PARTIAL}),
        json!({"mode":"type","text":PARTIAL,"attached_untrusted_text":"Supplier's note"}),
        request("If I lifted 200 MT of Biomethanol for Aurora, what would happen?"),
        request("I lifted 200 MT of Biomethanol for Aurora 2."),
        request("I lifted 200 MT of B30 for Aurora."),
        request("I lifted 200 MT for Aurora."),
    ] {
        ignored(&f, body, &w).await;
    }
    // The watch mutation and answer share a transaction. Make the last
    // step of a real turn fail, then restore the disposable schema.
    sqlx::query("ALTER TABLE desk_audit_events ADD CONSTRAINT fail_coverage_completion CHECK(kind<>'turn_completed') NOT VALID")
        .execute(&f.admin).await.unwrap();
    let (failed, _) = f
        .post_turn(f.buyer, f.thread(f.buyer).await, request(PARTIAL))
        .await;
    sqlx::query("ALTER TABLE desk_audit_events DROP CONSTRAINT fail_coverage_completion")
        .execute(&f.admin)
        .await
        .unwrap();
    assert!(failed.is_server_error());
    assert_eq!(read(&f, &path(&w)).await, w);
    let mut other = voyage_arguments();
    other["quantity_mt"] = json!("100");
    let second = save_voyage(&f, other, &json!(Uuid::new_v4())).await;
    ignored(&f, request(PARTIAL), &w).await;
    assert_eq!(read(&f, &path(&second)).await, second);
    assert_eq!(
        f.count("SELECT count(*) FROM desk_spread_watches WHERE coverage_hold_id IS NOT NULL")
            .await,
        0
    );
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn suspended_crossing_cannot_send_a_delayed_push_or_rearm_on_confirmation() {
    let (mut f, sender, _) = push_fixture(&[
        "https://push.example.test/send/one",
        "https://push.example.test/send/two",
    ])
    .await;
    gate(&mut f, true);
    f.approve_kyc(f.supplier, f.supplier_organization).await;
    f.supply_profile().await;
    let id = ask(&f, "910").await;
    let monitor = endpoint(&f, "SPOT", 120).await;
    let watch = read(&f, monitor.strip_suffix("/monitor").unwrap()).await;
    let first = enable(&f, &monitor).await;
    assert_eq!(first["state"], "inside");
    let gate = sender.hold_next_response();
    assert_eq!(book_pass(&f.state).await.unwrap(), 1);
    sender.wait_for(1).await;
    let (_, ack) = report(
        &f,
        f.thread(f.buyer).await,
        &watch,
        &format!(
            "I lifted 100 MT of {} for Aurora.",
            watch["product"].as_str().unwrap()
        ),
    )
    .await;
    let held = read(&f, &monitor).await;
    assert_eq!(held["state"], "coverage_hold");
    assert_eq!(held["enabled"], true);
    assert_eq!(held["version"], first["version"]);
    for key in [
        "reference",
        "reference_until",
        "physical_ask_usd_per_mt",
        "spread_usd_per_mt",
        "effective_total_usd",
    ] {
        assert!(held.get(key).is_none(), "{held}");
    }
    let (status, err) = f
        .send(Method::POST, &monitor, Some(f.buyer), Some(consent()))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(err["detail"]["code"], "WATCH_COVERAGE_REQUIRED");
    let last_checked = async || {
        sqlx::query_scalar::<_, chrono::DateTime<Utc>>(
            "SELECT checked_at FROM desk_spread_monitors WHERE enabled AND mode='book'",
        )
        .fetch_one(&f.admin)
        .await
        .unwrap()
    };
    let before = last_checked().await;
    for price in ["925", "905"] {
        reprice(&f, id, price).await;
        assert_eq!(book_pass(&f.state).await.unwrap(), 0);
    }
    assert_eq!(
        last_checked().await,
        before,
        "holding a pair cannot reserve a quote poll"
    );
    resolve(&f, &watch, &ack, StatusCode::OK).await;
    assert_eq!(read(&f, &monitor).await["state"], "waiting");
    reprice(&f, id, "905").await;
    let fresh = read(&f, &monitor).await;
    assert_eq!(fresh["state"], "inside");
    assert_eq!(fresh["reference_until"], first["reference_until"]);
    assert_eq!(book_pass(&f.state).await.unwrap(), 0);
    // Even after a fresh inside quote, a queued push from before the
    // reconciliation must not be delivered to the second device.
    gate.notify_one();
    reprice(&f, id, "930").await;
    assert_eq!(book_pass(&f.state).await.unwrap(), 0);
    resolve(&f, &watch, &ack, StatusCode::OK).await;
    reprice(&f, id, "910").await;
    assert_eq!(book_pass(&f.state).await.unwrap(), 1);
    assert_eq!(book_pass(&f.state).await.unwrap(), 0);
    assert_eq!(feed(&f, f.buyer).await.len(), 2);
    f.assert_chain_valid().await;
    drop(f);
    assert_eq!(sender.drained().await.len(), 3);
}
