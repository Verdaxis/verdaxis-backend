//! Device logout; cookie removal is independent of transaction outcome.
//!
//! A device logout revokes, in the same transaction, the desk Web Push
//! subscriptions of each user whose session it ends and who has no live
//! session left on any device. A user who is still signed in on another
//! device keeps that device's alerts; the signing-out browser removes its own
//! subscription (the frontend's desk push sign-out). Password reset,
//! credential revocation and offboarding still revoke every subscription of
//! the account (`offboarding::revoke_account_credentials`).
use crate::{
    ApiError,
    auth::{
        cookies::AuthCookies,
        error::{AuthCode, AuthFailure},
        lock::WriteConflict,
        offboarding::revoke_push_subscriptions_of,
        origin::require_trusted_origin,
        store,
        token_bytes::token_digest,
    },
};
use axum::{
    Router,
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use axum_extra::extract::CookieJar;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use serde_json::Value;
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;
#[derive(Clone)]
pub struct LogoutState {
    pool: PgPool,
    environment: String,
    keys: Arc<Vec<DecodingKey>>,
    issuer: String,
    audience: String,
    #[cfg(feature = "contract-tests")]
    pub device_locked: Option<Arc<tokio::sync::Barrier>>,
}
impl LogoutState {
    pub fn new(
        pool: PgPool,
        environment: &str,
        secret: &str,
        previous: Option<&str>,
        issuer: &str,
        audience: &str,
    ) -> Self {
        Self {
            pool,
            environment: environment.into(),
            keys: Arc::new(
                std::iter::once(secret)
                    .chain(previous)
                    .map(|s| DecodingKey::from_secret(s.as_bytes()))
                    .collect(),
            ),
            issuer: issuer.into(),
            audience: audience.into(),
            #[cfg(feature = "contract-tests")]
            device_locked: None,
        }
    }
}
pub fn router(state: LogoutState) -> Router {
    Router::new()
        .route("/api/auth/logout", post(logout))
        .route("/api/auth/logout/", post(logout))
        .with_state(state)
}
async fn logout(State(state): State<LogoutState>, jar: CookieJar, request: Request) -> Response {
    let presented = AuthCookies::read(&jar);
    let cleared = AuthCookies::for_environment(&state.environment).clear(jar);
    let headers = request.headers().clone();
    drop(request);
    let result = async {
        require_trusted_origin(
            &headers,
            &state.environment,
            presented.cookie_authenticated(),
        )
        .map_err(|_| ApiError::from(AuthFailure::new(AuthCode::BrowserOriginRejected)))?;
        let family = presented
            .refresh
            .as_deref()
            .and_then(|token| legacy_family(&state, token));
        let device = presented.valid_device().map(token_digest);
        if device.is_none() && family.is_none() {
            return Ok(());
        }
        for attempt in 0..2 {
            let result = async {
                let mut tx = state.pool.begin().await?;
                sqlx::query("SET TRANSACTION READ WRITE")
                    .execute(&mut *tx)
                    .await?;
                if let Some(device) = &device {
                    store::lock_device(&mut tx, device).await?;
                    #[cfg(feature = "contract-tests")]
                    if let Some(barrier) = &state.device_locked {
                        barrier.wait().await;
                        barrier.wait().await;
                    }
                    let presented_family = family.map(|(_, f)| f);
                    let users = device_session_users(&mut tx, device, presented_family).await?;
                    store::revoke_device_families(&mut tx, device, presented_family).await?;
                    revoke_push_of_signed_out_users(&mut tx, &users).await?;
                } else if let Some((user, family)) = family {
                    revoke_legacy_family(&mut tx, user, family).await?;
                }
                tx.commit().await
            }
            .await;
            match result {
                Ok(()) => return Ok(()),
                Err(error) if attempt == 0 && error.is_write_conflict() => continue,
                Err(_) => {
                    return Err(ApiError {
                        status: StatusCode::SERVICE_UNAVAILABLE,
                        ..ApiError::database()
                    });
                }
            }
        }
        Err(ApiError::database())
    }
    .await;
    let response = match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error.into_response(),
    };
    (cleared, response).into_response()
}
async fn revoke_legacy_family(
    conn: &mut sqlx::PgConnection,
    user: Uuid,
    family: Uuid,
) -> Result<(), sqlx::Error> {
    store::lock_user(conn, user).await?;
    store::revoke_family(conn, user, family).await?;
    revoke_push_of_signed_out_users(conn, &[user]).await
}

/// Revoke the desk push subscriptions of each of `users` who has no live
/// refresh session left, after this transaction revoked the device's
/// sessions. The user rows are locked in id order after the device lock (the
/// order of `auth::lock`), so of two concurrent logouts of one user's last
/// two devices, the later one sees the earlier one's revocation and revokes
/// the subscriptions.
async fn revoke_push_of_signed_out_users(
    conn: &mut sqlx::PgConnection,
    users: &[Uuid],
) -> Result<(), sqlx::Error> {
    let mut ordered = users.to_vec();
    ordered.sort_unstable();
    ordered.dedup();
    for user in &ordered {
        store::lock_user(conn, *user).await?;
    }
    let signed_out: Vec<Uuid> = sqlx::query_scalar(
        "SELECT u.id FROM unnest($1::uuid[]) AS u(id) \
         WHERE NOT EXISTS (SELECT 1 FROM refresh_sessions s \
           WHERE s.user_id = u.id AND NOT s.revoked AND s.expires_at > now())",
    )
    .bind(&ordered)
    .fetch_all(&mut *conn)
    .await?;
    revoke_push_subscriptions_of(conn, &signed_out).await?;
    Ok(())
}

/// The users whose live sessions this device logout ends: the live families
/// bound to the device and the presented family. The caller holds the device
/// lock, so no session of the device starts before the revocation.
async fn device_session_users(
    conn: &mut sqlx::PgConnection,
    device_hash: &str,
    presented_family: Option<Uuid>,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT DISTINCT user_id FROM refresh_sessions \
         WHERE NOT revoked AND (device_id_hash = $1 OR family_id = $2)",
    )
    .bind(device_hash)
    .bind(presented_family)
    .fetch_all(conn)
    .await
}

fn legacy_family(state: &LogoutState, token: &str) -> Option<(Uuid, Uuid)> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.set_issuer(&[&state.issuer]);
    validation.set_audience(&[&state.audience]);
    validation.leeway = 0;
    let claims = state
        .keys
        .iter()
        .find_map(|key| decode::<Value>(token, key, &validation).ok())?
        .claims;
    if claims.get("type")?.as_str()? != "refresh" {
        return None;
    }
    Some((
        Uuid::parse_str(claims.get("sub")?.as_str()?).ok()?,
        Uuid::parse_str(claims.get("family_id")?.as_str()?).ok()?,
    ))
}
