# Vela voyages and spread monitoring

Buyers can save a fuel requirement and get booking reminders with or without a swap. Buyers with a full matching long can also check delivered spreads and opt into a separate spread watch. Chat, dictation and calls can prepare terms. Saving requires the buyer to review the terms on screen.

## How the conversation works

A buyer can start with “Remind me to book 500 MT of biomethanol for Aurora in Rotterdam on 11–12 January. My matching January Index A long is $2,000/MT. I want the spread below $35.” Vela asks when booking closes. The buyer can reply “Friday at three, Rotterdam time” and clarify the date if needed.

- **Draft.** The assistant calls `draft_voyage` when it has the full terms. Rust checks for the local hour and minute in the buyer’s current message or recent conversation about the same vessel. It validates the offset against the IANA time zone for the proposed date. If it cannot recognize the time, the tool requests clarification. The buyer reviews the calendar date, time and time zone together. The chat turn is recorded. No requirement or timer exists yet.
- **Confirm.** The buyer checks the full-volume hedge, index and pricing period and taps **Confirm match and save**. The client uses the draft artifact ID as the retry key for the normal authenticated create route. A typed yes cannot save anything. History reads batch the matching command IDs and attach current status only for the matching buyer, organization and terms.
- **Return.** A reminder can prefill a question in the empty composer. The message stays editable and waits for Send. An existing draft stays untouched. In a later chat the buyer can simply name the vessel. Vela uses `find_voyages` to retrieve the buyer’s open records, then asks which one if needed.
- **Check.** “Physical 2060 plus 20 delivery, bid to close 2052, nothing else” supplies all four current inputs. The model calls `check_voyage`. The server checks ownership, revision, status and expiry before calculating with exact decimals. The UI checks the result against the inputs independently and keeps the detailed workings collapsed.

These tools are available to buyers only when the pilot is enabled. None can write a watch or place an order. Chat questions, their quote inputs and the calculated replies are part of normal chat history. They do not refresh the saved terms or become live market data. Manual entry remains available from the saved voyage list.

### A second bid on the same terms

A buyer can change just the swap exit bid. For a previous $2,060/MT fuel price plus $20/MT delivery and $9/MT brokerage, a $2,054/MT exit bid gives a $35/MT spread. This misses a target of strictly below $35/MT. If the broker waives the fee, the spread becomes $26/MT. The delivery charge still applies.

The calculator can use the previous checked costs for a hypothetical in the same conversation. For a verified single comparison with a target and explicit fees, the service keeps the calculation basis with the chat event. It is available only for the adjacent follow-up within 15 minutes. The public comparison summary contains the spread, target, comparison rule and result. A voyage lookup can accompany one complete calculation. A corrected reply or competing calculations leave no reusable comparison. Ask for a matching USD/MT rate if a quote uses a different unit. Changing a bid in chat does not update the voyage, replace an active monitor’s inputs or authorize a trade.

### A dated check and a what-if

A buyer checks a $29/MT spread on 500 MT. Then they ask what an expired swap bid would have meant. A one-off calculation with check_delivered_spread at $28/MT leaves the dated check in place. A fresh $34/MT pair costs $2,500 more than the first quote and $3,000 more than the expired example.

When a fully priced one-off immediately follows one recent trusted voyage check, the next calculation can show both differences. The assistant and checker receive the same signed changes. Totals use the historical size conditionally. Neither side supplies a current quote or confirms the remaining quantity. The buyer decides which comparison matters. These details stay out of the saved card and market evidence.

## A booking reminder without a swap

> Remind me to book 500 MT of Bio Methanol for Aurora in Rotterdam for 12 January 2027. Give me a day’s notice.
>
> When does booking close? Include the date, time and time zone.
>
> 8 January 2027 at 3 pm Rotterdam time.

The review shows a 15:00 local cutoff on 8 January, a check-in on 7 January at 15:00 and the final reminder at 14:30 on 8 January. The owner can correct the amount before saving. Delivery on 12 January alone supplies no deadline. A reminder does not place an order or select a hedge.

With the buyer procurement pilot enabled, **Check offers** on a saved physical requirement reads fresh offers for its exact market. A due reminder can show the current offer automatically. A single eligible ask must cover the entire amount. Delivery, barging and other charges are separate. A 25 MT offer cannot price a 500 MT stem. Only an explicitly supported trading window is eligible. An exact delivery date or a free-form range never becomes SPOT automatically.

The private `GET /api/desk/watches/{watch_id}/recap` response carries `physical_offer` with observation and expiry times, or `physical_offer_status` when absent. `needs_window` means a trading window was not specified. `unsupported` indicates a market or amount outside the quote check. `no_match` means the check completed without an eligible ask. `unavailable` means a check could not be completed. A saved reminder remains valid through a market outage.

### A one-time alert for a full SPOT offer

> Let me know if I can get all 500 MT for Aurora below $950 before booking closes.

Vela matches the request to an active fuel-only SPOT booking. If two saved voyages use the same vessel name, Vela asks which port. If the amount differs, it asks the buyer to verify the saved amount. A reply such as “500 MT” prepares a review. **Save alert** gives consent for one notification. A named date, an unknown grade or a different port cannot silently become a price-only alert.

For a strict $950/MT ceiling, an offer of $950 does not qualify. A cheaper offer for 499 MT is also ineligible. One offer of $945/MT covering all 500 MT qualifies. The separate wording “at or below” includes $950. Both checks use the fuel price before delivery. A later **Check offers** reads a new price and preserves the original alert. Neither action submits an order.

- Enable `DESK_V2_PHYSICAL_OFFER_ALERTS_ENABLED=true` after the voyage, fuel-only, procurement and proactive readers are deployed. The `physical_offer_alerts` capability enables new requests. A buyer with an outstanding alert can still see and cancel it via `manage_physical_offer_alerts` during rollback. No new provider key is required.
- Confirm the latest reviewed artifact with `POST /api/desk/triggers/from-physical-offer/{artifact_id}` and an empty JSON object. The server checks the saved voyage, its revision, the booking cutoff and the live order book. If a qualifying offer is already available, the receipt records it immediately and there is no further alert. Retrying the same approval preserves its decision.
- Use `GET /api/desk/triggers?include_physical=true` for active alerts or `GET /api/desk/triggers?physical_offer_id={artifact_id}` to recover a decision. Cancel with `DELETE /api/desk/triggers/{id}` before changing the target. Stopping the booking retires its alert.
- A qualifying offer is checked again before delivery. If it has changed, the worker can look again on a later pass. The booking deadline ends the alert. A short-lived offer can disappear between passes.

