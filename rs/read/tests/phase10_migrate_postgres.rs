//! `migrate status` and `migrate run` on the disposable PostgreSQL of
//! `run_postgres.sh`: the sqlx history, the approved transitions and every
//! refusal. Adoption of an Alembic-built database is gone; a runner database
//! is initialized with the embedded baseline by plain sqlx migration runs.
//!
//! Each case creates an empty database, works as the migrator through
//! `SET ROLE`, and drops its database.
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgConnection};
use sqlx::{Connection, Row};
use std::str::FromStr;
use verdaxis_read::cli::migrate::{
    MIGRATOR, RunOutcome, RunRefusal, TransitionPolicy, run_to_target, run_transition, status_with,
};

const MIGRATOR_ROLE: &str = "verdaxis_migrator";

#[tokio::test]
#[ignore = "requires the disposable PostgreSQL of run_postgres.sh"]
async fn agent_upgrade_and_fresh_catalogs_match() {
    use verdaxis_read::cli::migrate::fingerprint;

    let upgraded = empty_database("agent_upgrade").await;
    let mut connection = as_migrator(&upgraded).await;
    for migration in MIGRATOR.iter().filter(|migration| migration.version <= 2) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(migration.sql.as_ref()))
            .execute(&mut connection)
            .await
            .expect("apply the prior schema");
    }
    let before = fingerprint(&mut connection).await.expect("prior catalog");
    sqlx::raw_sql(include_str!("../migrations/3_agent_foundation.sql"))
        .execute(&mut connection)
        .await
        .expect("apply agent storage to the prior schema");
    let after = fingerprint(&mut connection).await.expect("agent catalog");
    assert_ne!(before, after);
    let fresh = database_at("agent_fresh", 3).await;
    assert_eq!(
        after,
        fingerprint(&mut as_migrator(&fresh).await)
            .await
            .expect("fresh catalog")
    );
    for table in [
        "agent_conversations",
        "agent_messages",
        "order_drafts",
        "agent_audit_events",
        "agent_controls",
    ] {
        let exists: bool = sqlx::query_scalar("SELECT to_regclass('public.' || $1) IS NOT NULL")
            .bind(table)
            .fetch_one(&mut connection)
            .await
            .expect("agent table lookup");
        assert!(exists, "missing {table}");
    }
    for (index, table, columns, predicate) in [
        (
            "agent_messages_user_window_idx",
            "agent_messages",
            "conversation_id, created_at",
            "(role = 'user'::text)",
        ),
        (
            "agent_audit_events_user_at_idx",
            "agent_audit_events",
            "user_id, at",
            "(user_id IS NOT NULL)",
        ),
        (
            "agent_audit_events_organization_at_idx",
            "agent_audit_events",
            "organization_id, at",
            "(organization_id IS NOT NULL)",
        ),
    ] {
        let (definition, actual_predicate, valid, ready, unique): (String, String, bool, bool, bool) = sqlx::query_as(
            "SELECT pg_get_indexdef(i.indexrelid), pg_get_expr(i.indpred, i.indrelid), i.indisvalid, i.indisready, i.indisunique FROM pg_index i WHERE i.indexrelid = to_regclass('public.' || $1)",
        ).bind(index).fetch_one(&mut connection).await.expect("agent window index");
        assert_eq!(
            definition,
            format!(
                "CREATE INDEX {index} ON public.{table} USING btree ({columns}) WHERE {predicate}"
            )
        );
        assert_eq!(actual_predicate, predicate);
        assert!(
            valid && ready && !unique,
            "{index} must support window reads"
        );
    }
    drop(connection);
    drop_database(&upgraded).await;
    drop_database(&fresh).await;
}

/// Rows that a `sqlx_3` host holds before the ladder migration: a user, a
/// conversation and one open draft.
const SQLX_3_DRAFT_ROWS: &str = "INSERT INTO public.users (id, email, password_hash) VALUES \
     ('00000000-0000-0000-0000-000000000011', 'ladder@example.invalid', 'unused'); \
     INSERT INTO public.agent_conversations (id, user_id) VALUES \
     ('00000000-0000-0000-0000-000000000012', '00000000-0000-0000-0000-000000000011'); \
     INSERT INTO public.order_drafts (id, conversation_id, user_id, side, market_product, \
     delivery_point, availability_window, quantity_mt, limit_price_usd, terms_digest, source_text) VALUES \
     ('00000000-0000-0000-0000-000000000014', '00000000-0000-0000-0000-000000000012', \
     '00000000-0000-0000-0000-000000000011', 'BID', 'fuel', 'port', 'SPOT', \
     10.5, 905.25, 'digest', 'source');";

const OLD_DRAFT_READ: &str = "SELECT side, quantity_mt::text, limit_price_usd::text, status, \
     ladder_id IS NULL AND template_order_id IS NULL \
     FROM public.order_drafts WHERE id = '00000000-0000-0000-0000-000000000014'";

#[tokio::test]
#[ignore = "requires the disposable PostgreSQL of run_postgres.sh"]
async fn ladder_migration_moves_sqlx_3_to_sqlx_4_and_keeps_old_drafts_readable() {
    use verdaxis_read::cli::migrate::fingerprint;

    let upgraded = database_at("ladder_upgrade", 3).await;
    let mut connection = as_migrator(&upgraded).await;
    sqlx::raw_sql(SQLX_3_DRAFT_ROWS)
        .execute(&mut connection)
        .await
        .expect("insert sqlx_3 rows");
    let outcome = run_transition(
        &mut connection,
        &MIGRATOR,
        &TransitionPolicy::compiled(),
        "sqlx_3",
        "sqlx_4",
        true,
    )
    .await;
    assert_eq!(outcome, Ok(RunOutcome::Applied(vec![4])));
    let report = status_with(&mut connect(&upgraded).await, &MIGRATOR)
        .await
        .expect("status");
    assert_eq!(report.revision(), Some("sqlx_4".into()));
    let old: (String, String, String, String, bool) = sqlx::query_as(OLD_DRAFT_READ)
        .fetch_one(&mut connection)
        .await
        .expect("read the sqlx_3 draft");
    let expected = ("BID", "10.5", "905.25", "draft", true);
    assert_eq!(
        (
            old.0.as_str(),
            old.1.as_str(),
            old.2.as_str(),
            old.3.as_str(),
            old.4
        ),
        expected
    );
    assert_ladder_columns(&mut connection).await;
    let fresh = database_at("ladder_fresh", 4).await;
    assert_eq!(
        fingerprint(&mut connection)
            .await
            .expect("upgraded catalog"),
        fingerprint(&mut as_migrator(&fresh).await)
            .await
            .expect("fresh catalog")
    );
    drop(connection);
    drop_database(&upgraded).await;
    drop_database(&fresh).await;
}

/// A ladder groups drafts by a free identifier; a template must be an order.
async fn assert_ladder_columns(connection: &mut PgConnection) {
    sqlx::raw_sql("UPDATE public.order_drafts SET ladder_id = gen_random_uuid()")
        .execute(&mut *connection)
        .await
        .expect("a draft joins a ladder");
    let error =
        sqlx::raw_sql("UPDATE public.order_drafts SET template_order_id = gen_random_uuid()")
            .execute(&mut *connection)
            .await
            .expect_err("an unknown template order must be refused");
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("23503")
    );
    let (definition, valid): (String, bool) = sqlx::query_as(
        "SELECT pg_get_indexdef(i.indexrelid), i.indisvalid FROM pg_index i \
         WHERE i.indexrelid = to_regclass('public.order_drafts_ladder_id_idx')",
    )
    .fetch_one(&mut *connection)
    .await
    .expect("ladder index");
    assert_eq!(
        definition,
        "CREATE INDEX order_drafts_ladder_id_idx ON public.order_drafts USING btree (ladder_id) \
         WHERE (ladder_id IS NOT NULL)"
    );
    assert!(valid);
}

