//! Agent HTTP contracts with runtime sessions and migrated disposable PostgreSQL.
#![cfg(feature = "contract-tests")]

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode},
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::sync::Notify;
use tower::ServiceExt;
use tracing::instrument::WithSubscriber;
use uuid::Uuid;
use verdaxis_read::{
    AppState, MarketPolicy,
    agent::{
        audit::{self, AuditActor, AuditEvent, AuditKind},
        llm,
        routes::{RouteState, admin_routes, user_routes},
        tools::{self, CreateDraftArguments, DraftSide},
        turn::{ModelClient, ModelFuture},
        voice::{self, IssueError, IssueFuture, TokenGrant, VoiceTokenIssuer},
    },
    market::terms::digest_terms,
    order_write::market_slice_lock_key,
    routes::market_write::order_create::{CreateSettings, contract_hold_key, contract_router},
};

const SECRET: &str = "agent-routes-test-secret-at-least-32-characters";
const CONVERSATIONS: &str = "/api/agent/conversations";
const ADMIN: &str = "/api/auth/admin/agent";
const SAFE_REPLY: &str = "I can help with your market request.";
const AGENT_ISSUER: &str = "agent-routes-test";
/// The order component's contract router verifies this issuer and audience.
const ORDER_ISSUER: &str = "create-tests";
const DRAFT_PRODUCT: &str = "BIO_METHANOL";
const DRAFT_POINT: &str = "Singapore";
/// Above the 200 MT minimum lot of the product, so the order command accepts it.
const DRAFT_QUANTITY: &str = "250.5";
const DRAFT_PRICE: &str = "905.25";
const DRAFT_SOURCE_SEQ: i32 = 1;
/// A deterministic seed identity: only these may hold DEMO provenance.
const DEMO_ORGANIZATION: &str = "4da7b285-34ee-5443-9406-f96b4ed1a251";
const TRANSCRIPTION_TOKENS: &str = "/api/agent/voice/transcription-tokens";
/// The fake issuer's tokens are this text and a sequence number.
const FAKE_TOKEN_STEM: &str = "auth_tokens/voice-fixture-";
/// The audit payload of every dictation token request and token.
const DICTATION_PAYLOAD: &str = r#"{"purpose":"dictate","model":"gemini-3.5-transcribe-live"}"#;
/// Token requests of one user sent at the same time: five more than the limit.
const PARALLEL_TOKEN_REQUESTS: usize = 25;
const VOICE_SESSIONS: &str = "voice-sessions";
const VOICE_TOOL_CALLS: &str = "voice-tool-calls";
const VOICE_TURNS: &str = "voice-turns";
/// What the transcription heard in a call turn, and what the voice model said.
const VOICE_HEARD: &str = "Bid two hundred fifty tonnes of bio methanol in Singapore, spot.";
const VOICE_SAID: &str = "I saved a draft. Check the card and click Confirm.";
/// The tool calls that one voice turn can make.
const VOICE_TURN_CALLS: usize = 6;
/// The size limit of the serialized arguments of one voice tool call.
const VOICE_ARGUMENTS_LIMIT_BYTES: usize = 8_192;
/// The client's ID of one voice turn: a lowercase hyphenated UUID.
const VOICE_TURN_ID: &str = "7d0f6c1e-3b2a-4c5d-8e9f-0a1b2c3d4e5f";
/// The user text of a call turn in which nothing was heard.
const VOICE_PLACEHOLDER: &str = "(voice request)";

struct Fixture {
    app: PgPool,
    admin: PgPool,
    router: Router,
    route_state: RouteState,
    model: Arc<TestModel>,
    voice: Arc<FakeVoiceIssuer>,
    buyer: Uuid,
    other_buyer: Uuid,
    supplier: Uuid,
    administrator: Uuid,
    organization: Uuid,
}

