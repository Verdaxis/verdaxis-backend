use chrono::{TimeZone, Utc};
use serde_json::json;
use uuid::Uuid;
use verdaxis_read::crud::watchlists::{EventAdmission, Metrics, Target, project_summary};
use verdaxis_read::runtime::artifact::ALLOWED_REVISIONS;

fn target(id: u128, kind: &str) -> Target {
    serde_json::from_value(json!({"id":Uuid::from_u128(id),"target_type":kind,
        "market_product_code":"TEST_PRODUCT","delivery_point_id":Uuid::from_u128(99),
        "availability_window_code":"SPOT","order_id":if kind=="PIN" {Some(Uuid::from_u128(id+1000))}else{None},
        "created_at":"2026-10-19T00:00:00Z"})).unwrap()
}

#[test]
fn totals_are_computed_before_slice_truncation() {
    let targets = (1..=101).map(|id| target(id, "SLICE")).collect::<Vec<_>>();
    let metrics = Metrics::default();
    let summary = project_summary(
        Uuid::nil(),
        "Market Radar".into(),
        "RADAR_DEFAULT".into(),
        Utc.with_ymd_and_hms(2026, 10, 19, 0, 0, 0).unwrap(),
        targets,
        &metrics,
    );
    assert_eq!(summary.total_slice_count, 101);
    assert_eq!(summary.slices.len(), 100);
    assert!(summary.has_more_slices);
}

#[tokio::test]
async fn database_detail_is_actor_scoped_and_does_not_mutate_rows() {
    use verdaxis_read::crud::watchlists::load_detail;
    let Ok(url) = std::env::var("AUTH_INTEROP_ADMIN_URL") else {
        assert!(
            std::env::var("REQUIRE_AUTH_INTEROP").is_err(),
            "auth interop URL required"
        );
        return;
    };
    let mut connection = sqlx::PgConnection::connect(&url).await.unwrap();
    use sqlx::Connection;
    let owner = Uuid::parse_str("20000000-0000-4000-8000-000000000001").unwrap();
    let id = Uuid::from_u128(700);
    sqlx::query("INSERT INTO watchlists(id,user_id,name,kind,created_at) VALUES($1,$2,'fixture','CUSTOM','2026-10-19T00:00:00Z')")
        .bind(id).bind(owner).execute(&mut connection).await.unwrap();
    let before: String =
        sqlx::query_scalar("SELECT row_to_json(w)::text FROM watchlists w WHERE id=$1")
            .bind(id)
            .fetch_one(&mut connection)
            .await
            .unwrap();
    let admission = EventAdmission::new(Some(Utc.with_ymd_and_hms(2026, 10, 19, 0, 0, 0).unwrap()));
    let visible = std::collections::HashSet::new();
    assert!(
        load_detail(&mut connection, Uuid::nil(), id, &visible, &[], admission)
            .await
            .unwrap()
            .is_none()
    );
    let summary = load_detail(&mut connection, owner, id, &visible, &[], admission)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.total_slice_count, 0);
    assert_eq!(summary.name, "fixture");
    let legacy = verdaxis_read::crud::watchlists::load_legacy_list(&mut connection, owner)
        .await
        .unwrap();
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0].id, id);
    assert_eq!(legacy[0].entry_count, 0);
    assert!(
        verdaxis_read::crud::watchlists::load_legacy_list(&mut connection, Uuid::nil())
            .await
            .unwrap()
            .is_empty()
    );
    // Keep the database query count independent of target count: target and
    // event loading are one batch each, never a query per SLICE/PIN.
    let point = Uuid::from_u128(701);
    sqlx::query("INSERT INTO delivery_points(id,name,region,is_active) VALUES($1,'Fixture point','Fixture',true)")
        .bind(point).execute(&mut connection).await.unwrap();
    sqlx::query("INSERT INTO watchlist_targets(id,watchlist_id,target_type,market_product_code,delivery_point_id,availability_window_code,created_at) SELECT gen_random_uuid(),$1,'SLICE','TEST_PRODUCT',$2,'2026-'||lpad(n::text,2,'0'),'2026-10-19T00:00:00Z'::timestamptz FROM generate_series(1,10) n")
        .bind(id).bind(point).execute(&mut connection).await.unwrap();
    let populated = load_detail(&mut connection, owner, id, &visible, &[], admission)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(populated.total_slice_count, 10);
    sqlx::query("DELETE FROM watchlist_targets WHERE watchlist_id=$1")
        .bind(id)
        .execute(&mut connection)
        .await
        .unwrap();
    let after: String =
        sqlx::query_scalar("SELECT row_to_json(w)::text FROM watchlists w WHERE id=$1")
            .bind(id)
            .fetch_one(&mut connection)
            .await
            .unwrap();
    assert_eq!(before, after);
    sqlx::query("DELETE FROM watchlists WHERE id=$1")
        .bind(id)
        .execute(&mut connection)
        .await
        .unwrap();
}

