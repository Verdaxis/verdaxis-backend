//! The shared fixture of the Wave 3 desk PostgreSQL test files.
//!
//! Each case starts from emptied desk tables in the disposable database of
//! `run_desk_postgres.sh`, with one buyer organization (two buyers and an
//! administrator) and one supplier organization. The model refuses every
//! call, so these cases never reach a provider. A test may change
//! `state` (for example `state.desk_push`) before it builds the router.
#![allow(dead_code)]

use std::sync::Arc;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tower::ServiceExt;
use uuid::Uuid;
use verdaxis_read::{
    AppState,
    desk::{
        llm::{ChatRequest, DeskModel, ModelError, ModelFuture},
        orchestrator::DeskRuntime,
        routes::{admin_routes, user_routes},
    },
};

pub const SECRET: &str = "desk-routes-test-secret-at-least-32-characters";
pub const ISSUER: &str = "desk-routes-test";
pub const DESK: &str = "/api/desk";
pub const ADMIN: &str = "/api/auth/admin/desk";
/// The relying party and origin of the test passkeys.
pub const RP_ID: &str = "app.example.test";
pub const ORIGIN: &str = "https://app.example.test";
pub const PRODUCT: &str = "BIO_METHANOL";
pub const POINT: &str = "Singapore";
const TRUNCATE: &str = "TRUNCATE public.desk_audit_events RESTART IDENTITY; \
     TRUNCATE public.desk_controls, public.desk_proposals, public.desk_turn_attempts, \
     public.desk_events, public.desk_memory_items, public.desk_threads, \
     public.desk_mandates, public.desk_proactive_triggers, public.desk_push_subscriptions, \
     public.desk_webauthn_challenges, public.desk_webauthn_credentials, \
     public.supply_compliance_profiles, public.trader_desk_profiles, \
     public.organizations, public.users CASCADE;";

/// A model that refuses every call: these cases never run a turn.
struct RefusingModel;

impl DeskModel for RefusingModel {
    fn chat<'a>(&'a self, _request: &'a ChatRequest) -> ModelFuture<'a> {
        Box::pin(async { Err(ModelError::Transport) })
    }
}

pub fn token(user: Uuid) -> String {
    let now = Utc::now().timestamp();
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &json!({"sub": user, "type": "access", "iat": now - 1, "exp": now + 600,
            "iss": ISSUER, "aud": ISSUER}),
        &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .unwrap()
}

/// An access token that expires `seconds` from now.
pub fn token_expiring_in(user: Uuid, seconds: i64) -> String {
    let now = Utc::now().timestamp();
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &json!({"sub": user, "type": "access", "iat": now - 1, "exp": now + seconds,
            "iss": ISSUER, "aud": ISSUER}),
        &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .unwrap()
}

pub struct DeskFixture {
    pub app: PgPool,
    pub admin: PgPool,
    pub state: AppState,
    pub buyer: Uuid,
    pub other_buyer: Uuid,
    pub supplier: Uuid,
    pub administrator: Uuid,
    pub buyer_organization: Uuid,
    pub supplier_organization: Uuid,
}

impl DeskFixture {
    /// The desk with its proactive switch and the test passkey origin on.
    pub async fn new() -> Self {
        Self::with_desk(json!({
            "enabled": true,
            "proactive_enabled": true,
            "webauthn_rp_id": RP_ID,
            "webauthn_origin": ORIGIN,
        }))
        .await
    }

