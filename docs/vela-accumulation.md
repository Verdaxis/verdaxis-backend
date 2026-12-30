# Paced spot buying with Vela

A buyer can ask for a recurring spot purchase in typed chat, or choose **Buy over time** in Orders & Mandates.

> Build up to 5,000 MT of Singapore Bio Methanol spot over the next 10 UTC days. Use even pacing, $980/MT maximum and no more than $10/MT above the index. Limit each bid to 500 MT and each UTC day to 1,000 MT. Take up to 20% of the best eligible ask on each decision. Ask me before every order. Expire at midnight UTC after day ten.

The buyer supplies the limits and confirms the exact expiry. A draft, a simulation and a chat reply grant no trading authority. Review all limits before activation. The existing approval and passkey flow binds the complete rules, including the plan. A threshold of 0.01 MT requires review of every order. Without a threshold, eligible orders can be submitted automatically after activation. Pause or revoke from Orders & Mandates. Check open orders separately when pausing.

## Execution

Verdaxis evaluates the same spot, account, price, minimum lot, open work and circuit breaker rules as other mandates. The buyer's optional premium is measured against the market index. It does not represent a physical versus swap spread. No swap is traded.

The optional buyer-only rules.accumulation fields are target_mt (decimal MT up to 500000 and at least the order cap), participation_pct (whole percentage string from 1 through 100), and pacing (even or accelerating). Omitting the object preserves the standard mandate. The expiry must be within the existing mandate validity window.

* Each UTC date intersecting the active interval counts once. A partial first day receives a full day's allowance. A midnight expiry adds no extra day.
* At day k of N, the cumulative limit is target × k/N for even pacing or target × (k/N)² for accelerating pacing. For 5,000 MT over ten dates, day five permits 2,500 MT or 1,250 MT respectively. This is an upper bound. The engine never lifts the price or daily cap to catch up.
* Each decision takes the smallest of available allowance, remaining daily capacity, per-order cap and the requested fraction of real quantity at the best eligible ask. The fraction applies anew to the visible best level on each decision. This is not a cap on cumulative participation in an individual supplier's order or daily traded volume.
* Rounding is down to 0.01 MT. Quantities below the product lot are skipped. Submitted orders, even if later cancelled, and outstanding reservations consume capacity. Expired unsubmitted review cards release their holds. Committed quantity is distinct from fills. Pausing does not reset the schedule or the lifetime cap.
* A strategy may finish short. For example, 20% of a 900 MT ask is only 180 MT, below a 200 MT lot. A target below the lot cannot trade.

## Simulation

POST /api/desk/mandates/simulate takes the create body and makes no reservation or order. The current-book preview uses real order depth only. Account eligibility and circuit breakers are rechecked at execution. The replay translates an earlier interval of the same duration by whole UTC days and uses the first 500 confirmed, real spot trades in that exact market. One print supplies one hypothetical offer with the print's price and size. It assumes immediate approval and fill, no queue, no other account activity and a fixed current index if required. This is a sensitivity check, not reconstructed historical depth or an expected fill rate. A missing index blocks an indexed rule. Missing trades are reported separately from zero qualifying orders.

## Rollout

1. Keep DESK_V2_ACCUMULATION_ENABLED off. Update every API instance, active and standby mandate worker, and client. The feature reuses the existing JSON rules column. No migration or additional model key is needed.
2. Drain older workers before enabling. They do not enforce the new bounds. Keep DESK_V2_ENABLED and DESK_V2_PROACTIVE_ENABLED enabled and set DESK_V2_ACCUMULATION_ENABLED=true on the new instances. Verify the buyer's capabilities include accumulation_strategies.
3. On staging, review and simulate the example. Check the market, participation, size and confirmation threshold. Check that proposals and orders remain unchanged before approval. Use a test account and a last-look threshold of 0.01 MT to test activation and pause.
4. Before rolling back, stop mandate processing, pause or revoke every strategy including scheduled resumes, reconcile pending submissions and verify no strategy can be resumed on old workers. Disable the feature on all instances. Keep older workers offline while any strategy remains executable. Disabling new strategies does not cancel outstanding orders.
