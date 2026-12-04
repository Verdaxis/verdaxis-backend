//! A software passkey for the desk PostgreSQL tests.
//!
//! It answers the server's creation and request options as a browser and a
//! platform authenticator would: an ES256 P-256 key, `fmt: "none"`
//! attestation, the user-present and user-verified flags, and a sign
//! counter that it advances for each assertion.
#![allow(dead_code)]

use aws_lc_rs::{
    rand::SystemRandom,
    signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING},
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// User present, user verified.
const FLAGS: u8 = 0x01 | 0x04;
/// Attested credential data follows.
const FLAG_ATTESTED_CREDENTIAL: u8 = 0x40;

fn head(major: u8, value: usize) -> Vec<u8> {
    let major = major << 5;
    match value {
        0..=23 => vec![major | value as u8],
        24..=0xff => vec![major | 24, value as u8],
        _ => [vec![major | 25], (value as u16).to_be_bytes().to_vec()].concat(),
    }
}

fn int(value: i64) -> Vec<u8> {
    if value >= 0 {
        head(0, value as usize)
    } else {
        head(1, (-1 - value) as usize)
    }
}

fn bytes(value: &[u8]) -> Vec<u8> {
    [head(2, value.len()), value.to_vec()].concat()
}

fn text(value: &str) -> Vec<u8> {
    [head(3, value.len()), value.as_bytes().to_vec()].concat()
}

fn map(entries: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    let mut out = head(5, entries.len());
    for (key, value) in entries {
        out.extend_from_slice(key);
        out.extend_from_slice(value);
    }
    out
}

fn encode(value: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(value)
}

pub struct PasskeyAuthenticator {
    key: EcdsaKeyPair,
    pub credential_id: Vec<u8>,
    /// The last counter value that the authenticator sent.
    pub counter: u32,
    origin: String,
}

impl PasskeyAuthenticator {
    /// A new passkey that the browser at `origin` uses.
    pub fn new(origin: &str) -> Self {
        let mut credential_id = vec![0u8; 32];
        aws_lc_rs::rand::fill(&mut credential_id).unwrap();
        Self {
            key: EcdsaKeyPair::generate(&ECDSA_P256_SHA256_ASN1_SIGNING).unwrap(),
            credential_id,
            counter: 0,
            origin: origin.to_owned(),
        }
    }

    pub fn credential_id_text(&self) -> String {
        encode(&self.credential_id)
    }

    fn cose_key(&self) -> Vec<u8> {
        let point: &[u8] = self.key.public_key().as_ref();
        map(&[
            (int(1), int(2)),
            (int(3), int(-7)),
            (int(-1), int(1)),
            (int(-2), bytes(&point[1..33])),
            (int(-3), bytes(&point[33..65])),
        ])
    }

    fn client_data(&self, kind: &str, challenge: &str) -> Vec<u8> {
        json!({"type": kind, "challenge": challenge, "origin": self.origin, "crossOrigin": false})
            .to_string()
            .into_bytes()
    }

    fn auth_data(&self, rp_id: &str, flags: u8, counter: u32, attested: bool) -> Vec<u8> {
        let mut data = Sha256::digest(rp_id.as_bytes()).to_vec();
        data.push(flags);
        data.extend_from_slice(&counter.to_be_bytes());
        if attested {
            data.extend_from_slice(&[0u8; 16]);
            data.extend_from_slice(&(self.credential_id.len() as u16).to_be_bytes());
            data.extend_from_slice(&self.credential_id);
            data.extend_from_slice(&self.cose_key());
        }
        data
    }

    /// The `register/finish` body for a `register/start` answer.
    pub fn register(&self, start: &Value, label: &str) -> Value {
        let options = &start["options"];
        let rp_id = options["rp"]["id"].as_str().expect("the relying party id");
        let challenge = options["challenge"].as_str().expect("the challenge");
        let client = self.client_data("webauthn.create", challenge);
        let auth_data = self.auth_data(rp_id, FLAGS | FLAG_ATTESTED_CREDENTIAL, self.counter, true);
        let attestation = map(&[
            (text("fmt"), text("none")),
            (text("attStmt"), map(&[])),
            (text("authData"), bytes(&auth_data)),
        ]);
        json!({
            "challenge_id": start["challenge_id"],
            "label": label,
            "credential": {
                "credential_id": self.credential_id_text(),
                "client_data_json": encode(&client),
                "attestation_object": encode(&attestation),
                "transports": ["internal"],
            },
        })
    }

    /// A `WebAuthnAssertion` for a `step-up/start` answer (or the request
    /// options of any challenge), with the next counter value.
    pub fn assert(&mut self, start: &Value) -> Value {
        self.counter += 1;
        self.assert_with_counter(start, self.counter)
    }

    /// A `WebAuthnAssertion` with a chosen counter value.
    pub fn assert_with_counter(&self, start: &Value, counter: u32) -> Value {
        let options = &start["options"];
        let rp_id = options["rpId"].as_str().expect("the relying party id");
        let challenge = options["challenge"].as_str().expect("the challenge");
        let client = self.client_data("webauthn.get", challenge);
        let auth_data = self.auth_data(rp_id, FLAGS, counter, false);
        let mut message = auth_data.clone();
        message.extend_from_slice(&Sha256::digest(&client));
        let signature = self.key.sign(&SystemRandom::new(), &message).unwrap();
        json!({
            "challenge_id": start["challenge_id"],
            "credential_id": self.credential_id_text(),
            "client_data_json": encode(&client),
            "authenticator_data": encode(&auth_data),
            "signature": encode(signature.as_ref()),
            "user_handle": null,
        })
    }
}
