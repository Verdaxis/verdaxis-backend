//! Passkey routes on the disposable desk database with deployed ACLs.
//!
//! A software authenticator answers each ceremony. Run by
//! `run_desk_postgres.sh`; every case starts from emptied desk tables.
#![cfg(feature = "contract-tests")]

#[path = "support/desk_fixture.rs"]
mod desk_fixture;
#[path = "support/passkey_authenticator.rs"]
mod passkey_authenticator;

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};
use uuid::Uuid;

use desk_fixture::{DESK, DeskFixture, ORIGIN};
use passkey_authenticator::PasskeyAuthenticator;

fn path(tail: &str) -> String {
    format!("{DESK}/webauthn/{tail}")
}

/// Register `passkey` for `user`; `start_body` may carry the step-up of an
/// additional passkey. The finish answer.
async fn register(
    f: &DeskFixture,
    user: Uuid,
    passkey: &PasskeyAuthenticator,
    start_body: Value,
) -> (StatusCode, Value) {
    let (status, start) = f
        .send(
            Method::POST,
            &path("register/start"),
            Some(user),
            Some(start_body),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{start}");
    let finish = passkey.register(&start, "Work phone");
    f.send(
        Method::POST,
        &path("register/finish"),
        Some(user),
        Some(finish),
    )
    .await
}

/// `register/start` for `user` with `body`; the start answer.
async fn register_start(f: &DeskFixture, user: Uuid, body: Value) -> Value {
    let (status, start) = f
        .send(
            Method::POST,
            &path("register/start"),
            Some(user),
            Some(body),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{start}");
    start
}

/// `register/finish` of `passkey` for the ceremony `start`; the answer.
async fn register_finish(
    f: &DeskFixture,
    user: Uuid,
    passkey: &PasskeyAuthenticator,
    start: &Value,
) -> (StatusCode, Value) {
    let finish = passkey.register(start, "Spare key");
    f.send(
        Method::POST,
        &path("register/finish"),
        Some(user),
        Some(finish),
    )
    .await
}

/// Register the first passkey of `user`; its row id.
async fn register_first(f: &DeskFixture, user: Uuid, passkey: &PasskeyAuthenticator) -> String {
    let (status, finished) = register(f, user, passkey, json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{finished}");
    finished["credential"]["id"].as_str().unwrap().to_owned()
}

/// Start a step-up challenge; the answer.
async fn step_up(f: &DeskFixture, user: Uuid, purpose: &str, target: &str) -> Value {
    let (status, start) = f
        .send(
            Method::POST,
            &path("step-up/start"),
            Some(user),
            Some(json!({"purpose": purpose, "target_id": target})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{start}");
    start
}

async fn credentials(f: &DeskFixture, user: Uuid) -> Vec<Value> {
    let (status, body) = f
        .send(Method::GET, &path("credentials"), Some(user), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["credentials"].as_array().unwrap().clone()
}

async fn has_passkey(f: &DeskFixture, user: Uuid) -> bool {
    let (status, body) = f
        .send(
            Method::GET,
            &format!("{DESK}/capabilities"),
            Some(user),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["has_passkey"].as_bool().unwrap()
}

/// Remove a passkey with an optional assertion; the answer.
async fn revoke(
    f: &DeskFixture,
    user: Uuid,
    credential: &str,
    assertion: Option<Value>,
) -> (StatusCode, Value) {
    let body = assertion.map(|assertion| json!({"webauthn_assertion": assertion}));
    f.send(
        Method::DELETE,
        &path(&format!("credentials/{credential}")),
        Some(user),
        body,
    )
    .await
}

fn refusal_code(body: &Value) -> &str {
    body["detail"]["code"].as_str().unwrap_or_default()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_passkey_registers_lists_and_shows_in_the_capabilities() {
    let f = DeskFixture::new().await;
    assert!(!has_passkey(&f, f.buyer).await);
    let (status, start) = f
        .send(
            Method::POST,
            &path("register/start"),
            Some(f.buyer),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{start}");
    let options = &start["options"];
    assert_eq!(options["rp"]["id"], desk_fixture::RP_ID);
    assert_eq!(options["pubKeyCredParams"][0]["alg"], -7);
    assert_eq!(
        options["authenticatorSelection"]["userVerification"],
        "required"
    );
    assert_eq!(options["attestation"], "none");
    assert_eq!(options["timeout"], 60_000);
    let passkey = PasskeyAuthenticator::new(ORIGIN);
    let finish = passkey.register(&start, "Work phone");
    let (status, finished) = f
        .send(
            Method::POST,
            &path("register/finish"),
            Some(f.buyer),
            Some(finish.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{finished}");
    assert_eq!(finished["credential"]["label"], "Work phone");
    // The registration challenge is single-use.
    let (status, replayed) = f
        .send(
            Method::POST,
            &path("register/finish"),
            Some(f.buyer),
            Some(finish),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{replayed}");
    assert_eq!(refusal_code(&replayed), "WEBAUTHN_CHALLENGE_INVALID");
    let listed = credentials(&f, f.buyer).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["id"], finished["credential"]["id"]);
    assert!(has_passkey(&f, f.buyer).await);
    let audited = f
        .count("SELECT count(*) FROM public.desk_audit_events WHERE kind = 'passkey_registered'")
        .await;
    assert_eq!(audited, 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_registration_from_another_origin_is_refused() {
    let f = DeskFixture::new().await;
    let passkey = PasskeyAuthenticator::new("https://evil.example.test");
    let (status, refused) = register(&f, f.buyer, &passkey, json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refusal_code(&refused), "WEBAUTHN_REGISTRATION_INVALID");
    assert!(credentials(&f, f.buyer).await.is_empty());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_second_passkey_needs_a_step_up_and_the_assertion_is_single_use() {
    let f = DeskFixture::new().await;
    let mut first = PasskeyAuthenticator::new(ORIGIN);
    register_first(&f, f.buyer, &first).await;
    // A stolen session alone cannot add a passkey.
    let (status, refused) = f
        .send(
            Method::POST,
            &path("register/start"),
            Some(f.buyer),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refusal_code(&refused), "WEBAUTHN_REQUIRED");
    let challenge = step_up(&f, f.buyer, "register", "add-credential").await;
    let assertion = first.assert(&challenge);
    let second = PasskeyAuthenticator::new(ORIGIN);
    let body = json!({"webauthn_assertion": assertion});
    let (status, finished) = register(&f, f.buyer, &second, body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{finished}");
    assert_eq!(credentials(&f, f.buyer).await.len(), 2);
    // The same assertion cannot authorize a second addition.
    let (status, replayed) = f
        .send(
            Method::POST,
            &path("register/start"),
            Some(f.buyer),
            Some(body),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{replayed}");
    assert_eq!(refusal_code(&replayed), "WEBAUTHN_CHALLENGE_INVALID");
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_step_up_is_bound_to_its_purpose_and_target() {
    let f = DeskFixture::new().await;
    let mut passkey = PasskeyAuthenticator::new(ORIGIN);
    let credential = register_first(&f, f.buyer, &passkey).await;
    let target = format!("revoke-credential:{credential}");
    let other_purpose = step_up(&f, f.buyer, "confirm_proposal", &target).await;
    let (status, refused) = revoke(
        &f,
        f.buyer,
        &credential,
        Some(passkey.assert(&other_purpose)),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refusal_code(&refused), "WEBAUTHN_CHALLENGE_INVALID");
    let other_target = step_up(&f, f.buyer, "register", "revoke-credential:other").await;
    let (status, refused) = revoke(
        &f,
        f.buyer,
        &credential,
        Some(passkey.assert(&other_target)),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refusal_code(&refused), "WEBAUTHN_CHALLENGE_INVALID");
    let (status, refused) = f
        .send(
            Method::POST,
            &path("step-up/start"),
            Some(f.buyer),
            Some(json!({"purpose": "approve_everything", "target_id": target})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(credentials(&f, f.buyer).await.len(), 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn an_expired_step_up_challenge_is_refused() {
    let f = DeskFixture::new().await;
    let mut passkey = PasskeyAuthenticator::new(ORIGIN);
    let credential = register_first(&f, f.buyer, &passkey).await;
    let target = format!("revoke-credential:{credential}");
    let challenge = step_up(&f, f.buyer, "register", &target).await;
    let challenge_id: Uuid = challenge["challenge_id"].as_str().unwrap().parse().unwrap();
    sqlx::query(
        "UPDATE public.desk_webauthn_challenges \
         SET expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(challenge_id)
    .execute(&f.admin)
    .await
    .unwrap();
    let (status, refused) =
        revoke(&f, f.buyer, &credential, Some(passkey.assert(&challenge))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refusal_code(&refused), "WEBAUTHN_CHALLENGE_INVALID");
    assert!(has_passkey(&f, f.buyer).await);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_sign_counter_that_goes_back_is_refused() {
    let f = DeskFixture::new().await;
    let passkey = PasskeyAuthenticator::new(ORIGIN);
    register_first(&f, f.buyer, &passkey).await;
    let challenge = step_up(&f, f.buyer, "register", "add-credential").await;
    let body = json!({"webauthn_assertion": passkey.assert_with_counter(&challenge, 5)});
    let (status, started) = f
        .send(
            Method::POST,
            &path("register/start"),
            Some(f.buyer),
            Some(body),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let stored: i64 = sqlx::query_scalar(
        "SELECT sign_count FROM public.desk_webauthn_credentials WHERE user_id = $1",
    )
    .bind(f.buyer)
    .fetch_one(&f.admin)
    .await
    .unwrap();
    assert_eq!(stored, 5);
    let challenge = step_up(&f, f.buyer, "register", "add-credential").await;
    let body = json!({"webauthn_assertion": passkey.assert_with_counter(&challenge, 3)});
    let (status, refused) = f
        .send(
            Method::POST,
            &path("register/start"),
            Some(f.buyer),
            Some(body),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refusal_code(&refused), "WEBAUTHN_ASSERTION_INVALID");
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn removing_a_passkey_needs_an_assertion_bound_to_that_passkey() {
    let f = DeskFixture::new().await;
    let mut passkey = PasskeyAuthenticator::new(ORIGIN);
    let credential = register_first(&f, f.buyer, &passkey).await;
    // A stolen bearer session alone cannot strip the passkey protection.
    let (status, refused) = revoke(&f, f.buyer, &credential, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refusal_code(&refused), "WEBAUTHN_REQUIRED");
    assert!(has_passkey(&f, f.buyer).await);
    let target = format!("revoke-credential:{credential}");
    let challenge = step_up(&f, f.buyer, "register", &target).await;
    let (status, revoked) =
        revoke(&f, f.buyer, &credential, Some(passkey.assert(&challenge))).await;
    assert_eq!(status, StatusCode::OK, "{revoked}");
    assert_eq!(revoked["revoked"]["id"], credential.as_str());
    assert!(credentials(&f, f.buyer).await.is_empty());
    assert!(!has_passkey(&f, f.buyer).await);
    let (status, gone) = revoke(&f, f.buyer, &credential, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{gone}");
    assert_eq!(refusal_code(&gone), "WEBAUTHN_CREDENTIAL_NOT_FOUND");
    let audited = f
        .count("SELECT count(*) FROM public.desk_audit_events WHERE kind = 'passkey_revoked'")
        .await;
    assert_eq!(audited, 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_second_bootstrap_registration_cannot_finish_after_the_first() {
    let f = DeskFixture::new().await;
    // Two ceremonies start while the account has no passkey.
    let first_start = register_start(&f, f.buyer, json!({})).await;
    let second_start = register_start(&f, f.buyer, json!({})).await;
    let first = PasskeyAuthenticator::new(ORIGIN);
    let (status, finished) = register_finish(&f, f.buyer, &first, &first_start).await;
    assert_eq!(status, StatusCode::CREATED, "{finished}");
    // The second one would add a passkey without the first one's approval.
    let second = PasskeyAuthenticator::new(ORIGIN);
    let (status, refused) = register_finish(&f, f.buyer, &second, &second_start).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refusal_code(&refused), "WEBAUTHN_CHALLENGE_INVALID");
    assert_eq!(credentials(&f, f.buyer).await.len(), 1);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn removing_a_passkey_ends_the_enrollments_that_it_approved() {
    let f = DeskFixture::new().await;
    let mut first = PasskeyAuthenticator::new(ORIGIN);
    let credential = register_first(&f, f.buyer, &first).await;
    let approval = step_up(&f, f.buyer, "register", "add-credential").await;
    let body = json!({"webauthn_assertion": first.assert(&approval)});
    let unfinished = register_start(&f, f.buyer, body).await;
    let target = format!("revoke-credential:{credential}");
    let challenge = step_up(&f, f.buyer, "register", &target).await;
    let (status, revoked) = revoke(&f, f.buyer, &credential, Some(first.assert(&challenge))).await;
    assert_eq!(status, StatusCode::OK, "{revoked}");
    let spare = PasskeyAuthenticator::new(ORIGIN);
    let (status, refused) = register_finish(&f, f.buyer, &spare, &unfinished).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refusal_code(&refused), "WEBAUTHN_CHALLENGE_INVALID");
    assert!(credentials(&f, f.buyer).await.is_empty());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn passkeys_of_another_user_are_neither_listed_nor_removable() {
    let f = DeskFixture::new().await;
    let passkey = PasskeyAuthenticator::new(ORIGIN);
    let credential = register_first(&f, f.buyer, &passkey).await;
    assert!(credentials(&f, f.other_buyer).await.is_empty());
    assert!(!has_passkey(&f, f.other_buyer).await);
    let (status, refused) = revoke(&f, f.other_buyer, &credential, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    // A user without a passkey has nothing to sign with.
    let (status, refused) = f
        .send(
            Method::POST,
            &path("step-up/start"),
            Some(f.other_buyer),
            Some(json!({"purpose": "confirm_proposal", "target_id": "anything"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refusal_code(&refused), "WEBAUTHN_NOT_REGISTERED");
    assert_eq!(credentials(&f, f.buyer).await.len(), 1);
}