impl Fixture {
    async fn new(options: Value, blocking: bool) -> Self {
        let app_url = std::env::var("AGENT_ROUTES_APP_DATABASE_URL").expect("disposable app URL");
        let admin_url =
            std::env::var("AGENT_ROUTES_ADMIN_DATABASE_URL").expect("disposable admin URL");
        for value in [&app_url, &admin_url] {
            let url = url::Url::parse(value).unwrap();
            assert_eq!(url.host_str(), Some("127.0.0.1"));
            assert_eq!(url.path(), "/verdaxis_agent_routes_test");
        }
        let app = verdaxis_read::runtime::db::connect_contract_pool(
            app_url.parse().unwrap(),
            6,
            "UTC".into(),
        )
        .await
        .unwrap();
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&admin_url)
            .await
            .unwrap();
        sqlx::raw_sql("TRUNCATE public.agent_audit_events RESTART IDENTITY; TRUNCATE public.agent_controls,public.agent_conversations,public.order_drafts,public.agent_messages,public.organizations,public.users CASCADE;")
            .execute(&admin).await.unwrap();
        let organization = Uuid::new_v4();
        sqlx::query("INSERT INTO public.organizations(id,name,type,verification_status,provenance,created_at) VALUES($1,'Agent route buyer','SHIP_OPERATOR','APPROVED','REAL',now())")
            .bind(organization).execute(&admin).await.unwrap();
        let buyer = Uuid::new_v4();
        let other_buyer = Uuid::new_v4();
        let supplier = Uuid::new_v4();
        let administrator = Uuid::new_v4();
        for (user, role) in [
            (buyer, "BUYER"),
            (other_buyer, "BUYER"),
            (supplier, "SUPPLIER"),
            (administrator, "ADMIN"),
        ] {
            sqlx::query("INSERT INTO public.users(id,email,password_hash,role,status,email_verified,organization_id,kyc_status) VALUES($1,$2,'test-hash',$3,'APPROVED',true,$4,'PENDING')")
                .bind(user).bind(format!("{user}@example.test")).bind(role)
                .bind(organization).execute(&admin).await.unwrap();
        }
        let mut agent = json!({
            "enabled":true, "model":llm::models::MODELS[0].id,
            "rate_limit_messages":100, "rate_limit_window_seconds":3600,
            "daily_token_budget":100000
        });
        for (key, value) in options.as_object().unwrap() {
            agent[key] = value.clone();
        }
        let config = serde_json::from_value(json!({
            "environment":"test", "release_sha":verdaxis_read::compiled_sha(),
            "migration_revision":verdaxis_read::runtime::artifact::ALLOWED_REVISIONS[0],
            "database_url":app_url, "db_session_time_zone":"UTC", "bind":"127.0.0.1:0",
            "read_admission_slots":6, "pool_max":7, "python_budget":0,
            "configured_max_connections":100,
            "phase2":{
                "jwt_secret":SECRET,"jwt_issuer":"agent-routes-test",
                "jwt_audience":"agent-routes-test","frontend_url":"https://app.example.test",
                "email_from":"team@example.test","resend_api_key":"test",
                "auth_domain_datasets":"null","agent":agent
            }
        }))
        .unwrap();
        let state = AppState::new(
            config,
            verdaxis_read::runtime::db::Pools {
                read: app.clone(),
                health: verdaxis_read::runtime::db::connect_contract_pool(
                    app_url.parse().unwrap(),
                    1,
                    "UTC".into(),
                )
                .await
                .unwrap(),
            },
            serde_json::from_str(include_str!("../../../deploy/rust/market-policy.json")).unwrap(),
        )
        .unwrap();
        let model = Arc::new(TestModel {
            calls: AtomicUsize::new(0),
            blocking,
            started: Notify::new(),
            release: Notify::new(),
            requests: Mutex::new(Vec::new()),
        });
        let voice = Arc::new(FakeVoiceIssuer::default());
        let route_state = RouteState {
            app: state.clone(),
            model_client: model.clone(),
            voice_issuer: Some(voice.clone()),
        };
        let router = user_routes(route_state.clone()).merge(admin_routes(route_state.clone()));
        Self {
            app,
            admin,
            router,
            route_state,
            model,
            voice,
            buyer,
            other_buyer,
            supplier,
            administrator,
            organization,
        }
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        user: Option<Uuid>,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        send(&self.router, method, path, user, body).await
    }

    async fn conversation(&self, user: Uuid) -> Uuid {
        let (status, _, body) = self
            .send(Method::POST, CONVERSATIONS, Some(user), Some(json!({})))
            .await;
        assert!(status.is_success(), "{status}: {body}");
        body["id"].as_str().unwrap().parse().unwrap()
    }

    async fn draft(&self, conversation: Uuid, status: &str, expired: bool) -> Uuid {
        let id = Uuid::new_v4();
        let mut tx = self.admin.begin_with("BEGIN READ WRITE").await.unwrap();
        sqlx::query("INSERT INTO public.order_drafts(id,conversation_id,user_id,side,market_product,delivery_point,availability_window,quantity_mt,limit_price_usd,terms_digest,source_text,status,expires_at) SELECT $1,id,user_id,'BID','BIO_METHANOL','Singapore','SPOT',10.50,905.25,'fixture-digest','Prepare a draft.',$3,CASE WHEN $4 THEN now() ELSE NULL END FROM public.agent_conversations WHERE id=$2")
            .bind(id).bind(conversation).bind(status).bind(expired).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        id
    }

    async fn message(&self, conversation: Uuid) -> (StatusCode, HeaderMap, Value) {
        self.send(
            Method::POST,
            &format!("{CONVERSATIONS}/{conversation}/messages"),
            Some(self.buyer),
            Some(json!({"text":"Help me review the market."})),
        )
        .await
    }

    async fn control(&self, scope: &str, scope_id: Option<Uuid>, paused: bool) -> Value {
        let (status, _, body) = self
            .send(
                Method::PUT,
                &format!("{ADMIN}/controls"),
                Some(self.administrator),
                Some(json!({"scope":scope,"scope_id":scope_id,"paused":paused,"reason":"Operator maintenance"})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn count(&self, table: &str) -> i64 {
        let sql = match table {
            "messages" => "SELECT count(*) FROM public.agent_messages",
            "controls" => "SELECT count(*) FROM public.agent_controls",
            "control_events" => {
                "SELECT count(*) FROM public.agent_audit_events WHERE kind='control_changed'"
            }
            _ => panic!("unsupported test table"),
        };
        sqlx::query_scalar(sql).fetch_one(&self.app).await.unwrap()
    }

    async fn assert_read_only(&self) {
        let mode: String = sqlx::query_scalar("SHOW default_transaction_read_only")
            .fetch_one(&self.app)
            .await
            .unwrap();
        assert_eq!(mode, "on");
    }

    /// Give the buyer the KYC state that the order command accepts or refuses.
    async fn set_buyer_kyc(&self, approved: bool) {
        let sql = if approved {
            "UPDATE public.users SET kyc_status='APPROVED',kyc_organization_id=$2 WHERE id=$1"
        } else {
            "UPDATE public.users SET kyc_status='REJECTED',kyc_organization_id=$2 WHERE id=$1"
        };
        sqlx::query(sql)
            .bind(self.buyer)
            .bind(self.organization)
            .execute(&self.admin)
            .await
            .unwrap();
    }

    /// Store a buyer draft with the digest that the draft tool computes, and
    /// the `draft_created` evidence that holds its source message.
    async fn confirmable_draft(&self, conversation: Uuid, side: &str, price: Option<&str>) -> Uuid {
        let arguments = CreateDraftArguments {
            side: if side == "ASK" {
                DraftSide::Ask
            } else {
                DraftSide::Bid
            },
            market_product: DRAFT_PRODUCT.into(),
            delivery_point: DRAFT_POINT.into(),
            availability_window: "SPOT".into(),
            quantity_mt: DRAFT_QUANTITY.into(),
            limit_price_usd: price.map(str::to_owned),
            expires_at: None,
            source_message_seq: DRAFT_SOURCE_SEQ,
        };
        let terms = arguments
            .canonical_terms(&policy(), Utc::now())
            .unwrap_or_else(|_| panic!("fixture draft terms are valid"));
        let digest = digest_terms(&terms).unwrap();
        let id = Uuid::new_v4();
        let mut tx = self.admin.begin_with("BEGIN READ WRITE").await.unwrap();
        sqlx::query(
            "INSERT INTO public.order_drafts(id,conversation_id,user_id,side,market_product,\
            delivery_point,availability_window,quantity_mt,limit_price_usd,terms_digest,source_text,\
            status) SELECT $1,id,user_id,$3,$4,$5,'SPOT',$6::numeric,$7::numeric,$8,\
            'Prepare a draft.','draft' FROM public.agent_conversations WHERE id=$2",
        )
            .bind(id).bind(conversation).bind(side).bind(DRAFT_PRODUCT).bind(DRAFT_POINT)
            .bind(DRAFT_QUANTITY).bind(price).bind(&digest)
            .execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let actor = AuditActor {
            user_id: Some(self.buyer),
            organization_id: Some(self.organization),
            conversation_id: Some(conversation),
        };
        let payload =
            json!({"draft_id":id,"terms_digest":digest,"source_message_seq":DRAFT_SOURCE_SEQ});
        let event = AuditEvent {
            kind: AuditKind::DraftCreated,
            actor,
            payload,
        };
        audit::append(&self.app, event).await.unwrap();
        id
    }

    /// One open DEMO bid makes the draft's market slice `DEMO_ONLY`.
    async fn demo_only_market(&self) {
        let organization: Uuid = DEMO_ORGANIZATION.parse().unwrap();
        sqlx::query(
            "INSERT INTO public.organizations(id,name,type,verification_status,provenance,\
            created_at) VALUES($1,'Demo liquidity','SHIP_OPERATOR','APPROVED','DEMO',now())",
        )
        .bind(organization)
        .execute(&self.admin)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO public.orderbook_orders(id,organization_id,side,quantity_mt,\
            remaining_quantity_mt,price_per_mt_usd,availability_window,status,expires_at,\
            product_id,delivery_point_id,provenance) VALUES(gen_random_uuid(),$1,'BID',300,300,\
            880,'SPOT','OPEN',now()+interval '1 day',$2,$3,'DEMO')",
        )
        .bind(organization)
        .bind(product_id())
        .bind(point_id())
        .execute(&self.admin)
        .await
        .unwrap();
    }

    async fn confirm(&self, draft: Uuid, user: Uuid) -> (StatusCode, HeaderMap, Value) {
        self.send(Method::POST, &confirm_path(draft), Some(user), None)
            .await
    }

    async fn buyer_order_count(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM public.orderbook_orders WHERE organization_id=$1")
            .bind(self.organization)
            .fetch_one(&self.app)
            .await
            .unwrap()
    }

    /// The same routes with voice off: no issuer, so the voice route is not mounted.
    fn router_without_voice(&self) -> Router {
        let state = RouteState {
            voice_issuer: None,
            ..self.route_state.clone()
        };
        user_routes(state)
    }

    async fn transcription_token(&self, user: Uuid) -> (StatusCode, HeaderMap, Value) {
        self.send(Method::POST, TRANSCRIPTION_TOKENS, Some(user), None)
            .await
    }

    /// The payloads of the `voice_token_issued` events: one for each token.
    async fn voice_events(&self) -> Vec<Value> {
        self.audit_payloads("voice_token_issued").await
    }

    /// The payloads of the `voice_token_requested` events: one for each
    /// request that passed the rate limit.
    async fn voice_requests(&self) -> Vec<Value> {
        self.audit_payloads("voice_token_requested").await
    }

    async fn audit_payloads(&self, kind: &str) -> Vec<Value> {
        sqlx::query_scalar(
            "SELECT payload FROM public.agent_audit_events WHERE kind=$1 ORDER BY id",
        )
        .bind(kind)
        .fetch_all(&self.app)
        .await
        .unwrap()
    }

    /// Sessions of other roles that wait inside an open transaction.
    async fn idle_transactions(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
            WHERE usename <> current_user AND state LIKE 'idle in transaction%'",
        )
        .fetch_one(&self.admin)
        .await
        .unwrap()
    }

    /// Advisory locks that sessions of other roles hold.
    async fn advisory_locks(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a USING (pid) \
            WHERE l.locktype = 'advisory' AND l.granted AND a.usename <> current_user",
        )
        .fetch_one(&self.admin)
        .await
        .unwrap()
    }

    /// Audit rows whose payload holds `text` anywhere.
    async fn audit_rows_containing(&self, text: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM public.agent_audit_events WHERE strpos(payload::text, $1) > 0",
        )
        .bind(text)
        .fetch_one(&self.app)
        .await
        .unwrap()
    }

    async fn confirm_events(&self) -> Vec<Value> {
        sqlx::query_scalar(
            "SELECT payload FROM public.agent_audit_events WHERE kind='draft_confirmed' ORDER BY id",
        )
        .fetch_all(&self.app)
        .await
        .unwrap()
    }

    /// The order request body that the confirm route builds from the draft's
    /// stored terms, including the stored expiry when the draft has one.
    async fn draft_order_body(&self, draft: Uuid) -> Value {
        // `to_jsonb(NULL)` is SQL NULL, so a draft without expiry gives `None`.
        let expires_at: Option<Value> =
            sqlx::query_scalar("SELECT to_jsonb(expires_at) FROM public.order_drafts WHERE id=$1")
                .bind(draft)
                .fetch_one(&self.admin)
                .await
                .unwrap();
        let mut order_body = json!({
            "side":"BID","product_id":product_id(),"delivery_point_id":point_id(),
            "quantity_mt":DRAFT_QUANTITY,"price_per_mt_usd":DRAFT_PRICE,
            "availability_window":"SPOT","is_anonymous":true
        });
        if let Some(expires_at) = expires_at {
            order_body["expires_at"] = expires_at;
        }
        order_body
    }

    /// Place an order as `user` through the public order route with the
    /// draft's key `agent-draft-<draft>`.
    async fn order_with_draft_key(&self, draft: Uuid, user: Uuid, order_body: Value) -> Value {
        let orders = contract_router(self.app.clone(), SECRET, CreateSettings::default());
        let request = Request::builder()
            .method(Method::POST)
            .uri("/api/orderbook")
            .header(
                "authorization",
                format!("Bearer {}", token_for(user, ORDER_ISSUER)),
            )
            .header("content-type", "application/json")
            .header("idempotency-key", format!("agent-draft-{draft}"))
            .body(Body::from(order_body.to_string()))
            .unwrap();
        let response = orders.oneshot(request).await.unwrap();
        let order_status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let order: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(order_status, StatusCode::CREATED, "{order}");
        assert_eq!(self.draft_status(draft).await, "draft");
        order
    }

    /// Place the draft's order through the order route with the confirm
    /// route's key, as if the confirm crashed before it marked the draft.
    async fn order_without_draft_mark(&self, draft: Uuid) -> Value {
        let order_body = self.draft_order_body(draft).await;
        self.order_with_draft_key(draft, self.buyer, order_body)
            .await
    }

    /// Give the draft an expiry four seconds from now. The order of the draft
    /// carries the same expiry, so its request hash stays the draft's.
    async fn expire_draft_soon(&self, draft: Uuid) {
        sqlx::query(
            "UPDATE public.order_drafts SET expires_at=now()+interval '4 seconds' WHERE id=$1",
        )
        .bind(draft)
        .execute(&self.admin)
        .await
        .unwrap();
    }

    /// Give the other buyer of the organization an approved KYC state.
    async fn approve_other_buyer_kyc(&self) {
        self.approve_kyc(self.other_buyer).await;
    }

    /// Give a user of the organization an approved KYC state.
    async fn approve_kyc(&self, user: Uuid) {
        sqlx::query(
            "UPDATE public.users SET kyc_status='APPROVED',kyc_organization_id=$2 WHERE id=$1",
        )
        .bind(user)
        .bind(self.organization)
        .execute(&self.admin)
        .await
        .unwrap();
    }

    /// One more buyer of the organization, with a pending KYC state.
    async fn add_buyer(&self) -> Uuid {
        let buyer = Uuid::new_v4();
        let insert = "INSERT INTO public.users(id,email,password_hash,role,status,\
            email_verified,organization_id,kyc_status) \
            VALUES($1,$2,'test-hash','BUYER','APPROVED',true,$3,'PENDING')";
        sqlx::query(insert)
            .bind(buyer)
            .bind(format!("{buyer}@example.test"))
            .bind(self.organization)
            .execute(&self.admin)
            .await
            .unwrap();
        buyer
    }

    /// Let the draft's expiry pass. The stored status stays `draft`.
    async fn expire_draft(&self, draft: Uuid) {
        sqlx::query("UPDATE public.order_drafts SET expires_at=now() WHERE id=$1")
            .bind(draft)
            .execute(&self.admin)
            .await
            .unwrap();
    }

    /// Wait up to 5 s until a request waits for an advisory lock.
    async fn wait_for_advisory_lock_waiter(&self) {
        let query = "SELECT EXISTS(SELECT 1 FROM pg_stat_activity \
            WHERE wait_event='advisory' AND datname=current_database())";
        for _ in 0..2_500 {
            let waits: bool = sqlx::query_scalar(query)
                .fetch_one(&self.app)
                .await
                .unwrap();
            if waits {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("no request waits for an advisory lock");
    }

    /// Wait up to 5 s until a request waits for a row lock.
    async fn wait_for_row_lock_waiter(&self) {
        self.wait_for_row_lock_waiters(1).await;
    }

    /// Wait up to 5 s until at least `count` requests wait for a row lock.
    async fn wait_for_row_lock_waiters(&self, count: i64) {
        for _ in 0..2_500 {
            if self.row_lock_waiters().await >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("fewer than {count} requests wait for a row lock");
    }

    async fn row_lock_waiters(&self) -> i64 {
        let query = "SELECT count(*) FROM pg_stat_activity \
            WHERE wait_event_type='Lock' AND wait_event IN ('transactionid','tuple') \
            AND datname=current_database()";
        sqlx::query_scalar(query)
            .fetch_one(&self.app)
            .await
            .unwrap()
    }

    /// True when no transaction holds the row lock of `draft`.
    async fn draft_row_is_free(&self, draft: Uuid) -> bool {
        let mut probe = self.app.begin_with("BEGIN READ WRITE").await.unwrap();
        let locked =
            sqlx::query("SELECT id FROM public.order_drafts WHERE id=$1 FOR UPDATE NOWAIT")
                .bind(draft)
                .execute(&mut *probe)
                .await;
        probe.rollback().await.unwrap();
        locked.is_ok()
    }

    async fn discard(&self, draft: Uuid, user: Uuid) -> (StatusCode, HeaderMap, Value) {
        let path = format!("/api/agent/drafts/{draft}/discard");
        self.send(Method::POST, &path, Some(user), None).await
    }

    async fn discard_event_count(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM public.agent_audit_events WHERE kind='draft_discarded'",
        )
        .fetch_one(&self.app)
        .await
        .unwrap()
    }

    async fn draft_status(&self, draft: Uuid) -> String {
        sqlx::query_scalar("SELECT status FROM public.order_drafts WHERE id=$1")
            .bind(draft)
            .fetch_one(&self.app)
            .await
            .unwrap()
    }

    async fn draft_source_text(&self, draft: Uuid) -> String {
        sqlx::query_scalar("SELECT source_text FROM public.order_drafts WHERE id=$1")
            .bind(draft)
            .fetch_one(&self.app)
            .await
            .unwrap()
    }

    async fn voice_session(
        &self,
        conversation: Uuid,
        user: Uuid,
    ) -> (StatusCode, HeaderMap, Value) {
        let path = voice_path(conversation, VOICE_SESSIONS);
        self.send(Method::POST, &path, Some(user), None).await
    }

    /// A buyer conversation with one started call: the conversation and the session ID.
    async fn started_call(&self) -> (Uuid, String) {
        let conversation = self.conversation(self.buyer).await;
        let (status, _, body) = self.voice_session(conversation, self.buyer).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let session = body["session_id"].as_str().unwrap().to_owned();
        (conversation, session)
    }

    async fn voice_tool_call(&self, call: VoiceCall<'_>) -> (StatusCode, HeaderMap, Value) {
        let path = voice_path(call.conversation, VOICE_TOOL_CALLS);
        let body = json!({
            "session_id": call.session,
            "call_id": call.call_id,
            "tool": call.tool,
            "arguments": call.arguments,
        });
        self.send(Method::POST, &path, Some(call.user), Some(body))
            .await
    }

    async fn voice_turn(
        &self,
        conversation: Uuid,
        session: &str,
        call_ids: &[&str],
    ) -> (StatusCode, HeaderMap, Value) {
        let body = json!({
            "session_id": session,
            "heard": VOICE_HEARD,
            "said": VOICE_SAID,
            "call_ids": call_ids,
        });
        self.post_voice_turn(conversation, body).await
    }

    /// A `voice-turns` post of the buyer with any body.
    async fn post_voice_turn(
        &self,
        conversation: Uuid,
        body: Value,
    ) -> (StatusCode, HeaderMap, Value) {
        let path = voice_path(conversation, VOICE_TURNS);
        self.send(Method::POST, &path, Some(self.buyer), Some(body))
            .await
    }

    /// The stored rows of one role in a conversation, replaced placeholders included.
    async fn message_rows(&self, conversation: Uuid, role: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM public.agent_messages WHERE conversation_id=$1 AND role=$2",
        )
        .bind(conversation)
        .bind(role)
        .fetch_one(&self.app)
        .await
        .unwrap()
    }

    /// The stored content of one message row.
    async fn message_content(&self, conversation: Uuid, seq: i64) -> Value {
        let seq = i32::try_from(seq).unwrap();
        sqlx::query_scalar(
            "SELECT content FROM public.agent_messages WHERE conversation_id=$1 AND seq=$2",
        )
        .bind(conversation)
        .bind(seq)
        .fetch_one(&self.app)
        .await
        .unwrap()
    }

    /// The history route's messages of a conversation.
    async fn history_messages(&self, conversation: Uuid) -> Vec<Value> {
        let path = format!("{CONVERSATIONS}/{conversation}");
        let (status, _, history) = self.send(Method::GET, &path, Some(self.buyer), None).await;
        assert_eq!(status, StatusCode::OK, "{history}");
        history["messages"].as_array().unwrap().clone()
    }

    async fn draft_rows(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM public.order_drafts")
            .fetch_one(&self.app)
            .await
            .unwrap()
    }

    /// The numbers of `tool_call_intent` and `tool_call_receipt` events.
    async fn tool_audit_pairs(&self) -> (usize, usize) {
        let intents = self.audit_payloads("tool_call_intent").await.len();
        let receipts = self.audit_payloads("tool_call_receipt").await.len();
        (intents, receipts)
    }
}

/// One voice tool call as the browser posts it.
struct VoiceCall<'a> {
    conversation: Uuid,
    user: Uuid,
    session: &'a str,
    call_id: &'a str,
    tool: &'a str,
    arguments: Value,
}

fn voice_path(conversation: Uuid, route: &str) -> String {
    format!("{CONVERSATIONS}/{conversation}/{route}")
}

/// The `create_draft` arguments of the voice declaration: no `source_message_seq`.
fn voice_draft_arguments() -> Value {
    json!({
        "side": "BID",
        "market_product": DRAFT_PRODUCT,
        "delivery_point": DRAFT_POINT,
        "availability_window": "SPOT",
        "quantity_mt": DRAFT_QUANTITY,
        "limit_price_usd": DRAFT_PRICE,
    })
}

/// A ladder call as a voice model could send it, without the source message.
fn voice_ladder_arguments() -> Value {
    json!({
        "side": "BID",
        "market_product": DRAFT_PRODUCT,
        "delivery_point": DRAFT_POINT,
        "first_window": "2028-Q1",
        "last_window": "2028-Q3",
        "first_price_usd": DRAFT_PRICE,
        "price_step_usd": "100",
        "quantity_mt": DRAFT_QUANTITY,
    })
}

fn policy() -> MarketPolicy {
    serde_json::from_str(include_str!("../../../deploy/rust/market-policy.json")).unwrap()
}

