//! Desk trigger routes, the proactive feed page and the live feed stream on a
//! migrated disposable PostgreSQL with deployed ACLs. Run by
//! `run_desk_postgres.sh`; every case starts from emptied desk tables.
#![cfg(feature = "contract-tests")]

#[path = "support/desk_fixture.rs"]
mod desk_fixture;

use std::collections::HashSet;
use std::time::Duration;

use axum::{
    body::{Body, BodyDataStream},
    http::{Method, Request, StatusCode},
    response::Response,
};
use chrono::{DateTime, Utc};
use desk_fixture::{DESK, DeskFixture, ISSUER, POINT, PRODUCT, SECRET, token};
use futures_util::StreamExt;
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use tower::ServiceExt;
use uuid::Uuid;
use verdaxis_read::desk::{
    DeskActor, DeskRole,
    artifacts::{DeskArtifact, Provenance},
    feed::{FeedEventKind, FeedMessage, FeedScope, append_feed_event, feed_thread_id},
    triggers::{TriggerKind, claim_fire, due_triggers},
};

const BEGIN_READ_WRITE: &str = "BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE";
/// The longest wait for one stream frame.
const FRAME_WAIT: Duration = Duration::from_secs(10);

fn price_trigger(threshold: &str) -> Value {
    json!({
        "kind": "price_below",
        "config": {
            "market_product": PRODUCT,
            "delivery_point": POINT,
            "threshold_usd_per_mt": threshold,
        },
    })
}

/// A stream token of `user` for `organization`, as `/api/auth/stream-token`
/// issues it, valid for `seconds`.
fn stream_token(user: Uuid, organization: Uuid, seconds: i64) -> String {
    let now = Utc::now().timestamp();
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &json!({"sub": user, "org_id": organization, "environment": "test", "type": "stream",
            "iat": now - 1, "exp": now + seconds, "iss": ISSUER, "aud": ISSUER}),
        &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .unwrap()
}

fn opportunity(headline: &str) -> DeskArtifact {
    DeskArtifact::ProactiveOpportunity {
        morning_brief: None,
        annual_availability: None,
        port_savings: None,
        physical_offer_alert: None,
        price_alert: None,
        artifact_id: Uuid::new_v4(),
        trigger_kind: "price_below".to_owned(),
        headline: headline.to_owned(),
        summary: "A real offer is at or below your threshold.".to_owned(),
        recommended_proposal_id: None,
        savings_usd_per_mt: None,
        provenance: Provenance::Live,
    }
}

fn actor(f: &DeskFixture, user: Uuid) -> DeskActor {
    DeskActor {
        user_id: user,
        organization_id: f.buyer_organization,
        role: DeskRole::Buyer,
    }
}

/// The live feed of `user` in `organization`.
fn scope(user: Uuid, organization: Uuid) -> FeedScope {
    FeedScope {
        user_id: user,
        organization_id: organization,
    }
}

