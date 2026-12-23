//! The app view that a voice call shows beside it.
//!
//! A view is only a place in the app: one page, or one market. The server
//! checks every name against the catalog, and the app decides whether to move
//! the screen. A view never fills in, submits or confirms anything.
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{ToolContext, ToolError, ToolOutput, market::canonical_window};
use crate::MarketPolicy;

pub const OPEN_VIEW: (&str, &str) = (
    "Open one view of the app on the user's screen, when the user asks to see or go to it. page \
     market opens one market and needs market_product and delivery_point; the other pages take no \
     other argument. home shows the overview, marketplace the listings with the filters last used, \
     forward_curve the prices by delivery period, trades the trade history. It only changes what \
     the screen shows and returns no figures.",
    r#"{"type":"object","properties":{
        "page":{"type":"string","enum":["market","home","map","marketplace","forward_curve","watchlist","analytics","trades"]},
        "market_product":{"type":"string","description":"Product code from list_markets."},
        "delivery_point":{"type":"string","description":"Delivery point name from list_markets."},
        "availability_window":{"type":"string","description":"SPOT, YYYY-MM, YYYY-Qn or YYYY-CAL. Defaults to SPOT."}
    },"required":["page"],"additionalProperties":false}"#,
);

/// A page of the app that both trading roles have.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenPage {
    Home,
    Map,
    Marketplace,
    ForwardCurve,
    Watchlist,
    Analytics,
    Trades,
}

/// One place in the app.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScreenView {
    Page {
        page: ScreenPage,
    },
    Market {
        market_product: String,
        delivery_point: String,
        availability_window: String,
    },
}

/// True when the product has a market at the delivery point. The app opens
/// another market for a pair without one.
pub fn has_market(policy: &MarketPolicy, product: &str, point: &str) -> bool {
    let point = policy.points.iter().find(|entry| entry.name == point);
    let product = policy.products.iter().find(|entry| entry.code == product);
    matches!((product, point), (Some(product), Some(point)) if product.lanes.contains(&point.id))
}

/// A product code and a point name of `policy` that have no market together.
#[cfg(test)]
pub fn pair_without_market(policy: &MarketPolicy) -> (String, String) {
    policy
        .products
        .iter()
        .find_map(|product| {
            let mut points = policy.points.iter();
            let point = points.find(|point| !product.lanes.contains(&point.id))?;
            Some((product.code.clone(), point.name.clone()))
        })
        .expect("the policy limits the lanes of one product")
}

