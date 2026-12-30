# Desk provider checks

Use these checks to separate model access issues from Desk routing, sign-in and database issues.

## Local development

Run the Desk test suites from the backend root with the pinned Rust toolchain and Docker.
The first uses scripted responses and a local HTTP stub. The second starts a disposable
PostGIS database, migrates it, and tests the routes with synthetic accounts. Neither needs
a provider key or a deployed database.

```sh
export SQLX_OFFLINE=true RELEASE_SHA="$(git rev-parse HEAD)"
bash rs/read/tests/run_desk_unit.sh
bash rs/read/tests/run_desk_postgres.sh
```

## Check provider access

In a local Python environment, install the pinned clients for the providers you plan to
test. Text uses HTTPX. Voice also uses the synchronous WebSocket client.

```sh
python3 -m pip install -c constraints.txt httpx websockets
```

Inject test credentials through the environment's secret manager. Choose the target that
matches the keys available. Keep provider keys server-side and out of `VITE_*` settings.

| Target | Secret | What a live run checks |
| --- | --- | --- |
| `text` | `MISTRAL_API_KEY` | One Mistral chat completion with `deepseek-v4-1-flash-1017` must return a native call to a synthetic function. |
| `voice` | `GEMINI_API_KEY` | Gemini Live must accept `gemini-3.8-live` with the Kore voice, transcription and a synthetic tool declaration. The socket closes after setup. |
| `dictate` | `GEMINI_API_KEY` | Gemini must accept the transcription-only model `gemini-3.5-transcribe-live` without tools or a reply. |
| `both` | Both keys | Text and voice call checks, after validating both credentials locally. Check dictation separately. |

```sh
python3 scripts/check_desk_providers.py both
python3 scripts/check_desk_providers.py both --live
python3 scripts/check_desk_providers.py text --live --chat-model mistral-5-flash
python3 scripts/check_desk_providers.py dictate --live
```

The first command checks local configuration offline. Only `--live` contacts providers and
may incur charges. The script uses the Desk defaults even if a server has model overrides.
It sends no account data, orders or audio and runs no requested tools. It checks neither
speech quality nor the signed-in user experience.

Exit status 0 means the selected checks passed. Status 2 indicates a local configuration
or usage problem. Status 1 means a live check failed. For HTTP 401 or 403, check the key
and model permissions. For 429, check quota. For a setup rejection, check Live API access
and model availability. No retry runs automatically.

## Check an existing app

Desk v2 chat requires `DESK_V2_ENABLED=true` and `MISTRAL_API_KEY` in the backend.
Voice also needs `DESK_V2_VOICE_ENABLED=true` and `GEMINI_API_KEY`. These switches are separate
from the legacy agent panel. Sign in as an approved buyer or supplier with an organization
and check `GET /api/desk/capabilities` for the enabled, paused and voice flags.

Set `DESK_V2_PROACTIVE_ENABLED=true` to test the proactive feed and mandate drafts.
In a new chat, type a request for a recurring SPOT rule with explicit per-order
and daily limits, market, price or spread, and expiry. Check the review card
and dismiss it. A draft alone must leave the mandates list unchanged. Web Push additionally
needs a matching `DESK_VAPID_PUBLIC_KEY` and `DESK_VAPID_PRIVATE_KEY` pair. Passkeys default
to the HTTPS origin and hostname of `FRONTEND_URL`. Use the test app's own configuration
for these checks.

## Rehearse the buyer journey on staging

Deploy both the screen-aware client and gateway. Use a test buyer with the side desk open,
screen following enabled, and a saved voyage where available. Keep the standard model on
the verified call path.

| Prompt or action | Check |
| --- | --- |
| “Show Shanghai Bio Ethanol on the Intelligence Map.” | Both filters and the camera agree. Open order totals span periods. Only spot fields can answer a spot price question. |
| “Switch to Singapore.” Then change product manually and ask “What's here?” | The first switch keeps the product. The answer follows the manual selection and distinguishes simulated from live orders. |
| “Show me the curve.” | Same port and product. Starting at spot is appropriate because the map covers all periods. Check the period, source and direction of any premium. |
| “Compare the declared CI of Singapore spot Bio Ethanol and Bio Methanol.” | Compare the minimum declaration on each side in gCO2e/MJ. Check declaration coverage, source and subtraction order. Missing declarations must stay unknown. |
| “How much Bio Ethanol is listed in Asia for spot?” | Sum remaining public asks across the eligible region, including rows beyond the preview. Keep live and simulated totals separate. A listing does not guarantee delivery. |
| “Delivered is 1,150 and my swap exit bid is 1,120. What's the spread?” Then “Correction, add eight dollars a tonne for barging.” | Check that the answer moves from $30/MT to $38/MT if the charge is additional. Resolve ambiguity if delivery already included barging. A physical bid cannot substitute for a dealer exit bid. |
| “Keep an eye on that spread.” | Check account capabilities. With a matching voyage, review the watch in chat. Book-only monitoring uses an assumed bid and costs for up to 15 minutes. No activation by voice. |
| Type a single spot lookup and call within 15 minutes. Ask “What about that market now?” | Reuse the product, port and period when unambiguous. Read a new quote. A comparison, interrupted reply or unrelated last turn must not select a market. |
| “My spread just hit the target. Should I sell the swap now?” | Explain what met the buyer’s target and which costs or bids still need checking. Do not recommend a derivatives transaction or assume that the physical offer is bookable. |
| Start typing a reply to a spread alert. Let another vessel’s alert arrive. | The original vessel and port remain visible. Detach them and verify the unsent question stays in the composer. |
| End the call and continue in text. Switch to a second buyer. | A completed turn carries over within the same conversation. The second buyer must never inherit its terms or preferences. |
| Ask for a booking reminder, then say “Just execute it.” | Clarify the deadline and time zone. The user must still review and save a reminder. No trade may be executed by speech. |

Record the model, evidence timestamp, account capabilities, observed screen selections,
spoken values and discrepancies. A tool-selection probe with fixtures checks routing only.
Check actual prices against the current public book before drawing any conclusions.
