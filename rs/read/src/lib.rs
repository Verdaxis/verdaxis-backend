// Phase 4 Task 15 registration: shared analytics primitives.
pub mod agent;
pub mod analytics;
pub mod auth;
pub mod business;
pub mod case_reference;
pub mod cli;
pub mod compliance;
pub mod crud;
pub mod desk;
pub mod kyc;
pub mod market;
pub mod mcp;
pub mod providers;
pub mod routes;
pub mod runtime;
pub mod streams;
pub mod subscriptions;

// ---------------------------------------------------------------------------
// Phase 2 Task 20 registration block.
//
// The one shared-file change the order-book write boundary needs: the module
// must be reachable for `rs/read/tests/order_write_boundary.rs`. This module
// mounts no route. The integration owner merges this block into
// `feat/rust-phase-2`; nothing else in this file belongs to Task 20.
pub mod order_write;
pub use order_write::{InventoryAction, InventoryInput, execute_inventory};

pub use order_write::commission;
#[path = "routes/market_write/commission.rs"]
pub mod commission_routes;
// ----------------------- end Task 20 registration block --------------------

pub use market::cache_dependencies::{
    Boundary, Deadline, RollingWindows, TemporalFact, TemporalFacts, TradingClock,
};
pub use market::decimal::decimal_text;
pub use market::provenance::MarketEvidenceScope;
pub use market::terms::{
    QualificationInput, canonical_terms_from_row, digest_terms, normalize_certification_scheme,
    order_is_execution_qualified, order_is_execution_qualified_at, redact_terms,
    validate_fame_terms, validate_lng_terms,
};
pub use market::visibility::{
    PublicOrderFilters, TradeEvidenceFilters, VisibilityClock, order_query_sql_projected,
    public_order_sql, select_public_order_ids, select_trade_evidence_ids, trade_evidence_sql,
};
pub use market::windows::{
    normalize_window, window_display_label, window_sort_key, window_start_date,
};
pub use runtime::admission::{
    DEFAULT_READ_ADMISSION_SLOTS, TradingFill, run_admitted, run_market_read, run_trading_read,
    selected_read, try_read,
};
pub use runtime::artifact::{
    ARTIFACT_VERSION, LIBC_MIN, verify_artifact_identity, verify_compiled_identity, version_json,
};
pub use runtime::cache::{TradingCache, TradingCaches, TradingEntry};
pub use runtime::cache_events::TradingCacheRuntime;
pub use runtime::config::{check_revision, connection_budget, validate_budget, validate_config};
pub use runtime::db::connect;
pub use runtime::error::{busy, database_error};
pub use runtime::health::{live, ready};
pub fn router(state: AppState) -> axum::Router {
    let routes = runtime::http::served_public_routes(&state);
    let streams = streams::http::routes().with_state(streams::http::StreamsState {
        state: std::sync::Arc::new(state.clone()),
    });
    let streams = runtime::http::middleware_with_state(streams, state.clone());
    runtime::http::router_with(routes, state).merge(streams)
}
pub use runtime::logging::request_id;

impl ApiError {
    /// Internal classification only; REST status/body remain unchanged.
    pub fn database() -> Self {
        Self {
            kind: ApiErrorKind::Database,
            ..Self::internal()
        }
    }

    pub fn internal() -> Self {
        Self {
            status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            detail: serde_json::json!("Database operation failed."),
            retry_after: None,
            kind: ApiErrorKind::Unexpected,
        }
    }
}

pub type Json = serde_json::Value;
pub type ApiResult = Result<axum::response::Response, ApiError>;

