//! The app view that a call or a typed chat shows beside it.
//!
//! A view is only a place in the app: one page, or one market. The server
//! checks every name against the catalog, and the app decides whether to move
//! the screen. A view never fills in, submits or confirms anything.
mod intelligence_map;

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{ToolContext, ToolError, ToolOutput, market::canonical_window};
use crate::MarketPolicy;

pub const OPEN_VIEW: (&str, &str) = (
    "Use page current to read the selected market, Intelligence Map or curve without moving the screen. Other pages \
     return their name only. Use map for Intelligence Map, forward_curve for the curve. Pass only the \
     product, delivery point or period the caller changes. Omitted fields follow the current selection. \
     Map supports optional product and port, no period filter. Page market needs market_product and delivery_point. Other destinations take only page.",
    r#"{"type":"object","properties":{
        "page":{"type":"string","enum":["current","market","home","map","marketplace","forward_curve","watchlist","analytics","trades"]},
        "market_product":{"type":"string","description":"Product code from list_markets."},
        "delivery_point":{"type":"string","description":"Delivery point name from list_markets."},
        "reset_map":{"type":"boolean","description":"Map only. Clear inherited filters before applying any requested port or product."},
        "availability_window":{"type":"string","description":"SPOT, YYYY-MM, YYYY-Qn or YYYY-CAL. Defaults to SPOT."}
    },"required":["page"],"additionalProperties":false}"#,
);

/// A page of the app that both trading roles have.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    #[serde(rename = "page")]
    Curve {
        page: ScreenPage,
        market_product: String,
        delivery_point: String,
        availability_window: String,
    },
    #[serde(rename = "page")]
    Map {
        page: ScreenPage,
        #[serde(skip_serializing_if = "Option::is_none")]
        market_product: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        delivery_point: Option<String>,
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
    Current,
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
    #[serde(default)]
    reset_map: bool,
    market_product: Option<String>,
    delivery_point: Option<String>,
    availability_window: Option<String>,
}

/// A route hint, never a source of prices, account data or permissions.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    page: ScreenPage,
    market: Option<SelectedMarket>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectedMarket {
    product: String,
    port: String,
    window: String,
}

impl Selection {
    fn market(&self) -> Option<&SelectedMarket> {
        match self.page {
            ScreenPage::Marketplace | ScreenPage::ForwardCurve | ScreenPage::Map => {
                self.market.as_ref()
            }
            _ => None,
        }
    }
}

pub(in crate::desk) async fn dispatch(
    context: &ToolContext,
    arguments: serde_json::Value,
    selection: Option<&Selection>,
) -> ToolOutput {
    let result = match super::parse_arguments(arguments) {
        Ok(args) => open_view(context, args, selection).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(output) => super::bounded(output),
        Err(error) => ToolOutput::error(&error),
    }
}