## Enabling the pilot

Check the installed release helper before scheduling the migration. The older `scripts/deploy.sh` that targets only `sqlx_5` checks the revision pair before installing the new source. Use the reviewed release procedure to make a helper that supports `sqlx_10` available first. Match the signed artifact, approved commit, actual source revision and target. A dry run checks inputs only. After migration, use a release compatible with `sqlx_10` for recovery.

1. Deploy to `sqlx_10` using the release migration runner and refresh the application grants. Apply pending migrations through 10 from `sqlx_5`, `sqlx_6`, `sqlx_7`, `sqlx_8` or `sqlx_9`. A redeploy at 10 leaves the schema intact. No existing voyage is enrolled in monitoring on upgrade. Start with the optional switches unset.
2. Use an environment where Phase 2 and Desk are already mounted (`DESK_V2_ENABLED=true` and the existing server-side `MISTRAL_API_KEY`). No new credentials are required.
3. Set `DESK_V2_WATCHES_ENABLED=true` through the approved runtime projection and restart the serving processes. Staging reads the generated `.runtime-rust/runtime.env`. Verify readiness on the Rust staging listener at `127.0.0.1:8011/health/ready` and through the public staging API. This enables all eligible buyers on those processes. Keep the value consistent across replicas. The switch works independently of `DESK_V2_PROACTIVE_ENABLED`. Web Push and voice configuration are optional and unrelated to delivery.
4. Verify the buyer's `GET /api/desk/capabilities` returns `watch_mode` of `manual`. With proactive notifications on, test the closing booking prompt using `booking_attention` and the owner’s `GET /api/desk/watches?view=attention` response. Suppliers should receive `off`. Earlier servers may omit the field. An omitted field hides the entry points.
5. In an isolated test workspace, send a booking reminder request in chat and supply a cutoff 20 minutes from now. Confirm the displayed terms. Expect a single in-app reminder after the next eligible worker pass. Refresh, open it, check the example below and stop the voyage. Confirm the active list is empty.

For fuel-only reminders, deploy the server readers and booking workers first. Leave `DESK_V2_PHYSICAL_VOYAGES_ENABLED` off while old servers can still handle requests. Deploy clients that request `GET /api/desk/watches?include_physical=true` and understand both kinds of terms. Then enable the switch on servers with manual watches and verify the buyer’s `physical_voyages` capability. Legacy collection reads return only matched voyages. No migration or extra provider credential is needed for fuel-only reminders.

Turning the physical switch off stops new physical drafts and saves. Keep the dual readers and ordinary watches enabled after the first save so reminders, existing controls and retries of completed commands still work.

To turn off the pilot, unset the watches switch and restart all serving processes. Watch routes and the timer turn off. Leave the migrated tables intact. Before switching off, account for pending reminders. Re-enabling can still deliver a due reminder before the cutoff. Existing activity remains part of feed history.

## What gets saved

The authenticated account and current organization determine ownership. An immutable requirement holds vessel, port, delivery window, grade, full quantity, cutoff instant and time zone. A physical requirement sets `objective` to `physical` and omits hedge fields. A matched one omits `objective` and includes swap entry, index and period, an explicit full-match confirmation, spread target and comparison. There can be up to 50 open voyages per owner including paused ones. Buyers can review updated open quantities on a matched voyage. To change other booking terms, stop the voyage and save a new one.

| Method and path under `/api/desk/watches` | Purpose |
|---|---|
| GET on the collection | List open matched voyages before cutoff, earliest first. Use `include_physical=true` for both kinds |
| POST on the collection | Save reviewed terms with a fresh UUID `command_id` |
| GET `/{watch_id}` | Read the latest status, including closed or stopped voyages |
| POST `/{watch_id}/pause`, `/resume` or `/stop` | Send `expected_revision` and a new `command_id` for each decision |
| POST `/{watch_id}/review` | For a matched voyage, send `expected_revision` and four current decimal strings for one calculation |
| POST `/{watch_id}/confirm-coverage` | Confirm the original full match with `expected_revision`, `coverage_hold_id` and `quantity_mt` |
| POST `/{watch_id}/confirm-balance` | Approve a single review with `artifact_id`, `expected_revision`, `coverage_hold_id`, `fuel_needed_mt` and `swap_open_mt` |

On an interrupted command, retry the same body and command ID. A retry can return the original receipt. Fetch the watch again to learn its present status. A conflicting revision requires a fresh read. A standalone review writes no quotes, orders or new watch revisions. A conversational check persists its inputs and answer in the chat as described above.

## Returning to a booking

The ranking helps Vela decide what to surface. The buyer can steer the conversation to a particular ship, compare deadlines, or ask whether a reminder went out. Vela can check the current records again for a follow-up. A sent reminder means it appeared in the conversation. Phone delivery and booking status are separate. When the closing reminder was skipped, the daily alert limit had been reached. For a skipped early check-in, the worker records whether the allowance was exhausted or the remaining alerts were reserved for closing bookings. Older early records combine the two causes. They cannot tell us which one applied.

A buyer can ask “Which bookings need me today?” The dated answer uses the local calendar at each port. A closing booking in the next 30 minutes comes first, even across midnight. A booking with an early reminder today stays on the list between the early check ending and the final 30 minutes beginning.

An unpaused buyer with manual watches gets `booking_attention: true`. On a proactive Desk, opening or resuming the conversation can surface the nearest active cutoff above an empty composer. Tapping it opens that one booking. Writing a message, taking a call or reading the same closing reminder leaves the conversation clear. A paused or expired deadline never leads the prompt. The summary is independent of the notification budget. Seeing a deadline says nothing about whether the buyer booked fuel.

The private `GET /api/desk/watches?view=attention` returns `as_of`, `total` and at most ten ranked items. Only this owner response includes `watch_id` and `revision` for navigation. The conversation keeps a historical snapshot without those links. When an early check-in was skipped, the optional `check_in_skip_reason` is `daily_limit`, `reserved_for_closing` or `unknown`. A legacy skip can omit the field. This request reads no prices, creates no messages and consumes no reminder allowance. On older servers the client skips the request. Opening the detail view always reads current terms.

