//! Owned stream startup, supervision and shutdown in the serving process.

use std::{sync::Arc, time::Duration};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;

use super::{
    bus::{StreamHub, Terminal},
    dispatch::{Dispatch, PgDispatchStore},
    election::SessionSettings,
    heartbeat::HeartbeatStatus,
    http::Streams,
    policy::{self, StreamPolicy},
    price_alerts::{self, PriceAlertFeed, PriceAlertSink},
};
use crate::AppState;

/// The stream tables exist from this checkpoint on; every later checkpoint keeps them.
pub const STREAM_REVISION: &str = "sse_20261021_replay_floor";

/// Schema capability is independent of this release's startup admissions.
/// Historical checkpoints describe the same tables adopted by sqlx version 1.
pub fn schema_has_streams(revision: &str) -> bool {
    matches!(
        revision,
        STREAM_REVISION
            | "p5_20261020_read_indexes"
            | "p89_20261022_watchlist_producer"
            | "p89_20261022_trade_freeze"
            | "ob_20261031_offboarding"
            | "sqlx_1"
            | "sqlx_2"
            | "sqlx_3"
            | "sqlx_4"
            | "sqlx_5"
            | "sqlx_6"
            | "sqlx_7"
            | "sqlx_8"
            | "sqlx_9"
            | "sqlx_10"
    )
}
/// Wait between attempts to bring the streams back. Attempts never run out: a
/// slow host start must not leave the streams off until someone restarts the
/// process.
const RETRY_DELAY: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
pub struct CapacityConfig {
    pub per_channel: usize,
    pub process: usize,
    pub queue: usize,
    pub page_rows: usize,
    pub page_bytes: usize,
    pub event_bytes: usize,
}

impl Default for CapacityConfig {
    fn default() -> Self {
        Self {
            per_channel: policy::MAX_CHANNEL_SUBSCRIBERS,
            process: policy::MAX_PROCESS_SUBSCRIBERS,
            queue: policy::MAX_QUEUED_EVENTS,
            page_rows: policy::MAX_PAGE_ROWS,
            page_bytes: policy::MAX_PAGE_BYTES,
            event_bytes: policy::MAX_EVENT_BYTES,
        }
    }
}

impl CapacityConfig {
    pub fn policy(self) -> Result<StreamPolicy, &'static str> {
        if self.page_rows != policy::MAX_PAGE_ROWS
            || self.page_bytes != policy::MAX_PAGE_BYTES
            || self.event_bytes != policy::MAX_EVENT_BYTES
        {
            return Err("stream store bounds must match the compiled policy");
        }
        StreamPolicy::new(self.per_channel, self.process, self.queue)
            .map_err(|_| "stream subscriber limits are outside the compiled policy")
    }
}

pub fn enabled(config: &crate::Config) -> bool {
    config
        .prepared_budget
        .as_deref()
        .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
        .is_some_and(|budget| budget.get("stream_listener").and_then(|v| v.as_u64()) == Some(1))
}

pub fn ready(state: &AppState) -> bool {
    !enabled(&state.config)
        || state
            .streams
            .as_ref()
            .is_some_and(|streams| streams.hub.is_available())
}

/// Drop requests cancellation; explicit shutdown also waits for session release.
pub struct StreamRuntime {
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
    alerts: Option<JoinHandle<()>>,
    hub: StreamHub,
    producer_wake: Arc<Notify>,
}

impl StreamRuntime {
    /// A process-lifetime signal raised after each committed sequence
    /// assignment wake, for the watchlist producer. It survives dispatch
    /// cycle restarts; a stored permit means no wake is lost.
    pub fn producer_wake(&self) -> Arc<Notify> {
        self.producer_wake.clone()
    }