/// Every feed item of `user`, newest first, read `limit` at a time through
/// the page cursor.
async fn walk_feed(f: &DeskFixture, user: Uuid, limit: usize) -> Vec<Value> {
    let mut items = Vec::new();
    let mut before: Option<String> = None;
    loop {
        let path = match &before {
            Some(cursor) => format!("{DESK}/feed?limit={limit}&before={cursor}"),
            None => format!("{DESK}/feed?limit={limit}"),
        };
        let (status, page) = f.send(Method::GET, &path, Some(user), None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        items.extend(page["items"].as_array().unwrap().iter().cloned());
        match page["next_cursor"].as_str() {
            Some(cursor) => before = Some(cursor.to_owned()),
            None => return items,
        }
    }
}

fn created_at(event: &Value) -> DateTime<Utc> {
    event["created_at"].as_str().unwrap().parse().unwrap()
}

async fn read_write(f: &DeskFixture) -> sqlx::pool::PoolConnection<sqlx::Postgres> {
    f.app.acquire().await.unwrap()
}

/// Store `count` feed cards of `user` in one transaction, so they share one
/// time; returns their ids.
async fn store_cards(f: &DeskFixture, user: Uuid, count: usize) -> Vec<String> {
    let mut connection = read_write(f).await;
    let connection: &mut PgConnection = &mut connection;
    let mut tx = connection.begin_with(BEGIN_READ_WRITE).await.unwrap();
    let mut ids = Vec::new();
    for index in 0..count {
        let event = append_feed_event(
            &mut tx,
            &actor(f, user),
            FeedEventKind::ProactiveCard,
            &format!("Card {index}"),
            &[opportunity(&format!("Offer {index}"))],
        )
        .await
        .unwrap();
        ids.push(event["id"].as_str().unwrap().to_owned());
    }
    tx.commit().await.unwrap();
    ids
}

async fn open_stream(f: &DeskFixture, request: Request<Body>) -> Response {
    f.router().oneshot(request).await.unwrap()
}

fn stream_request(query_token: Option<&str>, bearer: Option<Uuid>) -> Request<Body> {
    let uri = match query_token {
        Some(value) => format!("{DESK}/feed/stream?stream_token={value}"),
        None => format!("{DESK}/feed/stream"),
    };
    let mut request = Request::builder().method(Method::GET).uri(uri);
    if let Some(user) = bearer {
        request = request.header("authorization", format!("Bearer {}", token(user)));
    }
    request.body(Body::empty()).unwrap()
}

async fn refusal(response: Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Read the stream until `text` holds `needle`.
async fn read_until(stream: &mut BodyDataStream, text: &mut String, needle: &str) {
    while !text.contains(needle) {
        let chunk = tokio::time::timeout(FRAME_WAIT, stream.next())
            .await
            .unwrap_or_else(|_| panic!("no {needle} in time; got {text}"))
            .unwrap_or_else(|| panic!("the stream ended before {needle}; got {text}"))
            .unwrap();
        text.push_str(&String::from_utf8_lossy(&chunk));
    }
}

/// The JSON data of the first frame named `name`.
fn frame_data(text: &str, name: &str) -> Value {
    let frame = text
        .split("\n\n")
        .find(|frame| frame.lines().any(|line| line == format!("event: {name}")))
        .unwrap_or_else(|| panic!("no {name} frame in {text}"));
    let data = frame
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap_or_else(|| panic!("no data in {frame}"));
    serde_json::from_str(data).unwrap()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn triggers_round_trip_and_belong_to_their_user() {
    let f = DeskFixture::new().await;
    let triggers = format!("{DESK}/triggers");
    let (status, created) = f
        .send(
            Method::POST,
            &triggers,
            Some(f.buyer),
            Some(price_trigger("748.50")),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let trigger = &created["trigger"];
    assert_eq!(trigger["kind"], "price_below");
    assert_eq!(trigger["config"]["threshold_usd_per_mt"], "748.5");
    assert_eq!(trigger["enabled"], true);
    assert_eq!(trigger["cooldown_seconds"], 1800);
    assert_eq!(trigger["last_fired_at"], Value::Null);
    let id = trigger["id"].as_str().unwrap().to_owned();
    let item = format!("{triggers}/{id}");

    let (status, listed) = f.send(Method::GET, &triggers, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["triggers"].as_array().unwrap().len(), 1);
    let (_, other) = f
        .send(Method::GET, &triggers, Some(f.other_buyer), None)
        .await;
    assert_eq!(other["triggers"], json!([]));

    let update = json!({"enabled": false, "cooldown_seconds": 300,
        "config": {"market_product": PRODUCT, "delivery_point": POINT, "threshold_usd_per_mt": "700"}});
    let (status, patched) = f
        .send(Method::PATCH, &item, Some(f.buyer), Some(update.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["trigger"]["enabled"], false);
    assert_eq!(patched["trigger"]["cooldown_seconds"], 300);
    assert_eq!(patched["trigger"]["config"]["threshold_usd_per_mt"], "700");
    let (status, _) = f
        .send(Method::PATCH, &item, Some(f.other_buyer), Some(update))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, short) = f
        .send(
            Method::PATCH,
            &item,
            Some(f.buyer),
            Some(json!({"cooldown_seconds": 59})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{short}");
    let wrong_shape = json!({"config": {"market_product": PRODUCT, "min_quantity_mt": "5"}});
    let (status, _) = f
        .send(Method::PATCH, &item, Some(f.buyer), Some(wrong_shape))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, _) = f
        .send(Method::DELETE, &item, Some(f.other_buyer), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, deleted) = f.send(Method::DELETE, &item, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["deleted"]["id"], json!(id));
    let (status, _) = f.send(Method::DELETE, &item, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let audited = f
        .count(
            "SELECT count(*) FROM public.desk_audit_events \
             WHERE kind IN ('trigger_created', 'trigger_updated', 'trigger_deleted')",
        )
        .await;
    assert_eq!(audited, 3);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn trigger_kinds_and_configs_are_checked_and_limited_per_user() {
    let f = DeskFixture::new().await;
    let triggers = format!("{DESK}/triggers");
    let refused = [
        json!({"kind": "price_drop", "config": {}}),
        json!({"kind": "morning_brief", "config": {"market_product": PRODUCT}}),
        json!({"kind": "bid_demand", "config": {"market_product": PRODUCT, "delivery_point": POINT,
            "min_quantity_mt": "-5"}}),
        json!({"kind": "price_above", "config": {"market_product": PRODUCT,
            "delivery_point": "Atlantis", "threshold_usd_per_mt": "700"}}),
        json!({"kind": "match_approval", "config": {}, "cooldown_seconds": 30}),
        price_trigger("100000.01"),
    ];
    for body in refused {
        let (status, answer) = f
            .send(Method::POST, &triggers, Some(f.buyer), Some(body.clone()))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body} {answer}");
    }
    let savings = json!({"kind": "compliant_savings",
        "config": {"market_product": PRODUCT, "min_savings_usd_per_mt": "12.5"}});
    let (status, _) = f
        .send(Method::POST, &triggers, Some(f.buyer), Some(savings))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    for _ in 1..20 {
        let brief = json!({"kind": "morning_brief", "config": {}});
        let (status, answer) = f
            .send(Method::POST, &triggers, Some(f.buyer), Some(brief))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
    }
    let brief = json!({"kind": "morning_brief", "config": {}});
    let (status, limited) = f
        .send(Method::POST, &triggers, Some(f.buyer), Some(brief.clone()))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{limited}");
    assert_eq!(limited["detail"]["code"], "TRIGGER_LIMIT");
    let (status, _) = f
        .send(Method::POST, &triggers, Some(f.other_buyer), Some(brief))
        .await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn due_triggers_follow_the_cooldown_and_one_claim_wins() {
    let f = DeskFixture::new().await;
    let (status, created) = f
        .send(
            Method::POST,
            &format!("{DESK}/triggers"),
            Some(f.buyer),
            Some(price_trigger("700")),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id: Uuid = created["trigger"]["id"].as_str().unwrap().parse().unwrap();
    let now = Utc::now();
    let mut connection = read_write(&f).await;
    let connection: &mut PgConnection = &mut connection;
    let due = due_triggers(connection, &[TriggerKind::PriceBelow], now, 10)
        .await
        .unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].0, actor(&f, f.buyer));
    assert_eq!(due[0].1.id, id);
    let other_kind = due_triggers(connection, &[TriggerKind::MorningBrief], now, 10)
        .await
        .unwrap();
    assert!(other_kind.is_empty());

    let mut tx = connection.begin_with(BEGIN_READ_WRITE).await.unwrap();
    // The reader evaluated the old price while the owner changed the rule.
    sqlx::query("UPDATE public.desk_proactive_triggers SET config = $2 WHERE id = $1")
        .bind(id)
        .bind(&price_trigger("701")["config"])
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(!claim_fire(&mut tx, &due[0].1, now).await.unwrap());
    let revised = due_triggers(&mut tx, &[TriggerKind::PriceBelow], now, 10)
        .await
        .unwrap();
    assert_eq!(revised.len(), 1);
    assert!(revised[0].1.last_fired_at.is_none());
    assert!(claim_fire(&mut tx, &revised[0].1, now).await.unwrap());
    assert!(!claim_fire(&mut tx, &revised[0].1, now).await.unwrap());
    tx.commit().await.unwrap();
    let cooling = due_triggers(connection, &[TriggerKind::PriceBelow], now, 10)
        .await
        .unwrap();
    assert!(cooling.is_empty());
    let later = now + chrono::Duration::seconds(1800);
    let ready = due_triggers(connection, &[TriggerKind::PriceBelow], later, 10)
        .await
        .unwrap();
    assert_eq!(ready.len(), 1);

    sqlx::query("UPDATE public.users SET status = 'REJECTED' WHERE id = $1")
        .bind(f.buyer)
        .execute(&f.admin)
        .await
        .unwrap();
    let rejected = due_triggers(connection, &[TriggerKind::PriceBelow], later, 10)
        .await
        .unwrap();
    assert!(rejected.is_empty());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn feed_pages_walk_back_without_skips_or_repeats() {
    let f = DeskFixture::new().await;
    // Five cards share one time; two more come later.
    let mut stored = store_cards(&f, f.buyer, 5).await;
    stored.extend(store_cards(&f, f.buyer, 2).await);
    store_cards(&f, f.other_buyer, 1).await;

    let mut seen = Vec::new();
    let mut before: Option<String> = None;
    let mut pages = 0;
    loop {
        let path = match &before {
            Some(cursor) => format!("{DESK}/feed?limit=3&before={cursor}"),
            None => format!("{DESK}/feed?limit=3"),
        };
        let (status, page) = f.send(Method::GET, &path, Some(f.buyer), None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        pages += 1;
        for item in page["items"].as_array().unwrap() {
            assert_eq!(item["mode"], "proactive");
            assert_eq!(item["kind"], "proactive_card");
            assert_eq!(
                item["artifacts"][0]["artifact_type"],
                "proactive_opportunity"
            );
            assert_eq!(
                item["thread_id"],
                json!(feed_thread_id(f.buyer, f.buyer_organization))
            );
            seen.push(item["id"].as_str().unwrap().to_owned());
        }
        match page["next_cursor"].as_str() {
            Some(cursor) => before = Some(cursor.to_owned()),
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(seen.len(), 7);
    let unique: HashSet<&String> = seen.iter().collect();
    assert_eq!(unique.len(), 7);
    let expected: HashSet<&String> = stored.iter().collect();
    assert_eq!(unique, expected);
    // The two later cards come first.
    let later: HashSet<&String> = stored[5..].iter().collect();
    let first_two: HashSet<&String> = seen[..2].iter().collect();
    assert_eq!(first_two, later);

    let (_, other) = f
        .send(
            Method::GET,
            &format!("{DESK}/feed"),
            Some(f.other_buyer),
            None,
        )
        .await;
    assert_eq!(other["items"].as_array().unwrap().len(), 1);
    assert_eq!(other["next_cursor"], Value::Null);
    // A delayed notification must reach its original event in one read,
    // even when more than a page of new alerts has arrived.
    store_cards(&f, f.buyer, 51).await;
    let path = format!("{DESK}/feed?event_id={}", stored[0]);
    let (status, linked) = f.send(Method::GET, &path, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{linked}");
    assert_eq!(linked["items"].as_array().unwrap().len(), 1);
    assert_eq!(linked["items"][0]["id"], stored[0]);
    assert_eq!(linked["next_cursor"], Value::Null);
    let (status, other) = f.send(Method::GET, &path, Some(f.other_buyer), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(other, json!({"items": [], "next_cursor": null}));

    // The cursor is the opaque text of a page; a time is not a cursor.
    for bad in [
        "?before=2999-01-01T00:00:00Z",
        "?before=not-a-cursor%20at-all",
        "?limit=0",
        "?limit=51",
        "?other=1",
        "?event_id=invalid",
        "?event_id=11111111-1111-4111-8111-111111111111&before=c2VxOjE",
    ] {
        let (status, _) = f
            .send(
                Method::GET,
                &format!("{DESK}/feed{bad}"),
                Some(f.buyer),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn an_older_feed_page_survives_new_alerts_and_rechecks_access() {
    fn ids(page: &Value) -> Vec<String> {
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["id"].as_str().unwrap().to_owned())
            .collect()
    }

    let f = DeskFixture::new().await;
    let mut older = store_cards(&f, f.buyer, 50).await;
    older.reverse();
    let thread = feed_thread_id(f.buyer, f.buyer_organization);
    // A legacy chat message sits at the page boundary. It must neither
    // appear in the feed nor displace the oldest alert to a third page.
    sqlx::query(
        "INSERT INTO public.desk_events (id, thread_id, user_id, organization_id, seq, \
         kind, mode, content, artifacts, created_at) \
         VALUES ($1, $2, $3, $4, 51, 'user_text', 'type', $5, '[]', now() - interval '1 hour')",
    )
    .bind(Uuid::new_v4())
    .bind(thread)
    .bind(f.buyer)
    .bind(f.buyer_organization)
    .bind(json!({"text":"Legacy chat"}))
    .execute(&f.admin)
    .await
    .unwrap();
    // The three foreign keys are independent. Put two otherwise valid alerts
    // immediately below the cursor, each mismatching just one owner field.
    // Leave room for the next 50 alerts and one final append at i32::MAX.
    for (seq, user, organization) in [
        (i32::MAX - 52, f.other_buyer, f.buyer_organization),
        (i32::MAX - 51, f.buyer, f.supplier_organization),
    ] {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO public.desk_events (id, thread_id, user_id, organization_id, seq, \
             kind, mode, artifacts) VALUES ($1, $2, $3, $4, $5, 'proactive_card', 'proactive', $6)",
        )
        .bind(id)
        .bind(thread)
        .bind(user)
        .bind(organization)
        .bind(seq)
        .bind(json!([opportunity("Out of scope")]))
        .execute(&f.admin)
        .await
        .unwrap();
        let link = format!("{DESK}/feed?event_id={id}");
        let (status, page) = f.send(Method::GET, &link, Some(f.buyer), None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page, json!({"items": [], "next_cursor": null}));
    }
    let mut newer = store_cards(&f, f.buyer, 50).await;
    newer.reverse();
    let path = format!("{DESK}/feed?limit=50");
    let (status, first) = f.send(Method::GET, &path, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(ids(&first), newer);
    let cursor = first["next_cursor"].as_str().unwrap();
    let next = format!("{path}&before={cursor}");

    let newest = store_cards(&f, f.buyer, 1).await;
    f.pause(true).await;
    let (status, refused) = f.send(Method::GET, &next, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::LOCKED, "{refused}");
    assert_eq!(refused["detail"]["code"], "DESK_PAUSED");
    f.pause(false).await;
    let (status, last) = f.send(Method::GET, &next, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{last}");
    assert_eq!(ids(&last), older);
    assert_eq!(last.get("next_cursor"), Some(&Value::Null));
    let single = format!("{DESK}/feed?limit=1");
    let (status, head) = f.send(Method::GET, &single, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{head}");
    assert_eq!(head["items"][0]["id"], newest[0]);
    assert_eq!(head["items"][0]["seq"], i32::MAX);
    let restart = format!("{path}&before={}", head["next_cursor"].as_str().unwrap());
    let (status, page) = f.send(Method::GET, &restart, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page, first);

    // A cursor supplies only a position. Another buyer in this organization
    // sees their own feed at that position.
    let own = store_cards(&f, f.other_buyer, 1).await;
    let (status, other) = f.send(Method::GET, &next, Some(f.other_buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{other}");
    assert_eq!(ids(&other), own);
    assert_eq!(other.get("next_cursor"), Some(&Value::Null));
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn feed_pages_follow_the_commit_order_of_the_feed_thread() {
    let f = DeskFixture::new().await;
    // A writer whose transaction starts first but appends and commits last.
    let mut late_connection = read_write(&f).await;
    let late_connection: &mut PgConnection = &mut late_connection;
    let mut late = late_connection.begin_with(BEGIN_READ_WRITE).await.unwrap();
    sqlx::query("SELECT 1").execute(&mut *late).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    // The checkpoint writer: three cards in one transaction share one time.
    let checkpoint = store_cards(&f, f.buyer, 3).await;
    let before_late = walk_feed(&f, f.buyer, 50).await;
    assert_eq!(before_late[0]["id"], json!(checkpoint[2]));
    let late_card = append_feed_event(
        &mut late,
        &actor(&f, f.buyer),
        FeedEventKind::ProactiveCard,
        "Late card",
        &[opportunity("Late offer")],
    )
    .await
    .unwrap();
    late.commit().await.unwrap();
    // The late card is older by time than the checkpoint, yet it committed
    // after it, so it comes first: a client that stops at its checkpoint
    // still reads it.
    assert!(created_at(&late_card) < created_at(&before_late[0]));
    let after_late = walk_feed(&f, f.buyer, 50).await;
    assert_eq!(after_late[0]["id"], late_card["id"]);
    assert_eq!(after_late[1]["id"], json!(checkpoint[2]));
    let newer = store_cards(&f, f.buyer, 2).await;
    // Pages of two split the cards that share one time; every card comes
    // once, in exact `seq` order.
    let items = walk_feed(&f, f.buyer, 2).await;
    let seqs: Vec<i64> = items
        .iter()
        .map(|item| item["seq"].as_i64().unwrap())
        .collect();
    assert_eq!(seqs, vec![6, 5, 4, 3, 2, 1]);
    let ids: Vec<Value> = items.iter().map(|item| item["id"].clone()).collect();
    let expected = vec![
        json!(newer[1]),
        json!(newer[0]),
        late_card["id"].clone(),
        json!(checkpoint[2]),
        json!(checkpoint[1]),
        json!(checkpoint[0]),
    ];
    assert_eq!(ids, expected);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn the_stream_sends_each_message_as_its_named_event_by_token_and_by_bearer() {
    let f = DeskFixture::new().await;
    let token = stream_token(f.buyer, f.buyer_organization, 60);
    let response = open_stream(&f, stream_request(Some(&token), None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let mut stream = response.into_body().into_data_stream();
    // A quiet stream still answers at once, so a proxy lets the app open it.
    let first = tokio::time::timeout(Duration::from_secs(2), stream.next()).await;
    assert_eq!(first.unwrap().unwrap().unwrap(), ": open\n\n");
    let event = store_cards(&f, f.buyer, 1).await;
    let card = json!({"id": event[0], "kind": "proactive_card"});
    f.state.desk_feed.publish(
        scope(f.other_buyer, f.buyer_organization),
        FeedMessage::ProactiveCard {
            event: json!({"id": "not yours"}),
        },
    );
    // The same user in another organization is another feed.
    f.state.desk_feed.publish(
        scope(f.buyer, f.supplier_organization),
        FeedMessage::ProactiveCard {
            event: json!({"id": "other organization"}),
        },
    );
    f.state.desk_feed.publish(
        scope(f.buyer, f.buyer_organization),
        FeedMessage::ProactiveCard {
            event: card.clone(),
        },
    );
    let mut text = String::new();
    read_until(&mut stream, &mut text, "event: proactive_card").await;
    read_until(&mut stream, &mut text, "\n\n").await;
    assert_eq!(frame_data(&text, "proactive_card"), json!({"event": card}));
    assert!(!text.contains("not yours"));
    assert!(!text.contains("other organization"));
    assert_eq!(f.state.desk_feed.subscriber_count(), 1);

    let bearer = open_stream(&f, stream_request(None, Some(f.buyer))).await;
    assert_eq!(bearer.status(), StatusCode::OK);
    let mut bearer_stream = bearer.into_body().into_data_stream();
    assert_eq!(f.state.desk_feed.subscriber_count(), 2);
    let receipt = json!({"id": "receipt", "kind": "system_event"});
    let proposal = json!({"id": "proposal", "status": "confirmed"});
    f.state.desk_feed.publish(
        scope(f.buyer, f.buyer_organization),
        FeedMessage::ExecutionReceipt {
            event: receipt.clone(),
        },
    );
    f.state.desk_feed.publish(
        scope(f.buyer, f.buyer_organization),
        FeedMessage::ProposalUpdated {
            proposal: proposal.clone(),
        },
    );
    let mut bearer_text = String::new();
    read_until(
        &mut bearer_stream,
        &mut bearer_text,
        "event: proposal_updated",
    )
    .await;
    read_until(&mut bearer_stream, &mut bearer_text, "\"confirmed\"}").await;
    assert_eq!(
        frame_data(&bearer_text, "execution_receipt"),
        json!({"event": receipt})
    );
    assert_eq!(
        frame_data(&bearer_text, "proposal_updated"),
        json!({"proposal": proposal})
    );
    read_until(&mut stream, &mut text, "event: proposal_updated").await;

    drop(stream);
    drop(bearer_stream);
    assert_eq!(f.state.desk_feed.subscriber_count(), 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn the_stream_ends_with_auth_expired_at_the_signed_expiry() {
    let f = DeskFixture::new().await;
    let token = stream_token(f.buyer, f.buyer_organization, 2);
    let response = open_stream(&f, stream_request(Some(&token), None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    let mut text = String::new();
    read_until(&mut stream, &mut text, "event: auth_expired").await;
    read_until(&mut stream, &mut text, "token_expired").await;
    let ended = tokio::time::timeout(FRAME_WAIT, stream.next())
        .await
        .expect("the stream ends after auth_expired");
    assert!(ended.is_none());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn the_stream_refuses_bad_credentials_other_roles_and_other_organizations() {
    let f = DeskFixture::new().await;
    let (status, body) = refusal(open_stream(&f, stream_request(None, None)).await).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["detail"]["code"], "STREAM_TOKEN_REQUIRED");
    let (status, body) =
        refusal(open_stream(&f, stream_request(Some("not-a-token"), None)).await).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["detail"]["code"], "STREAM_TOKEN_INVALID");
    let foreign = stream_token(f.buyer, f.supplier_organization, 60);
    let (status, _) = refusal(open_stream(&f, stream_request(Some(&foreign), None)).await).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let administrator = stream_token(f.administrator, f.buyer_organization, 60);
    let (status, body) =
        refusal(open_stream(&f, stream_request(Some(&administrator), None)).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["detail"]["code"], "TRADER_REQUIRED");
    let (status, _) =
        refusal(open_stream(&f, stream_request(None, Some(f.administrator))).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(f.state.desk_feed.subscriber_count(), 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_paused_desk_refuses_the_feed_and_the_stream_with_423() {
    let f = DeskFixture::new().await;
    f.pause(true).await;
    let (status, body) = f
        .send(Method::GET, &format!("{DESK}/feed"), Some(f.buyer), None)
        .await;
    assert_eq!(status, StatusCode::LOCKED, "{body}");
    let token = stream_token(f.buyer, f.buyer_organization, 60);
    let (status, body) = refusal(open_stream(&f, stream_request(Some(&token), None)).await).await;
    assert_eq!(status, StatusCode::LOCKED);
    assert_eq!(body["detail"]["code"], "DESK_PAUSED");
    assert_eq!(body["detail"]["reason"], "Operator maintenance");
    let (status, _) = f
        .send(
            Method::GET,
            &format!("{DESK}/triggers"),
            Some(f.buyer),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::LOCKED);
    f.pause(false).await;
    let response = open_stream(&f, stream_request(Some(&token), None)).await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn the_stream_is_refused_while_the_proactive_switch_is_off() {
    let f = DeskFixture::with_desk(json!({"enabled": true})).await;
    let token = stream_token(f.buyer, f.buyer_organization, 60);
    let (status, body) = refusal(open_stream(&f, stream_request(Some(&token), None)).await).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["detail"]["code"], "DESK_PROACTIVE_OFF");
    let (status, page) = f
        .send(Method::GET, &format!("{DESK}/feed"), Some(f.buyer), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["items"], json!([]));
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn alerts_do_not_replace_the_conversation_on_resume() {
    let f = DeskFixture::new().await;
    let path = format!("{DESK}/threads");
    let (status, chat) = f
        .send(Method::POST, &path, Some(f.buyer), Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{chat}");
    store_cards(&f, f.buyer, 1).await;
    let (status, listed) = f.send(Method::GET, &path, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    // This is how useDeskThread selects the conversation on mount.
    let selected = listed["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|thread| thread["status"] == "open")
        .unwrap();
    assert_eq!(selected["id"], chat["id"], "resumed {}", selected["title"]);

    // Simulate an older client that used the feed as its default thread.
    // Its conversation is still recoverable. A later alert must not bump
    // it above the more recent chat, even with a one-row page.
    let feed = feed_thread_id(f.buyer, f.buyer_organization);
    sqlx::query(
        "INSERT INTO public.desk_events (id, thread_id, user_id, organization_id, seq, \
         kind, mode, content, artifacts, created_at) \
         VALUES ($1, $2, $3, $4, 2, 'user_text', 'type', $5, '[]', now() - interval '1 hour')",
    )
    .bind(Uuid::new_v4())
    .bind(feed)
    .bind(f.buyer)
    .bind(f.buyer_organization)
    .bind(json!({"text":"My trades"}))
    .execute(&f.admin)
    .await
    .unwrap();
    store_cards(&f, f.buyer, 1).await;
    let (_, listed) = f.send(Method::GET, &path, Some(f.buyer), None).await;
    assert_eq!(listed["threads"][0]["id"], chat["id"]);
    assert_eq!(listed["threads"][1]["id"], json!(feed));
    assert!(listed["threads"][0]["preview"].is_null());
    assert_eq!(listed["threads"][1]["preview"], "My trades");
    let (_, page) = f
        .send(Method::GET, &format!("{path}?limit=1"), Some(f.buyer), None)
        .await;
    assert_eq!(page["threads"][0]["id"], chat["id"]);
}
