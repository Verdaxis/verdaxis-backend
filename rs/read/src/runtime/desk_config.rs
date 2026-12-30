//! Desk v2 settings. Missing settings leave every desk route unmounted.
//!
//! The deployed environment names are `DESK_V2_ENABLED`, `DESK_V2_VOICE_ENABLED`,
//! `DESK_V2_PROACTIVE_ENABLED`, `DESK_V2_INTELLIGENCE_ENABLED`, `DESK_V2_ACCUMULATION_ENABLED`, `DESK_V2_PROCUREMENT_ENABLED`, `DESK_V2_WATCHES_ENABLED`,
//! `DESK_V2_PHYSICAL_VOYAGES_ENABLED`,
//! `DESK_V2_PHYSICAL_OFFER_ALERTS_ENABLED`,
//! `DESK_V2_COVERAGE_HOLDS_ENABLED`,
//! `DESK_V2_VOYAGE_BALANCES_ENABLED`, `DESK_V2_PORT_VOYAGE_SAVINGS_ENABLED`,
//! `DESK_MODEL`, `DESK_VOICE_MODEL`, `DESK_VOICE_NAME`,
//! `DESK_V2_BOOK_WATCHES_ENABLED`, `DESK_V2_SPREADS_ENABLED`, `DESK_SPREAD_CONNECTORS`,
//! `DESK_VAPID_PUBLIC_KEY`, `DESK_VAPID_PRIVATE_KEY`, `DESK_WEBAUTHN_RP_ID` and
//! `DESK_WEBAUTHN_ORIGIN`. The voice switch and model mount the voice socket
//! with `GEMINI_API_KEY`. The proactive switch starts the proactive reactor
//! and the feed stream; with both VAPID keys it also starts Web Push. The
//! passkey relying party is `DESK_WEBAUTHN_RP_ID` and `DESK_WEBAUTHN_ORIGIN`,
//! or the host and origin of `FRONTEND_URL` when they are absent.
use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use crate::auth::lock::is_sha256_hex;

pub const SWITCH: &str = "DESK_V2_ENABLED";
pub const VOICE_SWITCH: &str = "DESK_V2_VOICE_ENABLED";
pub const PROACTIVE_SWITCH: &str = "DESK_V2_PROACTIVE_ENABLED";
pub const PROCUREMENT_SWITCH: &str = "DESK_V2_PROCUREMENT_ENABLED";
pub const WATCHES_SWITCH: &str = "DESK_V2_WATCHES_ENABLED";
pub const ACCUMULATION_SWITCH: &str = "DESK_V2_ACCUMULATION_ENABLED";
pub const INTELLIGENCE_SWITCH: &str = "DESK_V2_INTELLIGENCE_ENABLED";
pub const PHYSICAL_VOYAGES_SWITCH: &str = "DESK_V2_PHYSICAL_VOYAGES_ENABLED";
pub const PHYSICAL_OFFER_ALERTS_SWITCH: &str = "DESK_V2_PHYSICAL_OFFER_ALERTS_ENABLED";
pub const COVERAGE_HOLDS_SWITCH: &str = "DESK_V2_COVERAGE_HOLDS_ENABLED";
pub const VOYAGE_BALANCES_SWITCH: &str = "DESK_V2_VOYAGE_BALANCES_ENABLED";
pub const PORT_VOYAGE_SAVINGS_SWITCH: &str = "DESK_V2_PORT_VOYAGE_SAVINGS_ENABLED";
pub const BOOK_WATCHES_SWITCH: &str = "DESK_V2_BOOK_WATCHES_ENABLED";
pub const SPREADS_SWITCH: &str = "DESK_V2_SPREADS_ENABLED";
pub const SPREAD_CONNECTORS: &str = "DESK_SPREAD_CONNECTORS";
pub const MODEL: &str = "DESK_MODEL";
pub const VOICE_MODEL: &str = "DESK_VOICE_MODEL";
pub const VOICE_NAME: &str = "DESK_VOICE_NAME";
pub const VAPID_PUBLIC_KEY: &str = "DESK_VAPID_PUBLIC_KEY";
pub const VAPID_PRIVATE_KEY: &str = "DESK_VAPID_PRIVATE_KEY";
pub const WEBAUTHN_RP_ID: &str = "DESK_WEBAUTHN_RP_ID";
pub const WEBAUTHN_ORIGIN: &str = "DESK_WEBAUTHN_ORIGIN";