A read in chat or a call shares the current booking evidence with the reply checker. The saved voyage lookup omits navigation identifiers from that check. A dated handover retains the reasons recorded at lookup time. Reading the same deadline list twice in one turn leaves the latest snapshot on screen. If a reply cannot be verified, the dated list remains visible when available.

The worker can post a reminder between “Which bookings close today?” and “Did hers go out?” On a trusted follow-up, Vela can see a new observation alongside the earlier one. The service checks for a deadline list in the last four responses within 15 minutes. In a call it uses the last four completed utterances and refreshes the evidence for the checker before releasing speech. This can add one read and a verification request even for a short answer. The observation neither changes the earlier list nor creates another card. A posted reminder says nothing about whether the buyer booked.

Roll out clients and readers that understand these reasons before enabling the updated reminder worker. The notice table already stores text. The worker continues to use the same unique notice key and daily allowance.

## When only one side changes

> **Buyer**  I lifted 200 MT of Bio Methanol for Aurora.
>
> **Vela**  I’ve kept the booking reminder and paused spread checks. How much fuel do you still need, and how much of the swap is still open?
>
> **Buyer**  300 needed, 500 swap.
>
> **Vela**  300 MT of fuel against 500 MT of swap leaves 200 MT of the swap unmatched. Spread checks stay paused.

A partial fill tells Vela that its earlier assumptions may be wrong. It does not tell Vela how much of the hedge the buyer closed. A clear typed report tied to one active matched voyage puts pricing on hold, retires prior monitoring permission and keeps the booking schedule. Only the buyer can save new amounts. The original booking remains in history.

The buyer can reply in the same conversation within 15 minutes. A later report should identify the vessel and fuel grade. The `voyage_balance` review shows both open amounts, which are decimal strings in MT with up to six decimal places, bounded by the saved matched size. A new report retires any earlier approval, including one open on another device. On a lost response, retry the exact request. The review artifact ID identifies that decision.

| What the buyer confirms | Result |
|---|---|
| The original amount on both sides | Confirm the original match if no balance review or saved unequal pair is outstanding |
| 300 MT of fuel and 500 MT of swap | Save both under `open_balance` and leave pricing paused. The original 500 MT is only a reference |
| 300 MT of each | Save a new 300 MT matched revision under the same watch. Ask for fresh prices. Monitoring needs new approval |
| One side at zero | Keep the other amount visible and keep the reminder |
| Both at zero | Offer to stop the reminder. Stopping still takes a separate action |

A confirmed change preserves booking time, timezone, earlier check-in and all existing reminder receipts. The watch returns `coverage_hold_id` while pricing is suspended and `balance_review_required: true` while a balance awaits approval. Pause and resume preserve a hold. Dated results remain readable. They cannot supply fresh prices.

### Rollout

Apply migration 10 and update all readers, writers and workers before enabling holds. Deploy clients that can display both the open pair and the original terms. With Desk and watches on, set `DESK_V2_COVERAGE_HOLDS_ENABLED=true` and `DESK_V2_VOYAGE_BALANCES_ENABLED=true` together for full review. Check the buyer's `voyage_balances` capability. Suppliers and paused accounts do not receive it. Disabling the balance switch stops new balance approvals. Leave support for existing holds, command receipts and reminders in place throughout rollback. Holds alone allow confirmation of the unchanged original amount.

## Worked example

For 500 MT fully matched to a long swap at $2,000/MT, submit the following quote review against revision 1.

```json
{
  "expected_revision": 1,
  "physical_ask_usd_per_mt": "2060",
  "delivery_usd_per_mt": "20",
  "other_costs_usd_per_mt": "0",
  "exit_bid_usd_per_mt": "2052"
}
```

The delivered ask is $2,080/MT. Subtracting the closing bid gives a $28/MT spread. Adding the swap entry gives $2,028/MT, or $1,014,000 after the hedge. A target **below $35** requires a bid above $2,045. A bid of exactly $2,045 works only for **at or below $35**. Enter charges once. A zero means the charge is known to be zero or included. The pilot assumes a matched long for the full physical volume and pricing period. It does not value partial hedges, basis mismatches or remaining exposure.

### When the supplier asks for more

Keep the saved 500 MT swap entry and target unchanged. Prices below are USD/MT. Both quotes need to cover the full stem at the same time for the saving to be available.

| Check | Fuel | Delivery | Other fees | Exit bid | Spread | Hedged total | Below $35? |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| First pair | 2,060 | 20 | 0 | 2,052 | 28 | $1,014,000 | Yes |
| Higher fuel price | 2,100 | 25 | 0 | 2,110 | 15 | $1,007,500 | Yes |
| Lower exit bid | 2,100 | 25 | 0 | 2,090 | 35 | $1,017,500 | No |

On the second pair, delivered cost rises by $45 but the exit bid improves by $58. That saves $13 per tonne, or $6,500. On the third pair, only the exit bid changes. The $20 fall adds $10,000. A $9 brokerage charge on the **first** pair would take its spread to $37 and add $4,500.

A dated check uses the saved entry and revision. It needs the current fuel, delivery, bid and other charges together. Vela can also work through a conditional comparison over several messages. That comparison leaves the saved result in place. The buyer can ask for the earlier figures without starting a watch.

For a new check on the same revision, the model and verifier receive changes in delivered cost including fees, the bid, the spread and the hedged total. The earlier summary alone cannot identify which component of the delivered cost changed. These comparison fields stay out of the public card and the alert worker.

When a buyer gives two or more amounts after a saved check and the first draft uses no tools, Vela gets one read-only look within the same turn budget. She sees the latest question and up to four earlier buyer messages. That second look omits her earlier replies. She can read the saved terms, calculate or ask for a missing input. A forwarded or attached message in the thread disables this automatic retry.

A buyer can change just the swap bid. When the buyer types a bid alone immediately after a trusted voyage check, the calculator keeps the earlier delivered price and any separate fees. If Vela tests the saved target, the calculator keeps its exact condition too. The same applies when the buyer explicitly keeps the costs unchanged. For example, $2,060 fuel plus $20 delivery and $9 fees against a $2,054 exit is $35 per tonne. A new quote of $2,060 **delivered** with no extra fees against that bid gives $6.

