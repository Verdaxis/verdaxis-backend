//! W02, W03 and W11: the default radar and custom container writes.
//!
//! Every write holds the actor's user-row lock from authentication to commit.
//! The custom container writes hold it exclusively, so the container cap needs no
//! further locking. The radar shares it with other reads, and the unique index
//! `uq_watchlists_user_default_radar` keeps one radar per user. Its summary is
//! read after the commit, without the lock.
use super::http::{WatchlistState, WriteControls, not_found, refusal, run, summary_response};
use super::validation::{parse_body, path_uuid, unprocessable, validate_create};
use crate::ApiError;
use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

const MAX_WATCHLISTS_PER_USER: i64 = 10;
const DEFAULT_RADAR_NAME: &str = "Market Radar";

/// The actor's one default radar. Python selects first and inserts only when
/// none exists; a concurrent insert resolves to the winner's row.
async fn ensure_radar(
    connection: &mut PgConnection,
    actor: Uuid,
    controls: &mut WriteControls,
) -> Result<Uuid, sqlx::Error> {
    const SELECT: &str =
        "SELECT id FROM watchlists WHERE user_id=$1 AND kind='RADAR_DEFAULT' LIMIT 1";
    if let Some(row) = sqlx::query(SELECT)
        .bind(actor)
        .fetch_optional(&mut *connection)
        .await?
    {
        return row.try_get("id");
    }
    let inserted = sqlx::query(
        "INSERT INTO watchlists(id,user_id,name,kind,created_at) \
         VALUES($1,$2,$3,'RADAR_DEFAULT',$4) ON CONFLICT DO NOTHING RETURNING id",
    )
    .bind(controls.next_id())
    .bind(actor)
    .bind(DEFAULT_RADAR_NAME)
    .bind(controls.now())
    .fetch_optional(&mut *connection)
    .await?;
    match inserted {
        Some(row) => row.try_get("id"),
        None => sqlx::query(SELECT)
            .bind(actor)
            .fetch_one(&mut *connection)
            .await?
            .try_get("id"),
    }
}

/// W02: ensure the default radar, commit it, then return its summary. A failed
/// summary is a response, never a reason to undo the radar.
pub(super) async fn radar(State(state): State<WatchlistState>, headers: HeaderMap) -> Response {
    let mut controls = state.settings.controls_for(&headers);
    let now = Utc::now();
    let fail_summary = controls.fail_summary;
    let ensured = run(
        &state,
        &headers,
        "POST",
        "/api/watchlists/me",
        move |transaction| {
            Box::pin(async move {
                let actor = transaction.actor().id;
                let radar = ensure_radar(transaction.connection(), actor, &mut controls)
                    .await
                    .map_err(|_| ApiError::database())?;
                Ok((actor, radar))
            })
        },
    )
    .await;
    match ensured {
        Ok(_) if fail_summary => ApiError::database().into_response(),
        Ok((actor, radar)) => summary_response(&state, now, actor, radar).await,
        Err(response) => response,
    }
}

/// W03: a custom container, limited to ten per user of any kind.
pub(super) async fn create(
    State(state): State<WatchlistState>,
    headers: HeaderMap,
    raw: Bytes,
) -> Response {
    // JSON syntax is refused before authentication, as FastAPI reads the body first.
    let body = match parse_body(&raw) {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let mut controls = state.settings.controls_for(&headers);
    let result = run(&state, &headers, "POST", "/api/watchlists", move |transaction| {
        Box::pin(async move {
            let name = validate_create(&body).map_err(unprocessable)?;
            let actor = transaction.actor().id;
            let existing: i64 =
                sqlx::query_scalar("SELECT count(id) FROM watchlists WHERE user_id=$1")
                    .bind(actor)
                    .fetch_one(&mut *transaction.connection())
                    .await
                    .map_err(|_| ApiError::database())?;
            if existing >= MAX_WATCHLISTS_PER_USER {
                return Err(refusal(
                    StatusCode::BAD_REQUEST,
                    "Maximum of 10 watchlists allowed",
                ));
            }
            let id = controls.next_id();
            let created_at: DateTime<Utc> = sqlx::query_scalar(
                "INSERT INTO watchlists(id,user_id,name,kind,created_at) \
                 VALUES($1,$2,$3,'CUSTOM',$4) RETURNING created_at",
            )
            .bind(id)
            .bind(actor)
            .bind(&name)
            .bind(controls.now())
            .fetch_one(&mut *transaction.connection())
            .await
            .map_err(|_| ApiError::database())?;
            Ok(json!({"id":id,"name":name,"entry_count":0,"entries":[],"created_at":created_at}))
        })
    })
    .await;
    match result {
        Ok(value) => (StatusCode::CREATED, Json(value)).into_response(),
        Err(response) => response,
    }
}

/// W11: delete a custom container and everything under it. Entries have no
/// database cascade, so every child table is cleared explicitly, children first.
pub(super) async fn delete(
    State(state): State<WatchlistState>,
    headers: HeaderMap,
    Path(raw): Path<String>,
) -> Response {
    let result = run(
        &state,
        &headers,
        "DELETE",
        "/api/watchlists/{watchlist_id}",
        move |transaction| {
            Box::pin(async move {
                let id =
                    path_uuid("watchlist_id", &raw).map_err(|item| unprocessable(vec![item]))?;
                let actor = transaction.actor().id;
                let kind: Option<String> = sqlx::query_scalar(
                    "SELECT kind::text FROM watchlists WHERE id=$1 AND user_id=$2",
                )
                .bind(id)
                .bind(actor)
                .fetch_optional(&mut *transaction.connection())
                .await
                .map_err(|_| ApiError::database())?;
                match kind.as_deref() {
                    None => return Err(not_found("Watchlist not found")),
                    Some("RADAR_DEFAULT") => {
                        return Err(refusal(
                            StatusCode::BAD_REQUEST,
                            "The Market Radar container cannot be deleted",
                        ));
                    }
                    Some(_) => {}
                }
                for statement in [
                    "DELETE FROM watchlist_events WHERE watchlist_id=$1",
                    "DELETE FROM watchlist_targets WHERE watchlist_id=$1",
                    "DELETE FROM watchlist_entries WHERE watchlist_id=$1",
                    "DELETE FROM watchlists WHERE id=$1",
                ] {
                    sqlx::query(statement)
                        .bind(id)
                        .execute(&mut *transaction.connection())
                        .await
                        .map_err(|_| ApiError::database())?;
                }
                Ok(())
            })
        },
    )
    .await;
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(response) => response,
    }
}