pub const DEFAULT_MODEL: &str = "deepseek-v4-1-flash-1017";
/// 3.8 generates speech ahead of playback, shortening the wait for a checked answer.
pub const DEFAULT_VOICE_MODEL: &str = "gemini-3.8-live";
/// Vela has one voice for every user. This is a Gemini prebuilt voice name.
pub const DEFAULT_VOICE_NAME: &str = "Kore";

/// The longest accepted value of a model name, key or passkey setting.
const MAX_SETTING_CHARS: usize = 512;

const MAX_SPREAD_CONNECTORS: usize = 64;
const MAX_CONNECTOR_BYTES: usize = 32 * 1024;

/// Each owner has separate, high-entropy bearer tokens for the two sources.
/// The server receives only their lowercase hex digests.
#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpreadConnector {
    pub organization_id: Uuid,
    pub user_id: Uuid,
    pub swap_token_sha256: String,
    pub supply_token_sha256: String,
}

/// Desk admission settings. No `Debug` output for private keys or connectors.
#[derive(Clone, serde::Deserialize)]
#[serde(default)]
pub struct DeskOptions {
    pub enabled: bool,
    pub voice_enabled: bool,
    pub proactive_enabled: bool,
    pub accumulation_enabled: bool,
    pub intelligence_enabled: bool,
    /// Buy-side recommendations and preferences. This grants no trading authority.
    pub procurement_enabled: bool,
    pub watches_enabled: bool,
    /// Enable new physical reminders after readers understand both term shapes.
    pub physical_voyages_enabled: bool,
    /// One-time full-size offers on explicitly approved SPOT reminders.
    pub physical_offer_alerts_enabled: bool,
    /// Pause spread checks on a reported change to fuel or swap exposure.
    pub coverage_holds_enabled: bool,
    /// Review remaining fuel and swap quantities on a held voyage.
    pub voyage_balances_enabled: bool,
    /// Offer a one-time saving on a detour before a saved booking deadline.
    pub port_voyage_savings_enabled: bool,
    pub book_watches_enabled: bool,
    pub spreads_enabled: bool,
    pub spread_connectors: Vec<SpreadConnector>,
    pub model: String,
    pub voice_model: String,
    pub voice_name: String,
    pub vapid_public_key: Option<String>,
    pub vapid_private_key: Option<String>,
    pub webauthn_rp_id: Option<String>,
    pub webauthn_origin: Option<String>,
}

impl Default for DeskOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            voice_enabled: false,
            proactive_enabled: false,
            accumulation_enabled: false,
            intelligence_enabled: false,
            procurement_enabled: false,
            watches_enabled: false,
            physical_voyages_enabled: false,
            physical_offer_alerts_enabled: false,
            coverage_holds_enabled: false,
            voyage_balances_enabled: false,
            port_voyage_savings_enabled: false,
            book_watches_enabled: false,
            spreads_enabled: false,
            spread_connectors: Vec::new(),
            model: DEFAULT_MODEL.to_owned(),
            voice_model: DEFAULT_VOICE_MODEL.to_owned(),
            voice_name: DEFAULT_VOICE_NAME.to_owned(),
            vapid_public_key: None,
            vapid_private_key: None,
            webauthn_rp_id: None,
            webauthn_origin: None,
        }
    }
}

impl DeskOptions {
    /// Buyers can compare offers without opting into alerts or automatic trading.
    pub fn procurement_configured(&self) -> bool {
        self.enabled && self.procurement_enabled
    }

    /// New approvals require every reader to honor a coverage hold. Existing
    /// receipts and booking timers remain readable during a feature rollback.
    pub fn voyage_balances_configured(&self) -> bool {
        self.enabled
            && self.watches_enabled
            && self.coverage_holds_enabled
            && self.voyage_balances_enabled
    }