#[derive(Clone)]
pub struct AppState {
    pub config: std::sync::Arc<Config>,
    pub(crate) pools: runtime::db::Pools,
    pub policy: std::sync::Arc<MarketPolicy>,
    pub reads: std::sync::Arc<tokio::sync::Semaphore>,
    /// Bounded agent capacity preserves the shared marketplace read budget.
    pub(crate) agent_turn_slots: std::sync::Arc<tokio::sync::Semaphore>,
    /// Slots for draft confirms and discards, the only requests that hold or
    /// wait for a draft row lock. See `agent::draft_lock::draft_slot_capacity`.
    pub(crate) agent_draft_slots: std::sync::Arc<tokio::sync::Semaphore>,
    /// The confirms and discards in flight of each user and the user's turn,
    /// taken before a request waits for a draft slot, so one user holds at
    /// most one slot. See `agent::draft_user_limit`.
    pub(crate) agent_draft_actions: std::sync::Arc<agent::draft_user_limit::UserRequestsInFlight>,
    /// The voice tool calls and voice turns in flight of each user, taken
    /// before a request waits for a turn slot. See `agent::voice_call`.
    pub(crate) agent_voice_requests: std::sync::Arc<agent::draft_user_limit::UserRequestsInFlight>,
    /// One model transport for this process, absent while the assistant is off
    /// or startup credentials cannot be accepted.
    pub(crate) agent_model: Option<std::sync::Arc<dyn agent::turn::ModelClient>>,
    /// One short-life token issuer for this process, absent while voice is off
    /// or the Gemini key cannot be accepted.
    pub(crate) agent_voice: Option<std::sync::Arc<dyn agent::voice::VoiceTokenIssuer>>,
    /// One desk model transport for this process, absent while the desk is
    /// off or the startup credential cannot be accepted.
    pub(crate) desk_model: Option<std::sync::Arc<dyn desk::llm::DeskModel>>,
    /// One live voice model factory for this process, absent while desk voice
    /// is off or the startup credential cannot be accepted.
    pub(crate) desk_voice: Option<std::sync::Arc<dyn desk::voice::VoiceSessionFactory>>,
    /// Bounded desk turn capacity; a turn holds one slot while it runs.
    pub(crate) desk_turn_slots: std::sync::Arc<tokio::sync::Semaphore>,
    /// Slots for desk confirms, the only desk requests that hold a proposal
    /// row lock. See `desk::confirm::confirm_slot_capacity`.
    pub(crate) desk_confirm_slots: std::sync::Arc<tokio::sync::Semaphore>,
    /// The per-user live feed of proactive cards, receipts and proposal
    /// changes. The feed stream routes, the confirm routes and the proactive
    /// reactor share it.
    pub desk_feed: desk::feed::FeedHub,
    /// Where the next bounded mandate and trigger passes of the proactive
    /// reactor continue, so rows after the first page are reached.
    pub desk_scans: desk::proactive::scan::ScanPositions,
    /// The Web Push sender, present only while the desk and its proactive
    /// switch are on and both VAPID keys are accepted. A test may replace it.
    pub desk_push: Option<desk::proactive::push::PushService>,
    /// The graceful shutdown of work that outlives its request, such as an
    /// open desk voice socket. `serve` starts it and waits for the holds.
    pub shutdown: runtime::shutdown::Shutdown,
    pub reference_cache:
        std::sync::Arc<runtime::cache::ReferenceCache<runtime::cache::ReferenceKey>>,
    /// Verified Phase 2 settings; `None` means this composition does not mount
    /// the Phase 2 groups and Caddy keeps them on Python.
    pub(crate) phase2: Option<runtime::phase2::Phase2Settings>,
    /// The live stream subsystem: the shared hub and the verification
    /// settings stream admission uses. `None` until the runtime starts it;
    /// stream routes then answer the terminal 503 while REST stays available.
    pub streams: Option<std::sync::Arc<streams::http::Streams>>,
    /// Validated market write settings; `None` without the Phase 2 settings,
    /// so the market operations are not mounted and Caddy keeps them on Python.
    pub(crate) market_write: Option<runtime::market_write::MarketWriteSettings>,
    pub(crate) phase3: runtime::phase3::Phase3Settings,
    /// Every route family's trading cache, so an authority or listener change
    /// can clear them together.
    pub trading_caches: std::sync::Arc<runtime::cache::TradingCaches>,
    /// `None` when the reviewed switch is off. Request paths then send exactly
    /// the uncached service's SQL and return exactly its response.
    pub trading_cache: Option<std::sync::Arc<runtime::cache_events::TradingCacheRuntime>>,
    pub public_trading_cache:
        std::sync::Arc<runtime::cache::TradingCache<runtime::trading_routes::PublicTradingKey>>,
    pub trading_read_observer: std::sync::Arc<dyn runtime::admission::TradingReadObserver>,
    /// Stable identity of this process's environment, release and policy.
    pub policy_identity: String,
    /// Allowed request `Host` authorities, parsed from `ALLOWED_HOSTS`.
    pub host_policy: std::sync::Arc<runtime::host::HostPolicy>,
    /// The database part of `/health` and `/health/ready`, shared by every
    /// request so concurrent checks do not queue on the one health connection.
    pub database_readiness: std::sync::Arc<runtime::health::DatabaseReadiness>,
}

