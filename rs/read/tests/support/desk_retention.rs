//! Sweep real persisted payloads with both optional monitoring switches off.
//! The fixture's public Desk routes create the voyage. The administrator
//! backdates quote and reference deadlines rather than sleeping.
use super::*;
use verdaxis_read::desk::proactive::booking::retention_pass;

async fn voyage(f: &DeskFixture) -> Uuid {
    let watch = create(f, terms()).await;
    watch["watch_id"].as_str().unwrap().parse().unwrap()
}

fn leg(id: &str, age: i64, remaining: i64) -> Value {
    let now = Utc::now();
    json!({
        "status":"firm", "quote_id": id, "unit": "USD/MT",
        "observed_at": (now - Duration::seconds(age)).to_rfc3339_opts(SecondsFormat::Micros,true),
        "valid_until": (now + Duration::seconds(remaining)).to_rfc3339_opts(SecondsFormat::Micros,true),
        "private_price": "2034.567"
    })
}

async fn firm(f: &DeskFixture, id: Uuid, swap: &Value, supply: &Value) {
    sqlx::query(
        "INSERT INTO public.desk_spread_monitors
           (watch_id,user_id,organization_id,watch_revision,subscription_id,enabled,
            swap_quote,supply_quote,swap_seq,supply_seq,episode,latched)
         SELECT id,user_id,organization_id,revision,gen_random_uuid(),true,$2,$3,22,11,3,true
           FROM public.desk_spread_watches WHERE id=$1",
    )
    .bind(id)
    .bind(swap)
    .bind(supply)
    .execute(&f.admin)
    .await
    .unwrap();
}