pub(super) async fn open_view(
    context: &ToolContext,
    mut args: OpenViewArguments,
    selection: Option<&Selection>,
) -> Result<ToolOutput, ToolError> {
    if args.reset_map && args.page != PageArgument::Map {
        return Err(ToolError::invalid("Only map can reset map filters."));
    }
    let reading = args.page == PageArgument::Current;
    let selected = selection.and_then(Selection::market);
    if reading {
        if args.has_terms() {
            return Err(ToolError::invalid(
                "Use current alone to inspect the selected page.",
            ));
        }
        let Some(screen) = selection else {
            return Err(ToolError::invalid(
                "No page selection is available. Ask which market to check.",
            ));
        };
        if selected.is_none() && screen.page != ScreenPage::Map {
            return Ok(ToolOutput::content(
                json!({"page":screen.page,"note":"Only the page name is known. Use a dedicated tool for data."}),
            ));
        }
        if let Some(market) = selected
            && screen.page == ScreenPage::Marketplace
            && market.window.is_empty()
            && has_market(&context.app.policy, &market.product, &market.port)
        {
            return Ok(ToolOutput::content(
                json!({"page":screen.page,"market_product":market.product,
                "delivery_point":market.port,"note":"All periods are shown. Ask which period to price."}),
            ));
        }
        args.page = match screen.page {
            ScreenPage::ForwardCurve => PageArgument::ForwardCurve,
            ScreenPage::Map => PageArgument::Map,
            _ => PageArgument::Market,
        };
    }
    if reading || matches!(args.page, PageArgument::ForwardCurve | PageArgument::Map) {
        args.inherit(selected);
    }
    let on_map = args.page == PageArgument::Map;
    let requested = args.availability_window.clone();
    let view = args.view(&context.app.policy, context.now)?;
    if reading
        && let ScreenView::Market {
            market_product,
            delivery_point,
            availability_window,
        } = view
    {
        let args = super::market::SliceArguments {
            market_product,
            delivery_point,
            availability_window,
            limit_price_usd: None,
        };
        return Ok(super::market::get_market_slice(context, args)
            .await?
            .showing(None));
    }
    let mut content = json!({"view":view});
    if on_map {
        content["intelligence_map"] = intelligence_map::evidence(context, &view)
            .await
            .unwrap_or_else(|_| json!({"unavailable":true}));
    }
    if let ScreenView::Curve {
        market_product,
        delivery_point,
        availability_window,
        ..
    } = &view
    {
        content["forward_curve"] =
            super::curve::evidence(context, market_product, delivery_point, availability_window)
                .await
                .unwrap_or_else(|_| json!({"unavailable":true}));
        if let Some(month) = requested
            && super::curve::quarter_of(&month).as_ref() == Some(availability_window)
        {
            content["requested_month"] = json!(month);
            content["period_note"] = json!(
                "The curve has no column for that month, so this is its quarter. Say so. The mark is for the quarter, not the month."
            );
        }
        let book = &content["forward_curve"]["selected"];
        if book.is_object()
            && (book["book_source"] != "LIVE_ORDER"
                || book["best_bid_usd_per_mt"].is_null()
                || book["best_ask_usd_per_mt"].is_null())
        {
            super::market::liquidity::attach(
                context,
                market_product,
                delivery_point,
                availability_window,
                &mut content,
            )
            .await;
        }
    }
    content["note"] = if reading {
        json!(
            "Fresh lookup for the selected market, not a screenshot. The displayed snapshot may differ."
        )
    } else {
        json!(
            "Navigation requested. The app may hold the view for the user to open. This does not confirm what is displayed."
        )
    };
    Ok(ToolOutput::content(content).showing((!reading).then_some(view)))
}

impl OpenViewArguments {
    fn has_terms(&self) -> bool {
        self.market_product.is_some()
            || self.delivery_point.is_some()
            || self.availability_window.is_some()
    }

    fn inherit(&mut self, selected: Option<&SelectedMarket>) {
        if let Some(market) = selected.filter(|_| !self.reset_map) {
            if !market.product.is_empty() {
                self.market_product
                    .get_or_insert_with(|| market.product.clone());
            }
            if !market.port.is_empty() {
                self.delivery_point
                    .get_or_insert_with(|| market.port.clone());
            }
            if self.page != PageArgument::Map && !market.window.is_empty() {
                self.availability_window
                    .get_or_insert_with(|| market.window.clone());
            }
        }
    }

