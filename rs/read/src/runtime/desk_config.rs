//! Desk v2 settings. Missing settings leave every desk route unmounted.
//!
//! The deployed environment names are `DESK_V2_ENABLED`, `DESK_V2_VOICE_ENABLED`,
//! `DESK_V2_PROACTIVE_ENABLED`, `DESK_MODEL`, `DESK_VOICE_MODEL`, `DESK_VOICE_NAME`,
//! `DESK_VAPID_PUBLIC_KEY`, `DESK_VAPID_PRIVATE_KEY`, `DESK_WEBAUTHN_RP_ID` and
//! `DESK_WEBAUTHN_ORIGIN`. The voice switch and model mount the voice socket
//! with `GEMINI_API_KEY`. The proactive switch starts the proactive reactor
//! and the feed stream; with both VAPID keys it also starts Web Push. The
//! passkey relying party is `DESK_WEBAUTHN_RP_ID` and `DESK_WEBAUTHN_ORIGIN`,
//! or the host and origin of `FRONTEND_URL` when they are absent.
use std::collections::HashMap;

pub const SWITCH: &str = "DESK_V2_ENABLED";
pub const VOICE_SWITCH: &str = "DESK_V2_VOICE_ENABLED";
pub const PROACTIVE_SWITCH: &str = "DESK_V2_PROACTIVE_ENABLED";
pub const MODEL: &str = "DESK_MODEL";
pub const VOICE_MODEL: &str = "DESK_VOICE_MODEL";
pub const VOICE_NAME: &str = "DESK_VOICE_NAME";
pub const VAPID_PUBLIC_KEY: &str = "DESK_VAPID_PUBLIC_KEY";
pub const VAPID_PRIVATE_KEY: &str = "DESK_VAPID_PRIVATE_KEY";
pub const WEBAUTHN_RP_ID: &str = "DESK_WEBAUTHN_RP_ID";
pub const WEBAUTHN_ORIGIN: &str = "DESK_WEBAUTHN_ORIGIN";

pub const DEFAULT_MODEL: &str = "deepseek-v4-1-flash-1017";
/// The gateway holds an answer until it is checked, so the model must generate
/// speech faster than it plays. `gemini-4-live` and `gemini-live-1` generate it
/// at playing speed, which adds the length of the answer as silence.
pub const DEFAULT_VOICE_MODEL: &str = "gemini-3.8-live";
/// Vela has one voice for every user. This is a Gemini prebuilt voice name.
pub const DEFAULT_VOICE_NAME: &str = "Kore";

/// The longest accepted value of a model name, key or passkey setting.
const MAX_SETTING_CHARS: usize = 512;

/// Desk admission settings. The private push key has no `Debug` output.
#[derive(Clone, serde::Deserialize)]
#[serde(default)]
pub struct DeskOptions {
    pub enabled: bool,
    pub voice_enabled: bool,
    pub proactive_enabled: bool,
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
        Ok(())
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
        let options = Self {
            enabled: switch(environment, SWITCH)?,
            voice_enabled: switch(environment, VOICE_SWITCH)?,
            proactive_enabled: switch(environment, PROACTIVE_SWITCH)?,
            model: text(MODEL).unwrap_or(defaults.model),
            voice_model: text(VOICE_MODEL).unwrap_or(defaults.voice_model),
            voice_name: text(VOICE_NAME).unwrap_or(defaults.voice_name),
            vapid_public_key: text(VAPID_PUBLIC_KEY),
            vapid_private_key: text(VAPID_PRIVATE_KEY),
            webauthn_rp_id: text(WEBAUTHN_RP_ID),
            webauthn_origin: text(WEBAUTHN_ORIGIN),
        };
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
        assert_eq!(options.model, DEFAULT_MODEL);
        assert_eq!(options.voice_model, DEFAULT_VOICE_MODEL);
        assert_eq!(options.voice_name, DEFAULT_VOICE_NAME);
        assert!(options.validate().is_ok());
        let phase2: crate::Phase2Options = serde_json::from_str("{}").unwrap();
        assert!(!phase2.desk.enabled);
        let deployed = DeskOptions::from_environment(&HashMap::new()).unwrap();
        assert!(!deployed.enabled);
    }

    #[test]
    fn deployed_switches_use_the_boolean_spellings() {
        let options = DeskOptions::from_environment(&environment(&[
            (SWITCH, "yes"),
            (VOICE_SWITCH, "off"),
            (PROACTIVE_SWITCH, " 1 "),
        ]))
        .unwrap();
        assert!(options.enabled);
        assert!(!options.voice_enabled);
        assert!(options.proactive_enabled);
        let named =
            DeskOptions::from_environment(&environment(&[(VOICE_NAME, " Aoede ")])).unwrap();
        assert_eq!(named.voice_name, "Aoede");
        assert!(DeskOptions::from_environment(&environment(&[(VOICE_NAME, "two words")])).is_err());
        assert!(DeskOptions::from_environment(&environment(&[(SWITCH, "maybe")])).is_err());
    }

    #[test]
    fn unsupported_models_and_unsafe_settings_are_refused() {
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