/// Rows that a `sqlx_4` host holds before the desk migration: an organization,
/// a user, a conversation and one open draft.
const SQLX_4_ROWS: &str = "INSERT INTO public.organizations (id, name, type) VALUES \
     ('00000000-0000-0000-0000-000000000020', 'Desk upgrade', 'SHIP_OPERATOR'); \
     INSERT INTO public.users (id, email, password_hash, organization_id) VALUES \
     ('00000000-0000-0000-0000-000000000021', 'desk@example.invalid', 'unused', \
     '00000000-0000-0000-0000-000000000020'); \
     INSERT INTO public.agent_conversations (id, user_id) VALUES \
     ('00000000-0000-0000-0000-000000000022', '00000000-0000-0000-0000-000000000021'); \
     INSERT INTO public.order_drafts (id, conversation_id, user_id, side, market_product, \
     delivery_point, availability_window, quantity_mt, limit_price_usd, terms_digest, source_text) VALUES \
     ('00000000-0000-0000-0000-000000000023', '00000000-0000-0000-0000-000000000022', \
     '00000000-0000-0000-0000-000000000021', 'BID', 'fuel', 'port', 'SPOT', \
     10.5, 905.25, 'digest', 'source');";

/// The tables that the desk migration adds.
const DESK_TABLES: [&str; 14] = [
    "trader_desk_profiles",
    "supply_compliance_profiles",
    "desk_threads",
    "desk_events",
    "desk_turn_attempts",
    "desk_memory_items",
    "desk_mandates",
    "desk_proposals",
    "desk_proactive_triggers",
    "desk_push_subscriptions",
    "desk_webauthn_credentials",
    "desk_webauthn_challenges",
    "desk_audit_events",
    "desk_controls",
];

#[tokio::test]
#[ignore = "requires the disposable PostgreSQL of run_postgres.sh"]
async fn desk_migration_moves_sqlx_4_to_sqlx_5_and_keeps_old_rows() {
    use verdaxis_read::cli::migrate::fingerprint;

    let upgraded = database_at("desk_upgrade", 4).await;
    let mut connection = as_migrator(&upgraded).await;
    sqlx::raw_sql(SQLX_4_ROWS)
        .execute(&mut connection)
        .await
        .expect("insert sqlx_4 rows");
    let outcome = run_transition(
        &mut connection,
        &MIGRATOR,
        &TransitionPolicy::compiled(),
        "sqlx_4",
        "sqlx_5",
        true,
    )
    .await;
    assert_eq!(outcome, Ok(RunOutcome::Applied(vec![5])));
    let report = status_with(&mut connect(&upgraded).await, &MIGRATOR)
        .await
        .expect("status");
    assert_eq!(report.revision(), Some("sqlx_5".into()));
    let draft_status: String = sqlx::query_scalar(
        "SELECT status FROM public.order_drafts WHERE id = '00000000-0000-0000-0000-000000000023'",
    )
    .fetch_one(&mut connection)
    .await
    .expect("read the sqlx_4 draft");
    assert_eq!(draft_status, "draft");
    for table in DESK_TABLES {
        let exists: bool = sqlx::query_scalar("SELECT to_regclass('public.' || $1) IS NOT NULL")
            .bind(table)
            .fetch_one(&mut connection)
            .await
            .expect("desk table lookup");
        assert!(exists, "missing {table}");
    }
    assert_desk_constraints(&mut connection).await;
    let fresh = database_at("desk_fresh", 5).await;
    assert_eq!(
        fingerprint(&mut connection)
            .await
            .expect("upgraded catalog"),
        fingerprint(&mut as_migrator(&fresh).await)
            .await
            .expect("fresh catalog")
    );
    drop(connection);
    drop_database(&upgraded).await;
    drop_database(&fresh).await;
}

#[tokio::test]
#[ignore = "requires the disposable PostgreSQL of run_postgres.sh"]
async fn watch_upgrade_preserves_desk_rows_and_can_be_redeployed() {
    use verdaxis_read::cli::migrate::fingerprint;

    let upgraded = database_at("watch_upgrade", 5).await;
    let mut connection = as_migrator(&upgraded).await;
    sqlx::raw_sql(SQLX_4_ROWS)
        .execute(&mut connection)
        .await
        .unwrap();
    assert_desk_constraints(&mut connection).await;
    let policy = TransitionPolicy::compiled();
    for (from, expected) in [
        ("sqlx_5", RunOutcome::Applied(vec![6])),
        ("sqlx_6", RunOutcome::AtTarget),
    ] {
        let actual =
            run_transition(&mut connection, &MIGRATOR, &policy, from, "sqlx_6", true).await;
        assert_eq!(actual, Ok(expected));
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM public.desk_threads WHERE id = '00000000-0000-0000-0000-000000000024'",
        )
        .fetch_one(&mut connection)
        .await
        .unwrap(),
        1
    );
    for table in [
        "desk_requirements",
        "desk_spread_watches",
        "desk_watch_commands",
        "desk_watch_notices",
    ] {
        assert!(
            sqlx::query_scalar::<_, bool>("SELECT to_regclass('public.' || $1) IS NOT NULL")
                .bind(table)
                .fetch_one(&mut connection)
                .await
                .unwrap(),
            "missing {table}"
        );
    }
    let fresh = database_at("watch_fresh", 6).await;
    assert_eq!(
        fingerprint(&mut connection).await.unwrap(),
        fingerprint(&mut as_migrator(&fresh).await).await.unwrap()
    );
    drop(connection);
    drop_database(&upgraded).await;
    drop_database(&fresh).await;
}

#[tokio::test]
#[ignore = "requires the disposable PostgreSQL of run_postgres.sh"]
async fn spread_monitor_upgrade_preserves_manual_watches_and_starts_disabled() {
    use verdaxis_read::cli::migrate::fingerprint;

    let fresh = database_at("spread_fresh", 7).await;
    let catalog = fingerprint(&mut as_migrator(&fresh).await).await.unwrap();
    drop_database(&fresh).await;

    let policy = TransitionPolicy::compiled();
    for (version, due) in [(5, vec![6, 7]), (6, vec![7])] {
        let database = database_at("spread", version).await;
        let mut conn = as_migrator(&database).await;
        sqlx::raw_sql(SQLX_4_ROWS).execute(&mut conn).await.unwrap();
        if version == 6 {
            sqlx::raw_sql(
                "WITH saved AS (
                     INSERT INTO public.desk_requirements (id, user_id, organization_id, terms)
                     SELECT gen_random_uuid(), id, organization_id, '{\"vessel\":\"Aurora\"}'
                       FROM public.users WHERE email = 'desk@example.invalid'
                     RETURNING *
                 )
                 INSERT INTO public.desk_spread_watches
                     (id, user_id, organization_id, requirement_id, cutoff_at, reminder_at)
                 SELECT gen_random_uuid(), user_id, organization_id, id,
                        now() + interval '1 hour', now() + interval '30 minutes' FROM saved",
            )
            .execute(&mut conn)
            .await
            .unwrap();
        }
        let source = format!("sqlx_{version}");
        assert_eq!(
            run_transition(&mut conn, &MIGRATOR, &policy, &source, "sqlx_7", true).await,
            Ok(RunOutcome::Applied(due))
        );
        assert_eq!(
            run_transition(&mut conn, &MIGRATOR, &policy, "sqlx_7", "sqlx_7", true).await,
            Ok(RunOutcome::AtTarget)
        );
        assert_eq!(fingerprint(&mut conn).await.unwrap(), catalog);
        let empty: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT FROM public.desk_spread_monitors)
                AND NOT EXISTS (SELECT FROM public.desk_spread_crossings)",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert!(empty, "an upgrade cannot subscribe buyers");
        if version == 6 {
            let disabled: bool = sqlx::query_scalar(
                "INSERT INTO public.desk_spread_monitors
                     (watch_id, user_id, organization_id, watch_revision, subscription_id)
                 SELECT w.id, w.user_id, w.organization_id, w.revision, gen_random_uuid()
                   FROM public.desk_spread_watches w
                   JOIN public.desk_requirements r ON r.id = w.requirement_id
                  WHERE r.terms->>'vessel' = 'Aurora' AND w.status = 'active'
                    AND NOT w.reminder_sent AND w.revision = 1
                 RETURNING NOT enabled AND NOT latched AND version = 1 AND episode = 0
                       AND swap_seq = 0 AND supply_seq = 0 AND swap_quote IS NULL AND supply_quote IS NULL",
            )
            .fetch_one(&mut conn)
            .await
            .unwrap();
            assert!(disabled);
            assert_crossing_receipts(&mut conn).await;
        }
        drop(conn);
        drop_database(&database).await;
    }
}