/// The market that the screen follows for one answer: the one that every
/// lookup behind it read. An answer that compares markets moves nothing.
pub fn followed_market(lookups: &[ScreenView]) -> Option<&ScreenView> {
    let first = lookups.first()?;
    lookups.iter().all(|view| view == first).then_some(first)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PageArgument {
    Market,
    Home,
    Map,
    Marketplace,
    ForwardCurve,
    Watchlist,
    Analytics,
    Trades,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenViewArguments {
    page: PageArgument,
    market_product: Option<String>,
    delivery_point: Option<String>,
    availability_window: Option<String>,
}

pub fn open_view(context: &ToolContext, args: OpenViewArguments) -> Result<ToolOutput, ToolError> {
    let view = args.view(&context.app.policy, context.now)?;
    Ok(ToolOutput {
        content: json!({
            "view": view,
            "note": "The app was asked to show this view. If the user turned screen moves off or \
                     has a form open, they get a button to open it instead.",
        }),
        screen: Some(view),
        ..ToolOutput::default()
    })
}

impl OpenViewArguments {
    fn view(
        self,
        policy: &MarketPolicy,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<ScreenView, ToolError> {
        let page = match self.page {
            PageArgument::Market => return self.market(policy, now),
            PageArgument::Home => ScreenPage::Home,
            PageArgument::Map => ScreenPage::Map,
            PageArgument::Marketplace => ScreenPage::Marketplace,
            PageArgument::ForwardCurve => ScreenPage::ForwardCurve,
            PageArgument::Watchlist => ScreenPage::Watchlist,
            PageArgument::Analytics => ScreenPage::Analytics,
            PageArgument::Trades => ScreenPage::Trades,
        };
        if self.market_product.is_some()
            || self.delivery_point.is_some()
            || self.availability_window.is_some()
        {
            return Err(ToolError::invalid(
                "Only page market takes a product, delivery point or window.",
            ));
        }
        Ok(ScreenView::Page { page })
    }

    fn market(
        self,
        policy: &MarketPolicy,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<ScreenView, ToolError> {
        let (Some(market_product), Some(delivery_point)) =
            (self.market_product, self.delivery_point)
        else {
            return Err(ToolError::invalid(
                "page market needs market_product and delivery_point.",
            ));
        };
        let product = policy
            .products
            .iter()
            .find(|product| product.code == market_product)
            .ok_or_else(|| ToolError::invalid("Use a market product code from list_markets."))?;
        let point = policy
            .points
            .iter()
            .find(|point| point.name == delivery_point)
            .ok_or_else(|| ToolError::invalid("Use a delivery point name from list_markets."))?;
        if !product.lanes.contains(&point.id) {
            return Err(ToolError::invalid(
                "This product has no market at that delivery point.",
            ));
        }
        let window = self.availability_window.as_deref().unwrap_or("SPOT");
        Ok(ScreenView::Market {
            availability_window: canonical_window(window, now)?,
            market_product,
            delivery_point,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, TimeZone, Utc};
    use serde_json::Value;

    fn view(arguments: Value) -> Result<ScreenView, ToolError> {
        let policy: MarketPolicy = serde_json::from_str(include_str!(
            "../../../../../deploy/rust/market-policy.json"
        ))
        .unwrap();
        let now: DateTime<Utc> = Utc.with_ymd_and_hms(2026, 12, 3, 10, 30, 15).unwrap();
        serde_json::from_value::<OpenViewArguments>(arguments)
            .map_err(|_| ToolError::invalid("schema"))?
            .view(&policy, now)
    }

    #[test]
    fn open_view_takes_every_listed_page_and_checks_a_market_against_the_catalog() {
        let schema: Value = serde_json::from_str(OPEN_VIEW.1).unwrap();
        for page in schema["properties"]["page"]["enum"].as_array().unwrap() {
            if page == "market" {
                continue;
            }
            let opened = serde_json::to_value(view(json!({"page": page})).unwrap()).unwrap();
            assert_eq!(opened, json!({"kind": "page", "page": page}));
        }
        // The window defaults to SPOT and is stored in its canonical form.
        for window in [None, Some("spot")] {
            let opened = view(json!({
                "page": "market", "market_product": "B100", "delivery_point": "Singapore",
                "availability_window": window,
            }));
            let expected = ScreenView::Market {
                market_product: "B100".to_owned(),
                delivery_point: "Singapore".to_owned(),
                availability_window: "SPOT".to_owned(),
            };
            assert_eq!(opened, Ok(expected));
        }
        let policy = serde_json::from_str(include_str!(
            "../../../../../deploy/rust/market-policy.json"
        ))
        .unwrap();
        let (closed, closed_at) = pair_without_market(&policy);
        for refused in [
            json!({}),
            json!({"page": "settings"}),
            json!({"page": "market"}),
            json!({"page": "market", "market_product": "B100"}),
            json!({"page": "market", "market_product": "NOPE", "delivery_point": "Singapore"}),
            json!({"page": "market", "market_product": "B100", "delivery_point": "Atlantis"}),
            json!({"page": "market", "market_product": "B100", "delivery_point": "Singapore",
                "availability_window": "someday"}),
            json!({"page": "market", "market_product": closed, "delivery_point": closed_at}),
            json!({"page": "trades", "market_product": "B100"}),
            json!({"page": "trades", "url": "https://example.com"}),
        ] {
            assert!(view(refused.clone()).is_err(), "{refused}");
        }
    }
}