Vela handles a longer question as a whole. If the exit bid is the only figure in the question, a conflicting reconstruction of the earlier costs cannot support a verdict. A buyer can also change a cost in words. For example, “What if the broker waives the fee?” keeps the bid and drops $9. The calculator asks for the buyer’s exact words about the change so the verifier can check the new assumption. This checks the source of the words. Their meaning still depends on model judgment. None of these comparisons refresh the saved prices.

“Below $35” and “at most $35” lead to opposite decisions at equality. Immediately after a single trusted quote, both models can see the earlier result and target for that vessel and port. A buyer who changes just the exit bid can compare it at the previous costs. The earlier delivered amount already includes delivery. The calculation shows any other fees separately. These figures cannot substitute for a fresh pair or update an alert. For a follow-up comparison with an explicit target, the assistant event keeps the calculated spread, target, condition and outcome. A short question like “Am I still inside?” can refer to that result. The checker reviews a verdict even when the draft contains no numbers. This reference expires after 15 minutes or the next exchange. The one-off result supplies no prices, swap entry, watch identifier or authority to act. A corrected reply or a comparison with no target leaves no verdict for the next turn. A revised bid can still continue the discussion. The calculator checks the new terms before Vela can give another verdict.

Even one amount immediately after a recent saved check can change the answer. A deadline, a different calculation or a failed lookup provides no evidence of the new spread. Without a new spread calculation the verifier can accept a supported answer as written or withhold it. It cannot rewrite an answer using an earlier price. A question about a missing charge, general advice or an explanation of the previous checks can still be useful. This distinction depends on the model. Measure both missed price checks and unnecessary interruptions in the pilot.

A price can also be attributed to the wrong side. Take the second pair above. “They’re at $2,094” gives $9/MT if that is the new fuel ask, or $31/MT if it is the bid to close. The amount alone cannot identify the speaker. The next comparison can use the buyer’s clarification even when they give no new number. This requires a single change after a recent dated check and a verified comparison in the same conversation. The calculator accepts that number on the other side with the original fuel or bid restored, the same delivery and fees, and any repeated target unchanged. The assumption is available for that exchange only. Neither scenario refreshes the dated check.

On a standalone matched hedge, the delivered subtotal is fuel plus delivery. With a separate fee, both models also see the full physical cost and how it contributes to the spread and hedged invoice. For example, $725.60 plus $14.30 delivery makes $739.90. Add $2.50 brokerage to reach $742.40. A $730.25 exit bid puts the spread at $12.15. With an entry of $702.25, the gain on the swap is $28, so the hedged cost is $714.40, or $428,640 for 600 MT. The original card and its replay preserve all three charge fields.

### Quoting in several messages

> **Buyer**  500 MT of biomethanol in Rotterdam. I’m long a matched swap at $2,000/MT. Are we inside my $35 spread?
>
> **Vela**  What do you have for fuel ask, swap exit bid, delivery and other fees in USD/MT?
>
> **Buyer**  Fuel $2,060 plus $20 delivery. Swap bid $2,050.
>
> **Vela**  Any other fees? If so, how much per tonne in USD?
>
> **Buyer**  None.

The net spread is $30/MT, $5/MT inside the target. Vela asks for a per-tonne rate when barging might be a flat amount for the whole stem. It also checks fees given before the two prices, or unqualified charges as large as the fuel price. “Delivery included?” leaves delivery open. A time like “delivery at 0930” cannot supply a rate. If Vela asks for just one amount in USD/MT, the buyer can answer “1.50” and Vela keeps the unit and language of the question. “My bid” alone could be a fuel order price, so Vela needs the swap exit bid identified before using it. The calculation uses the original typed amounts, with no market lookup, alert or order.

### A quick correction to a standalone quote

“Swap bid is now $1,120/MT and delivered is $1,150/MT. What's my spread?” is a question about two prices. The agent can check the $30/MT difference without asking for a quantity or swap entry. A separate broker fee still matters. A bid on its own can update a recent matched scenario only if its terms are intact.

A fresh standalone pair can go straight to the calculator. In a conversation the same pair may answer a question about a saved voyage. For example, the buyer mentions a separate $9/MT broker fee before quoting $1,150/MT delivered and a $1,120/MT exit bid. The fee moves the spread from $30/MT to $39/MT. If the buyer corrects the first quote to fuel only and confirms $8/MT delivery as well, the spread is $47/MT. All four amounts must be supported together for the saved voyage check. A bare pair cannot replace the saved terms or remove the fee.

A buyer can type “Long 500 MT at $2,000. Physical $2,060, delivery $20, no other costs. Swap bid $2,050. Am I inside $35/MT?” The spread is $30/MT. The buyer can then say “Bid’s now $2,040”. The cost rises by $5,000 across 500 MT, the spread is $40/MT and a $2,045/MT swap bid would reach the $35/MT target. A subsequent $2,045 bid lowers the cost by $2,500 from the immediately preceding check.

If the buyer says “target below $35”, a $2,045 bid produces a spread of exactly $35 and misses. A bid **above** $2,045 is needed. The standalone check, subsequent bids and saved voyage use the same comparison. For a strict limit, `check_hedge` takes `target_comparator: "lt"` alongside the target. Missing comparators on older cards mean “at most”. The price preview and reminder draft keep the distinction.

This correction reuses only the buyer's recent, explicitly identified inputs in the same conversation. The original 15-minute clock continues across corrections. An interrupted answer, unrelated turn, forwarded quote, book lookup, changed unit or ambiguous source requires a fresh check. The calculation cannot approve a change to a watch, provide an executable quote or create a bid.

## Delivery and failure cases

The local booking time is converted to a UTC instant. Time-zone validation rejects a nonexistent local time and checks the offset at a repeated hour. The worker scans every 15 seconds for reminders due from 30 minutes before booking until the cutoff. A late save enters the next eligible pass. The buyer can read the reminder in the app when they return. Booking reminders need no price feed. With proactive Web Push enabled, an enrolled device may also receive a generic notification outside quiet hours.