    pub async fn shutdown(mut self) {
        self.hub.set_available(false, Terminal::Shutdown);
        self.stop.send_replace(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        if let Some(alerts) = self.alerts.take() {
            let _ = alerts.await;
        }
    }
}

impl Drop for StreamRuntime {
    fn drop(&mut self) {
        self.hub.set_available(false, Terminal::Shutdown);
        self.stop.send_replace(true);
    }
}

/// Publish a stable, unavailable holder before any database I/O. A failed
/// start and a later loss both retry until they succeed or the process stops.
pub async fn start_streams(
    state: &mut AppState,
    capacity: CapacityConfig,
) -> Option<StreamRuntime> {
    if !enabled(&state.config) {
        return None;
    }
    let config = &state.config;
    let policy = capacity.policy().ok()?;
    let options = &config.phase2;
    let verification = crate::auth::VerificationSettings::new(
        options
            .jwt_secret
            .clone()
            .filter(|secret| secret.len() >= 32)?,
        options.jwt_secret_previous.clone(),
        options
            .jwt_issuer
            .clone()
            .filter(|value| !value.is_empty())?,
        options
            .jwt_audience
            .clone()
            .filter(|value| !value.is_empty())?,
    );
    let heartbeat = HeartbeatStatus::parse(
        options.system_status.as_deref(),
        options.system_status_message.as_deref(),
    )
    .ok()?;
    let hub = StreamHub::new(policy);
    hub.set_available(false, Terminal::Unavailable);
    state.streams = Some(Arc::new(Streams {
        hub: hub.clone(),
        verification,
        heartbeat,
    }));
    let (stop, shutdown) = watch::channel(false);
    let task_hub = hub.clone();
    let config = state.config.clone();
    let read = state.pools.read.clone();
    // One evaluator task for the process lifetime. Dispatch cycles come and
    // go; each one offers executed trades to this same queue.
    let (alert_feed, alerts) = price_alerts::spawn(read.clone(), stop.subscribe());
    let initial = initialize(&config, &read, &hub, &alert_feed).await;
    if initial.is_ok() {
        hub.set_available(true, Terminal::Unavailable);
    }
    let producer_wake = Arc::new(Notify::new());
    let cycle_producer_wake = producer_wake.clone();
    let task = tokio::spawn(async move {
        supervise(
            config,
            read,
            task_hub,
            alert_feed,
            shutdown,
            initial,
            cycle_producer_wake,
        )
        .await;
    });
    Some(StreamRuntime {
        stop,
        task: Some(task),
        alerts: Some(alerts),
        hub,
        producer_wake,
    })
}

type Initialized = Result<
    (
        SessionSettings,
        Dispatch<PriceAlertSink<StreamHub>>,
        super::election::ElectionSession,
    ),
    (),
>;

async fn initialize(
    config: &crate::Config,
    read: &sqlx::PgPool,
    hub: &StreamHub,
    alert_feed: &PriceAlertFeed,
) -> Initialized {
    if !schema_has_streams(&config.migration_revision) {
        return Err(());
    }
    crate::runtime::config::validate_prepared_budget(
        config,
        config.prepared_budget.as_deref().ok_or(())?,
    )
    .map_err(|_| ())?;
    let settings = SessionSettings::from_config(config).map_err(|_| ())?;
    let mut store = PgDispatchStore::new(read.clone());
    let sink = PriceAlertSink::new(hub.clone(), alert_feed.clone());
    let dispatch = Dispatch::initialize(&mut store, sink)
        .await
        .map_err(|_| ())?;
    let session = super::election::ElectionSession::open(&settings)
        .await
        .map_err(|_| ())?;
    Ok((settings, dispatch, session))
}

async fn stopping(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stop| *stop).await;
}

struct AvailabilityGuard(StreamHub);

impl Drop for AvailabilityGuard {
    fn drop(&mut self) {
        self.0.set_available(false, Terminal::Unavailable);
    }
}

async fn supervise(
    config: Arc<crate::Config>,
    read: sqlx::PgPool,
    hub: StreamHub,
    alert_feed: PriceAlertFeed,
    mut shutdown: watch::Receiver<bool>,
    initial: Initialized,
    producer_wake: Arc<Notify>,
) {
    let mut initial = Some(initial);
    let _availability = AvailabilityGuard(hub.clone());
    loop {
        // Only the first pass has a result already; every later pass is a retry.
        let initialized = if let Some(initial) = initial.take() {
            initial
        } else {
            let retry = async {
                tokio::time::sleep(RETRY_DELAY).await;
                initialize(&config, &read, &hub, &alert_feed).await
            };
            tokio::select! {
                biased;
                () = stopping(&mut shutdown) => return,
                result = retry => result,
            }
        };
        let (settings, mut dispatch, session) = match initialized {
            Ok(parts) => parts,
            Err(()) => {
                hub.set_available(false, Terminal::Unavailable);
                tracing::warn!(
                    reason = "stream_unavailable",
                    "stream initialization unavailable"
                );
                continue;
            }
        };
        hub.set_available(true, Terminal::Unavailable);
        tracing::info!("streams available");
        let (cycle_stop, cycle_shutdown) = watch::channel(false);
        let wake = Arc::new(Notify::new());
        let (sender, mut receiver) = mpsc::channel(1);
        let mut election = tokio::spawn(super::election::run_election_with_session(
            settings.clone(),
            Some(session),
            wake.clone(),
            cycle_shutdown.clone(),
        ));
        let mut store = PgDispatchStore::new(read.clone());
        let drain_hub = hub.clone();
        let mut drain = tokio::spawn(async move {
            let _availability = AvailabilityGuard(drain_hub);
            dispatch
                .run(&mut store, &mut receiver, &mut cycle_shutdown.clone())
                .await
        });
        let bridge_stop = cycle_stop.subscribe();
        let bridge_producer_wake = producer_wake.clone();
        let bridge = tokio::spawn(async move {
            let mut stop = bridge_stop;
            loop {
                tokio::select! {
                    biased;
                    () = stopping(&mut stop) => break,
                    () = wake.notified() => {
                        let _ = sender.try_send(());
                        bridge_producer_wake.notify_one();
                    }
                }
            }
        });
        let failed_part = tokio::select! {
            biased;
            () = stopping(&mut shutdown) => None,
            _ = &mut election => Some("election"),
            _ = &mut drain => Some("dispatch"),
        };
        hub.set_available(
            false,
            if failed_part.is_some() {
                Terminal::Unavailable
            } else {
                Terminal::Shutdown
            },
        );
        cycle_stop.send_replace(true);
        // A finished JoinHandle must not be polled twice.
        if !election.is_finished() {
            let _ = election.await;
        }
        if !drain.is_finished() {
            let _ = drain.await;
        }
        let _ = bridge.await;
        let Some(part) = failed_part else {
            return;
        };
        tracing::warn!(part, "streams stopped; retrying");
    }
}