#[tokio::test]
#[ignore = "requires the disposable PostgreSQL of run_postgres.sh"]
async fn port_savings_upgrade_keeps_existing_alerts_and_requires_one_shot_expiry() {
    use verdaxis_read::cli::migrate::fingerprint;

    let fresh = database_at("ports_fresh", 8).await;
    let catalog = fingerprint(&mut as_migrator(&fresh).await).await.unwrap();
    drop_database(&fresh).await;

    let policy = TransitionPolicy::compiled();
    for (version, due) in [(5, vec![6, 7, 8]), (6, vec![7, 8]), (7, vec![8])] {
        let database = database_at("ports", version).await;
        let mut conn = as_migrator(&database).await;
        sqlx::raw_sql(SQLX_4_ROWS).execute(&mut conn).await.unwrap();
        let id = sqlx::query_scalar::<_, uuid::Uuid>(
            "INSERT INTO public.desk_proactive_triggers (id, user_id, organization_id, kind, config)
             SELECT gen_random_uuid(), id, organization_id, 'morning_brief', '{}'::jsonb
             FROM public.users WHERE email='desk@example.invalid' RETURNING id",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        let source = format!("sqlx_{version}");
        assert_eq!(
            run_transition(&mut conn, &MIGRATOR, &policy, &source, "sqlx_8", true).await,
            Ok(RunOutcome::Applied(due))
        );
        assert_eq!(
            run_transition(&mut conn, &MIGRATOR, &policy, "sqlx_8", "sqlx_8", true).await,
            Ok(RunOutcome::AtTarget)
        );
        assert_eq!(fingerprint(&mut conn).await.unwrap(), catalog);
        let unchanged = sqlx::query_scalar::<_, bool>(
            "SELECT id=$1 AND kind='morning_brief' AND enabled AND expires_at IS NULL
             AND last_fired_at IS NULL AND cooldown_seconds=1800 FROM public.desk_proactive_triggers",
        )
        .bind(id)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert_eq!(unchanged, [true]);
        for stmt in [
            "UPDATE public.desk_proactive_triggers SET kind='unknown'",
            "UPDATE public.desk_proactive_triggers SET expires_at=created_at + interval '1 hour'",
            "UPDATE public.desk_proactive_triggers SET kind='port_savings'",
            "UPDATE public.desk_proactive_triggers SET kind='port_savings',expires_at=created_at",
            "UPDATE public.desk_proactive_triggers SET kind='port_savings',expires_at=created_at + interval '25 hours'",
            "UPDATE public.desk_proactive_triggers SET kind='port_savings',expires_at=created_at + interval '24 hours',last_fired_at=now()",
        ] {
            let error = sqlx::query(sqlx::AssertSqlSafe(stmt))
                .execute(&mut conn)
                .await
                .unwrap_err();
            assert_eq!(
                error.as_database_error().unwrap().code().as_deref(),
                Some("23514")
            );
        }
        sqlx::query(
            "UPDATE public.desk_proactive_triggers SET kind='port_savings',
             expires_at=created_at + interval '24 hours', last_fired_at=now(), enabled=false",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        drop(conn);
        drop_database(&database).await;
    }
}

#[tokio::test]
#[ignore = "requires the disposable PostgreSQL of run_postgres.sh"]
async fn offer_alert_upgrade_keeps_bookings_and_existing_trigger_decisions_separate() {
    use verdaxis_read::cli::migrate::fingerprint;
    let fresh = database_at("offers_fresh", 9).await;
    let catalog = fingerprint(&mut as_migrator(&fresh).await).await.unwrap();
    drop_database(&fresh).await;

    let policy = TransitionPolicy::compiled();
    for version in 5..=8 {
        let database = database_at("offers", version).await;
        let mut conn = as_migrator(&database).await;
        sqlx::raw_sql(SQLX_4_ROWS).execute(&mut conn).await.unwrap();
        // A live legacy rule. At 8 we also have a terminal port decision.
        let id = sqlx::query_scalar::<_, uuid::Uuid>(
            "INSERT INTO public.desk_proactive_triggers (id, user_id, organization_id, kind, config)
             SELECT gen_random_uuid(), id, organization_id, 'morning_brief', '{}'::jsonb
             FROM public.users WHERE email='desk@example.invalid' RETURNING id",
        )
        .fetch_one(&mut conn).await.unwrap();
        if version == 8 {
            sqlx::query(
                "INSERT INTO public.desk_proactive_triggers
                (id,user_id,organization_id,kind,config,enabled,last_fired_at,expires_at)
                SELECT gen_random_uuid(),user_id,organization_id,'port_savings','{}'::jsonb,
                 false,now(),now()+interval '20 hours'
                 FROM public.desk_proactive_triggers WHERE id=$1",
            )
            .bind(id)
            .execute(&mut conn)
            .await
            .unwrap();
        }
        let source = format!("sqlx_{version}");
        let due = ((version + 1)..=9).collect();
        assert_eq!(
            run_transition(&mut conn, &MIGRATOR, &policy, &source, "sqlx_9", true).await,
            Ok(RunOutcome::Applied(due))
        );
        assert_eq!(
            run_transition(&mut conn, &MIGRATOR, &policy, "sqlx_9", "sqlx_9", true).await,
            Ok(RunOutcome::AtTarget)
        );
        assert_eq!(fingerprint(&mut conn).await.unwrap(), catalog);
        let kept = sqlx::query_scalar::<_, bool>(
            "SELECT (id=$1 AND kind='morning_brief' AND enabled AND expires_at IS NULL
             AND last_fired_at IS NULL AND cooldown_seconds=1800)
             OR (kind='port_savings' AND NOT enabled AND expires_at IS NOT NULL AND last_fired_at IS NOT NULL)
             FROM public.desk_proactive_triggers"
        ).bind(id).fetch_all(&mut conn).await.unwrap();
        assert_eq!(kept, vec![true; if version == 8 { 2 } else { 1 }]);
        for stmt in [
            "UPDATE public.desk_proactive_triggers SET kind='physical_offer' WHERE id=$1",
            "UPDATE public.desk_proactive_triggers SET kind='physical_offer',expires_at=created_at WHERE id=$1",
            "UPDATE public.desk_proactive_triggers SET kind='physical_offer',expires_at=created_at+interval '1 hour',last_fired_at=now() WHERE id=$1",
        ] {
            let error = sqlx::query(sqlx::AssertSqlSafe(stmt))
                .bind(id)
                .execute(&mut conn)
                .await
                .unwrap_err();
            assert_eq!(
                error.as_database_error().unwrap().code().as_deref(),
                Some("23514")
            );
        }
        sqlx::query("UPDATE public.desk_proactive_triggers SET kind='physical_offer',
                     expires_at=created_at+interval '12 hours',last_fired_at=now(),enabled=false WHERE id=$1")
            .bind(id).execute(&mut conn).await.unwrap();
        drop(conn);
        drop_database(&database).await;
    }
}

#[tokio::test]
#[ignore = "requires the disposable PostgreSQL of run_postgres.sh"]
async fn coverage_upgrade_keeps_due_state_and_requires_two_exact_unmatched_balances() {
    use verdaxis_read::cli::migrate::fingerprint;

    let fresh = migrated_database("coverage_fresh").await;
    let catalog = fingerprint(&mut as_migrator(&fresh).await).await.unwrap();
    drop_database(&fresh).await;
    let policy = TransitionPolicy::compiled();
    for version in 5..=9 {
        let db = database_at("coverage", version).await;
        let mut conn = as_migrator(&db).await;
        sqlx::raw_sql(SQLX_4_ROWS).execute(&mut conn).await.unwrap();
        if version >= 6 {
            sqlx::raw_sql(
                "WITH saved AS (
                   INSERT INTO public.desk_requirements (id, user_id, organization_id, terms)
                   SELECT gen_random_uuid(), id, organization_id, jsonb_build_object('quantity_mt','500')
                   FROM public.users WHERE email='desk@example.invalid'
                   RETURNING *
                 ), watch AS (
                   INSERT INTO public.desk_spread_watches
                       (id,user_id,organization_id,requirement_id,cutoff_at,reminder_at,reminder_sent)
                   SELECT gen_random_uuid(),user_id,organization_id,id,
                          now()+interval '1 hour',now()-interval '1 hour',true FROM saved
                   RETURNING *
                 ) INSERT INTO public.desk_watch_commands
                     (user_id,organization_id,command_id,watch_id,revision,operation,request_digest,response)
                   SELECT user_id,organization_id,gen_random_uuid(),id,1,'create',
                          decode(repeat('00',32),'hex'),jsonb_build_object('quantity_mt','500') FROM watch",
            ).execute(&mut conn).await.unwrap();
        }
        let source = format!("sqlx_{version}");
        assert_eq!(
            run_transition(&mut conn, &MIGRATOR, &policy, &source, "sqlx_10", true).await,
            Ok(RunOutcome::Applied(((version + 1)..=10).collect()))
        );
        assert_eq!(
            run_transition(&mut conn, &MIGRATOR, &policy, "sqlx_10", "sqlx_10", true).await,
            Ok(RunOutcome::AtTarget)
        );
        assert_eq!(fingerprint(&mut conn).await.unwrap(), catalog);
        let original: Vec<bool> = sqlx::query_scalar(
            "SELECT w.revision=1 AND w.reminder_sent AND w.status='active'
                 AND w.coverage_hold_id IS NULL AND w.coverage_confirmed_at IS NULL
                 AND w.fuel_needed_mt IS NULL AND w.swap_open_mt IS NULL AND w.balance_review_id IS NULL
                 AND c.operation='create' AND c.response->>'quantity_mt'='500'
             FROM public.desk_spread_watches w JOIN public.desk_watch_commands c ON c.watch_id=w.id"
        ).fetch_all(&mut conn).await.unwrap();
        assert_eq!(original, vec![true; usize::from(version >= 6)]);
        if version == 9 {
            for assignment in [
                "coverage_confirmed_at=now()",
                "balance_review_id=gen_random_uuid()",
                "fuel_needed_mt=300,swap_open_mt=500",
                "coverage_hold_id=gen_random_uuid(),fuel_needed_mt=300",
                "coverage_hold_id=gen_random_uuid(),swap_open_mt=500",
                "coverage_hold_id=gen_random_uuid(),fuel_needed_mt=300,swap_open_mt=300",
                "coverage_hold_id=gen_random_uuid(),fuel_needed_mt=-1,swap_open_mt=300",
                "coverage_hold_id=gen_random_uuid(),fuel_needed_mt=1.0000001,swap_open_mt=500",
                "coverage_hold_id=gen_random_uuid(),fuel_needed_mt=300,swap_open_mt=100001",
                "coverage_hold_id=gen_random_uuid(),fuel_needed_mt=300,swap_open_mt='NaN'",
                "coverage_hold_id=gen_random_uuid(),coverage_confirmed_at=now(),balance_review_id=gen_random_uuid()",
                "coverage_hold_id=gen_random_uuid(),coverage_confirmed_at=now(),fuel_needed_mt=300,swap_open_mt=500",
            ] {
                let stmt = format!("UPDATE public.desk_spread_watches SET {assignment}");
                let error = sqlx::query(sqlx::AssertSqlSafe(stmt))
                    .execute(&mut conn)
                    .await
                    .unwrap_err();
                assert_eq!(
                    error.as_database_error().unwrap().code().as_deref(),
                    Some("23514"),
                    "{assignment}"
                );
            }
            let valid = sqlx::query(
                "UPDATE public.desk_spread_watches SET coverage_hold_id=gen_random_uuid(),
                 fuel_needed_mt=0,swap_open_mt=500.000001,balance_review_id=gen_random_uuid()",
            )
            .execute(&mut conn)
            .await
            .unwrap();
            assert_eq!(valid.rows_affected(), 1);
            sqlx::query(
                "INSERT INTO public.desk_watch_commands
                   (user_id,organization_id,command_id,watch_id,revision,operation,request_digest,response)
                 SELECT user_id,organization_id,gen_random_uuid(),watch_id,2,'confirm_balance',
                   request_digest,'{}'::jsonb FROM public.desk_watch_commands"
            ).execute(&mut conn).await.unwrap();
        }
        drop(conn);
        drop_database(&db).await;
    }
}

async fn assert_crossing_receipts(conn: &mut PgConnection) {
    const RECEIPT: &str = "INSERT INTO public.desk_spread_crossings
         (watch_id, user_id, organization_id, watch_revision, subscription_id, episode,
          swap_seq, supply_seq, event_id, suppression_reason)
         SELECT watch_id, user_id, organization_id, watch_revision, subscription_id, 1,
                1, 1, $1, $2 FROM public.desk_spread_monitors";
    for (event, reason, code) in [
        (None, None, Some("23514")),
        (Some(uuid::Uuid::new_v4()), Some("daily_cap"), Some("23514")),
        (None, Some("daily_cap"), None),
        (None, Some("daily_cap"), Some("23505")),
    ] {
        let row = sqlx::query(RECEIPT)
            .bind(event)
            .bind(reason)
            .execute(&mut *conn)
            .await;
        if let Some(code) = code {
            let error = row.expect_err("invalid or duplicate receipt");
            assert_eq!(
                error.as_database_error().unwrap().code().as_deref(),
                Some(code)
            );
        } else {
            assert_eq!(row.unwrap().rows_affected(), 1);
        }
    }
}

/// The desk checks refuse a second global control, a proposal above the
/// quantity bound and an unknown event kind.
async fn assert_desk_constraints(connection: &mut PgConnection) {
    let user = "'00000000-0000-0000-0000-000000000021'";
    let global_control = format!(
        "INSERT INTO public.desk_controls (scope, scope_id, updated_by) VALUES ('global', NULL, {user})"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(global_control.clone()))
        .execute(&mut *connection)
        .await
        .expect("the first global control");
    let duplicate = sqlx::raw_sql(sqlx::AssertSqlSafe(global_control))
        .execute(&mut *connection)
        .await
        .expect_err("a second global control must be refused");
    assert_eq!(
        duplicate.as_database_error().unwrap().code().as_deref(),
        Some("23505")
    );
    let thread = format!(
        "INSERT INTO public.desk_threads (id, user_id, organization_id) VALUES \
         ('00000000-0000-0000-0000-000000000024', {user}, '00000000-0000-0000-0000-000000000020')"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(thread))
        .execute(&mut *connection)
        .await
        .expect("a desk thread");
    let oversized = format!(
        "INSERT INTO public.desk_proposals (id, thread_id, user_id, organization_id, kind, side, \
         market_product, delivery_point, availability_window, quantity_mt, terms_digest, source_text) \
         VALUES (gen_random_uuid(), '00000000-0000-0000-0000-000000000024', {user}, \
         '00000000-0000-0000-0000-000000000020', 'single_order', 'BID', 'fuel', 'port', 'SPOT', \
         100001, 'digest', 'source')"
    );
    let refused = sqlx::raw_sql(sqlx::AssertSqlSafe(oversized))
        .execute(&mut *connection)
        .await
        .expect_err("a proposal above 100000 MT must be refused");
    assert_eq!(
        refused.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );
    let unknown_kind = format!(
        "INSERT INTO public.desk_events (id, thread_id, user_id, organization_id, seq, kind, mode) \
         VALUES (gen_random_uuid(), '00000000-0000-0000-0000-000000000024', {user}, \
         '00000000-0000-0000-0000-000000000020', 1, 'unknown', 'type')"
    );
    let refused = sqlx::raw_sql(sqlx::AssertSqlSafe(unknown_kind))
        .execute(&mut *connection)
        .await
        .expect_err("an unknown event kind must be refused");
    assert_eq!(
        refused.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );
}

#[tokio::test]
#[ignore = "requires the disposable PostgreSQL of run_postgres.sh"]
async fn agent_storage_enforces_scopes_sequences_and_exact_amounts() {
    let database = migrated_database("agent_constraints").await;
    let mut connection = as_migrator(&database).await;
    sqlx::raw_sql(
        "INSERT INTO public.users (id, email, password_hash) VALUES \
         ('00000000-0000-0000-0000-000000000001', 'agent@example.invalid', 'unused'); \
         INSERT INTO public.agent_conversations (id, user_id) VALUES \
         ('00000000-0000-0000-0000-000000000002', '00000000-0000-0000-0000-000000000001'); \
         INSERT INTO public.agent_messages (id, conversation_id, seq, role, content) VALUES \
         ('00000000-0000-0000-0000-000000000003', '00000000-0000-0000-0000-000000000002', 1, 'user', '{}'); \
         INSERT INTO public.order_drafts (id, conversation_id, user_id, side, market_product, \
         delivery_point, availability_window, quantity_mt, limit_price_usd, terms_digest, source_text) VALUES \
         ('00000000-0000-0000-0000-000000000004', '00000000-0000-0000-0000-000000000002', \
         '00000000-0000-0000-0000-000000000001', 'BID', 'fuel', 'port', 'SPOT', \
         123.123456789012345678, 456.123456789012345678, 'digest', 'source'); \
         INSERT INTO public.agent_controls (scope, reason, updated_by) VALUES \
         ('global', 'test', '00000000-0000-0000-0000-000000000001');",
    )
    .execute(&mut connection)
    .await
    .expect("insert agent storage rows");
    let amounts: (String, String) =
        sqlx::query_as("SELECT quantity_mt::text, limit_price_usd::text FROM public.order_drafts")
            .fetch_one(&mut connection)
            .await
            .expect("read exact amounts");
    assert_eq!(amounts.0, "123.123456789012345678");
    assert_eq!(amounts.1, "456.123456789012345678");
    for (statement, code) in [
        (
            "UPDATE public.agent_conversations SET status = 'invalid'",
            "23514",
        ),
        ("UPDATE public.agent_messages SET role = 'invalid'", "23514"),
        ("UPDATE public.agent_messages SET seq = 0", "23514"),
        (
            "INSERT INTO public.agent_messages SELECT gen_random_uuid(), conversation_id, seq, role, content, created_at FROM public.agent_messages",
            "23505",
        ),
        (
            "UPDATE public.agent_messages SET conversation_id = gen_random_uuid()",
            "23503",
        ),
        ("UPDATE public.order_drafts SET side = 'invalid'", "23514"),
        ("UPDATE public.order_drafts SET status = 'invalid'", "23514"),
        (
            "UPDATE public.order_drafts SET quantity_mt = 'NaN'",
            "23514",
        ),
        (
            "UPDATE public.order_drafts SET limit_price_usd = 'Infinity'",
            "23514",
        ),
        (
            "INSERT INTO public.agent_controls SELECT * FROM public.agent_controls",
            "23505",
        ),
        ("UPDATE public.agent_controls SET scope = 'user'", "23514"),
        (
            "UPDATE public.agent_controls SET scope_id = gen_random_uuid()",
            "23514",
        ),
    ] {
        let error = sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
            .execute(&mut connection)
            .await
            .expect_err("invalid agent row must be refused");
        assert_eq!(
            error.as_database_error().unwrap().code().as_deref(),
            Some(code)
        );
    }
    drop(connection);
    drop_database(&database).await;
}

fn admin_url() -> String {
    std::env::var("RUST_TEMPLATE_ADMIN_DATABASE_URL")
        .expect("RUST_TEMPLATE_ADMIN_DATABASE_URL must name the disposable server")
}

async fn connect(database: &str) -> PgConnection {
    let options = PgConnectOptions::from_str(&admin_url())
        .expect("parse the administrator URL")
        .database(database);
    PgConnection::connect_with(&options)
        .await
        .expect("connect to the disposable server")
}

/// A connection to `database` acting as the migrator role.
async fn as_migrator(database: &str) -> PgConnection {
    let mut connection = connect(database).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET ROLE {MIGRATOR_ROLE}")))
        .execute(&mut connection)
        .await
        .expect("become the migrator");
    connection
}

fn case_name(label: &str) -> String {
    format!("verdaxis_migrate_{label}_{}", uuid::Uuid::new_v4().simple())
}

/// An empty database prepared as on the deployed hosts: PostGIS created by the
/// administrator, the schema owned by the migrator.
async fn empty_database(label: &str) -> String {
    let name = case_name(label);
    let mut admin = connect("postgres").await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE DATABASE {name} OWNER {MIGRATOR_ROLE}"
    )))
    .execute(&mut admin)
    .await
    .expect("create an empty database");
    let mut database = connect(&name).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE EXTENSION IF NOT EXISTS postgis; ALTER SCHEMA public OWNER TO {MIGRATOR_ROLE};"
    )))
    .execute(&mut database)
    .await
    .expect("prepare the empty database");
    name
}