async fn saved(f: &DeskFixture, id: Uuid) -> Value {
    sqlx::query_scalar("SELECT to_jsonb(m) FROM public.desk_spread_monitors m WHERE watch_id=$1")
        .bind(id)
        .fetch_one(&f.admin)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn spread_retention_clears_each_expired_leg_without_rearming_or_discarding_fences() {
    let f = fixture().await;
    let id = voyage(&f).await;
    let ended = leg("expired-bid", 5, -1);
    let live = leg("live-ask", 1, 180);
    firm(&f, id, &ended, &live).await;
    let before = saved(&f, id).await;
    assert_eq!(retention_pass(&f.state).await.unwrap(), 1);
    let after = saved(&f, id).await;
    assert_eq!(
        after["swap_quote"],
        json!({"invalid":"stale","observed_at":ended["observed_at"]})
    );
    assert_eq!(after["supply_quote"], live);
    for key in [
        "subscription_id",
        "version",
        "enabled",
        "swap_seq",
        "supply_seq",
        "episode",
        "latched",
    ] {
        assert_eq!(after[key], before[key], "{key}");
    }
    let next: DateTime<Utc> = after["purge_at"].as_str().unwrap().parse().unwrap();
    let observed: DateTime<Utc> = live["observed_at"].as_str().unwrap().parse().unwrap();
    assert_eq!(next, observed + Duration::seconds(60));
    assert_eq!(retention_pass(&f.state).await.unwrap(), 0);

    // The provider's deadline cannot extend the 60 second age bound.
    let old = leg("stale-ask", 65, 180);
    sqlx::query(
        "UPDATE public.desk_spread_monitors SET supply_quote=$2,purge_at=now() WHERE watch_id=$1",
    )
    .bind(id)
    .bind(&old)
    .execute(&f.admin)
    .await
    .unwrap();
    assert_eq!(retention_pass(&f.state).await.unwrap(), 1);
    let cleared = saved(&f, id).await;
    assert_eq!(
        cleared["supply_quote"],
        json!({"invalid":"stale","observed_at":old["observed_at"]})
    );
    assert_eq!(cleared["swap_quote"], after["swap_quote"]);
    assert!(!cleared.to_string().contains("private_price"));
    assert_eq!(retention_pass(&f.state).await.unwrap(), 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn spread_retention_revokes_cutoff_and_expired_assumptions_even_with_feeds_off() {
    let f = fixture().await;
    let cutoff = voyage(&f).await;
    let expired = voyage(&f).await;
    let live = voyage(&f).await;
    firm(&f, cutoff, &leg("swap", 1, 90), &leg("supply", 1, 90)).await;
    sqlx::query(
        "UPDATE public.desk_spread_watches SET cutoff_at=now()-interval '1 second',
            reminder_at=now()-interval '31 minutes' WHERE id=$1",
    )
    .bind(cutoff)
    .execute(&f.admin)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO public.desk_spread_monitors
           (watch_id,user_id,organization_id,watch_revision,subscription_id,enabled,
            mode,reference_terms,reference_until)
         SELECT id,user_id,organization_id,revision,gen_random_uuid(),true,
            'book',jsonb_build_object('exit_bid_usd_per_mt','2040'),
            CASE WHEN id=$1 THEN now()-interval '1 second' ELSE now()+interval '12 minutes' END
           FROM public.desk_spread_watches WHERE id IN ($1,$2)",
    )
    .bind(expired)
    .bind(live)
    .execute(&f.admin)
    .await
    .unwrap();
    assert_eq!(retention_pass(&f.state).await.unwrap(), 3);
    for id in [expired, cutoff] {
        let row = saved(&f, id).await;
        assert_eq!(row["enabled"], false);
        assert_eq!(row["version"], 2);
        for field in [
            "swap_quote",
            "supply_quote",
            "reference_terms",
            "reference_until",
        ] {
            assert_eq!(row[field], Value::Null, "{field}");
        }
    }
    let kept = saved(&f, live).await;
    assert_eq!(kept["enabled"], true);
    assert_eq!(kept["reference_terms"]["exit_bid_usd_per_mt"], "2040");
    assert_eq!(kept["purge_at"], kept["reference_until"]);
    assert_eq!(retention_pass(&f.state).await.unwrap(), 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn spread_retention_bounds_each_pass_and_skips_inflight_replacements() {
    let f = fixture().await;
    let locked = voyage(&f).await;
    firm(
        &f,
        locked,
        &leg("expired", 61, 120),
        &leg("expired", 61, 120),
    )
    .await;
    sqlx::query(
        "WITH requirements AS (
            INSERT INTO public.desk_requirements(id,user_id,organization_id,terms)
            SELECT gen_random_uuid(),$1,$2,'{}'::jsonb FROM generate_series(1,101)
            RETURNING id,user_id,organization_id
         ), watches AS (
            INSERT INTO public.desk_spread_watches
              (id,user_id,organization_id,requirement_id,cutoff_at,reminder_at)
            SELECT gen_random_uuid(),user_id,organization_id,id,
                   now()-interval '1 day', now()-interval '2 days' FROM requirements
            RETURNING id,user_id,organization_id
         )
         INSERT INTO public.desk_spread_monitors
            (watch_id,user_id,organization_id,watch_revision,subscription_id,enabled)
         SELECT id,user_id,organization_id,1,gen_random_uuid(),true FROM watches",
    )
    .bind(f.buyer)
    .bind(f.buyer_organization)
    .execute(&f.admin)
    .await
    .unwrap();
    let mut writer = f.admin.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM public.desk_spread_monitors WHERE watch_id=$1 FOR UPDATE")
        .bind(locked)
        .execute(&mut *writer)
        .await
        .unwrap();
    assert_eq!(retention_pass(&f.state).await.unwrap(), 100);
    assert_eq!(retention_pass(&f.state).await.unwrap(), 1);
    assert_eq!(retention_pass(&f.state).await.unwrap(), 0);
    writer.rollback().await.unwrap();
    let (a, b) = tokio::join!(retention_pass(&f.state), retention_pass(&f.state));
    assert_eq!(a.unwrap() + b.unwrap(), 1);
    let purged = saved(&f, locked).await;
    assert_eq!(purged["swap_quote"]["invalid"], "stale");
    assert_eq!(purged["supply_quote"]["invalid"], "stale");
}
