//! The HTTP command, immutable requirement and chat draft share the same
//! two shapes. A draft can describe a hedge but cannot supply consent.
use super::{Comparator, Coverage, Hedge, Objective, VoyageTerms};
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Deserializer};

// An absent key and a null placeholder are different requests. Decode
// optional variant fields only when present, rejecting explicit nulls.
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

// Keep one flat reader. An untagged enum flattened inside Create would
// leave its keys unconsumed under serde's deny_unknown_fields.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    vessel: String,
    port: String,
    product: String,
    delivery_window: String,
    quantity_mt: String,
    #[serde(default, deserialize_with = "present")]
    objective: Option<String>,
    #[serde(default, deserialize_with = "present")]
    entry_usd_per_mt: Option<String>,
    #[serde(default, deserialize_with = "present")]
    hedge_period: Option<String>,
    #[serde(default, deserialize_with = "present")]
    matched_long: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    target_usd_per_mt: Option<String>,
    #[serde(default, deserialize_with = "present")]
    comparator: Option<Comparator>,
    pub(super) cutoff_at: DateTime<FixedOffset>,
    timezone: String,
    // A legacy explicit null had the same command digest as omission.
    #[serde(default, deserialize_with = "present")]
    heads_up_hours: Option<Option<u16>>,
}

impl Input {
    pub(super) fn into_terms(self, draft: bool) -> Result<VoyageTerms, &'static str> {
        // The model does not attest to a match. A hedged command requires
        // the buyer's explicit true confirmation on the reviewed card.
        let required_match = if draft { None } else { Some(true) };
        let coverage = match (
            self.objective.as_deref(),
            self.matched_long,
            self.entry_usd_per_mt,
            self.hedge_period,
            self.target_usd_per_mt,
            self.comparator,
        ) {
            (Some("physical"), None, None, None, None, None)
                if self.heads_up_hours != Some(None) =>
            {
                Coverage::Physical {
                    objective: Objective::Physical,
                }
            }
            (
                None,
                matched,
                Some(entry_usd_per_mt),
                Some(hedge_period),
                Some(target_usd_per_mt),
                Some(comparator),
            ) if matched == required_match => Coverage::Hedged(Hedge {
                entry_usd_per_mt,
                hedge_period,
                matched_long: true,
                target_usd_per_mt,
                comparator,
            }),
            _ => return Err("Use either a physical requirement or a complete matched hedge."),
        };
        Ok(VoyageTerms {
            vessel: self.vessel,
            port: self.port,
            product: self.product,
            delivery_window: self.delivery_window,
            quantity_mt: self.quantity_mt,
            coverage,
            cutoff_at: self.cutoff_at.to_utc(),
            timezone: self.timezone,
            heads_up_hours: self.heads_up_hours.flatten(),
        })
    }
}

impl TryFrom<Input> for VoyageTerms {
    type Error = &'static str;

    fn try_from(input: Input) -> Result<Self, Self::Error> {
        input.into_terms(false)
    }
}