async fn drop_database(name: &str) {
    let mut admin = connect("postgres").await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
    )))
    .execute(&mut admin)
    .await
    .expect("drop the case database");
}

async fn history_rows(database: &str) -> Vec<(i64, String, bool, Vec<u8>, String)> {
    let mut connection = connect(database).await;
    sqlx::query(
        "SELECT version, description, success, checksum, installed_on::text AS installed_on \
         FROM public._sqlx_migrations ORDER BY version",
    )
    .fetch_all(&mut connection)
    .await
    .expect("history rows")
    .iter()
    .map(|row| {
        (
            row.get("version"),
            row.get("description"),
            row.get("success"),
            row.get("checksum"),
            row.get("installed_on"),
        )
    })
    .collect()
}

/// The sqlx baseline leaves no Alembic history behind: a database built from
/// the embedded migrations reports only sqlx revisions.
#[tokio::test]
#[ignore = "requires the disposable PostgreSQL of run_postgres.sh"]
async fn migrate_status_is_read_only_and_reports_pending() {
    let database = empty_database("status").await;
    MIGRATOR
        .run(&mut as_migrator(&database).await)
        .await
        .expect("apply the embedded migrations");
    let report = status_with(&mut connect(&database).await, &MIGRATOR)
        .await
        .expect("status");
    assert_eq!(report.revision(), Some("sqlx_10".into()));
    assert!(report.pending.is_empty());
    assert!(report.foreign.is_empty());
    drop_database(&database).await;

    // An empty database has no history: everything is pending, and reading
    // the status writes nothing.
    let database = empty_database("status_empty").await;
    let report = status_with(&mut as_migrator(&database).await, &MIGRATOR)
        .await
        .expect("status");
    assert_eq!(report.revision(), None);
    assert_eq!(report.pending, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
    assert!(report.foreign.is_empty());
    assert!(
        !sqlx::query_scalar::<_, bool>("SELECT to_regclass('public._sqlx_migrations') IS NOT NULL")
            .fetch_one(&mut connect(&database).await)
            .await
            .expect("history table lookup"),
        "status created the history table"
    );
    drop_database(&database).await;
}

// The test-only change must never collide with the newest embedded migration.
fn probe_version() -> i64 {
    MIGRATOR.iter().map(|m| m.version).max().unwrap() + 1
}

/// The embedded baseline plus a second migration, in a fresh folder.
async fn migrator_with_second_version() -> Migrator {
    migrator_with_second_migration("CREATE TABLE public.migrate_probe (id integer);\n").await
}

/// The embedded migrations plus one more with `sql`, in a fresh folder.
async fn migrator_with_second_migration(sql: &str) -> Migrator {
    let folder = std::env::temp_dir().join(format!(
        "verdaxis-migrations-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&folder).expect("migration folder");
    for migration in MIGRATOR.iter() {
        let name = format!(
            "{}_{}.sql",
            migration.version,
            migration.description.replace(' ', "_")
        );
        std::fs::write(folder.join(name), migration.sql.as_str())
            .expect("copy an embedded migration");
    }
    std::fs::write(
        folder.join(format!("{}_migrate_probe.sql", probe_version())),
        sql,
    )
    .expect("write the extra migration");
    let migrator = Migrator::new(folder.as_path())
        .await
        .expect("read the migration folder");
    std::fs::remove_dir_all(&folder).expect("remove the migration folder");
    migrator
}

fn policy(rows: &[(&str, &str)]) -> TransitionPolicy {
    let text: String = rows
        .iter()
        .map(|(current, target)| format!("{current}\t{target}\n"))
        .collect();
    TransitionPolicy::parse(&text).expect("a test policy")
}

async fn probe_exists(database: &str) -> bool {
    let mut connection = connect(database).await;
    sqlx::query_scalar("SELECT to_regclass('public.migrate_probe') IS NOT NULL")
        .fetch_one(&mut connection)
        .await
        .expect("probe lookup")
}

/// A database at the embedded migration `version` and every one before it.
async fn database_at(label: &str, version: i64) -> String {
    let database = empty_database(label).await;
    MIGRATOR
        .run_to(version, &mut as_migrator(&database).await)
        .await
        .expect("apply the embedded migrations up to the version");
    database
}

/// A database at the newest embedded migration.
async fn migrated_database(label: &str) -> String {
    let database = empty_database(label).await;
    MIGRATOR
        .run(&mut as_migrator(&database).await)
        .await
        .expect("apply the embedded migrations");
    database
}

#[tokio::test]
#[ignore = "requires the disposable PostgreSQL of run_postgres.sh"]
async fn run_to_exact_approved_target_is_idempotent() {
    let target = &*format!("sqlx_{}", probe_version());
    let database = migrated_database("run").await;
    let head = format!("sqlx_{}", MIGRATOR.iter().map(|m| m.version).max().unwrap());
    let second = migrator_with_second_version().await;
    let rules = policy(&[(&head, &head), (&head, target), (target, target)]);

    let at_head = run_to_target(
        &mut as_migrator(&database).await,
        &MIGRATOR,
        &rules,
        &head,
        &head,
        true,
    )
    .await;
    assert_eq!(at_head, Ok(RunOutcome::AtTarget));

    let before = history_rows(&database).await;
    let dry = run_to_target(
        &mut as_migrator(&database).await,
        &second,
        &rules,
        &head,
        target,
        false,
    )
    .await;
    assert_eq!(dry, Ok(RunOutcome::WouldApply(vec![probe_version()])));
    assert_eq!(
        history_rows(&database).await,
        before,
        "a dry run wrote history"
    );
    assert!(
        !probe_exists(&database).await,
        "a dry run applied the migration"
    );

    let applied = run_to_target(
        &mut as_migrator(&database).await,
        &second,
        &rules,
        &head,
        target,
        true,
    )
    .await;
    assert_eq!(applied, Ok(RunOutcome::Applied(vec![probe_version()])));
    assert!(probe_exists(&database).await);
    let report = status_with(&mut connect(&database).await, &second)
        .await
        .expect("status");
    assert_eq!(report.revision(), Some(target.into()));
    assert!(report.pending.is_empty() && report.foreign.is_empty());

    let after = history_rows(&database).await;
    let repeat = run_to_target(
        &mut as_migrator(&database).await,
        &second,
        &rules,
        target,
        target,
        true,
    )
    .await;
    assert_eq!(repeat, Ok(RunOutcome::AtTarget));
    assert_eq!(
        history_rows(&database).await,
        after,
        "a repeat changed the history"
    );
    // A deploy interrupted after the migration committed reruns with the same
    // approval. The database is at the target, so the rerun reports it without
    // a write.
    let resumed = run_to_target(
        &mut as_migrator(&database).await,
        &second,
        &rules,
        &head,
        target,
        true,
    )
    .await;
    assert_eq!(resumed, Ok(RunOutcome::AtTarget));
    assert_eq!(
        history_rows(&database).await,
        after,
        "a resume changed the history"
    );
    drop_database(&database).await;
}

/// label, policy rows, expected current, target and the refusal it must give.
type RefusalCase<'a> = (
    &'a str,
    &'a [(&'a str, &'a str)],
    &'a str,
    &'a str,
    RunRefusal,
);

#[tokio::test]
#[ignore = "requires the disposable PostgreSQL of run_postgres.sh"]
async fn unapproved_transition_or_pending_version_refuses_before_mutation() {
    let target = &*format!("sqlx_{}", probe_version());
    let head = format!("sqlx_{}", MIGRATOR.iter().map(|m| m.version).max().unwrap());
    let second = migrator_with_second_version().await;
    let database = migrated_database("refuse").await;
    let before = history_rows(&database).await;
    let cases: [RefusalCase<'_>; 4] = [
        (
            "unlisted pair",
            &[(&head, &head)],
            &head,
            target,
            RunRefusal::Transition,
        ),
        (
            "wrong current",
            &[(target, target)],
            target,
            target,
            RunRefusal::CurrentRevision,
        ),
        (
            "unknown target",
            &[(&head, "sqlx_99")],
            &head,
            "sqlx_99",
            RunRefusal::Target,
        ),
        (
            "alembic current",
            &[("p89_20261022_trade_freeze", "sqlx_1")],
            "p89_20261022_trade_freeze",
            "sqlx_1",
            RunRefusal::Transition,
        ),
    ];
    for (label, rows, current, target, refusal) in cases {
        let outcome = run_to_target(
            &mut as_migrator(&database).await,
            &second,
            &policy(rows),
            current,
            target,
            true,
        )
        .await;
        assert_eq!(outcome, Err(refusal), "{label}");
        assert_eq!(
            history_rows(&database).await,
            before,
            "{label}: history changed"
        );
        assert!(!probe_exists(&database).await, "{label}: a migration ran");
    }
    drop_database(&database).await;

    // A failed row for a pending version makes the history foreign: refused.
    let database = migrated_database("foreign_run").await;
    sqlx::query(
        "INSERT INTO public._sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES ($1, 'migrate probe', false, '\\x00', 0)",
    )
    .bind(probe_version())
    .execute(&mut as_migrator(&database).await)
    .await
    .expect("seed a failed row");
    let before = history_rows(&database).await;
    let rules = policy(&[(&head, target)]);
    let outcome = run_to_target(
        &mut as_migrator(&database).await,
        &second,
        &rules,
        &head,
        target,
        true,
    )
    .await;
    assert_eq!(outcome, Err(RunRefusal::History));
    assert_eq!(history_rows(&database).await, before);
    assert!(!probe_exists(&database).await);
    drop_database(&database).await;
}

/// An Alembic literal is refused everywhere: the adoption finished and no
/// Python schema tool runs. Even a listed pair refuses when either literal is
/// not a sqlx revision, and an unlisted pair refuses before anything else.
#[tokio::test]
#[ignore = "requires the disposable PostgreSQL of run_postgres.sh"]
async fn alembic_literals_are_refused_everywhere() {
    let head = format!("sqlx_{}", MIGRATOR.iter().map(|m| m.version).max().unwrap());
    let database = migrated_database("alembic_refused").await;
    let before = history_rows(&database).await;
    for (current, target) in [
        ("ob_20261031_offboarding", "sqlx_1"),
        ("ob_20261031_offboarding", "ob_20261031_offboarding"),
        (&head, "ob_20261031_offboarding"),
    ] {
        assert_eq!(
            run_transition(
                &mut as_migrator(&database).await,
                &MIGRATOR,
                &policy(&[(current, target), ("ob_20261031_offboarding", "sqlx_1")]),
                current,
                target,
                true,
            )
            .await,
            Err(RunRefusal::Target),
            "{current} -> {target}"
        );
        // The compiled policy has no row between an Alembic and a sqlx
        // revision; only the retired chain's own history rows remain.
        if current.starts_with("sqlx_") != target.starts_with("sqlx_") {
            assert!(!TransitionPolicy::compiled().allows(current, target));
        }
        assert_eq!(
            history_rows(&database).await,
            before,
            "{current} -> {target}: history changed"
        );
    }
    // An unlisted Alembic pair is refused before anything else.
    assert_eq!(
        run_transition(
            &mut as_migrator(&database).await,
            &MIGRATOR,
            &policy(&[("sqlx_1", "sqlx_1")]),
            "p89_20261022_trade_freeze",
            "sqlx_2",
            true,
        )
        .await,
        Err(RunRefusal::Transition)
    );
    drop_database(&database).await;
}

#[test]
fn compiled_policy_parses_and_keeps_only_the_sqlx_rows() {
    let compiled = TransitionPolicy::compiled();
    // Retain historical transitions. New hosts must first reach Desk v2.
    assert!(compiled.allows("sqlx_1", "sqlx_2"));
    assert!(compiled.allows("sqlx_2", "sqlx_2"));
    assert!(compiled.allows("sqlx_2", "sqlx_3"));
    assert!(compiled.allows("sqlx_3", "sqlx_3"));
    assert!(compiled.allows("sqlx_3", "sqlx_4"));
    assert!(compiled.allows("sqlx_4", "sqlx_4"));
    assert!(!compiled.allows("sqlx_2", "sqlx_4"));
    assert!(compiled.allows("sqlx_4", "sqlx_5"));
    assert!(compiled.allows("sqlx_5", "sqlx_5"));
    assert!(compiled.allows("sqlx_3", "sqlx_5"));
    assert!(!compiled.allows("sqlx_2", "sqlx_5"));
    assert!(compiled.allows("sqlx_5", "sqlx_6"));
    assert!(compiled.allows("sqlx_6", "sqlx_6"));
    assert!(!compiled.allows("sqlx_4", "sqlx_6"));
    assert!(compiled.allows("sqlx_5", "sqlx_7"));
    assert!(compiled.allows("sqlx_6", "sqlx_7"));
    assert!(compiled.allows("sqlx_7", "sqlx_7"));
    assert!(!compiled.allows("sqlx_4", "sqlx_7"));
    for source in ["sqlx_5", "sqlx_6", "sqlx_7", "sqlx_8"] {
        assert!(compiled.allows(source, "sqlx_8"));
    }
    assert!(!compiled.allows("sqlx_4", "sqlx_8"));
    for source in ["sqlx_5", "sqlx_6", "sqlx_7", "sqlx_8", "sqlx_9"] {
        assert!(compiled.allows(source, "sqlx_9"));
    }
    assert!(!compiled.allows("sqlx_4", "sqlx_9"));
    for source in ["sqlx_5", "sqlx_6", "sqlx_7", "sqlx_8", "sqlx_9", "sqlx_10"] {
        assert!(compiled.allows(source, "sqlx_10"));
    }
    assert!(!compiled.allows("sqlx_4", "sqlx_10"));
    assert!(!compiled.allows("sqlx_1", "sqlx_1"));
    assert!(!compiled.allows("ob_20261031_offboarding", "sqlx_1"));
    assert!(!compiled.allows("ob_20261031_offboarding", "sqlx_2"));
    assert!(!compiled.allows("sqlx_2", "head"));
    assert!(
        TransitionPolicy::parse("a\tHEAD\n").is_none(),
        "an alias or upper case parsed"
    );
}

#[test]
fn deploy_owned_requires_exact_state_nonce_sha_and_both_locks() {
    use std::os::unix::fs::PermissionsExt;
    use verdaxis_read::cli::migrate::{DeployOwnership, require_deploy_ownership};
    use verdaxis_read::cli::state::StateLock;
    use verdaxis_read::cli::{Environment, Exit};

    let directory =
        std::env::temp_dir().join(format!("verdaxis-deploy-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&directory).expect("deploy directory");
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).expect("private");
    let sha = "a".repeat(40);
    let nonce = "0123456789abcdef0123456789abcdef";
    let state = |phase: &str, env: &str, sha: &str, nonce: &str| {
        let path = directory.join("staging.state");
        std::fs::write(&path, format!("DEPLOYMENT_STATE={phase}\nENVIRONMENT={env}\nRELEASE_SHA={sha}\nDEPLOY_NONCE={nonce}\n"))
            .expect("write state");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("state mode");
    };
    let owner = DeployOwnership {
        deploy_directory: &directory,
        environment: Environment::Staging,
        release_sha: &sha,
        nonce,
    };

    // Missing lock files: refused, and the check creates none.
    state("blocked", "staging", &sha, nonce);
    assert_eq!(require_deploy_ownership(&owner), Err(Exit::Precondition));
    assert!(
        !directory.join("staging.lock").exists(),
        "the check created a lock file"
    );

    let main = StateLock::try_acquire(&directory.join("staging.lock"))
        .expect("main")
        .expect("free");
    // Only the main lock held: refused.
    {
        let restart_path = directory.join("staging.restart.lock");
        drop(
            StateLock::try_acquire(&restart_path)
                .expect("create")
                .expect("free"),
        );
        assert_eq!(require_deploy_ownership(&owner), Err(Exit::Precondition));
    }
    let restart = StateLock::try_acquire(&directory.join("staging.restart.lock"))
        .expect("restart")
        .expect("free");
    assert_eq!(
        require_deploy_ownership(&owner),
        Ok(()),
        "exact state and both locks"
    );

    let other_sha = "b".repeat(40);
    for (label, phase, env, state_sha, state_nonce) in [
        (
            "restart phase",
            "restart-authorized",
            "staging",
            sha.as_str(),
            nonce,
        ),
        (
            "other environment",
            "blocked",
            "production",
            sha.as_str(),
            nonce,
        ),
        (
            "other release",
            "blocked",
            "staging",
            other_sha.as_str(),
            nonce,
        ),
        (
            "other nonce",
            "blocked",
            "staging",
            sha.as_str(),
            "ffffffffffffffffffffffffffffffff",
        ),
    ] {
        state(phase, env, state_sha, state_nonce);
        assert_eq!(
            require_deploy_ownership(&owner),
            Err(Exit::Precondition),
            "{label}"
        );
    }
    state("blocked", "staging", &sha, nonce);
    let short = DeployOwnership {
        nonce: "abc",
        ..owner
    };
    assert_eq!(
        require_deploy_ownership(&short),
        Err(Exit::Usage),
        "a short nonce"
    );

    drop(restart);
    drop(main);
    let owner = DeployOwnership {
        deploy_directory: &directory,
        environment: Environment::Staging,
        release_sha: &sha,
        nonce,
    };
    assert_eq!(
        require_deploy_ownership(&owner),
        Err(Exit::Precondition),
        "no lock held"
    );
    std::fs::remove_dir_all(&directory).expect("clean up");
}

#[test]
fn production_literal_and_allowlist_move_together() {
    use verdaxis_read::runtime::artifact::ALLOWED_REVISIONS;
    use verdaxis_read::runtime::config::PRODUCTION_REVISIONS;

    let allowlist: Vec<String> =
        serde_json::from_str(include_str!("../../../deploy/rust/allowed-revisions.json"))
            .expect("the reviewed allowlist is a JSON list");
    assert_eq!(
        allowlist, ALLOWED_REVISIONS,
        "the binary allowlist drifted from the file"
    );
    for revision in PRODUCTION_REVISIONS {
        assert!(
            allowlist.iter().any(|allowed| allowed == revision),
            "{revision} is not allowed"
        );
    }
    // A sqlx literal is in both or in neither, and names an embedded version.
    let sqlx_production: Vec<&str> = PRODUCTION_REVISIONS
        .iter()
        .copied()
        .filter(|revision| revision.starts_with("sqlx_"))
        .collect();
    let sqlx_allowed: Vec<&str> = allowlist
        .iter()
        .map(String::as_str)
        .filter(|revision| revision.starts_with("sqlx_"))
        .collect();
    assert_eq!(sqlx_production, sqlx_allowed);
    for revision in sqlx_allowed {
        let version: i64 = revision["sqlx_".len()..].parse().expect("a sqlx version");
        assert!(
            MIGRATOR
                .iter()
                .any(|migration| migration.version == version),
            "{revision} names no embedded migration"
        );
    }
}

#[tokio::test]
#[ignore = "requires the disposable PostgreSQL of run_postgres.sh"]
async fn migrate_and_app_request_do_not_half_apply() {
    let target = &*format!("sqlx_{}", probe_version());
    let head = format!("sqlx_{}", MIGRATOR.iter().map(|m| m.version).max().unwrap());
    let two_changes = "CREATE TABLE public.migrate_probe (id integer);\n\
                       ALTER TABLE public.products ADD COLUMN migrate_probe_flag boolean;\n";
    let second = migrator_with_second_migration(two_changes).await;
    let rules = policy(&[(&head, target)]);
    // Both changes, read by the application in one statement (one snapshot).
    // Both facts are read from the catalog tables under the statement's one
    // snapshot. `to_regclass` would consult the catalog cache instead, whose
    // view can differ from the snapshot and show a torn pair on its own.
    let observe = "SELECT EXISTS (SELECT 1 FROM pg_class c \
                                  JOIN pg_namespace n ON n.oid = c.relnamespace \
                                  WHERE n.nspname = 'public' AND c.relname = 'migrate_probe'), \
                   EXISTS (SELECT 1 FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid \
                           JOIN pg_namespace n ON n.oid = c.relnamespace \
                           WHERE n.nspname = 'public' AND c.relname = 'products' \
                             AND a.attname = 'migrate_probe_flag' AND NOT a.attisdropped)";

    // 1. An application lock blocks the migration: it fails whole, with no
    //    history row and neither change.
    let database = migrated_database("blocked").await;
    let mut app = connect(&database).await;
    sqlx::raw_sql("BEGIN; SELECT count(*) FROM public.products;")
        .execute(&mut app)
        .await
        .expect("the application holds a lock on products");
    let mut migrator = as_migrator(&database).await;
    sqlx::raw_sql("SET lock_timeout = '500ms'")
        .execute(&mut migrator)
        .await
        .expect("a short lock wait");
    let blocked = run_to_target(&mut migrator, &second, &rules, &head, target, true).await;
    assert_eq!(
        blocked,
        Err(RunRefusal::Database),
        "the blocked migration must fail"
    );
    // sqlx keeps its session advisory lock after a failed run; the `migrate`
    // command is one process per run, so its exit ends that session. Here the
    // failed session is closed the same way before the retry.
    drop(migrator);
    sqlx::raw_sql("COMMIT")
        .execute(&mut app)
        .await
        .expect("release");
    let (table, column): (bool, bool) = sqlx::query_as(observe)
        .fetch_one(&mut connect(&database).await)
        .await
        .expect("observe");
    assert_eq!(
        (table, column),
        (false, false),
        "a failed migration left part of its change"
    );
    let report = status_with(&mut connect(&database).await, &second)
        .await
        .expect("status");
    assert_eq!(report.revision(), Some(head.clone()));
    assert_eq!(report.pending, vec![probe_version()]);
    assert!(report.foreign.is_empty(), "a failed run left a history row");

    // 2. Once released, a retry applies both changes, and an application that
    // reads throughout sees neither or both, never one.
    let watcher_database = database.clone();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watcher_stop = stop.clone();
    let watcher = tokio::spawn(async move {
        let mut app = connect(&watcher_database).await;
        let mut seen = std::collections::BTreeSet::new();
        while !watcher_stop.load(std::sync::atomic::Ordering::SeqCst) {
            let pair: (bool, bool) = sqlx::query_as(observe)
                .fetch_one(&mut app)
                .await
                .expect("observe");
            seen.insert(pair);
        }
        let last: (bool, bool) = sqlx::query_as(observe)
            .fetch_one(&mut app)
            .await
            .expect("observe");
        seen.insert(last);
        seen
    });
    let applied = run_to_target(
        &mut as_migrator(&database).await,
        &second,
        &rules,
        &head,
        target,
        true,
    )
    .await;
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let seen = watcher.await.expect("the application watcher");
    assert_eq!(applied, Ok(RunOutcome::Applied(vec![probe_version()])));
    for pair in &seen {
        assert!(
            pair.0 == pair.1,
            "the application saw half of the migration: {pair:?}"
        );
    }
    assert!(
        seen.contains(&(true, true)),
        "the application never saw the applied schema"
    );
    drop(app);
    drop_database(&database).await;
}

#[tokio::test]
async fn migrate_command_refuses_before_any_connection() {
    use std::collections::HashMap;
    use verdaxis_read::cli::migrate::run_with;
    use verdaxis_read::cli::{Environment, Exit, IdentityArgs, MigrateArgs, MigrationAction};

    let args = |action, apply: bool, current: Option<&str>, target: Option<&str>| MigrateArgs {
        action,
        identity: IdentityArgs {
            environment: Environment::Staging,
            release_sha: "a".repeat(40),
        },
        check: false,
        expected_current: current.map(str::to_owned),
        target: target.map(str::to_owned),
        apply,
        deploy_nonce: None,
        environment_file: None,
    };
    let never_opened = |_: Environment, _: String| async {
        panic!("a refused migrate command opened a connection")
    };
    let no_vars = HashMap::new();
    for (label, request, expected) in [
        (
            "status with --apply",
            args(MigrationAction::Status, true, None, None),
            Exit::Usage,
        ),
        (
            "run without a target",
            args(MigrationAction::Run, false, Some("sqlx_1"), None),
            Exit::Usage,
        ),
        (
            "run --apply without deploy state",
            args(MigrationAction::Run, true, Some("sqlx_1"), Some("sqlx_2")),
            Exit::Precondition,
        ),
        (
            "verify",
            args(MigrationAction::Verify, false, None, None),
            Exit::Precondition,
        ),
        (
            "status --check without a literal",
            MigrateArgs {
                check: true,
                ..args(MigrationAction::Status, false, None, None)
            },
            Exit::Usage,
        ),
        (
            "--check on run",
            MigrateArgs {
                check: true,
                ..args(MigrationAction::Run, false, Some("sqlx_1"), Some("sqlx_2"))
            },
            Exit::Usage,
        ),
    ] {
        assert_eq!(
            run_with(&request, &no_vars, never_opened).await,
            expected,
            "{label}"
        );
    }
}

/// Initialize a disposable runner database with the compiled sqlx migrations:
/// plain `MIGRATOR.run`, the same embedded migrations and checksums the
/// runtime applies. This helper accepts only numeric loopback endpoints and
/// test database names. Run with `cargo test ... --test group_phase10
/// phase10_migrate_postgres::runner_database_applies_the_baseline -- --ignored`.
#[tokio::test]
#[ignore = "run by the component runners through their migrator URL"]
async fn runner_database_applies_the_baseline() {
    let raw = std::env::var("RUST_RUNNER_MIGRATOR_DATABASE_URL")
        .expect("RUST_RUNNER_MIGRATOR_DATABASE_URL must name the runner's migrator URL");
    let url = url::Url::parse(&raw).expect("parse the runner URL");
    assert!(matches!(
        url.host_str(),
        Some("127.0.0.1" | "[::1]" | "::1")
    ));
    let database = url.path().trim_start_matches('/');
    assert!(
        database.ends_with("_test") || database.ends_with("_template"),
        "runner database must have a disposable test name"
    );
    let options = PgConnectOptions::from_str(&raw).expect("parse the runner migrator URL");
    let mut connection = PgConnection::connect_with(&options)
        .await
        .expect("connect as the runner migrator");
    let initialized: bool =
        sqlx::query_scalar("SELECT to_regclass('public._sqlx_migrations') IS NOT NULL")
            .fetch_one(&mut connection)
            .await
            .expect("inspect runner sqlx history");
    if !initialized {
        let application_objects: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace \
             WHERE n.nspname='public' AND c.relkind IN ('r','p','v','m','S','f') \
             AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid='pg_class'::regclass \
                 AND d.objid=c.oid AND d.deptype='e')",
        )
        .fetch_one(&mut connection)
        .await
        .expect("inspect empty runner schema");
        assert_eq!(
            application_objects, 0,
            "refuse to initialize a populated schema"
        );
    }
    MIGRATOR
        .run(&mut connection)
        .await
        .expect("apply the runner sqlx baseline");
    let current = status_with(&mut connection, &MIGRATOR)
        .await
        .expect("read runner sqlx status");
    assert!(current.foreign.is_empty());
    assert!(current.pending.is_empty());
    let head = format!("sqlx_{}", MIGRATOR.iter().map(|m| m.version).max().unwrap());
    assert_eq!(current.revision().as_deref(), Some(head.as_str()));
    // No Alembic history remains: the runner databases are sqlx-only.
    assert!(
        !sqlx::query_scalar::<_, bool>("SELECT to_regclass('public.alembic_version') IS NOT NULL")
            .fetch_one(&mut connection)
            .await
            .expect("inspect runner schema history"),
        "the runner database still carries an alembic_version table"
    );
}