A pause defers an eligible delivery. An exhausted shared daily alert budget records a suppressed notice, visible in the voyage details. The worker rechecks membership, account status, deadline and controls under lock. Feed entry, audit, notice and processed status commit together before stream publication. The unique watch and cutoff pair prevents duplicate reminders, including after resume. If publication is interrupted, the saved feed is available on reload.

## Watching the spread

Looking up a voyage returns the saved facts. Vela can answer a reminder question about Aurora even if the buyer mentions discussing the spread later. When the buyer asks to check a watch, Vela can use `spread_monitor` to open its private review. The buyer decides whether to make a change.

A spread answers “when do the two prices work together?” Vela uses the supplier's ask plus excluded delivery, barging, other incremental charges and unwind fees, then subtracts the dealer’s bid to close the long swap. The swap entry matters for the effective hedged cost. It stays out of the comparison to the target. All figures are USD per metric tonne. Count any included charge once.

A buyer with a saved voyage for a vessel named Aurora can ask “Watch Aurora's spread.” Vela finds the active voyage and opens a review. The assistant can prepare a review and explain the result. Only the signed-in buyer can approve a change. Vela never sends a quote request, books a delivery, places an order or unwinds a hedge. Partial matches, prior fixings, benchmark substitutions and mismatched contracts need a separate analysis.

### Without connected providers

Enable `DESK_V2_BOOK_WATCHES_ENABLED=true` on a Desk with voyage watches enabled. No additional vendor or model key is required. The capability is `book_monitoring: true` for eligible buyers without firm feeds. A buyer can start with “Watch Aurora’s spread for 15 minutes using my $900/MT swap bid, $18 delivery and $2 other costs.” Supply all three labelled figures in that message, including zero or included charges. Review the rates and confirm in the chat.

The buyer can also ask “Keep an eye on Aurora’s spread” and answer Vela’s question with “Swap bid $900, barge $4,509 for the whole stem, other fees $2/MT.” A complete, clearly labelled answer directly after the unanswered review can skip the next model call for up to 15 minutes. Vela takes the voyage and version from the review, checks ownership and the current revision, looks up the saved quantity and reads prices from this reply alone. The reply remains in chat history and can be included in subsequent model context. Sending prices never starts a watch by itself.

For a saved quantity of 250.5 MT, “barge $4,509 for the whole stem” gives $18/MT. Vela converts an explicit flat charge only when the exact rate fits six decimal places and reproduces the total. An unlabelled set of figures, an unsupported unit or a repeating rate leaves the fields unfilled. Supply the agreed USD/MT amounts in that case.

“Aurora’s swap bid is now $890, same costs” prepares a bid-only change. The review shows the old and new bid and the two charges the buyer is keeping. A changed bid starts a new comparison of up to 15 minutes once approved.

After a supplier price check on one approved watch, “My swap bid is now $905/MT, same costs” and “Aurora 的掉期买价改成每吨 905 美元，费用不变” can go directly to review. The server takes the new bid from the buyer’s message and the charges from the current approval. It verifies the latest watch, version and vessel. A similar vessel name such as Aurora II cannot use Aurora’s charges. A competing update in another tab requires a fresh check. Outside an immediate reply, give the vessel name.

**A bid may be good for less time.** Say “Swap bid $900 good for five minutes, delivery $18, other costs $2” or “掉期买价900有效五分钟，配送费18，其他费用2。” Use the remaining time in whole minutes or seconds. If the bid arrives at 12:00 and the buyer approves at 12:04, the comparison ends at 12:05. Vela shows the exact end before approval. The clock starts when the server receives the original message. It includes time spent processing and reviewing it. No comparison outlives the booking cutoff.

“Watch Aurora’s spread for five minutes” can come before the price reply. The earlier limit applies when the reply arrives inside that window. An expired invitation needs a fresh set of prices. On a running comparison, the same request lets the buyer shorten the watch without repeating the bid or charges. “Watch it for a minute” also works as an immediate follow-up to one active approval. A longer deadline on the same bid cannot refresh the earlier one. If a proposed change expires while the buyer is reading, the current comparison keeps its original terms. Use one clear relative duration. For ambiguous times such as “until noon”, give the remaining minutes or seconds.

The buyer can give the time in a separate reply, for example “My bid is good for five minutes” or “我的掉期买价有效五分钟。” With no approval on that voyage, Vela keeps the deadline and asks for the bid, delivery and other costs together. This includes unanswered or dismissed price reviews. Only the deadline carries over. With one matching active approval, “My swap bid is only valid for 90 seconds” offers to shorten the watch using the approved rates. The buyer can decline to leave the existing terms in place. A question about a bid or a physical order instruction does not qualify as a statement of swap validity.

“The barge is now $6,262.50 for the stem” prepares a delivery change directly after a single current watch in chat. For 250.5 MT that is $25/MT. Switching from $18/MT adds $1,753.50 to the total. The review shows the difference, the existing bid deadline and the other fee. The buyer can use a rate instead, for example “Update delivery to $25/MT.” To identify a voyage explicitly, say “Aurora’s barge is now $25/MT.” An absolute charge needs a USD amount with a per-tonne or whole-stem basis. A question like “What if barging goes up by $7/MT?” only shows a hypothetical calculation.

Each shortcut uses the buyer’s active approval for this voyage. If two current voyages share the vessel name or the approval has expired, supply the complete terms. Changing another charge also takes a complete set. Vela never copies numbers from earlier chat messages. The buyer must approve the change against the current revision, version and enabled state. Keeping the same bid preserves the existing deadline unless the buyer explicitly shortens it. Declining leaves the comparison running. Retrying an accepted update does not extend it.

An immediate follow-up to a proposed change checks whether the approved terms match what the buyer just reviewed. If another tab approved a different set, Vela asks for context. Repeating the current rate requires no approval. A change that leaves a current watch inside its target keeps the previous alert quiet until a valid observation outside the target re-arms it. If no seller is available, the reply shows the active charges so the buyer can see which terms are in effect.

The worker tries to reserve up to 100 of the oldest due subscriptions every five seconds. Each replica skips locked subscriptions. The worker checks one watch at a time when fewer than eight read permits are available at the start of the page. With eight or more permits, it can check two watches concurrently. Each check still takes a read permit and its own transaction. Failed checks rotate to the back of the queue and abandoned reservations become eligible again after four seconds. Busy periods can lengthen the interval between checks. A separate status read checks the current book when the buyer opens the chat. Each price response is valid for at most 15 seconds. The assumed bid and charges last 15 minutes at most and end at the voyage cutoff if earlier. The buyer can stop the comparison and keep the booking reminder.

