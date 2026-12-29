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