    /// The caller must additionally check owner, market pilot, role and pause.
    pub fn port_voyage_savings_configured(&self) -> bool {
        self.enabled
            && self.watches_enabled
            && self.proactive_enabled
            && self.port_voyage_savings_enabled
    }

    fn spreads_requested(&self) -> bool {
        self.enabled && self.watches_enabled && self.spreads_enabled
    }

    /// For use after startup validation. The mandate reactor is independent.
    pub fn spreads_configured(&self) -> bool {
        self.spreads_requested() && !self.spread_connectors.is_empty()
    }

    fn validate_connectors(&self) -> Result<(), String> {
        if self.spreads_requested() && self.spread_connectors.is_empty() {
            return Err(format!("{SPREAD_CONNECTORS} is required for spreads"));
        }
        if self.spread_connectors.len() > MAX_SPREAD_CONNECTORS {
            return Err(format!("{SPREAD_CONNECTORS} exceeds the owner limit"));
        }
        let mut owners = HashSet::new();
        let mut digests = HashSet::new();
        for connector in &self.spread_connectors {
            if connector.organization_id.is_nil()
                || connector.user_id.is_nil()
                || !owners.insert((connector.organization_id, connector.user_id))
            {
                return Err(format!(
                    "{SPREAD_CONNECTORS} requires distinct valid owners"
                ));
            }
            for digest in [&connector.swap_token_sha256, &connector.supply_token_sha256] {
                if !is_sha256_hex(digest) || !digests.insert(digest) {
                    return Err(format!(
                        "{SPREAD_CONNECTORS} requires distinct SHA-256 digests"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Refuse an unsupported model or an unsafe optional setting, also while
    /// the desk is off, so a later switch cannot start with a bad value.
    pub fn validate(&self) -> Result<(), String> {
        if !crate::desk::llm::is_supported_model(&self.model) {
            return Err(format!("{MODEL} is not supported"));
        }
        if !is_safe_setting(&self.voice_model) {
            return Err(format!("{VOICE_MODEL} is not valid"));
        }
        if !is_safe_setting(&self.voice_name) {
            return Err(format!("{VOICE_NAME} is not valid"));
        }
        let optional = [
            (VAPID_PUBLIC_KEY, &self.vapid_public_key),
            (VAPID_PRIVATE_KEY, &self.vapid_private_key),
            (WEBAUTHN_RP_ID, &self.webauthn_rp_id),
            (WEBAUTHN_ORIGIN, &self.webauthn_origin),
        ];
        for (key, value) in optional {
            if value.as_deref().is_some_and(|text| !is_safe_setting(text)) {
                return Err(format!("{key} is not valid"));
            }
        }
        let origin_is_https = self
            .webauthn_origin
            .as_deref()
            .is_none_or(|origin| origin.starts_with("https://"));
        if !origin_is_https {
            return Err(format!("{WEBAUTHN_ORIGIN} must be an https origin"));
        }
        self.validate_connectors()
    }

    /// Read the deployed settings. An absent switch is off.
    pub fn from_environment(environment: &HashMap<String, String>) -> Result<Self, String> {
        let defaults = Self::default();
        let text = |key: &str| {
            environment
                .get(key)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        let mut options = Self {
            enabled: switch(environment, SWITCH)?,
            voice_enabled: switch(environment, VOICE_SWITCH)?,
            proactive_enabled: switch(environment, PROACTIVE_SWITCH)?,
            accumulation_enabled: switch(environment, ACCUMULATION_SWITCH)?,
            intelligence_enabled: switch(environment, INTELLIGENCE_SWITCH)?,
            procurement_enabled: switch(environment, PROCUREMENT_SWITCH)?,
            watches_enabled: switch(environment, WATCHES_SWITCH)?,
            physical_voyages_enabled: switch(environment, PHYSICAL_VOYAGES_SWITCH)?,
            physical_offer_alerts_enabled: switch(environment, PHYSICAL_OFFER_ALERTS_SWITCH)?,
            coverage_holds_enabled: switch(environment, COVERAGE_HOLDS_SWITCH)?,
            voyage_balances_enabled: switch(environment, VOYAGE_BALANCES_SWITCH)?,
            port_voyage_savings_enabled: switch(environment, PORT_VOYAGE_SAVINGS_SWITCH)?,
            book_watches_enabled: switch(environment, BOOK_WATCHES_SWITCH)?,
            spreads_enabled: switch(environment, SPREADS_SWITCH)?,
            spread_connectors: Vec::new(),
            model: text(MODEL).unwrap_or(defaults.model),
            voice_model: text(VOICE_MODEL).unwrap_or(defaults.voice_model),
            voice_name: text(VOICE_NAME).unwrap_or(defaults.voice_name),
            vapid_public_key: text(VAPID_PUBLIC_KEY),
            vapid_private_key: text(VAPID_PRIVATE_KEY),
            webauthn_rp_id: text(WEBAUTHN_RP_ID),
            webauthn_origin: text(WEBAUTHN_ORIGIN),
        };
        if options.spreads_requested()
            && let Some(raw) = environment.get(SPREAD_CONNECTORS)
        {
            let invalid = || format!("{SPREAD_CONNECTORS} is not valid");
            if raw.len() > MAX_CONNECTOR_BYTES || raw.chars().any(char::is_control) {
                return Err(invalid());
            }
            // Deserialization errors can contain unknown field names or values.
            options.spread_connectors = serde_json::from_str(raw).map_err(|_| invalid())?;
        }
        options.validate()?;
        Ok(options)
    }
}

/// A non-empty ASCII value without control characters or spaces.
fn is_safe_setting(value: &str) -> bool {
    let has_unsafe_character = value
        .chars()
        .any(|character| character.is_control() || character == ' ');
    !value.is_empty()
        && value.len() <= MAX_SETTING_CHARS
        && value.is_ascii()
        && !has_unsafe_character
}

/// The deployed boolean spellings; an absent or blank key is off.
fn switch(environment: &HashMap<String, String>, key: &str) -> Result<bool, String> {
    let Some(value) = environment.get(key) else {
        return Ok(false);
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "" => Ok(false),
        "true" | "t" | "y" | "yes" | "1" | "on" => Ok(true),
        "false" | "f" | "n" | "no" | "0" | "off" => Ok(false),
        _ => Err(format!("{key} must be true or false")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn missing_settings_leave_the_desk_off() {
        let options: DeskOptions = serde_json::from_str("{}").unwrap();
        assert!(!options.enabled);
        assert!(!options.voice_enabled);
        assert!(!options.proactive_enabled);
        assert!(!options.procurement_enabled);
        assert!(!options.watches_enabled);
        assert!(!options.physical_voyages_enabled);
        assert!(!options.physical_offer_alerts_enabled);
        assert!(!options.coverage_holds_enabled);
        assert!(!options.voyage_balances_enabled);
        assert!(!options.port_voyage_savings_enabled);
        assert!(!options.book_watches_enabled);
        assert!(!options.spreads_enabled);
        assert!(options.spread_connectors.is_empty());
        assert!(!options.spreads_configured());
        assert_eq!(options.model, DEFAULT_MODEL);
        assert_eq!(options.voice_model, DEFAULT_VOICE_MODEL);
        assert_eq!(options.voice_name, DEFAULT_VOICE_NAME);
        assert!(options.validate().is_ok());
        let phase2: crate::Phase2Options = serde_json::from_str("{}").unwrap();
        assert!(!phase2.desk.enabled);
        let deployed = DeskOptions::from_environment(&HashMap::new()).unwrap();
        assert!(!deployed.enabled);
        assert!(!deployed.procurement_enabled);
    }

    #[test]
    fn linked_savings_are_opt_in_and_require_both_workers() {
        let switches = [
            SWITCH,
            WATCHES_SWITCH,
            PROACTIVE_SWITCH,
            PORT_VOYAGE_SAVINGS_SWITCH,
        ];
        for mask in 0..16 {
            let env = environment(
                &switches
                    .into_iter()
                    .enumerate()
                    .map(|(bit, name)| (name, if mask & (1 << bit) == 0 { "0" } else { "1" }))
                    .collect::<Vec<_>>(),
            );
            let options = DeskOptions::from_environment(&env).unwrap();
            assert_eq!(options.port_voyage_savings_configured(), mask == 15);
        }
        assert!(
            DeskOptions::from_environment(&environment(&[(PORT_VOYAGE_SAVINGS_SWITCH, "maybe")]))
                .is_err()
        );
    }

    #[test]
    fn procurement_needs_its_own_switch_and_the_desk() {
        for (desk, procurement, expected) in [
            ("yes", "on", true),
            ("1", "0", false),
            ("no", "true", false),
            ("true", "", false),
        ] {
            let options = DeskOptions::from_environment(&environment(&[
                (SWITCH, desk),
                (PROCUREMENT_SWITCH, procurement),
            ]))
            .unwrap();
            assert_eq!(options.procurement_configured(), expected);
            assert!(!options.proactive_enabled);
            assert!(!options.watches_enabled);
        }
        assert!(
            DeskOptions::from_environment(&environment(&[(PROCUREMENT_SWITCH, "maybe")])).is_err()
        );
    }

    #[test]
    fn deployed_switches_use_the_boolean_spellings() {
        let options = DeskOptions::from_environment(&environment(&[
            (SWITCH, "yes"),
            (VOICE_SWITCH, "off"),
            (PROACTIVE_SWITCH, " 1 "),
            (ACCUMULATION_SWITCH, "yes"),
            (INTELLIGENCE_SWITCH, "yes"),
        ]))
        .unwrap();
        assert!(options.enabled);
        assert!(!options.voice_enabled);
        assert!(options.proactive_enabled);
        assert!(options.accumulation_enabled);
        assert!(options.intelligence_enabled);
        let named =
            DeskOptions::from_environment(&environment(&[(VOICE_NAME, " Aoede ")])).unwrap();
        assert_eq!(named.voice_name, "Aoede");
        assert!(DeskOptions::from_environment(&environment(&[(VOICE_NAME, "two words")])).is_err());
        assert!(!options.watches_enabled);
        assert!(!options.book_watches_enabled);
        let watches = DeskOptions::from_environment(&environment(&[
            (SWITCH, "on"),
            (WATCHES_SWITCH, "on"),
            (PHYSICAL_VOYAGES_SWITCH, "on"),
            (PHYSICAL_OFFER_ALERTS_SWITCH, "on"),
            (COVERAGE_HOLDS_SWITCH, "on"),
            (VOYAGE_BALANCES_SWITCH, "on"),
            (BOOK_WATCHES_SWITCH, "yes"),
        ]))
        .unwrap();
        assert!(watches.book_watches_enabled);
        assert!(!watches.spreads_configured());
        assert!(watches.spread_connectors.is_empty());
        assert!(
            DeskOptions::from_environment(&environment(&[(BOOK_WATCHES_SWITCH, "maybe")])).is_err()
        );
        assert!(watches.watches_enabled);
        assert!(watches.physical_voyages_enabled);
        assert!(watches.physical_offer_alerts_enabled);
        assert!(watches.coverage_holds_enabled);
        assert!(watches.voyage_balances_enabled);
        assert!(watches.voyage_balances_configured());
        for missing in [
            SWITCH,
            WATCHES_SWITCH,
            COVERAGE_HOLDS_SWITCH,
            VOYAGE_BALANCES_SWITCH,
        ] {
            let mut settings = environment(&[
                (SWITCH, "true"),
                (WATCHES_SWITCH, "true"),
                (COVERAGE_HOLDS_SWITCH, "true"),
                (VOYAGE_BALANCES_SWITCH, "true"),
            ]);
            settings.remove(missing);
            assert!(
                !DeskOptions::from_environment(&settings)
                    .unwrap()
                    .voyage_balances_configured()
            );
        }
        assert!(
            DeskOptions::from_environment(&environment(&[(PHYSICAL_VOYAGES_SWITCH, "unknown")]))
                .is_err()
        );
        assert!(!watches.proactive_enabled);
        assert!(DeskOptions::from_environment(&environment(&[(WATCHES_SWITCH, "maybe")])).is_err());
        assert!(DeskOptions::from_environment(&environment(&[(SWITCH, "maybe")])).is_err());
    }

    fn connector(n: u128) -> serde_json::Value {
        serde_json::json!({
            "organization_id": Uuid::from_u128(100),
            "user_id": Uuid::from_u128(n),
            "swap_token_sha256": format!("{:064x}", 2 * n),
            "supply_token_sha256": format!("{:064x}", 2 * n + 1),
        })
    }

    fn spread_options(raw: &str) -> Result<DeskOptions, String> {
        DeskOptions::from_environment(&environment(&[
            (SWITCH, "on"),
            (WATCHES_SWITCH, "yes"),
            (SPREADS_SWITCH, "true"),
            (SPREAD_CONNECTORS, raw),
        ]))
    }

    #[test]
    fn spread_owners_and_sources_are_bounded_and_unique() {
        let mut rows: Vec<_> = (1..=64).map(connector).collect();
        let parse =
            |rows: &[serde_json::Value]| spread_options(&serde_json::to_string(rows).unwrap());
        let options = parse(&rows).unwrap();
        assert!(options.spreads_configured());
        assert_eq!(options.spread_connectors.len(), 64);
        assert!(!options.proactive_enabled);
        rows.push(connector(65));
        assert!(parse(&rows).is_err());

        for field in ["user_id", "organization_id"] {
            let mut row = connector(1);
            row[field] = serde_json::json!(Uuid::nil());
            assert!(parse(&[row]).is_err());
        }
        let mut same_owner = connector(2);
        same_owner["user_id"] = connector(1)["user_id"].clone();
        assert!(parse(&[connector(1), same_owner]).is_err());
        for first in [1, 2] {
            let mut reused = connector(2);
            reused["supply_token_sha256"] = connector(first)["swap_token_sha256"].clone();
            assert!(parse(&[connector(1), reused]).is_err());
        }
    }

    #[test]
    fn malformed_or_missing_connectors_never_echo_input() {
        for raw in ["", "[]", "[", "private-value", "[{\"private-value\":1}]"] {
            let error = spread_options(raw).err().unwrap();
            assert!(error.contains(SPREAD_CONNECTORS));
            assert!(!error.contains("private-value"));
        }
        for bad in [
            "a".repeat(63),
            "a".repeat(65),
            "A".repeat(64),
            "g".repeat(64),
        ] {
            let mut row = connector(1);
            row["swap_token_sha256"] = serde_json::json!(bad);
            let error = spread_options(&serde_json::json!([row]).to_string())
                .err()
                .unwrap();
            assert!(!error.contains(&bad));
        }
    }

    #[test]
    fn unsupported_models_and_unsafe_settings_are_refused() {
        for model in crate::desk::llm::MODELS {
            let options = DeskOptions {
                model: model.to_owned(),
                ..Default::default()
            };
            assert!(options.validate().is_ok(), "{model}");
        }
        for model in ["unknown", "deepseek v4", "\u{e9}"] {
            let options = DeskOptions {
                model: model.to_owned(),
                ..Default::default()
            };
            assert!(options.validate().is_err(), "{model}");
        }
        let plain_origin = DeskOptions {
            webauthn_origin: Some("http://desk.example.test".to_owned()),
            ..Default::default()
        };
        assert!(plain_origin.validate().is_err());
        let control = DeskOptions {
            vapid_private_key: Some("key\u{7}".to_owned()),
            ..Default::default()
        };
        assert!(control.validate().is_err());
        let secure = DeskOptions {
            webauthn_origin: Some("https://desk.example.test".to_owned()),
            webauthn_rp_id: Some("desk.example.test".to_owned()),
            ..Default::default()
        };
        assert!(secure.validate().is_ok());
    }
}