fn product_id() -> Uuid {
    let policy = policy();
    let product = policy
        .products
        .iter()
        .find(|item| item.code == DRAFT_PRODUCT);
    product.unwrap().id
}

fn point_id() -> Uuid {
    let policy = policy();
    let point = policy.points.iter().find(|item| item.name == DRAFT_POINT);
    point.unwrap().id
}

fn confirm_path(draft: Uuid) -> String {
    format!("/api/agent/drafts/{draft}/confirm")
}

struct TestModel {
    calls: AtomicUsize,
    blocking: bool,
    started: Notify,
    release: Notify,
    /// The messages of each request, as JSON text.
    requests: Mutex<Vec<String>>,
}

impl TestModel {
    fn last_request(&self) -> String {
        let requests = self.requests.lock().unwrap();
        requests.last().cloned().expect("the model was called")
    }
}

impl ModelClient for TestModel {
    fn complete<'a>(&'a self, request: &'a llm::Request, remaining: Duration) -> ModelFuture<'a> {
        Box::pin(async move {
            assert!(!remaining.is_zero());
            self.calls.fetch_add(1, Ordering::SeqCst);
            let messages = json!(request.messages).to_string();
            self.requests.lock().unwrap().push(messages);
            if self.blocking {
                self.started.notify_one();
                self.release.notified().await;
            }
            Ok(llm::Completion {
                content: json!({"reply":SAFE_REPLY,"citations":[]}).to_string(),
                receipts: vec![llm::Receipt {
                    slot: 1,
                    model: request.model.clone(),
                    request_id: Uuid::new_v4(),
                    attempt: 1,
                    latency_ms: 1,
                    status: Some(200),
                    usage: llm::Usage {
                        prompt_tokens: Some(80),
                        completion_tokens: Some(20),
                        total_tokens: Some(100),
                    },
                    cost: Some(serde_json::Number::from(0)),
                    error: None,
                    refused_check: None,
                }],
            })
        })
    }
}

/// Records the body of each grant and returns a token of the probe's shape.
/// It never calls Google. With `hold_first`, the next call waits for `release`,
/// as a slow Google answer would.
#[derive(Default)]
struct FakeVoiceIssuer {
    bodies: Mutex<Vec<Value>>,
    fail: AtomicBool,
    hold_first: AtomicBool,
    started: Notify,
    release: Notify,
}

impl FakeVoiceIssuer {
    fn bodies(&self) -> Vec<Value> {
        self.bodies.lock().unwrap().clone()
    }
}

impl VoiceTokenIssuer for FakeVoiceIssuer {
    fn issue<'a>(&'a self, grant: &'a TokenGrant) -> IssueFuture<'a> {
        Box::pin(async move {
            if self.hold_first.swap(false, Ordering::SeqCst) {
                self.started.notify_one();
                self.release.notified().await;
            }
            if self.fail.load(Ordering::SeqCst) {
                return Err(IssueError::HttpStatus);
            }
            let mut bodies = self.bodies.lock().unwrap();
            bodies.push(grant.request_body());
            Ok(format!("{FAKE_TOKEN_STEM}{}", bodies.len()))
        })
    }
}

/// Collects every log line that the code under test writes.
#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl LogCapture {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync + 'static {
        tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_writer(self.clone())
            .finish()
    }
}