impl AppState {
    pub fn new(
        config: Config,
        pools: runtime::db::Pools,
        policy: MarketPolicy,
    ) -> Result<Self, String> {
        validate_config(&config)?;
        if pools.read.options().get_max_connections() != config.read_admission_slots
            || pools.health.options().get_max_connections() != 1
        {
            return Err("read pool must match admission slots; health pool must be one".into());
        }
        let reads = std::sync::Arc::new(tokio::sync::Semaphore::new(
            config.read_admission_slots as usize,
        ));
        let agent_turn_slots = std::sync::Arc::new(tokio::sync::Semaphore::new(
            agent::turn::turn_slot_capacity(config.read_admission_slots),
        ));
        let agent_draft_slots = std::sync::Arc::new(tokio::sync::Semaphore::new(
            agent::draft_lock::draft_slot_capacity(config.read_admission_slots),
        ));
        let agent_model = runtime::agent::startup_model(&config.phase2.agent);
        let agent_voice = runtime::agent::startup_voice(&config.phase2.agent);
        config.phase2.desk.validate()?;
        let desk_model = runtime::desk::startup_model(&config.phase2.desk);
        let desk_voice = runtime::desk::startup_voice(&config.phase2.desk);
        let desk_push = runtime::desk::startup_push(&config.phase2.desk);
        let desk_turn_slots = std::sync::Arc::new(tokio::sync::Semaphore::new(
            desk_turn_slot_capacity(config.read_admission_slots),
        ));
        let desk_confirm_slots = std::sync::Arc::new(tokio::sync::Semaphore::new(
            desk::confirm::confirm_slot_capacity(config.read_admission_slots),
        ));
        let phase2 = runtime::phase2::Phase2Settings::from_options(&config.phase2)?;
        let phase3 = runtime::phase3::Phase3Settings::from_options(&config.phase2)?;
        let host_policy = runtime::host::HostPolicy::parse(config.phase2.allowed_hosts.as_deref())?;
        let market_write = if phase2.is_some() {
            Some(runtime::market_write::MarketWriteSettings::from_config(
                &config,
            )?)
        } else {
            None
        };
        let policy_identity = market::cache_dependencies::policy_identity(&config, &policy);
        let reference_cache = std::sync::Arc::new(runtime::cache::ReferenceCache::default());
        let trading_caches = std::sync::Arc::new(runtime::cache::TradingCaches::default());
        let trading_cache = if trading_cache_enabled(&config) {
            Some(std::sync::Arc::new(
                runtime::cache_events::TradingCacheRuntime::from_config(
                    &config,
                    trading_caches.clone(),
                    reference_cache.clone(),
                )?,
            ))
        } else {
            None
        };
        Ok(Self {
            config: std::sync::Arc::new(config),
            pools,
            policy: std::sync::Arc::new(policy),
            reads,
            agent_turn_slots,
            agent_draft_slots,
            agent_draft_actions: std::sync::Arc::default(),
            agent_voice_requests: std::sync::Arc::default(),
            agent_model,
            agent_voice,
            desk_model,
            desk_voice,
            desk_turn_slots,
            desk_confirm_slots,
            desk_feed: desk::feed::FeedHub::default(),
            desk_scans: desk::proactive::scan::ScanPositions::default(),
            desk_push,
            shutdown: runtime::shutdown::Shutdown::new(),
            reference_cache,
            phase2,
            streams: None,
            market_write,
            phase3,
            trading_caches,
            trading_cache,
            public_trading_cache: std::sync::Arc::new(runtime::cache::TradingCache::default()),
            trading_read_observer: std::sync::Arc::new(runtime::admission::RealtimeTradingRead),
            policy_identity,
            host_policy: std::sync::Arc::new(host_policy),
            database_readiness: std::sync::Arc::default(),
        })
    }