    fn view(
        self,
        policy: &MarketPolicy,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<ScreenView, ToolError> {
        let page = match self.page {
            PageArgument::Current => return Err(ToolError::invalid("No selected page.")),
            PageArgument::Market => return self.market(policy, now),
            PageArgument::ForwardCurve if self.has_terms() => {
                if self.market_product.is_none() || self.delivery_point.is_none() {
                    return Err(ToolError::invalid(
                        "Ask for the missing curve product or delivery point.",
                    ));
                }
                let ScreenView::Market {
                    market_product,
                    delivery_point,
                    availability_window,
                } = self.market(policy, now)?
                else {
                    unreachable!()
                };
                return Ok(ScreenView::Curve {
                    page: ScreenPage::ForwardCurve,
                    market_product,
                    delivery_point,
                    availability_window: super::curve::column(&availability_window, now)?,
                });
            }
            PageArgument::Home => ScreenPage::Home,
            PageArgument::Map if self.has_terms() => {
                if self.availability_window.is_some() {
                    return Err(ToolError::invalid(
                        "Map covers all periods. Omit availability_window or use a curve for a specific period.",
                    ));
                }
                if let Some(product) = &self.market_product
                    && !policy
                        .products
                        .iter()
                        .any(|p| &p.code == product && p.execution_mode == "ORDERBOOK")
                {
                    return Err(ToolError::invalid(
                        "Use an order book product from list_markets.",
                    ));
                }
                if let Some(point) = &self.delivery_point
                    && !policy.points.iter().any(|p| &p.name == point)
                {
                    return Err(ToolError::invalid(
                        "Use a delivery point from list_markets.",
                    ));
                }
                if let (Some(product), Some(point)) = (&self.market_product, &self.delivery_point)
                    && !has_market(policy, product, point)
                {
                    return Err(ToolError::invalid(
                        "This product has no market at that delivery point.",
                    ));
                }
                return Ok(ScreenView::Map {
                    page: ScreenPage::Map,
                    market_product: self.market_product,
                    delivery_point: self.delivery_point,
                });
            }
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
                "This destination takes only the page name.",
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
        with_selection(arguments, None)
    }

    fn with_selection(
        arguments: Value,
        selection: Option<&Selection>,
    ) -> Result<ScreenView, ToolError> {
        let policy: MarketPolicy = serde_json::from_str(include_str!(
            "../../../../../deploy/rust/market-policy.json"
        ))
        .unwrap();
        let now: DateTime<Utc> = Utc.with_ymd_and_hms(2026, 12, 3, 10, 30, 15).unwrap();
        let mut args = serde_json::from_value::<OpenViewArguments>(arguments)
            .map_err(|_| ToolError::invalid("schema"))?;
        args.inherit(selection.and_then(Selection::market));
        args.view(&policy, now)
    }

    #[test]
    fn curve_inherits_only_unspecified_fields_and_checks_the_result() {
        let selected: Selection = serde_json::from_value(json!({"page":"marketplace","market":{"product":"E_METHANOL","port":"Singapore","window":"2027-Q1"}})).unwrap();
        for (product, port) in [
            ("E_METHANOL", "Singapore"),
            ("BIO_METHANOL", "Singapore"),
            ("E_METHANOL", "Shanghai"),
            ("BIO_ETHANOL", "Shanghai"),
        ] {
            let mut args = json!({"page":"forward_curve"});
            if product != "E_METHANOL" {
                args["market_product"] = json!(product);
            }
            if port != "Singapore" {
                args["delivery_point"] = json!(port);
            }
            let opened = with_selection(args, Some(&selected)).unwrap();
            assert_eq!(
                serde_json::to_value(opened).unwrap(),
                json!({"kind":"page","page":"forward_curve","market_product":product,"delivery_point":port,"availability_window":"2027-Q1"})
            );
        }
        assert!(view(json!({"page":"forward_curve","delivery_point":"Shanghai"})).is_err());
        assert!(
            with_selection(
                json!({"page":"forward_curve","market_product":"NOPE"}),
                Some(&selected)
            )
            .is_err()
        );
    }

    #[test]
    fn map_preserves_market_but_has_no_period_and_can_reset_to_partial_filters() {
        let selected = serde_json::from_value(json!({"page":"forward_curve","market":{"product":"E_METHANOL","port":"Singapore","window":"2027-Q1"}})).unwrap();
        for (args, expected) in [
            (
                json!({"page":"map"}),
                json!({"kind":"page","page":"map","market_product":"E_METHANOL","delivery_point":"Singapore"}),
            ),
            (
                json!({"page":"map","delivery_point":"Shanghai"}),
                json!({"kind":"page","page":"map","market_product":"E_METHANOL","delivery_point":"Shanghai"}),
            ),
            (
                json!({"page":"map","reset_map":true,"delivery_point":"Shanghai"}),
                json!({"kind":"page","page":"map","delivery_point":"Shanghai"}),
            ),
            (
                json!({"page":"map","reset_map":true,"market_product":"BIO_ETHANOL"}),
                json!({"kind":"page","page":"map","market_product":"BIO_ETHANOL"}),
            ),
            (
                json!({"page":"map","reset_map":true}),
                json!({"kind":"page","page":"map"}),
            ),
        ] {
            assert_eq!(
                serde_json::to_value(with_selection(args, Some(&selected)).unwrap()).unwrap(),
                expected
            );
        }
        let from_map = serde_json::from_value(
            json!({"page":"map","market":{"product":"","port":"Shanghai","window":"SPOT"}}),
        )
        .unwrap();
        assert!(with_selection(json!({"page":"forward_curve"}), Some(&from_map)).is_err());
        let curve = with_selection(
            json!({"page":"forward_curve","market_product":"BIO_ETHANOL"}),
            Some(&from_map),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(curve).unwrap(),
            json!({"kind":"page","page":"forward_curve","market_product":"BIO_ETHANOL","delivery_point":"Shanghai","availability_window":"SPOT"})
        );
    }

    #[test]
    fn a_curve_opens_only_on_a_period_it_shows() {
        let open = |period: &str| {
            view(json!({"page":"forward_curve","market_product":"E_METHANOL",
                "delivery_point":"Singapore","availability_window":period}))
        };
        // On 3 December 2026 the only month column is December.
        for (period, column) in [
            ("SPOT", "SPOT"),
            ("2026-12", "2026-12"),
            ("2027-01", "2027-Q1"),
            ("2027-12", "2027-Q4"),
            ("2031-Q4", "2031-Q4"),
        ] {
            let opened = serde_json::to_value(open(period).unwrap()).unwrap();
            assert_eq!(opened["availability_window"], column, "{period}");
        }
        // Refused before the screen moves, with the periods to offer instead.
        for period in ["2026-11", "2027-CAL", "2032-01"] {
            let error = open(period).unwrap_err();
            assert!(error.message.contains("quarters up to 2031-Q4"), "{period}");
        }
    }

    #[test]
    fn screen_selection_excludes_client_prices() {
        let mut frame = json!({"type":"screen_context","selection":{"page":"forward_curve","market":{"product":"B100","port":"Singapore","window":"SPOT"}}});
        assert!(crate::desk::voice::ClientFrame::parse(&frame.to_string()).is_some());
        frame["selection"]["market"]["price"] = json!(100);
        assert!(crate::desk::voice::ClientFrame::parse(&frame.to_string()).is_none());
    }

    #[test]
    fn open_view_takes_every_listed_page_and_checks_a_market_against_the_catalog() {
        let schema: Value = serde_json::from_str(OPEN_VIEW.1).unwrap();
        for page in schema["properties"]["page"]["enum"].as_array().unwrap() {
            if page == "market" || page == "current" {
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
            json!({"page": "map", "delivery_point": "Atlantis"}),
            json!({"page": "map", "market_product": "BAD"}),
            json!({"page": "map", "availability_window": "2027-Q1"}),
            json!({"page": "map", "market_product": closed, "delivery_point": closed_at}),
            json!({"page": "trades", "market_product": "B100"}),
            json!({"page": "trades", "url": "https://example.com"}),
        ] {
            assert!(view(refused.clone()).is_err(), "{refused}");
        }
    }
}
