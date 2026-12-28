//! Contract coverage for the buyer's read-only daily booking question.
use super::*;

const TODAY: &str = "/api/desk/watches?view=attention";

// Local times are current model evidence only. Compare every field with
// the UTC card and check that converting the clock never moves an instant.
fn check_clocks(items: &Value) -> Value {
    let mut plain = items.clone();
    for row in plain.as_array_mut().unwrap() {
        let times = row
            .as_object_mut()
            .unwrap()
            .remove("booking_local")
            .unwrap();
        let zone: chrono_tz::Tz = row["timezone"].as_str().unwrap().parse().unwrap();
        let local = |at: &Value| {
            at.as_str()
                .unwrap()
                .parse::<chrono::DateTime<Utc>>()
                .unwrap()
                .with_timezone(&zone)
        };
        let cutoff = local(&row["cutoff_at"]);
        let mut expected = json!({"booking_closes":cutoff});
        if row["reminder"] == "pending" {
            expected["standard_reminder"] = json!(cutoff - chrono::Duration::minutes(30));
        }
        if let Some(at) = row.get("check_in_at") {
            expected["early_check_in"] = json!(local(at));
        }
        assert_eq!(times, expected);
    }
    plain
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn voyage_attention_is_private_replayable_and_read_only() {
    let f = Fixture::with_watches(true).await;
    let mut terms = voyage_arguments();
    terms["cutoff_at"] = json!(
        (Utc::now() + chrono::Duration::minutes(15))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    );
    let saved = save_voyage(&f, terms, &json!(Uuid::new_v4())).await;
    let id = saved["watch_id"].as_str().unwrap().parse::<Uuid>().unwrap();
    sqlx::query(
        "INSERT INTO desk_watch_notices (watch_id, user_id, organization_id, cutoff_at, suppression_reason)
         SELECT id, user_id, organization_id, cutoff_at, 'daily_cap' FROM desk_spread_watches WHERE id = $1"
    ).bind(id).execute(&f.admin).await.unwrap();

    // Opening today's priority needs neither a chat turn nor a market lookup.
    let (status, direct) = f.send(Method::GET, TODAY, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{direct}");
    assert_eq!(direct["total"], 1);
    assert!(
        direct["as_of"]
            .as_str()
            .unwrap()
            .parse::<chrono::DateTime<Utc>>()
            .is_ok()
    );
    assert_eq!(direct["items"][0]["watch_id"], saved["watch_id"]);
    assert_eq!(direct["items"][0]["revision"], saved["revision"]);
    assert!(direct.get("watches").is_none());
    let (status, other) = f.send(Method::GET, TODAY, Some(f.other_buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{other}");
    assert_eq!(other["items"], json!([]));
    assert_eq!(other["total"], 0);
    let (status, seller) = f.send(Method::GET, TODAY, Some(f.supplier), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{seller}");
    assert_eq!(seller["detail"]["code"], "BUYER_REQUIRED");
    for query in ["view=unknown", "view=attention&now=2050-01-01"] {
        let url = format!("{DESK}/watches?{query}");
        let (status, reply) = f.send(Method::GET, &url, Some(f.buyer), None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    }
    assert_eq!(f.model.calls(), 0);
    assert_eq!(f.count("SELECT count(*) FROM desk_events").await, 0);

    let thread = f.thread(f.buyer).await;
    let question = || json!({"text":"Which voyages need attention today?", "mode":"type", "client_turn_id":Uuid::new_v4()});
    let body = question();
    let (status, turn) = f
        .turn(
            f.buyer,
            thread,
            body.clone(),
            vec![
                tool_reply("voyage_attention", json!({})),
                text_reply("Aurora is coming up first."),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    let content = voyage_tool_result(&f, "voyage_attention");
    let card = &turn["artifacts"][0];
    assert_eq!(card["artifact_type"], "voyage_attention", "{turn}");
    let summary = &card["summary"];
    let mut evidence = summary["items"].clone();
    assert!(evidence[0].get("reminder_skip_reason").is_none());
    evidence[0]["reminder_skip_reason"] = json!("daily alert limit reached");
    assert_eq!(check_clocks(&content["items"]), evidence);
    // This turn has no digits. The same dated facts should still reach the
    // verifier, with no private keys or change to stored history.
    let checked = f.model.last_verifier_payload();
    assert_eq!(checked["current_cards"][0]["summary"], content);
    assert_eq!(checked["evidence"], json!([]));
    assert_eq!(summary["total"], 1);
    assert_eq!(summary["items"][0]["vessel"], "Aurora");
    assert_eq!(summary["items"][0]["priority"], "urgent");
    assert_eq!(summary["items"][0]["reminder"], "suppressed");
    let mut linked = summary["items"].clone();
    linked[0]["watch_id"] = saved["watch_id"].clone();
    linked[0]["revision"] = saved["revision"].clone();
    assert_eq!(direct["items"], linked);
    assert!(summary["items"][0].get("revision").is_none());
    for secret in [
        "target_usd_per_mt",
        "entry_usd_per_mt",
        "January index A",
        "watch_id",
        "quantity_mt",
    ] {
        assert!(!content.to_string().contains(secret));
        assert!(!card.to_string().contains(secret));
    }
    assert_eq!(turn["proposals"], json!([]));
    let (status, replay) = f.post_turn(f.buyer, thread, body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay["artifacts"], turn["artifacts"]);

    // A named lookup need not create a card. The current outcome and the
    // earlier dated evidence still belong in the check, outside market data.
    let (status, follow_up) = f.turn(
        f.buyer,
        thread,
        json!({"text":"Did Aurora's reminder go out?", "mode":"type", "client_turn_id":Uuid::new_v4()}),
        vec![tool_reply("find_voyages", json!({"vessel":"Aurora"})), text_reply("It was skipped.")],
    ).await;
    assert_eq!(status, StatusCode::OK);
    let verified = f.model.last_verifier_payload();
    let lookup = &verified["desk_context"]["saved_settings"]["watches"][0];
    assert!(verified["desk_context"]["saved_settings"]["voyage_attention"].is_null());
    assert_eq!(lookup["vessel"], "Aurora");
    assert_eq!(
        lookup["booking_local"]["booking_closes"],
        content["items"][0]["booking_local"]["booking_closes"]
    );
    assert!(lookup["booking_local"]["scheduled_reminder"].is_string());
    assert!(lookup["booking_local"].get("posted_in_chat").is_none());
    assert_eq!(
        lookup["reminder_skip_reason"],
        evidence[0]["reminder_skip_reason"]
    );
    assert!(lookup.get("watch_id").is_none() && lookup.get("revision").is_none());
    assert_eq!(
        verified["shown_cards_in_history"][0]["summary"]["items"],
        evidence
    );
    assert_eq!(verified["evidence"], json!([]));
    assert_eq!(follow_up["artifacts"], json!([]));
    assert_eq!(
        follow_up["assistant_event"]["content"]["turn_evidence"],
        json!([])
    );

    let other = f.thread(f.other_buyer).await;
    let (status, answer) = f
        .turn(
            f.other_buyer,
            other,
            question(),
            vec![
                tool_reply("voyage_attention", json!({})),
                text_reply("Nothing is due today."),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["artifacts"][0]["summary"]["items"], json!([]));
    assert!(!f.model.last_messages().contains("Aurora"));
    let empty = f.model.last_verifier_payload();
    assert_eq!(empty["current_cards"][0]["summary"]["items"], json!([]));
    assert!(!empty.to_string().contains("Aurora"));
    assert!(
        !f.model
            .last_messages()
            .contains("daily alert limit reached")
    );
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_commands").await, 1);
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices").await, 1);
    assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn attention_shows_todays_early_check_in_separately_from_the_later_booking() {
    use chrono::{Duration, Timelike};
    use verdaxis_read::desk::proactive::booking::reminder_pass;

    let mut f = Fixture::with_watches(true).await;
    super::desk_physical_booking::physical(&mut f, true);
    // Pick a zone where the local hour is always between 06:00 and 18:00.
    // These future cutoffs and earlier reminders then cannot straddle today
    // by accident when the suite starts near midnight UTC.
    let now = Utc::now().with_nanosecond(0).unwrap();
    let zone = if (6..18).contains(&now.hour()) {
        "UTC"
    } else {
        "Etc/GMT-12"
    };
    let upcoming = now + Duration::minutes(15);
    let previous = now - Duration::minutes(5);
    for (vessel, when, hours) in [("Aurora", upcoming, 24), ("Vega", previous, 168)] {
        let mut terms = super::desk_physical_booking::request(when + Duration::hours(hours));
        terms["vessel"] = json!(vessel);
        terms["timezone"] = json!(zone);
        terms["heads_up_hours"] = json!(hours);
        terms["command_id"] = json!(Uuid::new_v4());
        let (status, reply) = f
            .send(
                Method::POST,
                &format!("{DESK}/watches"),
                Some(f.buyer),
                Some(terms),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{reply}");
    }
    let mut later = voyage_arguments();
    later["vessel"] = json!("Later today");
    later["timezone"] = json!(zone);
    later["cutoff_at"] = json!(now + Duration::hours(3));
    save_voyage(&f, later, &json!(Uuid::new_v4())).await;
    assert_eq!(reminder_pass(&f.state, now).await.unwrap(), 1);
    let (status, direct) = f.send(Method::GET, TODAY, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{direct}");
    assert_eq!(direct["total"], 3);
    let mut without_links = direct["items"].clone();
    for item in without_links.as_array_mut().unwrap() {
        let fields = item.as_object_mut().unwrap();
        assert!(fields.remove("watch_id").unwrap().is_string());
        assert_eq!(fields.remove("revision"), Some(json!(1)));
    }
    // The original list choices continue to return full saved terms.
    for (suffix, count) in [("", 1), ("?include_physical=true", 3)] {
        let url = format!("{DESK}/watches{suffix}");
        let (status, reply) = f.send(Method::GET, &url, Some(f.buyer), None).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["watches"].as_array().unwrap().len(), count);
        assert!(reply["watches"][0].get("quantity_mt").is_some());
        assert!(reply.get("items").is_none());
    }
    let thread = f.thread(f.buyer).await;
    let (status,turn)=f.turn(f.buyer,thread,
        json!({"mode":"type","text":"Which voyages need attention today?","client_turn_id":Uuid::new_v4()}),
        vec![tool_reply("voyage_attention",json!({})),text_reply("Aurora has a check-in first.")],
    ).await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    let summary = &turn["artifacts"][0]["summary"];
    assert_eq!(summary["total"], 3, "{turn}");
    assert_eq!(without_links, summary["items"]);
    let rows = &summary["items"];
    // Pending and sent notices have no skip reason, even in the tool output.
    let content = voyage_tool_result(&f, "voyage_attention");
    assert_eq!(&check_clocks(&content["items"]), rows);
    assert_eq!(
        f.model.last_verifier_payload()["current_cards"][0]["summary"],
        content
    );
    assert!(!content.to_string().contains("daily alert limit reached"));
    assert_eq!(rows[0]["vessel"], "Aurora");
    assert_eq!(rows[0]["objective"], "physical");
    assert_eq!(rows[0]["priority"], "today");
    assert_eq!(rows[0]["check_in_at"], json!(upcoming));
    assert_eq!(rows[0]["check_in_reminder"], "pending");
    assert_eq!(rows[0]["cutoff_at"], json!(upcoming + Duration::hours(24)));
    assert_eq!(rows[1]["vessel"], "Later today");
    assert!(rows[1].get("check_in_at").is_none());
    assert!(rows[1].get("objective").is_none());
    assert_eq!(rows[2]["vessel"], "Vega");
    assert_eq!(rows[2]["check_in_at"], json!(previous));
    assert_eq!(rows[2]["check_in_reminder"], "sent");
    assert_eq!(rows[2]["reminder"], "pending");
    assert!(!rows.to_string().contains("watch_id"));
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices").await, 1);
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_commands").await, 3);

    // Advance the worker to the pending check-in with no allowance left.
    // The sent check-in and closing reminders must stay unchanged.
    buyer_control(&f, json!({"max_daily_proactive_wakes": 0})).await;
    assert_eq!(reminder_pass(&f.state, upcoming).await.unwrap(), 0);
    assert_eq!(
        f.count(
            "SELECT count(*) FROM desk_watch_notices WHERE suppression_reason='early_daily_cap'"
        )
        .await,
        1
    );
    // The model recognizes the ship from context and asks for no tools.
    // Both models still see the worker's outcome, separately from the old
    // card. The refresh is neither a new card nor evidence of a price.
    let (status, implicit) = f
        .turn(
            f.buyer,
            thread,
            json!({"mode":"type","text":"Did hers go out?","client_turn_id":Uuid::new_v4()}),
            vec![text_reply("It was skipped.")],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{implicit}");
    assert!(
        f.model
            .last_messages()
            .contains("daily alert limit reached")
    );
    let checked = f.model.last_verifier_payload();
    let latest = &checked["desk_context"]["saved_settings"]["voyage_attention"];
    let mut observed = rows.clone();
    observed[0]["check_in_reminder"] = json!("suppressed");
    observed[0]["check_in_skip_reason"] = json!("daily alert limit reached");
    assert_eq!(check_clocks(&latest["items"]), observed);
    assert_eq!(
        checked["shown_cards_in_history"][0]["summary"]["items"],
        *rows
    );
    assert_eq!(checked["current_cards"], json!([]));
    assert_eq!(checked["evidence"], json!([]));
    assert_eq!(implicit["artifacts"], json!([]));
    assert_eq!(
        implicit["assistant_event"]["content"]["turn_evidence"],
        json!([])
    );
    let (status, turn) = f.turn(f.buyer, thread,
        json!({"mode":"type","text":"What happened to the early reminder?","client_turn_id":Uuid::new_v4()}),
        vec![tool_reply("voyage_attention",json!({})),text_reply("The daily alert limit was reached.")],
    ).await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    let updated = voyage_tool_result(&f, "voyage_attention");
    let mut expected = rows.clone();
    expected[0]["check_in_reminder"] = json!("suppressed");
    expected[0]["check_in_skip_reason"] = json!("daily_limit");
    assert_eq!(turn["artifacts"][0]["summary"]["items"], expected);
    assert_eq!(check_clocks(&updated["items"]), observed);
    assert!(
        f.model.last_verifier_payload()["desk_context"]["saved_settings"]["voyage_attention"]
            .is_null()
    );
    assert_eq!(
        f.model.last_verifier_payload()["current_cards"][0]["summary"],
        updated
    );
}

/// A supplier's claims cannot establish whether the buyer's reminder fired.
/// A subsequent question can still check the worker's receipt privately.
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_supplier_forward_does_not_hide_the_buyers_later_reminder_receipt() {
    let f = Fixture::with_watches(true).await;
    let mut terms = voyage_arguments();
    terms["cutoff_at"] = json!(
        (Utc::now() + chrono::Duration::minutes(15))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    );
    let saved = save_voyage(&f, terms, &json!(Uuid::new_v4())).await;
    let thread = f.thread(f.buyer).await;
    let message = |mode: &str, text: &str| {
        json!({
            "mode":mode,"text":text,"client_turn_id":Uuid::new_v4()
        })
    };
    let (status, first) = f
        .turn(
            f.buyer,
            thread,
            message("type", "Which reminder is next?"),
            vec![
                tool_reply("voyage_attention", json!({})),
                text_reply("Aurora is due first."),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let initial = &first["artifacts"][0]["summary"]["items"];
    assert_eq!(initial[0]["reminder"], "pending");
    let id: Uuid = saved["watch_id"].as_str().unwrap().parse().unwrap();
    sqlx::query(
        "INSERT INTO desk_watch_notices (watch_id, user_id, organization_id, cutoff_at, suppression_reason)
         SELECT id, user_id, organization_id, cutoff_at, 'daily_cap' FROM desk_spread_watches WHERE id = $1"
    ).bind(id).execute(&f.admin).await.unwrap();
    let (status, note) = f
        .turn(
            f.buyer,
            thread,
            message("forwarded", "Supplier says Aurora's reminder went out."),
            vec![text_reply("I have the supplier's note.")],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{note}");
    assert!(
        !f.model
            .last_messages()
            .contains("daily alert limit reached")
    );
    assert!(
        f.model.last_verifier_payload()["desk_context"]["saved_settings"]
            .get("voyage_attention")
            .is_none()
    );
    let (status, followup) = f
        .turn(
            f.buyer,
            thread,
            message("type", "Did hers actually go out?"),
            vec![text_reply("I saw the earlier reminder.")],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{followup}");
    // The receipt is for checking the draft only, separate from tool
    // selection, remembered facts, earlier cards and market prices.
    assert!(
        !f.model
            .last_messages()
            .contains("daily alert limit reached")
    );
    for name in ["save_memory", "spread_monitor", "compare_port_offers"] {
        assert!(!f.model.last_tools().iter().any(|n| n == name), "{name}");
    }
    let verified = f.model.last_verifier_payload();
    let latest = &verified["desk_context"]["saved_settings"]["voyage_attention"]["items"];
    assert_eq!(latest[0]["reminder"], "suppressed");
    assert_eq!(
        latest[0]["reminder_skip_reason"],
        "daily alert limit reached"
    );
    assert_eq!(latest[0]["vessel"], "Aurora");
    assert!(latest[0].get("watch_id").is_none());
    assert_eq!(
        verified["shown_cards_in_history"][0]["summary"]["items"],
        *initial
    );
    assert_eq!(verified["evidence"], json!([]));
    assert_eq!(followup["artifacts"], json!([]));
    assert_eq!(followup["proposals"], json!([]));
    assert_eq!(f.count("SELECT count(*) FROM desk_watch_notices").await, 1);
    assert_eq!(f.count("SELECT count(*) FROM orderbook_orders").await, 0);
}