The requested quantity must meet the product’s minimum lot. The buyer’s quote age limit applies on every check, with a maximum of 15 minutes. Filter older asks before ranking, even if the buyer’s approved bid is still valid. For example, a $908/MT offer last updated 25 minutes ago cannot displace a fresh $922/MT offer. With $20/MT delivery and a $900/MT exit bid, the checked spread is $42/MT. A fresh offer at $913/MT brings it down to $33/MT.

Only a single eligible external seller’s REAL offer, with an expiry and enough remaining quantity for the full stem, qualifies. The approved product, lane, unit, order status, ownership, compliance and active calendar window must match. Supported scalar grades use the deployed catalog and market size rules. A named berth date cannot select a spot contract. Use an exact `SPOT`, `YYYY-MM`, `YYYY-Qn` or `YYYY-CAL` window for an order-book comparison. Other voyages still support a private quote check. A book offer does not confirm delivery capacity or a firm swap bid.

For an ask of $908 with $18 delivery and $2 of other charges, the assumed $900 exit bid gives a $28 spread. With an entry of $850 and 250.5 MT the estimate is $878/MT or $219,939 in total. To get **below** $35 the broker needs to bid **above** $893. Exactly $893 works for an inclusive limit. If the ask changes or a charge changes, recompute the required bid before acting.

Open **Quotes and costs** to see how much delivery alone can cost at those prices. Keeping the $900 bid, $908 ask and $2 of other charges fixed, delivery has to stay below $25/MT or $6,262.50 for 250.5 MT. This is the total charge outside the ask. With $18/MT already quoted, a further $7/MT reaches the boundary and misses a strict target.

### Replying to an alert

A buyer opens a notification for Aurora and starts typing “Which vessel was that for? Did I buy anything?” A notice for Vega arrives before they send. Vela should still be able to explain the Aurora alert. Meeting a level records a comparison. An order, a fill and a physical booking each need their own evidence.

When the server advertises `spread_alert_context`, the first words of a new typed question can attach one visible alert. An explicit notification link resolves the selected event for one question. Otherwise the latest conversation item must be the only visible spread alert and less than 15 minutes old. The client sends the original feed event UUID as `spread_alert_id` alongside the text and `client_turn_id`. Clearing the draft allows a new selection. Replaying a send preserves both the question and the reference. Voice, forwarded material and other kinds of replies use their own context.

The server checks the buyer, organization, feed, price source and crossing record. A matching event posted by the time of the question can supply its time, vessel, port and whether the crossing used a firm or assumed exit bid. The answer and its review receive the same dated evidence. Missing or inaccessible notices supply no voyage. A previous supplier message leaves the buyer's own notification readable and the existing tool restrictions intact.

When a buyer opens yesterday’s notification, Vela can still explain that dated event. Only a question sent within 15 minutes of the event can use its reference to focus an automatic calculation such as “What changed?” The original approval must still cover the same watch revision and episode. The buyer's app reads current prices privately. A calculation rendered by the app needs no second model call to review its label. On a later turn the answer checker can see that a review was shown. That history supplies neither approved terms nor a watch ID. Stopping or changing the watch, withdrawing a price or letting it expire cannot turn the old notice into an executable quote.

### Following up in chat

After confirming a watch, the buyer can ask a short question in English or Simplified Chinese. A direct follow-up within 15 minutes of the last trusted review or calculation can skip the model when there is exactly one current approval in that mode. The server checks the voyage, owner, revision and approval version. Other topics and ambiguous requests go through normal chat.

| Ask Vela | What the answer measures |
| --- | --- |
| What changed? | Changes in the fuel offer, delivery, other charges, broker fees and exit bid, plus the change in hedged cost across the stem. Each fee counts once. |
| What if barging goes up? | How much delivery can increase or must fall to meet the target, including the difference between a strict and an inclusive limit. |
| What if delivery rises by $7/MT? | The additional cost for the full quantity and the resulting spread. A hypothetical change leaves the current watch untouched. |
| What if barging goes up by $3,500 for the whole stem? | The new total cost after hedging and how far it would be above or below the target for all the tonnes. |
| What’s the most I can pay delivered? | The ceiling for a delivered quote and, when delivery is separate, the ceiling for the underlying fuel. |
| Would $932/MT delivered work? | The spread and hedged total for this price including delivery. Only other fees are added. |
| Would $914/MT before delivery work? | The same check with delivery added at the current rate. |
| What swap bid do I need? | The minimum or strict lower bound on a new closing bid with other amounts fixed. |
| How far below my target is that? | The difference from the buyer’s own limit. This gives no evidence of savings against an executed trade. |

The delivered ceiling is useful even before a seller appears. For a book watch, Vela can use the current approved assumptions. For a connected watch, it needs both current sources. With a $900 bid and a target below $35, reserving $2 of other costs leaves a delivered quote below $933/MT. If delivery costs $18 extra, the fuel quote must be below $915/MT. Count each charge once. An inclusive target allows equality.

The buyer can test a particular supplier price in the same conversation. Give a USD/MT price and say whether delivery is included. With the assumptions above, $932 delivered and $914 before delivery both give a $34 spread. For 250.5 MT hedged at $850, the cost after hedging is $221,442. Only the second quote is sensitive to changes in the separate barge charge. If the supplier also changes other fees, check the full new terms together. Like the ceiling, this answer uses the current bid and charges when displayed. It never updates the approved prices, signs up a supplier or creates an alert.

For example, a $4/MT drop in the fuel offer can make a buyer worse off if delivery goes up by $12/MT. With the same bid, the spread rises by $8/MT and the cost of a 500 MT stem rises by $4,000. When two charges change by equal and opposite amounts, Vela shows both moves and a flat net cost. Manual comparison receipts without those individual amounts can only explain the combined change.

A what-if question can give an increase in dollars per tonne or a total dollar increase for the whole stem. For an explicit total, Vela adds it to the hedged total and compares it with the remaining room across the full quantity. It never rounds an implied per-tonne rate first. At a spread of $28/MT and a strict target below $35/MT, $3,500 more across 500 MT hits the limit and misses the target. A $3,499.99 increase would leave one cent of room. Vela needs the currency and the basis, such as “$7/MT” or “$3,500 for the whole stem”. A bare dollar amount does not trigger this calculation.

