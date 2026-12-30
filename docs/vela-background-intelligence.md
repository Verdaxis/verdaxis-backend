# Vela background reviews

Buyers can turn on **Let Vela flag opportunities** in Vela’s Profile. This works independently of the morning brief. Vela can leave a dated observation in chat while the buyer is away. **Talk it through** opens an editable question that asks Vela to check what has changed. A review never submits orders or changes a strategy.

## What Vela considers

Each review can use three upcoming active voyage requirements and three active accumulation strategies. For supported order books it includes the lowest real ask and available quantity at that price for each matching product, port and window. A free-form delivery date stays a scheduling signal. It never becomes a spot quote. The prior review can supply a dated comparison for the same market within seven days. A change in asking price says nothing about executed trades, delivered cost or the swap exit bid.

Each case bundles one requirement or strategy with the exact matching ask, when available. Vela can select a case and a reason, or stay silent. She never needs to index into a separate list of offers. A case carries the requested and quoted quantities, or the current strategy allocation, open work, price limit and time remaining. The worker computes the shortfall at the selected price for display. Submitted or reserved tonnes include cancellations and cannot establish how much was filled.

The previous review and the previous conversation are distinct. The worker checks the most recent delivered insight for this exact requirement or strategy and market within seven days. It can refer to the price it actually showed the buyer. A silent review or failed delivery never becomes a conversation. The worker uses the scheduled review time to calculate whole hours left for context. A clock tick alone does not change the strategy digest.

The message carries the same figures as data (`offer`): market, port, window, price, the quantity listed at that price and, for a voyage, the quantity needed. The quantity can come from more than one order. An insight without a matching ask has no `offer`.

There is no price or percentage threshold. The service supplies the numbers and localized wording and rereads the evidence before delivery. Identities, vessel names and raw chat text stay out of the review request. No tools are available to the reviewer.

## Operating limits

- A separate worker scans up to 20 opted-in profiles per page with a minute between pages. Reviews run serially on each worker. This is periodic monitoring, with no delivery deadline. Existing booking reminders still run separately.
- A private audit receipt limits model reviews to one per hour per buyer and skips an unchanged snapshot for 24 hours. Reviews time out after 15 seconds. A failed or invalid reply stays silent and still uses the review slot.
- Reviews require a positive profile budget. They run under their own throttles and do not debit interactive turn allowance. The desk provider can bill for silent reviews.
- A review can send at most one insight per rolling 24 hours, subject to the ordinary daily wake limit and booking priority. Identical observation text is suppressed for seven days. Pauses, quiet hours, buyer eligibility and consent are checked again at delivery.
- The review receipt records a snapshot digest and real ask prices keyed by a hash of the market. A successful delivery records the selected reason, a hashed case identifier and the displayed ask if present. The comparison looks back seven days. Receipts follow existing desk audit retention.
- Delivery uses the persisted Vela feed and its live stream. No email or device push is sent.

## Staging

Deploy compatible readers and the frontend first. Enable `DESK_V2_INTELLIGENCE_ENABLED=true` on the serving backend with the normal desk model, `DESK_V2_ENABLED`, `DESK_V2_PROACTIVE_ENABLED`, and at least one of `DESK_V2_WATCHES_ENABLED` or `DESK_V2_ACCUMULATION_ENABLED`. There is no additional credential or migration. The switch defaults off.

Use an approved buyer with an upcoming requirement. Opt in, leave the chat, then inspect the buyer’s audit entries for `intelligence_review_started`. An outreach adds `proactive_card_sent` with `trigger_kind=procurement_insight`. Verify that only the buyer sees the message, that its price is dated, and that opening the follow-up preserves an existing draft. Silence is a valid decision. Check the chosen language at opt-in and confirm opting out stops further reviews. Disable the worker switch to roll back while keeping feed readers available.