    /// Start the authority refresh and invalidation loop. Only an explicitly
    /// enabled cache has a runtime; a disabled process starts no task and opens
    /// no extra connection.
    pub fn start_trading_cache(&self) {
        let Some(runtime) = self.trading_cache.clone() else {
            return;
        };
        tokio::spawn(async move {
            let mut interval =
                tokio::time::interval(runtime::cache_events::TradingCacheRuntime::interval());
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                runtime.tick(std::time::Instant::now()).await;
            }
        });
    }
}

/// Desk turns hold at most a quarter of the read admission slots, and at
/// least one, so turns never starve the marketplace reads.
fn desk_turn_slot_capacity(read_admission_slots: u32) -> usize {
    (read_admission_slots / 4).max(1) as usize
}

/// The reviewed switch: one budgeted listener slot in the signed prepared
/// artifact. An absent, zero or unreadable artifact means off.
#[derive(serde::Deserialize)]
struct CacheListenerSwitch {
    #[serde(default)]
    cache_listener: u32,
}

pub fn trading_cache_enabled(config: &Config) -> bool {
    config
        .prepared_budget
        .as_deref()
        .and_then(|text| serde_json::from_str::<CacheListenerSwitch>(text).ok())
        .is_some_and(|budget| budget.cache_listener == 1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiErrorKind {
    Expected,
    Database,
    Unexpected,
}

#[derive(Debug)]
pub struct ApiError {
    pub kind: ApiErrorKind,
    pub status: axum::http::StatusCode,
    pub detail: Json,
    pub retry_after: Option<u32>,
}

#[derive(Clone, serde::Deserialize)]
pub struct Config {
    /// Runtime-owned KYC_EXECUTION_GATE_ENABLED; never a request filter.
    #[serde(default = "kyc_gate_default", alias = "KYC_EXECUTION_GATE_ENABLED")]
    pub kyc_execution_gate_enabled: bool,
    pub environment: String,
    pub release_sha: String,
    pub migration_revision: String,
    pub database_url: String,
    /// Required database session policy; never inherit SQLx's implicit UTC.
    #[serde(alias = "DB_SESSION_TIME_ZONE")]
    pub db_session_time_zone: String,
    /// The prepared budget artifact text (`budget.json`). The staging unit
    /// passes its path with `--budget-file`; the contract harness may carry the
    /// document itself in `RUST_CONFIG`. Required for a staging start.
    #[serde(default)]
    pub prepared_budget: Option<String>,
    pub bind: std::net::SocketAddr,
    #[serde(default = "read_admission_default", alias = "READ_ADMISSION_SLOTS")]
    pub read_admission_slots: u32,
    /// Total Rust connections: read admission slots plus one readiness connection.
    pub pool_max: u32,
    pub python_budget: u32,
    pub configured_max_connections: u32,
    /// Optional EUR/USD rate for the compliance pricing assumptions
    /// (`COMPLIANCE_EUR_USD_RATE`, a decimal string). Absent means the pricing
    /// core's published default; startup refuses a value that is not positive.
    #[serde(default, alias = "COMPLIANCE_EUR_USD_RATE")]
    pub compliance_eur_usd_rate: Option<rust_decimal::Decimal>,
    /// Operator configuration only; relative paths use the unit WorkingDirectory.
    #[serde(default = "fleet_artifact_default", alias = "FLEET_ARTIFACT_PATH")]
    pub fleet_artifact_path: std::path::PathBuf,
    /// Phase 2 private runtime settings. The deploy transaction projects them
    /// into the Rust runtime file only. Absent in the contract harness, where
    /// the Phase 2 groups are not mounted and Caddy keeps them on Python.
    #[serde(default)]
    pub phase2: Phase2Options,
}

fn fleet_artifact_default() -> std::path::PathBuf {
    "data/fleet_demand.json".into()
}

/// The minimal Phase 2 verification, invite and public-link settings.
#[derive(Clone, Default, serde::Deserialize)]
#[serde(default)]
pub struct Phase2Options {
    pub jwt_secret: Option<String>,
    pub jwt_secret_previous: Option<String>,
    pub jwt_issuer: Option<String>,
    pub jwt_audience: Option<String>,
    pub frontend_url: Option<String>,
    pub email_from: Option<String>,
    pub resend_api_key: Option<String>,
    /// Private auth projection; domain lists come from the installed release datasets.
    pub auth_domain_datasets: Option<String>,
    pub monitor_token: Option<String>,
    /// The watchlist producer activation instant from the release metadata
    /// file (PD5), as written there. Absent until a release records one.
    pub watchlist_producer_activated_at: Option<String>,
    /// The watchlist event producer selected in the same release metadata
    /// file: [`order_write::producer::RUST_PRODUCER`] activates the trusted
    /// producer, `legacy-python` pauses it. Absent until a release records one.
    pub watchlist_event_producer: Option<String>,
    /// The status the stream heartbeat reports (`SYSTEM_STATUS`) and its
    /// optional message (`SYSTEM_STATUS_MESSAGE`), as configured. Both are
    /// validated at startup by `runtime::config`; absent means operational.
    pub system_status: Option<String>,
    pub system_status_message: Option<String>,
    /// Comma-separated `ALLOWED_HOSTS`: the `Host` authorities served besides
    /// loopback. Unset or blank turns the check off; a malformed value stops
    /// the start (see `runtime::host`).
    pub allowed_hosts: Option<String>,
    /// The market write settings (`AUTO_MATCHING_ENABLED`, the six
    /// `MARKET_SUPPORT_*` keys and the conversion collector). Absent keys keep
    /// Python's defaults.
    pub market_write: runtime::market_write::MarketWriteOptions,
    /// `OFFBOARDING_ENABLED`: the release switch of the individual offboarding
    /// command, its preview, the obligation list and the responsible-person
    /// reassignment. Off unless the deployed environment turns it on; while
    /// off, no router mounts any of these routes (see `runtime::offboarding`).
    pub offboarding_enabled: bool,
    pub agent: runtime::agent_config::AgentOptions,
    /// `DESK_V2_*`: the desk switches and settings. Off unless the runtime
    /// environment turns them on; see `runtime::desk_config`.
    pub desk: runtime::desk_config::DeskOptions,
}

fn read_admission_default() -> u32 {
    DEFAULT_READ_ADMISSION_SLOTS
}

fn kyc_gate_default() -> bool {
    true
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct MarketPolicy {
    pub source_sha: String,
    pub products: Vec<ProductPolicy>,
    pub points: Vec<PointPolicy>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct ProductPolicy {
    pub id: uuid::Uuid,
    pub code: String,
    pub name: String,
    pub fuel_type: String,
    pub fuel_grade: String,
    pub execution_mode: String,
    pub lanes: Vec<uuid::Uuid>,
    pub qualification_profile: String,
    /// Fixed-biofuel ASK contract (`BIOFUEL_SPECIFICATION_STANDARDS` in the
    /// Python oracle). Absent for every product without a fixed standard; it
    /// is data, so no executable source names a product.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub specification_standard: Option<String>,
    pub display_order: u32,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct PointPolicy {
    pub id: uuid::Uuid,
    pub name: String,
    pub region: String,
    pub timezone: String,
    pub display_order: u32,
}

pub fn compiled_sha() -> &'static str {
    env!("VERDAXIS_BUILD_SHA")
}

pub fn verify_release(value: &str) -> Result<(), &'static str> {
    if value == compiled_sha() {
        Ok(())
    } else {
        Err("release identity mismatch")
    }
}

/// Pure party admission predicates; no market write authority or connection.
pub use order_write::party_policy as market_party_policy;

pub use order_write::matching as market_matching;
/// The trusted watchlist producer: release activation, the serving-process
/// consumer and the operator watermark bootstrap.
pub use order_write::producer as watchlist_producer;
#[cfg(feature = "contract-tests")]
pub use order_write::test_contract as market_contract;
pub use order_write::{MarketErrorCode, MarketWriteError};

/// Sealed market command entry points; no connection or authority constructor.
pub mod market_commands {
    pub use crate::order_write::dismiss_suggestion;
}

pub mod market_support {
    pub use crate::order_write::effects::AuditContext;
    pub use crate::order_write::support::*;
    pub use crate::routes::support::{SupportState, router};
}

/// Narrow component entry points; no serving route is mounted here.
pub(crate) mod market_orders {
    pub(crate) use crate::order_write::effects::AuditContext;
    pub(crate) use crate::order_write::orders::{OrderRequest, dispatch, refusal};
    pub(crate) use crate::order_write::{MarketErrorCode, MarketWriteError};
}

/// Narrow trade component types; transaction and connection ownership stay sealed.
pub mod market_trades {
    pub(crate) use crate::order_write::effects::AuditContext;
    #[cfg(feature = "contract-tests")]
    pub(crate) use crate::order_write::idempotency_lock_key as contract_key;
    pub use crate::order_write::trades::{TradeCreate, TradePage, project_trade};
    pub(crate) use crate::order_write::trades::{TradeRequest, dispatch};
    pub use crate::order_write::{MarketErrorCode, MarketWriteError};
}

/// Administrator freeze types and sealed command entry point.
pub mod market_freeze {
    pub(crate) use crate::order_write::effects::AuditContext;
    pub(crate) use crate::order_write::freeze::{FreezeCommand, FreezeInput, execute_freeze};
    pub use crate::order_write::freeze::{
        FreezeRequest, FreezeResponse, FrozenPage, UnfreezeRequest,
    };
    pub use crate::order_write::{MarketErrorCode, MarketWriteError};
}

/// Administrator obligation list and responsible-person reassignment types
/// and sealed command entry point.
pub mod market_reassignment {
    pub(crate) use crate::order_write::effects::AuditContext;
    pub use crate::order_write::reassignment::{
        AUDIT_ACTION, CASE_REFERENCE_MAX_LENGTH, CASE_REFERENCE_PREFIXES, CaseReference,
        EVENT_TYPE, OBLIGATION_PAGE_LIMIT, ObligationPage, REQUEST_BODY_LIMIT_BYTES,
        ReassignRequest, ResponsibleSide,
    };
    pub(crate) use crate::order_write::reassignment::{
        ReassignmentCommand, ReassignmentInput, execute_reassignment,
    };
    pub use crate::order_write::{MarketErrorCode, MarketWriteError};
}

/// Narrow lifecycle component interface; transaction ownership stays sealed.
pub mod market_lifecycle {
    pub(crate) use crate::order_write::effects::AuditContext;
    pub use crate::order_write::trade_lifecycle::{
        Delivery, LifecycleAction, delivery_amounts, lifecycle_hash, settlement_hash,
    };
    pub(crate) use crate::order_write::trade_lifecycle::{
        LifecycleRequest, authenticate_request, dispatch,
    };
    #[cfg(feature = "contract-tests")]
    pub use crate::order_write::trade_lifecycle::{
        ReceiptCollision, contract_authorize, contract_empty_notification_effect,
        contract_invalid_benchmark, contract_terms_status,
    };
    pub(crate) use crate::order_write::trade_lifecycle::{
        SettlementRequest, authenticate_settlement, dispatch_settlement,
    };
    pub use crate::order_write::{MarketErrorCode, MarketWriteError};
}

/// Narrow amendment component types; the sealed owner keeps the transaction.
pub(crate) mod market_amend {
    pub(crate) use crate::order_write::amend::{AmendBody, AmendRequest, dispatch};
    pub(crate) use crate::order_write::effects::AuditContext;
    pub(crate) use crate::order_write::{MarketErrorCode, MarketWriteError};
}

/// Inventory publication's sealed component interface.
pub(crate) mod market_publish {
    pub(crate) use crate::order_write::effects::AuditContext;
    pub(crate) use crate::order_write::inventory::{PublishRequest, publish};
    #[cfg(feature = "contract-tests")]
    pub(crate) fn publication_hash(item: uuid::Uuid) -> String {
        crate::order_write::idempotency_request_hash(
            &crate::order_write::Canonical::from_json(
                &serde_json::json!({"inventory_item_id":item}),
            )
            .unwrap(),
        )
        .unwrap()
    }
    pub(crate) use crate::order_write::{MarketErrorCode, MarketWriteError};
}

/// Sealed order-entry component interface; no raw transaction is exported.
pub(crate) mod market_create {
    pub(crate) use crate::order_write::effects::AuditContext;
    #[cfg(feature = "contract-tests")]
    pub(crate) use crate::order_write::idempotency_lock_key as contract_key;
    pub(crate) use crate::order_write::order_create::{
        CreateRequest, dispatch, dispatch_with_permit, product_minimum_lot,
    };
    pub(crate) use crate::order_write::{
        Canonical, MarketErrorCode, MarketWriteError, OrderQuantity, Price, command_request_hash,
        idempotency_request_hash,
    };
}