impl std::io::Write for LogCapture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogCapture {
    type Writer = Self;

    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

fn token(user: Uuid) -> String {
    token_for(user, AGENT_ISSUER)
}

fn token_for(user: Uuid, issuer: &str) -> String {
    let now = Utc::now().timestamp();
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &json!({"sub":user,"type":"access","iat":now-1,"exp":now+600,
            "iss":issuer,"aud":issuer}),
        &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .unwrap()
}

async fn send(
    router: &Router,
    method: Method,
    path: &str,
    user: Option<Uuid>,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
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
    let response = router
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({"response_text":String::from_utf8_lossy(&bytes)}));
    (status, headers, value)
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn authentication_and_trader_role_are_required() {
    let f = Fixture::new(json!({}), false).await;
    for (user, expected) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(f.administrator), StatusCode::FORBIDDEN),
    ] {
        let (status, _, body) = f
            .send(Method::POST, CONVERSATIONS, user, Some(json!({})))
            .await;
        assert_eq!(status, expected, "{body}");
    }
    let conversation = f.conversation(f.buyer).await;
    let path = format!("{CONVERSATIONS}/{conversation}");
    for (user, expected) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(f.administrator), StatusCode::FORBIDDEN),
        (Some(f.supplier), StatusCode::NOT_FOUND),
    ] {
        for (method, suffix, body) in [
            (Method::GET, "", None),
            (Method::POST, "/messages", Some(json!({"text":"Hello"}))),
        ] {
            let (status, _, body) = f.send(method, &format!("{path}{suffix}"), user, body).await;
            assert_eq!(status, expected, "{body}");
        }
    }
    let (status, _, body) = f.send(Method::GET, &path, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], conversation.to_string());
    let (status, _, body) = f.message(conversation).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["reply"], SAFE_REPLY);
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 1);
    f.assert_read_only().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn other_buyers_conversations_are_not_visible_or_writable() {
    let f = Fixture::new(json!({}), false).await;
    let conversation = f.conversation(f.other_buyer).await;
    for (method, suffix, body) in [
        (Method::GET, "", None),
        (Method::POST, "/messages", Some(json!({"text":"Hello"}))),
    ] {
        let (status, _, body) = f
            .send(
                method,
                &format!("{CONVERSATIONS}/{conversation}{suffix}"),
                Some(f.buyer),
                body,
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.count("messages").await, 0);
}

async fn pause_and_resume(scope: &str) {
    let f = Fixture::new(json!({}), false).await;
    let conversation = f.conversation(f.buyer).await;
    let scope_id = match scope {
        "global" => None,
        "organization" => Some(f.organization),
        "user" => Some(f.buyer),
        _ => unreachable!(),
    };
    let id = f.draft(conversation, "draft", false).await;
    f.control(scope, scope_id, true).await;
    for (method, path) in [
        (Method::GET, CONVERSATIONS.to_owned()),
        (Method::GET, format!("/api/agent/drafts/{id}")),
        (Method::POST, format!("/api/agent/drafts/{id}/discard")),
    ] {
        assert_eq!(
            f.send(method, &path, Some(f.buyer), None).await.0,
            StatusCode::LOCKED
        );
    }
    let (status, _, body) = f.message(conversation).await;
    assert_eq!(status, StatusCode::LOCKED, "{body}");
    assert_eq!(
        body,
        json!({"detail":"The assistant is paused.","reason":"Operator maintenance"})
    );
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.count("messages").await, 0);
    f.control(scope, scope_id, false).await;
    let (status, _, body) = f.message(conversation).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["reply"], SAFE_REPLY);
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 1);
    f.assert_read_only().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn global_pause_blocks_dispatch_until_resumed() {
    pause_and_resume("global").await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn organization_pause_blocks_dispatch_until_resumed() {
    pause_and_resume("organization").await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn user_pause_blocks_dispatch_until_resumed() {
    pause_and_resume("user").await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn control_changes_are_audited_and_identical_updates_are_idempotent() {
    let f = Fixture::new(json!({}), false).await;
    let first = f.control("user", Some(f.buyer), true).await;
    let repeated = f.control("user", Some(f.buyer), true).await;
    assert_eq!(first, repeated);
    assert_eq!(f.count("controls").await, 1);
    assert_eq!(f.count("control_events").await, 1);
    f.control("user", Some(f.buyer), false).await;
    assert_eq!(f.count("controls").await, 1);
    assert_eq!(f.count("control_events").await, 2);
    let rows: Vec<(Option<Uuid>, Value)> = sqlx::query_as(
        "SELECT user_id,payload FROM public.agent_audit_events WHERE kind='control_changed' ORDER BY id",
    ).fetch_all(&f.app).await.unwrap();
    assert!(rows.iter().all(|row| row.0 == Some(f.administrator)));
    assert!(
        rows.iter()
            .all(|row| row.1.to_string().contains("Operator maintenance"))
    );
    let (status, _, body) = f
        .send(
            Method::GET,
            &format!("{ADMIN}/controls"),
            Some(f.administrator),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let controls = body["controls"].as_array().unwrap();
    assert_eq!(controls.len(), 1);
    assert_eq!(controls[0]["paused"], false);
    let report = audit::verify_chain(&f.app, None, None).await.unwrap();
    assert_eq!(report.checked, 2);
    assert_eq!(report.first_broken_id, None);
    f.assert_read_only().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn rate_limit_counts_buyer_messages_across_conversations() {
    let f = Fixture::new(json!({"rate_limit_messages":2}), false).await;
    for _ in 0..2 {
        let conversation = f.conversation(f.buyer).await;
        let (status, _, body) = f.message(conversation).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let conversation = f.conversation(f.buyer).await;
    let (status, _, body) = f.message(conversation).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(body.to_string().contains("AGENT_RATE_LIMITED"));
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 2);
    assert_eq!(f.count("messages").await, 4);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn concurrent_conversations_share_one_user_rate_limit() {
    let f = Fixture::new(json!({"rate_limit_messages":1}), false).await;
    let first = f.conversation(f.buyer).await;
    let second = f.conversation(f.buyer).await;
    let (left, right) = tokio::join!(f.message(first), f.message(second));
    let mut statuses = [left.0.as_u16(), right.0.as_u16()];
    statuses.sort_unstable();
    assert!(
        matches!(statuses, [200, 429] | [200, 503]),
        "left={} right={}",
        left.2,
        right.2
    );
    let (status, headers, _) = f.message(second).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(headers.get("retry-after").is_some());
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 1);
    assert_eq!(f.count("messages").await, 2);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn daily_budget_uses_persisted_model_receipt_usage() {
    let f = Fixture::new(json!({"daily_token_budget":100}), false).await;
    let first = f.conversation(f.buyer).await;
    assert_eq!(f.message(first).await.0, StatusCode::OK);
    let usage: Value = sqlx::query_scalar(
        "SELECT payload->'outcome'->'receipts'->0->'usage' FROM public.agent_audit_events WHERE kind='model_request_receipt'",
    ).fetch_one(&f.app).await.unwrap();
    assert_eq!(usage["prompt_tokens"], 80);
    assert_eq!(usage["completion_tokens"], 20);
    assert_eq!(usage["total_tokens"], 100);
    let second = f.conversation(f.buyer).await;
    let (status, _, body) = f.message(second).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body, json!({"detail":"Daily assistant limit reached."}));
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 1);
    assert_eq!(f.count("messages").await, 2);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn occupied_turn_capacity_returns_busy_with_retry_after() {
    let f = Fixture::new(json!({}), true).await;
    let first = f.conversation(f.buyer).await;
    let second = f.conversation(f.buyer).await;
    let router = f.router.clone();
    let buyer = f.buyer;
    let first_request = tokio::spawn(async move {
        send(
            &router,
            Method::POST,
            &format!("{CONVERSATIONS}/{first}/messages"),
            Some(buyer),
            Some(json!({"text":"Review the market."})),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(10), f.model.started.notified())
        .await
        .expect("first request reached the model");
    let (status, headers, body) = tokio::time::timeout(Duration::from_secs(15), f.message(second))
        .await
        .expect("busy response is bounded");
    f.model.release.notify_one();
    let first_response = first_request.await.unwrap();
    assert_eq!(first_response.0, StatusCode::OK, "{}", first_response.2);
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(headers["retry-after"], "5");
    assert!(body.to_string().contains("AGENT_BUSY"));
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 1);
    assert_eq!(f.count("messages").await, 2);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn history_exposes_only_safe_user_and_assistant_content() {
    let f = Fixture::new(json!({}), false).await;
    let conversation = f.conversation(f.buyer).await;
    assert_eq!(f.message(conversation).await.0, StatusCode::OK);
    for (seq, role, content) in [
        (3, "tool", json!({"raw":"private-tool-sentinel"})),
        (4, "system_note", json!({"error":"private-error-sentinel"})),
        (
            5,
            "assistant",
            json!({"reply":"A safe stored answer.","citations":[],"drafts":[],"question":{"question":"Which port?","options":[null,"", "é".repeat(81),"Singapore","Rotterdam","A","B","C","D","E"]},"assistant_seq":5,"stopped":null,"error":"private-error-sentinel","tool_result":"private-tool-sentinel"}),
        ),
    ] {
        sqlx::query("INSERT INTO public.agent_messages(id,conversation_id,seq,role,content) VALUES($1,$2,$3,$4,$5)")
            .bind(Uuid::new_v4()).bind(conversation).bind(seq).bind(role).bind(content)
            .execute(&f.admin).await.unwrap();
    }
    let (status, _, body) = f
        .send(
            Method::GET,
            &format!("{CONVERSATIONS}/{conversation}"),
            Some(f.buyer),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(
        messages[2]["content"]["question"],
        json!({"question":"Which port?","options":["Singapore","Rotterdam","A","B","C","D"]})
    );
    assert_eq!(
        messages
            .iter()
            .map(|row| row["seq"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [1, 2, 5]
    );
    assert!(
        messages
            .iter()
            .all(|row| matches!(row["role"].as_str(), Some("user" | "assistant")))
    );
    let text = body.to_string();
    assert!(text.contains(SAFE_REPLY));
    assert!(text.contains("A safe stored answer."));
    assert!(!text.contains("private-tool-sentinel"));
    assert!(!text.contains("private-error-sentinel"));
    let (status, _, body) = f
        .send(
            Method::GET,
            &format!("{CONVERSATIONS}/{conversation}?limit=1&before_seq=5"),
            Some(f.buyer),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    assert_eq!(body["messages"][0]["seq"], 2);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn admin_audit_filters_and_verification_require_admin_role() {
    let f = Fixture::new(json!({}), false).await;
    for user in [f.buyer, f.other_buyer] {
        audit::append(&f.app, AuditEvent {
            kind: AuditKind::ControlChanged,
            actor: AuditActor { user_id:Some(user), organization_id:Some(f.organization), conversation_id:None },
            payload:json!({"scope":"user","scope_id":user,"paused":true,"reason":"Test maintenance"}),
        }).await.unwrap();
    }
    for path in ["/audit", "/audit/verify", "/controls"] {
        let (status, _, body) = f
            .send(Method::GET, &format!("{ADMIN}{path}"), Some(f.buyer), None)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    let (status, _, body) = f
        .send(
            Method::PUT,
            &format!("{ADMIN}/controls"),
            Some(f.buyer),
            Some(json!({"scope":"global","paused":true,"reason":"Test maintenance"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(f.count("controls").await, 0);
    let mut url = url::Url::parse("https://example.test").unwrap();
    url.set_path(&format!("{ADMIN}/audit"));
    url.query_pairs_mut()
        .append_pair("user_id", &f.buyer.to_string())
        .append_pair(
            "from",
            &(Utc::now() - ChronoDuration::minutes(1)).to_rfc3339(),
        )
        .append_pair(
            "to",
            &(Utc::now() + ChronoDuration::minutes(1)).to_rfc3339(),
        );
    let path = format!("{}?{}", url.path(), url.query().unwrap());
    let (status, _, body) = f
        .send(Method::GET, &path, Some(f.administrator), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let events = body["events"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["user_id"], f.buyer.to_string());
    url.query_pairs_mut().clear().append_pair(
        "from",
        &(Utc::now() + ChronoDuration::minutes(1)).to_rfc3339(),
    );
    let path = format!("{}?{}", url.path(), url.query().unwrap());
    let (status, _, body) = f
        .send(Method::GET, &path, Some(f.administrator), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["events"].as_array().unwrap().is_empty());
    url.query_pairs_mut().clear().append_pair(
        "to",
        &(Utc::now() - ChronoDuration::minutes(1)).to_rfc3339(),
    );
    let path = format!("{}?{}", url.path(), url.query().unwrap());
    let (status, _, body) = f
        .send(Method::GET, &path, Some(f.administrator), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["events"].as_array().unwrap().is_empty());
    let (status, _, body) = f
        .send(
            Method::GET,
            &format!("{ADMIN}/audit/verify"),
            Some(f.administrator),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["checked"], 2);
    assert_eq!(body["valid"], true);
    assert!(body["first_broken_id"].is_null());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn unknown_empty_and_excessive_bodies_are_rejected_before_dispatch() {
    let f = Fixture::new(json!({}), false).await;
    let conversation = f.conversation(f.buyer).await;
    let path = format!("{CONVERSATIONS}/{conversation}/messages");
    for body in [
        json!({"text":"Hello","extra":true}),
        json!({}),
        json!({"text":""}),
        json!({"text":"   "}),
        json!({"text":"x".repeat(4001)}),
        json!({"text":"Hello","untrusted":vec![json!({"label":"attachment","text":"data"});4]}),
        json!({"text":"Hello","untrusted":[{"label":"x".repeat(61),"text":"data"}]}),
        json!({"text":"Hello","untrusted":[{"label":"attachment","text":"x".repeat(20001)}]}),
        json!({"text":"Hello","untrusted":[{"label":"attachment","text":"data","extra":true}]}),
    ] {
        let (status, _, response) = f.send(Method::POST, &path, Some(f.buyer), Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{response}");
    }
    let (status, _, body) = f
        .send(
            Method::POST,
            CONVERSATIONS,
            Some(f.buyer),
            Some(json!({"extra":true})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    for body in [
        json!({"scope":"global","paused":true,"reason":"","extra":true}),
        json!({"scope":"global","paused":true,"reason":"   "}),
        json!({"scope":"global","paused":true,"reason":"x".repeat(201)}),
    ] {
        let (status, _, response) = f
            .send(
                Method::PUT,
                &format!("{ADMIN}/controls"),
                Some(f.administrator),
                Some(body),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{response}");
    }
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.count("messages").await, 0);
    assert_eq!(f.count("controls").await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn conversation_list_is_owned_ordered_and_bounded() {
    let f = Fixture::new(json!({}), false).await;
    f.conversation(f.other_buyer).await;
    let mut expected = Vec::new();
    for _ in 0..21 {
        expected.push(f.conversation(f.buyer).await.to_string());
    }
    expected.reverse();
    for (query, count) in [("", 20), ("?limit=1", 1), ("?limit=50", 21)] {
        let (status, _, v) = f
            .send(
                Method::GET,
                &format!("{CONVERSATIONS}{query}"),
                Some(f.buyer),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let rows = v["conversations"].as_array().unwrap();
        assert_eq!(rows.len(), count);
        for (row, id) in rows.iter().zip(&expected) {
            assert_eq!(row["id"].as_str(), Some(id.as_str()));
            assert_eq!(row.as_object().unwrap().len(), 4);
            for key in ["status", "created_at", "updated_at"] {
                assert!(row[key].is_string());
            }
        }
    }
    for limit in [0, 51] {
        assert_eq!(
            f.send(
                Method::GET,
                &format!("{CONVERSATIONS}?limit={limit}"),
                Some(f.buyer),
                None
            )
            .await
            .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn draft_read_and_discard_enforce_scope_and_audit_once() {
    let f = Fixture::new(json!({}), false).await;
    let conv = f.conversation(f.buyer).await;
    let id = f.draft(conv, "draft", false).await;
    let path = format!("/api/agent/drafts/{id}");
    let discard = format!("{path}/discard");
    for (method, url) in [
        (Method::GET, CONVERSATIONS),
        (Method::GET, &path),
        (Method::POST, &discard),
    ] {
        let (status, _, error) = f
            .send(method.clone(), url, Some(f.administrator), None)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(error["detail"]["code"], "TRADER_REQUIRED");
        if url == CONVERSATIONS {
            continue;
        }
        for outsider in [f.other_buyer, f.supplier] {
            assert_eq!(
                f.send(method.clone(), url, Some(outsider), None).await.0,
                StatusCode::NOT_FOUND
            );
        }
    }
    let (status, _, before) = f.send(Method::GET, &path, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(before.as_object().unwrap().len(), 15);
    assert!(before["order_id"].is_null());
    assert_eq!(before["quantity_mt"], "10.50");
    assert_eq!(before["limit_price_usd"], "905.25");
    let (a, b) = tokio::join!(
        f.send(Method::POST, &discard, Some(f.buyer), None),
        f.send(Method::POST, &discard, Some(f.buyer), None)
    );
    assert_eq!((a.0, b.0), (StatusCode::OK, StatusCode::OK));
    assert_eq!(a.2, b.2);
    assert_eq!(a.2["status"], "rejected");
    let events: Vec<Value> = sqlx::query_scalar(
        "SELECT payload FROM public.agent_audit_events WHERE kind='draft_discarded'",
    )
    .fetch_all(&f.app)
    .await
    .unwrap();
    assert_eq!(
        events,
        [json!({"draft_id":id,"terms_digest":"fixture-digest"})]
    );
    assert_eq!(
        audit::verify_chain(&f.app, None, None)
            .await
            .unwrap()
            .first_broken_id,
        None
    );
    f.assert_read_only().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn expired_and_confirmed_drafts_cannot_be_discarded() {
    let f = Fixture::new(json!({}), false).await;
    let conv = f.conversation(f.buyer).await;
    for (stored, expired, shown) in [
        ("draft", true, "expired"),
        ("confirmed", false, "confirmed"),
    ] {
        let id = f.draft(conv, stored, expired).await;
        let path = format!("/api/agent/drafts/{id}");
        let (status, _, draft) = f.send(Method::GET, &path, Some(f.buyer), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(draft["status"], shown);
        let (status, _, v) = f
            .send(
                Method::POST,
                &format!("{path}/discard"),
                Some(f.buyer),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(v["detail"]["code"], "DRAFT_NOT_OPEN");
        let history = f
            .send(
                Method::GET,
                &format!("{CONVERSATIONS}/{conv}"),
                Some(f.buyer),
                None,
            )
            .await
            .2;
        assert_eq!(history["drafts"][0]["status"], shown);
    }
}

fn same_order_ids(bodies: &[&Value]) -> bool {
    let first = &bodies[0]["order"]["id"];
    first.is_string() && bodies.iter().all(|body| &body["order"]["id"] == first)
}

async fn draft_digest(pool: &PgPool, draft: Uuid) -> String {
    sqlx::query_scalar("SELECT terms_digest FROM public.order_drafts WHERE id=$1")
        .bind(draft)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn confirm_places_one_order_with_the_draft_terms() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let (status, _, body) = f.confirm(draft, f.buyer).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let order_id = body["order"]["id"].as_str().unwrap().to_owned();
    assert_eq!(body["order"]["status"], "OPEN");
    assert_eq!(body["draft"]["status"], "confirmed");
    assert_eq!(body["draft"]["order_id"], order_id);
    let order: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object('side',side,'product_id',product_id,\
        'delivery_point_id',delivery_point_id,'availability_window',availability_window,\
        'quantity_mt',quantity_mt::text,'price_per_mt_usd',price_per_mt_usd::text,\
        'owner_user_id',owner_user_id) FROM public.orderbook_orders WHERE id=$1",
    )
    .bind(order_id.parse::<Uuid>().unwrap())
    .fetch_one(&f.app)
    .await
    .unwrap();
    let expected = json!({
        "side":"BID","product_id":product_id(),"delivery_point_id":point_id(),
        "availability_window":"SPOT","quantity_mt":DRAFT_QUANTITY,
        "price_per_mt_usd":DRAFT_PRICE,"owner_user_id":f.buyer
    });
    assert_eq!(order, expected);
    assert_eq!(f.buyer_order_count().await, 1);
    let read_path = format!("/api/agent/drafts/{draft}");
    let (status, _, read) = f.send(Method::GET, &read_path, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["status"], "confirmed");
    assert_eq!(read["order_id"], order_id);
    let history_path = format!("{CONVERSATIONS}/{conversation}");
    let (status, _, history) = f
        .send(Method::GET, &history_path, Some(f.buyer), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{history}");
    assert_eq!(history["drafts"][0]["order_id"], order_id);
    let digest = draft_digest(&f.app, draft).await;
    assert_eq!(
        f.confirm_events().await,
        [json!({"draft_id":draft,"terms_digest":digest,"order_id":order_id,"replayed":false})]
    );
    let report = audit::verify_chain(&f.app, None, None).await.unwrap();
    assert_eq!(report.first_broken_id, None);
    f.assert_read_only().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn confirm_twice_and_concurrently_gives_one_order() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let (first, second) = tokio::join!(f.confirm(draft, f.buyer), f.confirm(draft, f.buyer));
    assert_eq!(first.0, StatusCode::OK, "{}", first.2);
    assert_eq!(second.0, StatusCode::OK, "{}", second.2);
    let later = f.confirm(draft, f.buyer).await;
    assert_eq!(later.0, StatusCode::OK, "{}", later.2);
    assert!(same_order_ids(&[&first.2, &second.2, &later.2]));
    assert_eq!(later.2["draft"]["status"], "confirmed");
    assert_eq!(f.buyer_order_count().await, 1);
    assert_eq!(f.confirm_events().await.len(), 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn confirm_after_order_without_draft_mark_replays() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let order = f.order_without_draft_mark(draft).await;
    let (status, _, body) = f.confirm(draft, f.buyer).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["order"]["id"], order["id"]);
    assert_eq!(body["draft"]["status"], "confirmed");
    assert_eq!(f.draft_status(draft).await, "confirmed");
    assert_eq!(f.buyer_order_count().await, 1);
    let digest = draft_digest(&f.app, draft).await;
    assert_eq!(
        f.confirm_events().await,
        [json!({"draft_id":draft,"terms_digest":digest,"order_id":order["id"],"replayed":true})]
    );
}

/// The confirm marks the draft with its existing order and appends one event.
async fn assert_marked_with_order(f: &Fixture, draft: Uuid, order: &Value, body: &Value) {
    assert_eq!(body["order"]["id"], order["id"]);
    assert_eq!(body["draft"]["status"], "confirmed");
    assert_eq!(body["draft"]["order_id"], order["id"]);
    assert_eq!(f.draft_status(draft).await, "confirmed");
    assert_eq!(f.buyer_order_count().await, 1);
    let digest = draft_digest(&f.app, draft).await;
    assert_eq!(
        f.confirm_events().await,
        [json!({"draft_id":draft,"terms_digest":digest,"order_id":order["id"],"replayed":true})]
    );
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn confirm_marks_an_expired_draft_whose_order_exists() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    // The expiry is one of the draft's terms, so the order carries it, and
    // the draft expires after its order was placed.
    f.expire_draft_soon(draft).await;
    let order = f.order_without_draft_mark(draft).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let read_path = format!("/api/agent/drafts/{draft}");
    let (_, _, read) = f.send(Method::GET, &read_path, Some(f.buyer), None).await;
    assert_eq!(read["status"], "expired", "{read}");
    let (status, _, body) = f.confirm(draft, f.buyer).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_marked_with_order(&f, draft, &order, &body).await;
}

/// The confirm refuses an order under the draft's key that is not the
/// draft's order. The draft stays open and no evidence is written.
async fn assert_order_mismatch(f: &Fixture, draft: Uuid) {
    let (status, _, body) = f.confirm(draft, f.buyer).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "DRAFT_ORDER_MISMATCH");
    assert_eq!(
        body["detail"]["message"],
        "An order with this draft's key exists but does not have the draft's terms."
    );
    assert_eq!(f.draft_status(draft).await, "draft");
    assert_eq!(f.buyer_order_count().await, 1);
    assert!(f.confirm_events().await.is_empty());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn confirm_refuses_an_order_with_other_terms_under_the_draft_key() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let mut other_terms = f.draft_order_body(draft).await;
    other_terms["price_per_mt_usd"] = json!("915.75");
    other_terms["quantity_mt"] = json!("300");
    f.order_with_draft_key(draft, f.buyer, other_terms).await;
    assert_order_mismatch(&f, draft).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn confirm_refuses_an_order_of_another_buyer_under_the_draft_key() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    f.approve_other_buyer_kyc().await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    // The same terms, but another member of the organization owns the order.
    let same_terms = f.draft_order_body(draft).await;
    f.order_with_draft_key(draft, f.other_buyer, same_terms)
        .await;
    // The order of another member is not the draft's order.
    let draft_path = format!("/api/agent/drafts/{draft}");
    let (status, _, body) = f.send(Method::GET, &draft_path, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["order_id"].is_null(), "{body}");
    assert_order_mismatch(&f, draft).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn discard_of_a_draft_whose_order_exists_is_refused_and_confirm_marks_it() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    // A confirm placed the order and stopped before it marked the draft.
    let order = f.order_without_draft_mark(draft).await;
    // The order is live, so the draft must not read as discarded.
    let (status, _, body) = f.discard(draft, f.buyer).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "DRAFT_HAS_ORDER");
    assert_eq!(f.draft_status(draft).await, "draft");
    assert_eq!(f.discard_event_count().await, 0);
    let (status, _, body) = f.confirm(draft, f.buyer).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_marked_with_order(&f, draft, &order, &body).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn discard_waits_for_a_confirm_that_is_placing_the_order() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    // The confirm has checked the draft and waits in the order command.
    let slice_key = market_slice_lock_key(product_id(), Some(point_id()), "SPOT");
    let mut blocker = f.admin.begin().await.unwrap();
    contract_hold_key(&mut blocker, slice_key).await;
    let discard_path = format!("/api/agent/drafts/{draft}/discard");
    let discard_during_confirm = async {
        f.wait_for_advisory_lock_waiter().await;
        let discard = f.send(Method::POST, &discard_path, Some(f.buyer), None);
        let release = async {
            // Less than the order command's lock timeout of 500 ms.
            tokio::time::sleep(Duration::from_millis(150)).await;
            blocker.commit().await.unwrap();
        };
        tokio::join!(discard, release).0
    };
    let (confirmed, discarded) = tokio::join!(f.confirm(draft, f.buyer), discard_during_confirm);
    assert_eq!(confirmed.0, StatusCode::OK, "{}", confirmed.2);
    assert_eq!(discarded.0, StatusCode::CONFLICT, "{}", discarded.2);
    assert_eq!(discarded.2["detail"]["code"], "DRAFT_NOT_OPEN");
    assert_eq!(f.draft_status(draft).await, "confirmed");
    assert_eq!(f.buyer_order_count().await, 1);
    assert_eq!(f.confirm_events().await.len(), 1);
    let discard_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public.agent_audit_events WHERE kind='draft_discarded'",
    )
    .fetch_one(&f.app)
    .await
    .unwrap();
    assert_eq!(discard_events, 0);
}

/// Lock the draft row as a running confirm does, on the admin connection.
async fn hold_draft_row(blocker: &mut sqlx::PgConnection, draft: Uuid) {
    sqlx::query("SELECT id FROM public.order_drafts WHERE id=$1 FOR UPDATE")
        .bind(draft)
        .execute(blocker)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn discard_waits_for_the_draft_row_lock_and_then_sees_confirmed() {
    let f = Fixture::new(json!({}), false).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    // The blocker plays a confirm that holds the row lock and then commits.
    let mut blocker = f.admin.begin().await.unwrap();
    hold_draft_row(&mut blocker, draft).await;
    let confirm_commits = async {
        f.wait_for_row_lock_waiter().await;
        sqlx::query("UPDATE public.order_drafts SET status='confirmed' WHERE id=$1")
            .bind(draft)
            .execute(&mut *blocker)
            .await
            .unwrap();
        blocker.commit().await.unwrap();
    };
    let (discarded, ()) = tokio::join!(f.discard(draft, f.buyer), confirm_commits);
    assert_eq!(discarded.0, StatusCode::CONFLICT, "{}", discarded.2);
    assert_eq!(discarded.2["detail"]["code"], "DRAFT_NOT_OPEN");
    assert_eq!(f.draft_status(draft).await, "confirmed");
    assert_eq!(f.discard_event_count().await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn confirm_after_a_committed_discard_places_no_order() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let (status, _, body) = f.discard(draft, f.buyer).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, body) = f.confirm(draft, f.buyer).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "DRAFT_NOT_OPEN");
    assert_eq!(f.draft_status(draft).await, "rejected");
    assert_eq!(f.buyer_order_count().await, 0);
    assert!(f.confirm_events().await.is_empty());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn confirm_of_another_buyers_draft_does_not_delay_the_owner() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    // The other buyer's request stops at its own account lock, before the
    // ownership check. It must hold nothing that the owner's confirm needs.
    let mut blocker = f.admin.begin().await.unwrap();
    sqlx::query("SELECT id FROM public.users WHERE id=$1 FOR UPDATE")
        .bind(f.other_buyer)
        .execute(&mut *blocker)
        .await
        .unwrap();
    let owner_during_other = async {
        f.wait_for_row_lock_waiter().await;
        let owner = f.confirm(draft, f.buyer);
        let owner = tokio::time::timeout(Duration::from_secs(2), owner).await;
        blocker.commit().await.unwrap();
        owner.expect("the other buyer's request delays the owner's confirm")
    };
    let (other, owner) = tokio::join!(f.confirm(draft, f.other_buyer), owner_during_other);
    assert_eq!(owner.0, StatusCode::OK, "{}", owner.2);
    assert_eq!(other.0, StatusCode::NOT_FOUND, "{}", other.2);
    assert_eq!(other.2["detail"]["code"], "DRAFT_NOT_FOUND");
    assert_eq!(f.buyer_order_count().await, 1);
}

/// A request that cannot get the draft row lock in time gets 503 `DRAFT_BUSY`.
fn assert_draft_busy(response: (StatusCode, HeaderMap, Value)) {
    let (status, _, body) = response;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["detail"]["code"], "DRAFT_BUSY");
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn a_held_draft_row_gives_draft_busy_to_the_owner_only() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let mut blocker = f.admin.begin().await.unwrap();
    hold_draft_row(&mut blocker, draft).await;
    // The ownership filter is in the locking query, so another buyer gets
    // 404 at once and never waits for the row lock.
    let started = std::time::Instant::now();
    let (status, _, body) = f.confirm(draft, f.other_buyer).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, _, body) = f.discard(draft, f.other_buyer).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_draft_busy(f.confirm(draft, f.buyer).await);
    assert_draft_busy(f.discard(draft, f.buyer).await);
    blocker.commit().await.unwrap();
    assert_eq!(f.draft_status(draft).await, "draft");
    assert_eq!(f.buyer_order_count().await, 0);
    assert!(f.confirm_events().await.is_empty());
    assert_eq!(f.discard_event_count().await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn confirm_of_a_held_draft_gives_draft_busy_within_the_lock_timeout() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let mut blocker = f.admin.begin().await.unwrap();
    hold_draft_row(&mut blocker, draft).await;
    let started = std::time::Instant::now();
    assert_draft_busy(f.confirm(draft, f.buyer).await);
    let waited = started.elapsed();
    // The route's draft lock timeout is 3 s. The upper margin is for a slow runner.
    assert!(waited >= Duration::from_secs(2), "{waited:?}");
    assert!(waited < Duration::from_secs(6), "{waited:?}");
    blocker.commit().await.unwrap();
    assert_eq!(f.draft_status(draft).await, "draft");
    assert_eq!(f.buyer_order_count().await, 0);
    assert!(f.confirm_events().await.is_empty());
}

/// The fixture has 6 read admission permits, so (6 - 1) / 2 = 2 confirm slots.
const CONFIRM_SLOTS: i64 = 2;
/// The fixture's read pool has one connection for each read admission permit.
const READ_POOL_CONNECTIONS: usize = 6;

/// Hold all read pool connections but one, without read admission permits,
/// as long agent turns do. The confirm's steps before the row lock use one
/// connection at a time, so they still run.
async fn hold_all_pool_connections_but_one(
    pool: &PgPool,
) -> Vec<sqlx::pool::PoolConnection<sqlx::Postgres>> {
    let mut held = Vec::new();
    for _ in 1..READ_POOL_CONNECTIONS {
        held.push(pool.acquire().await.unwrap());
    }
    held
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn confirm_without_free_pool_connections_gives_busy_at_once_and_takes_no_row_lock() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let held = hold_all_pool_connections_but_one(&f.app).await;
    // The read permits are free, but the confirm needs two connections: one
    // for its locked transaction and one for the order command.
    let started = std::time::Instant::now();
    let (status, _, body) = f.confirm(draft, f.buyer).await;
    let elapsed = started.elapsed();
    drop(held);
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["detail"]["code"], "DRAFT_ACTIONS_BUSY");
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    assert_eq!(f.draft_status(draft).await, "draft");
    assert_eq!(f.buyer_order_count().await, 0);
    let (status, _, body) = f.confirm(draft, f.buyer).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(f.buyer_order_count().await, 1);
}

/// Hold all read pool connections but the two that a confirm reserves.
async fn hold_all_pool_connections_but_two(
    pool: &PgPool,
) -> Vec<sqlx::pool::PoolConnection<sqlx::Postgres>> {
    let mut held = hold_all_pool_connections_but_one(pool).await;
    held.pop();
    held
}

/// A row security probe on the order rows, as the order-command lock tests
/// use (`transaction::install_acquisition_abort`). The table is empty, so the
/// first probe call is the order insert's row check, which fails with a
/// serialization failure, so the order command tries again. The second call
/// is the insert of that next attempt. Sequences keep the backend of each
/// call, because a failed transaction keeps no row.
const ORDER_RETRY_PROBE: &str = "\
    DROP POLICY IF EXISTS agent_retry_probe ON public.orderbook_orders;
    DROP FUNCTION IF EXISTS public.agent_retry_probe();
    DROP SEQUENCE IF EXISTS public.agent_retry_probe_calls;
    DROP SEQUENCE IF EXISTS public.agent_retry_probe_first_backend;
    DROP SEQUENCE IF EXISTS public.agent_retry_probe_second_backend;
    CREATE SEQUENCE public.agent_retry_probe_calls;
    CREATE SEQUENCE public.agent_retry_probe_first_backend;
    CREATE SEQUENCE public.agent_retry_probe_second_backend;
    CREATE FUNCTION public.agent_retry_probe() RETURNS boolean LANGUAGE plpgsql VOLATILE
    SECURITY DEFINER SET search_path = pg_catalog, public AS $$
    DECLARE
        call_number bigint := nextval('public.agent_retry_probe_calls');
    BEGIN
        IF call_number = 1 THEN
            PERFORM setval('public.agent_retry_probe_first_backend', pg_backend_pid());
            RAISE EXCEPTION 'agent retry probe' USING ERRCODE = '40001';
        END IF;
        IF call_number = 2 THEN
            PERFORM setval('public.agent_retry_probe_second_backend', pg_backend_pid());
        END IF;
        RETURN true;
    END $$;
    ALTER TABLE public.orderbook_orders ENABLE ROW LEVEL SECURITY;
    CREATE POLICY agent_retry_probe ON public.orderbook_orders USING (public.agent_retry_probe());";

const REMOVE_ORDER_RETRY_PROBE: &str = "\
    DROP POLICY agent_retry_probe ON public.orderbook_orders;
    ALTER TABLE public.orderbook_orders DISABLE ROW LEVEL SECURITY;
    DROP FUNCTION public.agent_retry_probe();
    DROP SEQUENCE public.agent_retry_probe_calls;
    DROP SEQUENCE public.agent_retry_probe_first_backend;
    DROP SEQUENCE public.agent_retry_probe_second_backend;";

/// The probe's call count and the backends of its first and second calls.
async fn order_retry_probe_result(admin: &PgPool) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT c.last_value, f.last_value, s.last_value \
         FROM public.agent_retry_probe_calls c, public.agent_retry_probe_first_backend f, \
         public.agent_retry_probe_second_backend s",
    )
    .fetch_one(admin)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn confirm_retries_its_order_on_the_reserved_connection_without_a_free_one() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    sqlx::raw_sql(ORDER_RETRY_PROBE)
        .execute(&f.admin)
        .await
        .unwrap();
    // The confirm reserves the last two connections. No other is free when
    // the order command's first attempt fails.
    let held = hold_all_pool_connections_but_two(&f.app).await;
    let (status, _, body) = f.confirm(draft, f.buyer).await;
    let (calls, first_backend, second_backend) = order_retry_probe_result(&f.admin).await;
    drop(held);
    sqlx::raw_sql(REMOVE_ORDER_RETRY_PROBE)
        .execute(&f.admin)
        .await
        .unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(calls >= 2, "{calls}");
    // The second attempt ran on the connection of the first attempt.
    assert_eq!(first_backend, second_backend);
    assert_eq!(f.draft_status(draft).await, "confirmed");
    assert_eq!(f.buyer_order_count().await, 1);
    assert_eq!(f.confirm_events().await.len(), 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn paused_user_gets_the_stored_result_of_a_confirmed_draft_and_423_for_an_open_one() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let confirmed = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let open = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let (status, _, first) = f.confirm(confirmed, f.buyer).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    f.control("user", Some(f.buyer), true).await;
    let (status, _, again) = f.confirm(confirmed, f.buyer).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert!(same_order_ids(&[&first, &again]));
    assert_eq!(again["draft"]["status"], "confirmed");
    let (status, _, body) = f.confirm(open, f.buyer).await;
    assert_eq!(status, StatusCode::LOCKED, "{body}");
    assert_eq!(f.draft_status(open).await, "draft");
    assert_eq!(f.buyer_order_count().await, 1);
    assert_eq!(f.confirm_events().await.len(), 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn full_confirm_slots_give_busy_at_once_and_take_no_row_lock() {
    let logs = LogCapture::default();
    full_confirm_slots_test(&logs)
        .with_subscriber(logs.subscriber())
        .await;
}

/// One user holds at most one slot, so two buyers fill the slots: the buyer
/// with a double click (one confirm at the row lock, one waiting for the
/// buyer's turn) and the other buyer. A third buyer gets `DRAFT_ACTIONS_BUSY`.
async fn full_confirm_slots_test(logs: &LogCapture) {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    f.approve_other_buyer_kyc().await;
    let conversation = f.conversation(f.buyer).await;
    let held = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let other_conversation = f.conversation(f.other_buyer).await;
    let other_held = f
        .confirmable_draft(other_conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let third_buyer = f.add_buyer().await;
    let third_conversation = f.conversation(third_buyer).await;
    let free = f
        .confirmable_draft(third_conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let mut blocker = f.admin.begin().await.unwrap();
    hold_draft_row(&mut blocker, held).await;
    hold_draft_row(&mut blocker, other_held).await;
    let refused_while_full = async {
        f.wait_for_row_lock_waiters(CONFIRM_SLOTS).await;
        wait_for_log(logs, WAITS_FOR_TURN).await;
        let started = std::time::Instant::now();
        let refused = f.confirm(free, third_buyer).await;
        let elapsed = started.elapsed();
        let waiters = f.row_lock_waiters().await;
        let free_row = f.draft_row_is_free(free).await;
        blocker.commit().await.unwrap();
        (refused, elapsed, waiters, free_row)
    };
    let (first, second, other, (refused, elapsed, waiters, free_row)) = tokio::join!(
        f.confirm(held, f.buyer),
        f.confirm(held, f.buyer),
        f.confirm(other_held, f.other_buyer),
        refused_while_full
    );
    let (status, _, body) = refused;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["detail"]["code"], "DRAFT_ACTIONS_BUSY");
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    // The buyer's second confirm waits for the turn, not at the row lock.
    assert_eq!(waiters, CONFIRM_SLOTS);
    assert!(free_row);
    assert_eq!(first.0, StatusCode::OK, "{}", first.2);
    assert_eq!(second.0, StatusCode::OK, "{}", second.2);
    assert!(same_order_ids(&[&first.2, &second.2]));
    assert_eq!(other.0, StatusCode::OK, "{}", other.2);
    assert_eq!(f.draft_status(free).await, "draft");
    assert_eq!(f.buyer_order_count().await, 2);
    assert_eq!(f.confirm_events().await.len(), 2);
}

/// The debug log line of a draft action that waits for its user's earlier one.
const WAITS_FOR_TURN: &str = "a draft action waits for the user's earlier draft action";

/// Wait up to 5 s until the code under test has logged `line`.
async fn wait_for_log(logs: &LogCapture, line: &str) {
    for _ in 0..2_500 {
        if logs.text().contains(line) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("no log line: {line}");
}

/// A user with two draft requests in flight gets 429 at once.
fn assert_too_many_draft_requests(response: (StatusCode, HeaderMap, Value)) {
    let (status, _, body) = response;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["detail"]["code"], "DRAFT_TOO_MANY_REQUESTS");
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn a_third_draft_request_of_one_user_gets_429_and_other_users_go_on() {
    let logs = LogCapture::default();
    third_draft_request_test(&logs)
        .with_subscriber(logs.subscriber())
        .await;
}

/// The buyer's first discard holds a slot at a held row lock and the second
/// waits for the buyer's turn with no slot. A third request gets 429 at once,
/// and the other buyer's confirm ends while the row lock is still held.
async fn third_draft_request_test(logs: &LogCapture) {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    f.approve_other_buyer_kyc().await;
    let conversation = f.conversation(f.buyer).await;
    let held = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let free = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let other_conversation = f.conversation(f.other_buyer).await;
    let other = f
        .confirmable_draft(other_conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let mut blocker = f.admin.begin().await.unwrap();
    hold_draft_row(&mut blocker, held).await;
    let during_hold = async {
        f.wait_for_row_lock_waiter().await;
        wait_for_log(logs, WAITS_FOR_TURN).await;
        let started = std::time::Instant::now();
        let confirm = f.confirm(free, f.buyer).await;
        let discard = f.discard(free, f.buyer).await;
        let elapsed = started.elapsed();
        let free_row = f.draft_row_is_free(free).await;
        let other_started = std::time::Instant::now();
        let other_confirm = f.confirm(other, f.other_buyer).await;
        let other_elapsed = other_started.elapsed();
        let other_status = f.draft_status(other).await;
        let waiters = f.row_lock_waiters().await;
        blocker.commit().await.unwrap();
        let hold = (elapsed, free_row, other_elapsed, other_status, waiters);
        (confirm, discard, other_confirm, hold)
    };
    let (first, second, (confirm, discard, other_confirm, hold)) = tokio::join!(
        f.discard(held, f.buyer),
        f.discard(held, f.buyer),
        during_hold
    );
    let (elapsed, free_row, other_elapsed, other_status, waiters) = hold;
    assert_too_many_draft_requests(confirm);
    assert_too_many_draft_requests(discard);
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    assert!(free_row);
    // The other buyer's confirm ended before the blocker let the buyer's
    // requests go on, and only the buyer's first discard waited at the row.
    assert_eq!(other_confirm.0, StatusCode::OK, "{}", other_confirm.2);
    assert!(other_elapsed < Duration::from_secs(2), "{other_elapsed:?}");
    assert_eq!(other_status, "confirmed");
    assert_eq!(waiters, 1);
    assert_eq!(first.0, StatusCode::OK, "{}", first.2);
    assert_eq!(second.0, StatusCode::OK, "{}", second.2);
    assert_eq!(f.draft_status(held).await, "rejected");
    assert_eq!(f.discard_event_count().await, 1);
    assert_eq!(f.draft_status(free).await, "draft");
    // The held requests have ended, so the buyer can confirm again.
    let (status, _, body) = f.confirm(free, f.buyer).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(f.draft_status(free).await, "confirmed");
    assert_eq!(f.buyer_order_count().await, 2);
    assert_eq!(f.confirm_events().await.len(), 2);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn confirm_marks_a_paused_users_draft_only_when_its_order_exists() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let without_order = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let order = f.order_without_draft_mark(draft).await;
    f.control("user", Some(f.buyer), true).await;
    let (status, _, body) = f.confirm(without_order, f.buyer).await;
    assert_eq!(status, StatusCode::LOCKED, "{body}");
    assert_eq!(f.draft_status(without_order).await, "draft");
    assert!(f.confirm_events().await.is_empty());
    let (status, _, body) = f.confirm(draft, f.buyer).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_marked_with_order(&f, draft, &order, &body).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn confirm_marks_a_draft_whose_order_exists_in_a_demo_market() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let order = f.order_without_draft_mark(draft).await;
    // The buyer's open order is real liquidity. After it fills, only demo
    // liquidity is left, so the draft's market slice is `DEMO_ONLY`.
    sqlx::query(
        "UPDATE public.orderbook_orders SET status='FILLED',remaining_quantity_mt=0 WHERE id=$1",
    )
    .bind(order["id"].as_str().unwrap().parse::<Uuid>().unwrap())
    .execute(&f.admin)
    .await
    .unwrap();
    f.demo_only_market().await;
    let (status, _, body) = f.confirm(draft, f.buyer).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_marked_with_order(&f, draft, &order, &body).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn confirm_refuses_an_expired_draft_without_an_order() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    f.expire_draft(draft).await;
    let (status, _, body) = f.confirm(draft, f.buyer).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "DRAFT_NOT_OPEN");
    assert_eq!(f.draft_status(draft).await, "draft");
    assert_eq!(f.buyer_order_count().await, 0);
    assert!(f.confirm_events().await.is_empty());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn confirm_refuses() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let no_price = f.confirmable_draft(conversation, "BID", None).await;
    let ask = f
        .confirmable_draft(conversation, "ASK", Some(DRAFT_PRICE))
        .await;
    let discarded = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let discard_path = format!("/api/agent/drafts/{discarded}/discard");
    let (status, _, body) = f
        .send(Method::POST, &discard_path, Some(f.buyer), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let expired = f.draft(conversation, "draft", true).await;
    // The fixture digest is not the digest of the stored terms.
    let changed = f.draft(conversation, "draft", false).await;
    for (draft, code) in [
        (no_price, "DRAFT_NO_LIMIT_PRICE"),
        (ask, "DRAFT_SIDE_NOT_SUPPORTED"),
        (discarded, "DRAFT_NOT_OPEN"),
        (expired, "DRAFT_NOT_OPEN"),
        (changed, "DRAFT_CHANGED"),
    ] {
        let (status, _, body) = f.confirm(draft, f.buyer).await;
        assert_eq!(status, StatusCode::CONFLICT, "{code}: {body}");
        assert_eq!(body["detail"]["code"], code);
    }
    f.demo_only_market().await;
    let demo = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let (status, _, body) = f.confirm(demo, f.buyer).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "DRAFT_DEMO_MARKET");
    assert_eq!(f.buyer_order_count().await, 0);
    assert!(f.confirm_events().await.is_empty());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn confirm_passes_order_refusal() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(false).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let (status, _, body) = f.confirm(draft, f.buyer).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["detail"]["code"], "ORDER_REFUSED");
    assert_eq!(body["detail"]["order_error"]["code"], "KYC_REQUIRED");
    assert!(body["detail"]["order_error"]["message"].is_string());
    assert_eq!(f.draft_status(draft).await, "draft");
    assert_eq!(f.buyer_order_count().await, 0);
    assert!(f.confirm_events().await.is_empty());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn confirm_is_owner_only_and_trader_only() {
    let f = Fixture::new(json!({}), false).await;
    f.set_buyer_kyc(true).await;
    let conversation = f.conversation(f.buyer).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let (status, _, body) = f.send(Method::POST, &confirm_path(draft), None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let (status, _, body) = f.confirm(draft, f.other_buyer).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["detail"]["code"], "DRAFT_NOT_FOUND");
    let (status, _, body) = f.confirm(draft, f.supplier).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["detail"]["code"], "DRAFT_NOT_FOUND");
    let (status, _, body) = f.confirm(draft, f.administrator).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["detail"]["code"], "TRADER_REQUIRED");
    f.control("user", Some(f.buyer), true).await;
    let (status, _, body) = f.confirm(draft, f.buyer).await;
    assert_eq!(status, StatusCode::LOCKED, "{body}");
    assert_eq!(f.draft_status(draft).await, "draft");
    assert_eq!(f.buyer_order_count().await, 0);
    assert!(f.confirm_events().await.is_empty());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn a_supplier_uses_the_assistant_and_an_administrator_is_refused() {
    let f = Fixture::new(json!({}), false).await;
    let conversation = f.conversation(f.supplier).await;
    let (status, _, body) = f
        .send(Method::GET, CONVERSATIONS, Some(f.supplier), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["conversations"][0]["id"], conversation.to_string());
    let messages = format!("{CONVERSATIONS}/{conversation}/messages");
    let text = json!({"text":"Help me review the market."});
    let (status, _, body) = f
        .send(Method::POST, &messages, Some(f.supplier), Some(text))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["reply"], SAFE_REPLY);
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 1);
    let (status, _, body) = f
        .send(
            Method::POST,
            CONVERSATIONS,
            Some(f.administrator),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["detail"]["code"], "TRADER_REQUIRED");
    assert_eq!(
        body["detail"]["message"],
        "Buyer or supplier access is required."
    );
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn a_supplier_bid_draft_gets_the_order_command_role_refusal() {
    let f = Fixture::new(json!({}), false).await;
    f.approve_kyc(f.supplier).await;
    let conversation = f.conversation(f.supplier).await;
    let draft = f
        .confirmable_draft(conversation, "BID", Some(DRAFT_PRICE))
        .await;
    let (status, _, body) = f.confirm(draft, f.supplier).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["detail"]["code"], "ORDER_REFUSED");
    let order_error = &body["detail"]["order_error"];
    assert_eq!(order_error["code"], "VALIDATION_FAILED");
    assert_eq!(
        order_error["message"],
        "The account role cannot place this order side"
    );
    assert_eq!(f.draft_status(draft).await, "draft");
    assert_eq!(f.buyer_order_count().await, 0);
    assert!(f.confirm_events().await.is_empty());
}

fn parse_time(value: &Value) -> DateTime<Utc> {
    value.as_str().unwrap().parse().unwrap()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn transcription_token_is_locked_short_and_audited_without_the_token() {
    let f = Fixture::new(json!({}), false).await;
    let logs = LogCapture::default();
    let before = Utc::now();
    let (status, _, body) = f
        .transcription_token(f.buyer)
        .with_subscriber(logs.subscriber())
        .await;
    let after = Utc::now();
    assert_eq!(status, StatusCode::OK, "{body}");
    let token = format!("{FAKE_TOKEN_STEM}1");
    let expires_at = parse_time(&body["expires_at"]);
    assert_eq!(
        body,
        json!({
            "token": token,
            "model": "gemini-3.5-transcribe-live",
            "expires_at": body["expires_at"],
            "endpoint": voice::LIVE_ENDPOINT,
        })
    );
    assert!(expires_at > before);
    assert!(expires_at <= after + ChronoDuration::minutes(30));
    // A token without this setup is not locked, so every request carries it.
    let sent = f.voice.bodies();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0]["bidiGenerateContentSetup"],
        json!({"model": "models/gemini-3.5-transcribe-live", "inputAudioTranscription": {}})
    );
    assert_eq!(sent[0]["uses"], 1);
    assert_eq!(sent[0]["expireTime"], body["expires_at"]);
    let start_by = parse_time(&sent[0]["newSessionExpireTime"]);
    assert!(start_by <= after + ChronoDuration::seconds(60));
    let payload: Value = serde_json::from_str(DICTATION_PAYLOAD).unwrap();
    assert_eq!(f.voice_requests().await, vec![payload.clone()]);
    assert_eq!(f.voice_events().await, vec![payload]);
    assert_eq!(f.audit_rows_containing(FAKE_TOKEN_STEM).await, 0);
    assert!(!logs.text().contains(FAKE_TOKEN_STEM));
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn transcription_token_route_is_absent_while_voice_is_off() {
    let f = Fixture::new(json!({}), false).await;
    let router = f.router_without_voice();
    let (status, _, body) = send(
        &router,
        Method::POST,
        TRANSCRIPTION_TOKENS,
        Some(f.buyer),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // The call routes follow the same voice switch.
    let conversation = f.conversation(f.buyer).await;
    for route in [VOICE_SESSIONS, VOICE_TOOL_CALLS, VOICE_TURNS] {
        let path = voice_path(conversation, route);
        let (status, _, body) = send(&router, Method::POST, &path, Some(f.buyer), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{route}: {body}");
    }
    assert!(f.voice.bodies().is_empty());
    assert!(f.voice_requests().await.is_empty());
    assert!(f.voice_events().await.is_empty());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn the_twenty_first_transcription_token_is_rate_limited() {
    let f = Fixture::new(json!({}), false).await;
    let limit = usize::try_from(voice::RATE_LIMIT_TOKENS).unwrap();
    for _ in 0..limit {
        let (status, _, body) = f.transcription_token(f.buyer).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, headers, body) = f.transcription_token(f.buyer).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["detail"]["code"], "AGENT_RATE_LIMITED");
    assert_eq!(headers["retry-after"], "600");
    assert_eq!(f.voice.bodies().len(), limit);
    assert_eq!(f.voice_requests().await.len(), limit);
    assert_eq!(f.voice_events().await.len(), limit);
    // The limit is for each user.
    let (status, _, body) = f.transcription_token(f.other_buyer).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn transcription_token_is_for_traders_and_follows_the_pause() {
    let f = Fixture::new(json!({}), false).await;
    let (status, _, body) = f.send(Method::POST, TRANSCRIPTION_TOKENS, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let (status, _, body) = f.transcription_token(f.administrator).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["detail"]["code"], "TRADER_REQUIRED");
    f.control("user", Some(f.buyer), true).await;
    let (status, _, body) = f.transcription_token(f.buyer).await;
    assert_eq!(status, StatusCode::LOCKED, "{body}");
    assert!(f.voice.bodies().is_empty());
    assert!(f.voice_requests().await.is_empty());
    assert!(f.voice_events().await.is_empty());
    // A supplier dictates as a buyer does.
    let (status, _, body) = f.transcription_token(f.supplier).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(f.voice.bodies().len(), 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn a_refused_token_request_returns_unavailable_and_records_only_the_request() {
    let f = Fixture::new(json!({}), false).await;
    f.voice.fail.store(true, Ordering::SeqCst);
    let logs = LogCapture::default();
    let (status, _, body) = f
        .transcription_token(f.buyer)
        .with_subscriber(logs.subscriber())
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["detail"]["code"], "AGENT_VOICE_UNAVAILABLE");
    // The request counts against the limit; no token event is written.
    let payload: Value = serde_json::from_str(DICTATION_PAYLOAD).unwrap();
    assert_eq!(f.voice_requests().await, vec![payload]);
    assert!(f.voice_events().await.is_empty());
    let text = logs.text();
    assert!(text.contains("voice token was not issued"), "{text}");
    assert!(text.contains("HttpStatus"), "{text}");
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn parallel_token_requests_cannot_pass_the_limit_together() {
    let f = Fixture::new(json!({}), false).await;
    let limit = usize::try_from(voice::RATE_LIMIT_TOKENS).unwrap();
    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..PARALLEL_TOKEN_REQUESTS {
        let router = f.router.clone();
        let buyer = f.buyer;
        requests.spawn(async move {
            let (status, _, _) = send(
                &router,
                Method::POST,
                TRANSCRIPTION_TOKENS,
                Some(buyer),
                None,
            )
            .await;
            status
        });
    }
    let statuses = requests.join_all().await;
    let issued = statuses
        .iter()
        .filter(|status| **status == StatusCode::OK)
        .count();
    let refused = statuses
        .iter()
        .filter(|status| **status == StatusCode::TOO_MANY_REQUESTS)
        .count();
    assert_eq!(issued, limit, "{statuses:?}");
    assert_eq!(refused, PARALLEL_TOKEN_REQUESTS - limit, "{statuses:?}");
    assert_eq!(f.voice.bodies().len(), limit);
    assert_eq!(f.voice_requests().await.len(), limit);
    assert_eq!(f.voice_events().await.len(), limit);
}

/// A slow Google answer must not hold a database transaction, a pooled
/// connection or the user's voice lock.
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn a_token_call_in_flight_holds_no_transaction_or_lock() {
    let f = Fixture::new(json!({}), false).await;
    f.voice.hold_first.store(true, Ordering::SeqCst);
    let router = f.router.clone();
    let buyer = f.buyer;
    let held_request = tokio::spawn(async move {
        send(
            &router,
            Method::POST,
            TRANSCRIPTION_TOKENS,
            Some(buyer),
            None,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(10), f.voice.started.notified())
        .await
        .expect("first request reached the issuer");
    assert_eq!(f.idle_transactions().await, 0);
    assert_eq!(f.advisory_locks().await, 0);
    // The same user's next request does not wait for the first Google call.
    let (status, _, body) =
        tokio::time::timeout(Duration::from_secs(10), f.transcription_token(f.buyer))
            .await
            .expect("second request is not blocked by the first");
    assert_eq!(status, StatusCode::OK, "{body}");
    f.voice.release.notify_one();
    let (held_status, _, held_body) = held_request.await.unwrap();
    assert_eq!(held_status, StatusCode::OK, "{held_body}");
    assert_eq!(f.voice_requests().await.len(), 2);
    assert_eq!(f.voice_events().await.len(), 2);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn call_session_token_is_locked_to_the_call_setup_and_not_audited() {
    let f = Fixture::new(json!({}), false).await;
    let conversation = f.conversation(f.buyer).await;
    let logs = LogCapture::default();
    let before = Utc::now();
    let (status, _, body) = f
        .voice_session(conversation, f.buyer)
        .with_subscriber(logs.subscriber())
        .await;
    let after = Utc::now();
    assert_eq!(status, StatusCode::OK, "{body}");
    let token = format!("{FAKE_TOKEN_STEM}1");
    let session: Uuid = body["session_id"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        body,
        json!({
            "session_id": session,
            "token": token,
            "model": "gemini-3.8-live",
            "expires_at": body["expires_at"],
            "max_seconds": 900,
            "endpoint": voice::LIVE_ENDPOINT,
        })
    );
    // The start window and the 15-minute call; at most 30 minutes in every case.
    let expires_at = parse_time(&body["expires_at"]);
    assert!(expires_at > before + ChronoDuration::minutes(15));
    assert!(expires_at <= after + ChronoDuration::seconds(60 + 900));
    let sent = f.voice.bodies();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["uses"], 1);
    assert_eq!(sent[0]["expireTime"], body["expires_at"]);
    let expected_setup = json!({
        "model": "models/gemini-3.8-live",
        "generationConfig": {"responseModalities": ["AUDIO"]},
        "systemInstruction": {"parts": [{"text": voice::voice_instruction()}]},
        "tools": [{"functionDeclarations": tools::live_function_declarations()}],
        "inputAudioTranscription": {},
        "outputAudioTranscription": {},
    });
    assert_eq!(sent[0]["bidiGenerateContentSetup"], expected_setup);
    let payload = json!({
        "purpose": "call",
        "model": "gemini-3.8-live",
        "session_id": session,
        "expires_at": body["expires_at"],
    });
    assert_eq!(f.voice_requests().await, vec![payload.clone()]);
    assert_eq!(f.voice_events().await, vec![payload]);
    assert_eq!(f.audit_rows_containing(FAKE_TOKEN_STEM).await, 0);
    assert!(!logs.text().contains(FAKE_TOKEN_STEM));
    // Call sessions and dictation tokens share the user's token limit.
    let limit = usize::try_from(voice::RATE_LIMIT_TOKENS).unwrap();
    for _ in 1..limit {
        let (status, _, body) = f.transcription_token(f.buyer).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, _, body) = f.voice_session(conversation, f.buyer).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn call_routes_refuse_another_buyers_conversation_and_session() {
    let f = Fixture::new(json!({}), false).await;
    let other = f.conversation(f.other_buyer).await;
    let (status, _, body) = f.voice_session(other, f.other_buyer).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let other_session = body["session_id"].as_str().unwrap().to_owned();
    // Review Focus 3: a call for the conversation of user B gives 404.
    let (status, _, body) = f.voice_session(other, f.buyer).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let foreign_call = VoiceCall {
        conversation: other,
        user: f.buyer,
        session: &other_session,
        call_id: "call-foreign",
        tool: "list_markets",
        arguments: json!({}),
    };
    let (status, _, body) = f.voice_tool_call(foreign_call).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, _, body) = f.voice_turn(other, &other_session, &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // The session of user B does not open the conversation of user A.
    let own = f.conversation(f.buyer).await;
    let borrowed_session = VoiceCall {
        conversation: own,
        user: f.buyer,
        session: &other_session,
        call_id: "call-borrowed",
        tool: "list_markets",
        arguments: json!({}),
    };
    let (status, _, body) = f.voice_tool_call(borrowed_session).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["detail"]["code"], "VOICE_SESSION_NOT_FOUND");
    let (status, _, body) = f.voice_session(own, f.supplier).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, _, body) = f.voice_session(own, f.administrator).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["detail"]["code"], "TRADER_REQUIRED");
    f.control("user", Some(f.buyer), true).await;
    let (status, _, body) = f.voice_session(own, f.buyer).await;
    assert_eq!(status, StatusCode::LOCKED, "{body}");
    assert_eq!(f.tool_audit_pairs().await, (0, 0));
    assert_eq!(f.voice_events().await.len(), 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn voice_tool_calls_get_the_refusals_of_the_text_turn() {
    let f = Fixture::new(json!({}), false).await;
    let (conversation, session) = f.started_call().await;
    // A product code outside the catalog: the content of the tool layer.
    let mut arguments = voice_draft_arguments();
    arguments["market_product"] = json!("NOT_IN_CATALOG");
    let unknown_product = VoiceCall {
        conversation,
        user: f.buyer,
        session: &session,
        call_id: "call-product",
        tool: "create_draft",
        arguments,
    };
    let (status, _, body) = f.voice_tool_call(unknown_product).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], false);
    assert_eq!(
        body["content"],
        json!({
            "error_code": "INVALID_ARGUMENTS",
            "message": "Use a market_product code from list_markets.",
        })
    );
    assert_eq!(f.tool_audit_pairs().await, (1, 1));
    // Review Focus 3: an extra key, a tool outside the catalog, and the
    // source message that only the backend sets are refused before execution.
    let mut extra_key = voice_draft_arguments();
    extra_key["place_now"] = json!(true);
    let mut own_source = voice_draft_arguments();
    own_source["source_message_seq"] = json!(1);
    let refused = [
        ("create_draft", extra_key),
        ("create_draft", own_source),
        ("confirm_draft", json!({})),
        ("place_order", voice_draft_arguments()),
        ("list_markets", json!([])),
        // The supplier tools are for the text assistant only.
        ("list_my_supply_templates", json!({})),
        ("create_draft_ladder", voice_ladder_arguments()),
    ];
    for (index, (tool, arguments)) in refused.into_iter().enumerate() {
        let call_id = format!("call-refused-{index}");
        let call = VoiceCall {
            conversation,
            user: f.buyer,
            session: &session,
            call_id: &call_id,
            tool,
            arguments,
        };
        let (status, _, body) = f.voice_tool_call(call).await;
        assert_eq!(status, StatusCode::OK, "{tool}: {body}");
        assert_eq!(body["ok"], false, "{tool}: {body}");
        assert_eq!(body["content"]["error_code"], "INVALID_ARGUMENTS");
    }
    assert_eq!(f.tool_audit_pairs().await, (1, 1));
    assert_eq!(f.draft_rows().await, 0);
    assert_eq!(f.buyer_order_count().await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn the_seventh_voice_tool_call_of_a_turn_is_limited() {
    let f = Fixture::new(json!({}), false).await;
    let (conversation, session) = f.started_call().await;
    let mut call_ids = Vec::new();
    for index in 0..=VOICE_TURN_CALLS {
        let call_id = format!("call-question-{index}");
        // Each question differs, so the repeat guard does not answer it.
        let call = VoiceCall {
            conversation,
            user: f.buyer,
            session: &session,
            call_id: &call_id,
            tool: "ask_user",
            arguments: json!({"question": format!("Which port, {index}?")}),
        };
        let (status, _, body) = f.voice_tool_call(call).await;
        if index < VOICE_TURN_CALLS {
            assert_eq!(status, StatusCode::OK, "{index}: {body}");
            assert_eq!(body["ok"], true, "{body}");
            call_ids.push(call_id);
        } else {
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
            assert_eq!(body["detail"]["code"], "AGENT_VOICE_TOOL_LIMIT");
        }
    }
    let pairs = (VOICE_TURN_CALLS, VOICE_TURN_CALLS);
    assert_eq!(f.tool_audit_pairs().await, pairs);
    // The end of the turn starts a new count.
    let ids: Vec<&str> = call_ids.iter().map(String::as_str).collect();
    let (status, _, body) = f.voice_turn(conversation, &session, &ids).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let next_turn = VoiceCall {
        conversation,
        user: f.buyer,
        session: &session,
        call_id: "call-next-turn",
        tool: "list_markets",
        arguments: json!({}),
    };
    let (status, _, body) = f.voice_tool_call(next_turn).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true, "{body}");
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn repeated_voice_drafts_and_call_ids_run_once() {
    let f = Fixture::new(json!({}), false).await;
    let (conversation, session) = f.started_call().await;
    let draft_call = |call_id: &'static str| VoiceCall {
        conversation,
        user: f.buyer,
        session: &session,
        call_id,
        tool: "create_draft",
        arguments: voice_draft_arguments(),
    };
    let (status, _, first) = f.voice_tool_call(draft_call("call-draft")).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(first["provenance"], "USER_DATA");
    assert_eq!(first["content"]["status"], "draft");
    // The same call ID returns the stored result.
    let (status, _, again) = f.voice_tool_call(draft_call("call-draft")).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again, first);
    // An identical call in the same turn is not executed again.
    let (status, _, repeat) = f.voice_tool_call(draft_call("call-draft-repeat")).await;
    assert_eq!(status, StatusCode::OK, "{repeat}");
    assert_eq!(repeat, first);
    assert_eq!(f.draft_rows().await, 1);
    assert_eq!(f.tool_audit_pairs().await, (1, 1));
    let intent = &f.audit_payloads("tool_call_intent").await[0];
    assert_eq!(intent["tool"], "create_draft");
    assert_eq!(intent["model"], "gemini-3.8-live");
    assert_eq!(intent["session_id"], session);
    assert_eq!(intent["call_id"], "call-draft");
    assert_eq!(f.audit_rows_containing(FAKE_TOKEN_STEM).await, 0);
    assert!(!first.to_string().contains(FAKE_TOKEN_STEM));
    assert_eq!(f.buyer_order_count().await, 0);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn a_call_turn_names_its_draft_and_reaches_the_next_text_turn() {
    let f = Fixture::new(json!({}), false).await;
    let (conversation, session) = f.started_call().await;
    let call = VoiceCall {
        conversation,
        user: f.buyer,
        session: &session,
        call_id: "call-draft",
        tool: "create_draft",
        arguments: voice_draft_arguments(),
    };
    let (status, _, result) = f.voice_tool_call(call).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let draft = result["content"]["id"].as_str().unwrap().to_owned();
    let (status, _, turn) = f.voice_turn(conversation, &session, &["call-draft"]).await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    let user_seq = turn["user_seq"].as_i64().unwrap();
    let assistant_seq = turn["assistant_seq"].as_i64().unwrap();
    assert!(assistant_seq > user_seq, "{turn}");
    // The draft's source text is the heard text.
    let path = format!("/api/agent/drafts/{draft}");
    let (status, _, stored) = f.send(Method::GET, &path, Some(f.buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    let source: Value = serde_json::from_str(stored["source_text"].as_str().unwrap()).unwrap();
    assert_eq!(source["text"], VOICE_HEARD);
    // The history shows the call turn with its mode, and no placeholder.
    let history_path = format!("{CONVERSATIONS}/{conversation}");
    let (status, _, history) = f
        .send(Method::GET, &history_path, Some(f.buyer), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{history}");
    let messages = history["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2, "{history}");
    assert_eq!(messages[0]["seq"], user_seq);
    assert_eq!(messages[0]["mode"], "call");
    assert_eq!(messages[0]["content"]["text"], VOICE_HEARD);
    assert_eq!(messages[1]["seq"], assistant_seq);
    assert_eq!(messages[1]["mode"], "call");
    assert_eq!(messages[1]["content"]["reply"], VOICE_SAID);
    assert_eq!(messages[1]["content"]["drafts"][0]["id"], draft);
    // A typed message next: the text model gets the call turn as history.
    let (status, _, body) = f.message(conversation).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request = f.model.last_request();
    assert!(request.contains(VOICE_HEARD), "{request}");
    assert!(request.contains(VOICE_SAID), "{request}");
    assert!(request.contains(&draft), "{request}");
    let (status, _, history) = f
        .send(Method::GET, &history_path, Some(f.buyer), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{history}");
    let modes: Vec<&str> = history["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["mode"].as_str().unwrap())
        .collect();
    assert_eq!(modes, ["call", "call", "text", "text"]);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn oversized_voice_tool_arguments_are_refused_before_anything_is_stored() {
    let f = Fixture::new(json!({}), false).await;
    let (conversation, session) = f.started_call().await;
    let messages_before = f.count("messages").await;
    let audit_rows_before = f.audit_payloads("voice_token_issued").await.len();
    // A text model cannot write arguments this long; the browser can post them.
    let oversized_text = "A".repeat(VOICE_ARGUMENTS_LIMIT_BYTES);
    let call = VoiceCall {
        conversation,
        user: f.buyer,
        session: &session,
        call_id: "call-oversized",
        tool: "get_market_slice",
        arguments: json!({
            "market_product": oversized_text,
            "delivery_point": DRAFT_POINT,
            "availability_window": "SPOT",
        }),
    };
    let (status, _, body) = f.voice_tool_call(call).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["detail"]["code"], "INVALID_AGENT_REQUEST");
    assert_eq!(f.tool_audit_pairs().await, (0, 0));
    assert_eq!(f.count("messages").await, messages_before);
    assert_eq!(f.audit_rows_containing(&oversized_text).await, 0);
    let audit_rows_after = f.audit_payloads("voice_token_issued").await.len();
    assert_eq!(audit_rows_after, audit_rows_before);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn a_voice_turn_leaves_the_source_of_a_confirmed_draft_unchanged() {
    let f = Fixture::new(json!({}), false).await;
    let (conversation, session) = f.started_call().await;
    let call = VoiceCall {
        conversation,
        user: f.buyer,
        session: &session,
        call_id: "call-draft",
        tool: "create_draft",
        arguments: voice_draft_arguments(),
    };
    let (status, _, result) = f.voice_tool_call(call).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let draft: Uuid = result["content"]["id"].as_str().unwrap().parse().unwrap();
    // The draft leaves the `draft` status before the turn ends.
    let mut tx = f.admin.begin_with("BEGIN READ WRITE").await.unwrap();
    sqlx::query("UPDATE public.order_drafts SET status='rejected' WHERE id=$1")
        .bind(draft)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let source_before = f.draft_source_text(draft).await;
    let (status, _, turn) = f.voice_turn(conversation, &session, &["call-draft"]).await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    assert_eq!(f.draft_source_text(draft).await, source_before);
    assert!(!source_before.contains(VOICE_HEARD), "{source_before}");
    assert_eq!(f.draft_status(draft).await, "rejected");
}

/// A `voice-turns` body with the client's turn ID.
fn identified_turn(session: &str, client_turn_id: &str, call_ids: &[&str]) -> Value {
    json!({
        "session_id": session,
        "heard": VOICE_HEARD,
        "said": VOICE_SAID,
        "call_ids": call_ids,
        "client_turn_id": client_turn_id,
    })
}

/// A `create_draft` call of the buyer in a started call; returns the draft ID.
async fn voice_draft(f: &Fixture, conversation: Uuid, session: &str, call_id: &str) -> Uuid {
    let call = VoiceCall {
        conversation,
        user: f.buyer,
        session,
        call_id,
        tool: "create_draft",
        arguments: voice_draft_arguments(),
    };
    let (status, _, result) = f.voice_tool_call(call).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["ok"], true, "{result}");
    result["content"]["id"].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn a_repeated_voice_turn_post_with_one_id_is_stored_once() {
    let f = Fixture::new(json!({}), false).await;
    let (conversation, session) = f.started_call().await;
    voice_draft(&f, conversation, &session, "call-draft").await;
    let body = identified_turn(&session, VOICE_TURN_ID, &["call-draft"]);
    let (status, _, first) = f.post_voice_turn(conversation, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    // The response of the first post was lost; the client posts the same turn again.
    let (status, _, again) = f.post_voice_turn(conversation, body).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again, first);
    // The placeholder and the heard row; one assistant row.
    assert_eq!(f.message_rows(conversation, "user").await, 2);
    assert_eq!(f.message_rows(conversation, "assistant").await, 1);
    let user_row = f
        .message_content(conversation, first["user_seq"].as_i64().unwrap())
        .await;
    assert_eq!(user_row["voice"]["client_turn_id"], VOICE_TURN_ID);
    let history = f.history_messages(conversation).await;
    assert_eq!(history.len(), 2, "{history:?}");
    // A post without an ID is stored as a new turn, as before.
    let unidentified = json!({
        "session_id": session,
        "heard": VOICE_HEARD,
        "said": VOICE_SAID,
        "call_ids": [],
    });
    let (status, _, later) = f.post_voice_turn(conversation, unidentified).await;
    assert_eq!(status, StatusCode::OK, "{later}");
    assert!(
        later["assistant_seq"].as_i64() > first["assistant_seq"].as_i64(),
        "{later}"
    );
    assert_eq!(f.message_rows(conversation, "assistant").await, 2);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn a_voice_turn_id_that_is_not_a_lowercase_uuid_is_refused() {
    let f = Fixture::new(json!({}), false).await;
    let (conversation, session) = f.started_call().await;
    let messages_before = f.count("messages").await;
    let refused_ids = [
        json!(""),
        json!("turn-1"),
        json!("7D0F6C1E-3B2A-4C5D-8E9F-0A1B2C3D4E5F"),
        json!("7d0f6c1e3b2a4c5d8e9f0a1b2c3d4e5f"),
        json!("{7d0f6c1e-3b2a-4c5d-8e9f-0a1b2c3d4e5f}"),
        json!("urn:uuid:7d0f6c1e-3b2a-4c5d-8e9f-0a1b2c3d4e5f"),
        json!("00000000-0000-0000-0000-000000000000"),
        json!(42),
    ];
    for client_turn_id in refused_ids {
        let mut body = identified_turn(&session, VOICE_TURN_ID, &[]);
        body["client_turn_id"] = client_turn_id.clone();
        let (status, _, refused) = f.post_voice_turn(conversation, body).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{client_turn_id}: {refused}"
        );
        assert_eq!(refused["detail"]["code"], "INVALID_AGENT_REQUEST");
    }
    assert_eq!(f.count("messages").await, messages_before);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn a_voice_turn_id_of_another_session_is_not_a_match() {
    let f = Fixture::new(json!({}), false).await;
    let (conversation, first_session) = f.started_call().await;
    let (status, _, started) = f.voice_session(conversation, f.buyer).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let second_session = started["session_id"].as_str().unwrap().to_owned();
    let first_body = identified_turn(&first_session, VOICE_TURN_ID, &[]);
    let (status, _, first) = f.post_voice_turn(conversation, first_body).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let second_body = identified_turn(&second_session, VOICE_TURN_ID, &[]);
    let (status, _, second) = f.post_voice_turn(conversation, second_body).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_ne!(second, first);
    assert_eq!(f.message_rows(conversation, "user").await, 2);
    assert_eq!(f.message_rows(conversation, "assistant").await, 2);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn parallel_voice_turn_posts_with_one_id_store_one_turn() {
    let f = Fixture::new(json!({}), false).await;
    let (conversation, session) = f.started_call().await;
    let draft = voice_draft(&f, conversation, &session, "call-draft").await;
    let body = identified_turn(&session, VOICE_TURN_ID, &["call-draft"]);
    let (left, right) = tokio::join!(
        f.post_voice_turn(conversation, body.clone()),
        f.post_voice_turn(conversation, body)
    );
    let (left_status, _, left) = left;
    let (right_status, _, right) = right;
    assert_eq!(left_status, StatusCode::OK, "{left}");
    assert_eq!(right_status, StatusCode::OK, "{right}");
    assert_eq!(left, right);
    assert_eq!(f.message_rows(conversation, "user").await, 2);
    assert_eq!(f.message_rows(conversation, "assistant").await, 1);
    let history = f.history_messages(conversation).await;
    assert_eq!(history.len(), 2, "{history:?}");
    assert_eq!(history[1]["content"]["drafts"][0]["id"], draft.to_string());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn a_tool_only_call_turn_keeps_the_placeholder_text_and_names_its_drafts() {
    let f = Fixture::new(json!({}), false).await;
    let (conversation, session) = f.started_call().await;
    let draft = voice_draft(&f, conversation, &session, "call-draft").await;
    let source_before = f.draft_source_text(draft).await;
    // The call ended before the transcription gave any heard text.
    let body = json!({
        "session_id": session,
        "heard": "",
        "said": "",
        "call_ids": ["call-draft"],
    });
    let (status, _, turn) = f.post_voice_turn(conversation, body).await;
    assert_eq!(status, StatusCode::OK, "{turn}");
    let user_seq = turn["user_seq"].as_i64().unwrap();
    let assistant_seq = turn["assistant_seq"].as_i64().unwrap();
    assert_eq!(f.draft_source_text(draft).await, source_before);
    let assistant_row = f.message_content(conversation, assistant_seq).await;
    assert_eq!(assistant_row["voice"]["call_ids"], json!(["call-draft"]));
    assert_eq!(assistant_row["drafts"][0]["id"], draft.to_string());
    // The history shows the placeholder text once, then the drafts of the turn.
    let history = f.history_messages(conversation).await;
    assert_eq!(history.len(), 2, "{history:?}");
    assert_eq!(history[0]["seq"], user_seq);
    assert_eq!(history[0]["mode"], "call");
    assert_eq!(history[0]["content"]["text"], VOICE_PLACEHOLDER);
    assert_eq!(history[1]["seq"], assistant_seq);
    assert_eq!(history[1]["mode"], "call");
    assert_eq!(history[1]["content"]["reply"], "");
    assert_eq!(history[1]["content"]["drafts"][0]["id"], draft.to_string());
    // The turn is closed: the next empty post has no open turn.
    let again = json!({"session_id": session, "heard": "", "said": "", "call_ids": []});
    let (status, _, refused) = f.post_voice_turn(conversation, again).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(f.message_rows(conversation, "assistant").await, 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_agent_routes.sh"]
async fn an_empty_heard_text_without_an_open_call_turn_is_refused() {
    let f = Fixture::new(json!({}), false).await;
    let (conversation, session) = f.started_call().await;
    let messages_before = f.count("messages").await;
    for heard in ["", "   "] {
        let body = json!({
            "session_id": session,
            "heard": heard,
            "said": VOICE_SAID,
            "call_ids": [],
        });
        let (status, _, refused) = f.post_voice_turn(conversation, body).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{heard:?}: {refused}"
        );
        assert_eq!(refused["detail"]["code"], "INVALID_AGENT_REQUEST");
    }
    assert_eq!(f.count("messages").await, messages_before);
    assert!(f.history_messages(conversation).await.is_empty());
}