/// Sign-in, the trade reads and the desk wait for the actor's user row. The
/// market read behind a watchlist can take seconds, so it must not hold that
/// row. Here a table lock stands in for a slow market read.
#[tokio::test]
async fn slow_watchlist_reads_leave_the_user_row_free() {
    use axum::{Router, body::Body, http::Request};
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
    use std::time::Duration;
    use tower::ServiceExt;
    use verdaxis_read::auth::VerificationSettings;
    use verdaxis_read::crud::watchlists::{WatchlistSettings, router};
    let Ok(url) = std::env::var("AUTH_INTEROP_APP_URL") else {
        assert!(
            std::env::var("REQUIRE_AUTH_INTEROP").is_err(),
            "auth interop URL required"
        );
        return;
    };
    let app_role = url::Url::parse(&url).unwrap().username().to_owned();
    let admin = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&std::env::var("AUTH_INTEROP_ADMIN_URL").unwrap())
        .await
        .unwrap();
    let config = verdaxis_read::Config {
        kyc_execution_gate_enabled: true,
        environment: "test".into(),
        release_sha: verdaxis_read::compiled_sha().into(),
        migration_revision: ALLOWED_REVISIONS[0].into(),
        database_url: url,
        db_session_time_zone: "UTC".into(),
        prepared_budget: None,
        bind: "127.0.0.1:0".parse().unwrap(),
        read_admission_slots: 16,
        pool_max: 17,
        python_budget: 52,
        configured_max_connections: 100,
        compliance_eur_usd_rate: None,
        fleet_artifact_path: "data/fleet_demand.json".into(),
        phase2: Default::default(),
    };
    let pools = verdaxis_read::connect(&config).await.unwrap();
    let policy = verdaxis_read::MarketPolicy {
        source_sha: verdaxis_read::compiled_sha().into(),
        products: vec![],
        points: vec![],
    };
    let state = verdaxis_read::AppState::new(config, pools, policy).unwrap();
    let key = "watchlist-lock-fixture-key-not-for-runtime-0001";
    let settings = WatchlistSettings::new(
        VerificationSettings::new(key.into(), None, "issuer".into(), "audience".into()),
        None,
    );
    let app: Router = router(state, settings);
    let actor = Uuid::parse_str("20000000-0000-4000-8000-000000000001").unwrap();
    let now = Utc::now().timestamp();
    let token = encode(
        &Header::new(Algorithm::HS256),
        &json!({"sub": actor, "type": "access", "iat": now, "exp": now + 3600,
                "iss": "issuer", "aud": "audience"}),
        &EncodingKey::from_secret(key.as_bytes()),
    )
    .unwrap();
    let send = |method: &str, path: &str| {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        tokio::spawn(app.clone().oneshot(request))
    };

    let created = send("POST", "/api/watchlists/me").await.unwrap().unwrap();
    assert_eq!(created.status(), 200);
    let radar: Uuid =
        sqlx::query_scalar("SELECT id FROM watchlists WHERE user_id=$1 AND kind='RADAR_DEFAULT'")
            .bind(actor)
            .fetch_one(&admin)
            .await
            .unwrap();

    for (method, path) in [
        ("POST", "/api/watchlists/me".to_owned()),
        ("GET", format!("/api/watchlists/{radar}")),
        ("GET", format!("/api/watchlists/{radar}/events")),
    ] {
        let mut slow_market = admin.begin().await.unwrap();
        sqlx::query("LOCK TABLE orderbook_orders IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *slow_market)
            .await
            .unwrap();
        let response = send(method, &path);
        // The session gives up on a lock after three seconds, so stay below that.
        tokio::time::timeout(Duration::from_millis(2_500), async {
            loop {
                let waiting: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity \
                     WHERE usename=$1 AND wait_event_type='Lock'",
                )
                .bind(&app_role)
                .fetch_one(&admin)
                .await
                .unwrap();
                if waiting > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{method} {path} never reached the market read"));
        sqlx::query("SELECT id FROM users WHERE id=$1 FOR UPDATE NOWAIT")
            .bind(actor)
            .execute(&admin)
            .await
            .unwrap_or_else(|error| panic!("{method} {path} holds the user row: {error}"));
        slow_market.rollback().await.unwrap();
        assert_eq!(
            response.await.unwrap().unwrap().status(),
            200,
            "{method} {path}"
        );
    }
    sqlx::query("DELETE FROM watchlists WHERE id=$1")
        .bind(radar)
        .execute(&admin)
        .await
        .unwrap();
}

#[test]
fn public_visibility_snapshot_owns_ids_and_count_keys_together() {
    use verdaxis_read::crud::watchlists::VisibleSnapshot;
    let snapshot = VisibleSnapshot::from_orders(vec![(
        Uuid::from_u128(1),
        "TEST".into(),
        Uuid::from_u128(2),
        "SPOT".into(),
    )]);
    assert!(snapshot.contains(Uuid::from_u128(1)));
    assert!(!snapshot.contains(Uuid::from_u128(3)));
    assert_eq!(snapshot.order_count(), 1);
}

#[tokio::test]
async fn mounted_watchlist_reads_refuse_missing_bearer_before_bad_uuid() {
    use axum::{Router, body::Body, http::Request};
    use tower::ServiceExt;
    use verdaxis_read::crud::watchlists::{WatchlistSettings, router};
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(16)
        .connect_lazy("postgres://unused:unused@127.0.0.1:54321/unused_test")
        .unwrap();
    let config = verdaxis_read::Config {
        kyc_execution_gate_enabled: true,
        environment: "test".into(),
        release_sha: verdaxis_read::compiled_sha().into(),
        migration_revision: ALLOWED_REVISIONS[0].into(),
        database_url: "postgres://unused:unused@127.0.0.1:54321/unused_test".into(),
        db_session_time_zone: "UTC".into(),
        prepared_budget: None,
        bind: "127.0.0.1:0".parse().unwrap(),
        read_admission_slots: 16,
        pool_max: 17,
        python_budget: 52,
        configured_max_connections: 100,
        compliance_eur_usd_rate: None,
        fleet_artifact_path: "data/fleet_demand.json".into(),
        phase2: Default::default(),
    };
    let state = verdaxis_read::AppState::new(
        config,
        verdaxis_read::runtime::db::Pools {
            read: pool.clone(),
            health: sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .connect_lazy("postgres://unused:unused@127.0.0.1:54321/unused_test")
                .unwrap(),
        },
        verdaxis_read::MarketPolicy {
            source_sha: verdaxis_read::compiled_sha().into(),
            products: vec![],
            points: vec![],
        },
    )
    .unwrap();
    let settings = WatchlistSettings::new(
        verdaxis_read::auth::VerificationSettings::new(
            "synthetic".into(),
            None,
            "issuer".into(),
            "audience".into(),
        ),
        Some(Utc.with_ymd_and_hms(2026, 10, 19, 0, 0, 0).unwrap()),
    );
    let app: Router = router(state, settings);
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/watchlists/not-a-uuid")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(response.headers()["www-authenticate"], "Bearer");
}

#[test]
fn empty_projection_keeps_declared_nulls_and_default_fields() {
    let now = Utc.with_ymd_and_hms(2026, 10, 19, 0, 0, 0).unwrap();
    let summary = project_summary(
        Uuid::nil(),
        "empty".into(),
        "CUSTOM".into(),
        now,
        vec![],
        &Metrics::default(),
    );
    let wire = serde_json::to_value(summary).unwrap();
    assert_eq!(wire["latest_event_at"], serde_json::Value::Null);
    assert_eq!(wire["unread_event_count"], 0);
    assert_eq!(wire["slices"], json!([]));
}