The conversation stores the request and any hypothetical amount and delivery basis the buyer typed. The browser calculates answers from a new private price read. While a watch stays visible, it can compare consecutive readings for the same approval. Repeated prices keep the last change. A new approval, expired or withdrawn price, hidden view or reload clears that comparison. A returning buyer can still see the dated alert. Manual quote checks use their separate, dated comparison history.

A supplier can amend an offer before the dealer updates a bid, yet deliver that amendment to Vela afterward. If either timestamp overlaps the previous pair, Vela compares the two sets of prices without dating the move. The individual source times remain under **Quotes and costs**.

### With connected providers

Set `DESK_V2_SPREADS_ENABLED=true` and a single-line `DESK_SPREAD_CONNECTORS` JSON array of verified owner bindings. Each binding has `user_id`, `organization_id`, `swap_token_sha256` and `supply_token_sha256`. The last two are lowercase SHA-256 hex digests of different 64-character random bearer tokens. The server accepts up to 64 owner bindings and at most 32 KiB of configuration. Keep raw tokens outside the repository in separate, owner-only credential files. This switch should remain off until a dealer and supplier have authorized and tested the two sources.

The `spread_monitoring` capability takes precedence for a configured buyer. Activating a firm monitor issues a new subscription. Use `GET /api/desk/spread-feeds/swap` to list the relevant hedge terms and `GET /api/desk/spread-feeds/supply` to list the delivery terms. The two legs have separate bearer credentials, entitlements and sequences. Feed clients never receive a target or the opposite quote. Each source posts its subscription ID, positive increasing sequence and a single quote to its own path. An authorized adapter must independently match account, grade, instrument and contract. A key by itself cannot provide a bid.

The dealer must supply a firm full-size bid to unwind the unfixed matching long with explicit fees. The supplier must confirm the same vessel, fuel, slot, window and size with charges or explicit inclusion flags. Both quotes must be younger than 60 seconds, within 15 seconds of each other and before both expiries and cutoff. Newer routable bad data or a withdrawal invalidates that leg. A rejected sequence does not replace a newer observation. On a source interruption, withdraw the affected leg and reconcile the last accepted sequence before restarting. No live pair is shown while evidence is missing.

The adapter scripts are `scripts/vela_fix_bid.py` and `scripts/vela_supply_quote.py`. Use `scripts/vela_feed.py init` for local key creation, `list` to bind one reviewed source, `supervise` for a continuous parsed source, `publish` for a bounded batch or `withdraw` on interruption. The supervisor attempts withdrawal on silence, EOF, invalid input or shutdown. Monitor the service separately for host failure, hard kills and network outages. Server deadlines remain authoritative if withdrawal fails. The paired review kit includes the record formats and a complete connection guide.

### Delivery, stop and retention

- Read or update `/api/desk/watches/{watch_id}/monitor` under the buyer's own session. Send `enabled`, `expected_revision` and `expected_version`. A book start also includes a `reference` object with decimal strings `exit_bid_usd_per_mt`, `delivery_usd_per_mt` and `other_costs_usd_per_mt`. Replacing a running book watch additionally uses `expected_enabled: true`. A conflict requires a fresh read and review.
- When a review includes `review_until`, show that absolute end time. Send its `artifact_id` as `review_id` on approval. The server looks up that buyer’s original review, checks the watch, revision, version, enabled state and normalized prices, then applies the earliest deadline. It rejects an expired review. Omit the ID when stopping. Use `server_time` and `reference_until` from the private route for the active comparison.
- One transition into the chosen range creates at most one in-app alert. Missing, stale or withdrawn quotes cannot re-arm it. A valid outside pair can. The daily allowance reserves capacity for outstanding final reminders. A suppressed crossing is recorded without sending a notification. The live view can differ from a historical alert when the market changes.
- Vela persists the crossing and audit record before publication. A connected client receives an event with the watch reference. The current prices come from a private, uncached read. A visible monitor-capable client also checks for missed feed events on focus and approximately every 30 seconds. No device push is required. Returning buyers see the dated event even when the price has expired.
- The buyer’s open stream can receive two temporary signals after commit. Both carry only `{"watch_id":"…"}`. They add no items to the conversation and use no alert allowance. A provider update that takes a priced pair into a waiting state sends `spread_unavailable`. The client clears the old prices, cancels any earlier read and checks again immediately. The buyer can still stop while waiting.
- A first usable pair, a recovery, a change in either price or any charge, or a shorter validity window sends `spread_changed`. A new crossing card already supplies that signal. A suppressed crossing still refreshes a visible comparison. Changing the cost breakdown matters even when the total stays flat. Renewing unchanged prices for longer can wait for the regular check.
- A visible firm watch removes outdated figures on receipt and groups any revisions arriving in the next 100 milliseconds into one private read. A withdrawal or a stop cancels the queued read. A prior observation can explain a change only while unexpired and under the same approval. No offer answer survives a withdrawal.
- Each stream hub is local to its serving process. When at least half a stream’s queue is occupied, the hub skips optional repricing hints to leave room for withdrawals, receipts and alerts. A visible active watch also checks about five seconds after each response and clears prices at expiry. With an overloaded stream or a different replica handling price updates, that fallback can miss a brief window. The server still evaluates every accepted observation.
- Pausing or stopping the voyage revokes the monitor and clears its active terms. Resuming the voyage needs a fresh opt-in. Turning a deployment switch off is not a buyer cancellation. Withdraw both firm legs and stop active subscriptions before retiring a source. Revoking access requires consistent configuration on all replicas.
- An administrator pause blocks updates, including withdrawals. On pause and resume the server invalidates both affected firm prices. A delayed observation from before resume cannot restore either leg. Sequence numbers and the last crossing state survive. Reconnect both sources and send genuinely new observations before relying on the comparison again.
- The server independently sweeps up to 100 due rows every 30 seconds, including while Desk or the model is unavailable. It removes expired quote payloads, retaining only sequence and time information needed for replay protection, and clears expired active references. Read checks enforce expiry immediately. The worker schedule is a cleanup cadence. It does not guarantee physical erasure at the instant of expiry. Messages and explicitly supplied assumptions remain in the buyer’s normal chat history.