    /// The desk with the given `phase2.desk` settings.
    pub async fn with_desk(desk: Value) -> Self {
        let app_url = std::env::var("DESK_ROUTES_APP_DATABASE_URL").expect("disposable app URL");
        let admin_url =
            std::env::var("DESK_ROUTES_ADMIN_DATABASE_URL").expect("disposable admin URL");
        for value in [&app_url, &admin_url] {
            let url = url::Url::parse(value).unwrap();
            assert_eq!(url.host_str(), Some("127.0.0.1"));
            assert_eq!(url.path(), "/verdaxis_desk_routes_test");
        }
        let app = verdaxis_read::runtime::db::connect_contract_pool(
            app_url.parse().unwrap(),
            8,
            "UTC".into(),
        )
        .await
        .unwrap();
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&admin_url)
            .await
            .unwrap();
        sqlx::raw_sql(TRUNCATE).execute(&admin).await.unwrap();
        let buyer_organization = Uuid::new_v4();
        let supplier_organization = Uuid::new_v4();
        for (organization, name, kind) in [
            (buyer_organization, "Desk buyer", "SHIP_OPERATOR"),
            (supplier_organization, "Desk supplier", "FUEL_SUPPLIER"),
        ] {
            sqlx::query(
                "INSERT INTO public.organizations (id, name, type, verification_status, provenance, created_at) \
                 VALUES ($1, $2, $3, 'APPROVED', 'REAL', now())",
            )
            .bind(organization)
            .bind(name)
            .bind(kind)
            .execute(&admin)
            .await
            .unwrap();
        }
        let buyer = Uuid::new_v4();
        let other_buyer = Uuid::new_v4();
        let supplier = Uuid::new_v4();
        let administrator = Uuid::new_v4();
        for (user, role, organization) in [
            (buyer, "BUYER", buyer_organization),
            (other_buyer, "BUYER", buyer_organization),
            (supplier, "SUPPLIER", supplier_organization),
            (administrator, "ADMIN", buyer_organization),
        ] {
            sqlx::query(
                "INSERT INTO public.users (id, email, password_hash, role, status, email_verified, \
                 organization_id, kyc_status) VALUES ($1, $2, 'test-hash', $3, 'APPROVED', true, $4, 'PENDING')",
            )
            .bind(user)
            .bind(format!("{user}@example.test"))
            .bind(role)
            .bind(organization)
            .execute(&admin)
            .await
            .unwrap();
        }
        let config = serde_json::from_value(json!({
            "environment": "test", "release_sha": verdaxis_read::compiled_sha(),
            "migration_revision": verdaxis_read::runtime::artifact::ALLOWED_REVISIONS[0],
            "database_url": app_url, "db_session_time_zone": "UTC", "bind": "127.0.0.1:0",
            "read_admission_slots": 8, "pool_max": 9, "python_budget": 0,
            "configured_max_connections": 100,
            "phase2": {
                "jwt_secret": SECRET, "jwt_issuer": ISSUER, "jwt_audience": ISSUER,
                "frontend_url": ORIGIN, "email_from": "team@example.test",
                "resend_api_key": "test", "auth_domain_datasets": "null",
                "desk": desk
            }
        }))
        .unwrap();
        let health = verdaxis_read::runtime::db::connect_contract_pool(
            app_url.parse().unwrap(),
            1,
            "UTC".into(),
        )
        .await
        .unwrap();
        let state = AppState::new(
            config,
            verdaxis_read::runtime::db::Pools {
                read: app.clone(),
                health,
            },
            serde_json::from_str(include_str!("../../../../deploy/rust/market-policy.json"))
                .unwrap(),
        )
        .unwrap();
        Self {
            app,
            admin,
            state,
            buyer,
            other_buyer,
            supplier,
            administrator,
            buyer_organization,
            supplier_organization,
        }
    }

    /// The desk user and admin routes over the current `state`.
    pub fn router(&self) -> Router {
        let runtime = DeskRuntime {
            app: self.state.clone(),
            model: Arc::new(RefusingModel),
            voice: None,
        };
        user_routes(runtime.clone()).merge(admin_routes(runtime))
    }

    /// One JSON request as `user`; the answer's status and JSON body. A body
    /// that is not JSON comes back as `{"response_text": ...}`.
    pub async fn send(
        &self,
        method: Method,
        path: &str,
        user: Option<Uuid>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(user) = user {
            request = request.header("authorization", format!("Bearer {}", token(user)));
        }
        let body = match body {
            Some(value) => {
                request = request.header("content-type", "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        let response = self
            .router()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4 << 20).await.unwrap();
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({"response_text": String::from_utf8_lossy(&bytes)}));
        (status, value)
    }

    pub async fn count(&self, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(&self.admin)
            .await
            .unwrap()
    }

    pub async fn approve_kyc(&self, user: Uuid, organization: Uuid) {
        sqlx::query(
            "UPDATE public.users SET kyc_status = 'APPROVED', kyc_organization_id = $2 WHERE id = $1",
        )
        .bind(user)
        .bind(organization)
        .execute(&self.admin)
        .await
        .unwrap();
    }

    /// Set the global pause through the admin route.
    pub async fn pause(&self, paused: bool) {
        let body = json!({"scope": "global", "scope_id": null, "paused": paused,
            "reason": "Operator maintenance"});
        let (status, answer) = self
            .send(
                Method::PUT,
                &format!("{ADMIN}/controls"),
                Some(self.administrator),
                Some(body),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
    }
}