## One-time port savings alerts

An approved buyer can compare a planned port with a detour and choose **Alert me once**. The comparison alone creates no alert. Each check prices the entire quantity at each port using one eligible, full-size REAL SPOT ask from an approved independent supplier. Both asks must still be open and within 15 minutes of their last update, or the buyer’s shorter age limit. Earlier quote expiry wins. A missing ask prevents a signal.

Vela adds the buyer’s delivery rate per MT at each port. The alternate port also incurs the stated extra fuel, port fees and extra hours at the buyer’s hourly rate. The planned total less this alternate total must reach the buyer’s **positive minimum net savings in USD**. Equality qualifies. This is a snapshot using fixed assumptions. It excludes any unpriced costs, reserves no volume and never submits a bid.

### Enable and manage

Deploy `sqlx_10` as above. `DESK_V2_ENABLED`, `DESK_V2_PROCUREMENT_ENABLED` and `DESK_V2_PROACTIVE_ENABLED` all default off. The first two enable comparisons. All three must be on for new alerts and evaluation. Restart all serving processes with matching settings. Standalone comparisons and savings alerts work independently of the voyage and spread switches. Check for `port_savings: true` in the buyer’s capabilities. Upgrading or turning on a switch enrolls nobody.

- **Start.** `POST /api/desk/triggers/from-comparison/{artifact_id}` takes only `expires_at`, a UTC deadline after now and at most 24 hours from the comparison. Use the latest verified typed or dictated comparison in its thread. For a saved voyage, also apply the booking deadline and eligibility checks below. The server rereads both ports. If the target is already met, it returns the stamped result as `already_met` and starts no alert.
- **Retry or correct.** The same ID and deadline replay a decision without extending it. Each buyer and organization can have one active alert per ordered pair of ports, fuel and quantity. Active port alerts share the 20-trigger limit with recurring rules. To change the costs, cancel the alert and review a new comparison. A retry or PATCH cannot rearm it.
- **Inspect or cancel.** `GET /api/desk/triggers?comparison_id={artifact_id}` adds the owner’s decision ID and status when present. The possible states are `active`, `already_met`, `fired`, `expired` and `inactive` after cancellation. Use `DELETE /api/desk/triggers/{id}` to cancel. With Desk running, `manage_port_savings` allows owners to find active alerts even if procurement or proactive checks are off. A Desk pause blocks these routes with HTTP 423.

A current comparison shows both fuel offers and the time to recheck them separately from the maximum detour price. If a matching alert arrives, **Recheck both ports** moves to that alert. For 15 minutes after the last eligible comparison, it sends the source comparison ID and the short request in the same conversation. The server checks the latest turn and reads both ports again. A manual edit or an older comparison leaves the question open for review. On a call, adding a savings target to an otherwise unchanged comparison gives the buyer the corresponding per-tonne ceiling.

### When a comparison belongs to a saved voyage

A buyer might ask “Would Rotterdam save me $25,000 on Aurora?” Vela uses the saved SPOT stem, checks both ports and asks for any missing detour or delivery costs. If the buyer changes the route assumptions, Vela separates the change in those costs from any movement in the offers. The comparison prices a detour, without changing the voyage or a hedge.

Enable `DESK_V2_WATCHES_ENABLED` and `DESK_V2_PORT_VOYAGE_SAVINGS_ENABLED` in addition to the comparison and alert settings. The second switch defaults off. Upgrade the API, scanner and push workers before enabling it. Check for both `port_savings` and `port_voyage_savings` on the buyer's capabilities. Turning the new switch off stops new linked approvals, evaluations and pushes. Owners can still inspect and cancel earlier decisions. Drain or cancel linked alerts before reverting to workers that cannot check their voyage.

- An eligible comparison has `voyage_linked: true` and a `voyage` with the display fields `vessel`, `timezone` and `cutoff_at`. The trigger receipt and in-app alert carry the same display fields. A legacy comparison without the binding needs a fresh check. It cannot create a standalone alert.
- Show the earlier of the booking cutoff and 24 hours from the comparison, rounded down to the minute. An earlier user-selected expiry is allowed. Only send the agreed `expires_at`. A retry must keep that exact instant. The alert cannot outlive the booking.
- The server checks the owner, organization, watch revision, coverage confirmation, product, quantity and planned port when approving and again before issuing the alert or sending a push. Pausing or stopping the voyage, resizing it or reporting unmatched quantities retires the pending decision. If a typed balance report ends a live port alert, the saved reply tells the buyer. Resuming or matching later requires a new comparison and buyer approval. Cancelling just the alert keeps the booking reminder.
- If the voyage changed during review, the API returns `PORT_COMPARISON_CHANGED`. If the feature is unavailable, it returns `PORT_SAVINGS_UNAVAILABLE`. Neither response authorizes a substitute alert.

### Timing and delivery

The worker waits 5 seconds after a market signal and also checks on a 60-second timer. Each pass reads up to 200 market triggers in rotation, with port alerts first within that page. Load and page position can delay a check. A short-lived price change can be missed. The daily in-app alert budget defaults to 24 per user and organization per UTC day, subject to tighter controls and reserved closing reminders. A Desk pause, disabled switch or exhausted budget leaves an otherwise active alert eligible for a fresh check until its deadline. No check at or after expiry can fire it.

One successful check disables the alert and records the in-app comparison atomically. Push requires opt-in, respects quiet hours and carries a generic heading without prices or route details. The in-app card can explain a change using the earlier asks captured when the buyer activated the alert. If coverage was incomplete then, the card can report newly available coverage. For older alerts or inconsistent earlier data, Vela shows the qualifying snapshot without attributing a change. Recheck both ports before acting.

## Regression checks

From the backend repository with Rust, Docker and the test prerequisites available, run the following commands.

```sh
bash rs/read/tests/run_desk_unit.sh
bash rs/read/tests/run_desk_postgres.sh
python3 -B -m unittest discover -s tests/tooling -p 'test_vela_*.py'
```

The second script creates a disposable PostGIS database, applies the release migrations and role grants, and removes the container on exit. The browser harness in the paired review package also checks the named feed stream, durable reload, quote boundary and order count with a synthetic buyer.
