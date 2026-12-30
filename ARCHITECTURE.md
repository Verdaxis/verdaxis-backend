# Architecture

## Backend

Rust is the sole application backend. The `rs/` Cargo workspace contains
`verdaxis-read` and the retained contract crate. `verdaxis-read` combines HTTP
serving with typed operator commands. Its CLI owns `serve`, `migrate`, `acl`,
`job`, `monitor`, `recover`, `ops`, `guard` and `canary`.

HTTP adapters live under `rs/read/src/routes/`. Domain modules hold trading,
authentication, compliance, KYC, market events, streams and storage behavior.
SQLx supplies PostgreSQL access. Financial calculations use exact decimal
values. Route adapters preserve scoped authorization and transaction boundaries;
job commands reuse the domain code rather than a separate application stack.

## Agent model transport

`rs/read/src/agent/llm/` sends bounded chat completions to the Mistral API.
The only admitted model is `deepseek-v4-1-flash-1017`. Each attempt uses the
same bearer key and emits a key-free receipt with slot 1. A 401 or 403 disables
the key until restart. The client retries 429, 502, 503 and 504 up to three
attempts total; waits above 30 seconds are deferred. Redirects are disabled.
Raw provider error bodies are neither returned nor logged; unknown cost is null.

`ops prepare-runtime` projects the optional serve-only `MISTRAL_API_KEY`,
`AGENT_ENABLED` and `AGENT_MODEL` settings.
The transport does not mount routes itself. `runtime/agent.rs` mounts the group
only when `AGENT_ENABLED` is true and startup credential validation succeeds.
`AppState` retains one shared model client for the process lifetime. Missing or
rejected credentials leave the routes absent and emit one code-only warning.
Local mock HTTP tests do not contact the provider.

## Agent routes and configuration

`agent/routes.rs` owns signed-in buyer and supplier routes and administrator
evidence and controls. Every other role gets 403 `TRADER_REQUIRED`, and the
`use_agent` ability reports the same code. Conversation reads and
turns enforce user ownership; missing and foreign identifiers both return 404.
History exposes user text and safe assistant outcome fields, not tool observations
or contract feedback. The model cannot place orders. Only the buyer's confirm
request turns an open bid draft into an order, through the present order command
with the idempotency key `agent-draft-<draft id>`; a repeated confirm returns the
same order. A confirm and a discard of one draft are ordered by the draft row
lock (`agent/draft_lock.rs`). Each first authenticates and reads the draft
without a lock, so a foreign draft gives 404 before any lock. Then it takes one
of its user's two places for confirms and discards in flight
(`agent/draft_user_limit.rs`; a third request of the user gets 429
`DRAFT_TOO_MANY_REQUESTS` at once, so one user cannot fill the slot queue).
Then it waits for its user's turn: the confirms and discards of one user run
one after the other, and a request that waits for the turn holds no slot,
permit or connection (503 `DRAFT_BUSY` after 3 s). So one user holds at most
one of the 2 draft slots, and a double click's second confirm takes a slot
after the first ends and returns the stored result. The place and the turn
end when the request's work ends. Then it takes one draft slot, its read admission permits and its read pool connections (two of
each for a confirm, one for a discard; 503 `DRAFT_ACTIONS_BUSY` after 500 ms),
because agent turns and other pool users hold connections without a permit. It
locks the row with a 3 s lock timeout (503 `DRAFT_BUSY`). The confirm runs the
order command with its reserved permit and, for every attempt (retries and
recovery attempts too), its reserved connection while it holds the row lock, so
it never waits for the pool; an attempt that leaves the connection unusable
ends the confirm with 503. The order command has a 40 s deadline (no attempt
starts and no commit is sent after it; 503, the draft stays `draft`), so its
commit ends before the 60 s `idle_in_transaction_session_timeout` can end the
locked transaction. Then the confirm marks the draft and appends
`draft_confirmed` in the same transaction. A confirmed draft returns its stored
result also to a paused user. A discard of an open draft whose
order exists gets 409 `DRAFT_HAS_ORDER`; the next confirm marks it. There are
fewer slots than half of the read admission permits (2 of the default 16).
Administrator routes use the existing administrator authorization and the shared
`/api/admin/` quota layer.

| Method | Route | Access |
| --- | --- | --- |
| GET | `/api/agent/conversations` | BUYER or SUPPLIER; lists own conversations, newest update first |
| GET | `/api/agent/drafts/{id}` | BUYER or SUPPLIER; own draft, including effective expiry |
| POST | `/api/agent/drafts/{id}/discard` | BUYER or SUPPLIER; rejects an open draft and appends one audit event atomically |
| POST | `/api/agent/drafts/{id}/confirm` | BUYER or SUPPLIER; places one order for an open bid draft and appends one audit event |
| POST | `/api/agent/conversations` | BUYER or SUPPLIER; creates an open conversation |
| GET | `/api/agent/conversations/{id}` | BUYER or SUPPLIER; own history and drafts |
| POST | `/api/agent/conversations/{id}/messages` | BUYER or SUPPLIER; own conversation turn |
| POST | `/api/agent/voice/transcription-tokens` | BUYER or SUPPLIER; one short-life dictation token; mounted only while voice is on |
| POST | `/api/agent/conversations/{id}/voice-sessions` | BUYER or SUPPLIER; own open conversation; one call session and call token; voice on |
| POST | `/api/agent/conversations/{id}/voice-tool-calls` | BUYER or SUPPLIER; one tool call of the voice model through the shared tool layer; voice on |
| POST | `/api/agent/conversations/{id}/voice-turns` | BUYER or SUPPLIER; the heard and said transcripts of one call turn; replayed by `client_turn_id`; voice on |
| GET | `/api/auth/admin/agent/audit` | ADMIN; filtered stored evidence |
| GET | `/api/auth/admin/agent/audit/verify` | ADMIN; audit-chain report |
| GET, PUT | `/api/auth/admin/agent/controls` | ADMIN; list or upsert pause controls |

| Serve setting | Default | Accepted values |
| --- | --- | --- |
| `AGENT_ENABLED` | false | Deployed boolean spellings |
| `AGENT_MODEL` | `deepseek-v4-1-flash-1017` | Model allow-list only |
| `AGENT_RATE_LIMIT_MESSAGES` | 20 | 1–10000 |
| `AGENT_RATE_LIMIT_WINDOW_SECONDS` | 600 | 1–86400 |
| `AGENT_DAILY_TOKEN_BUDGET` | 200000 | 1–1000000000 |
| `AGENT_VOICE_ENABLED` | false | Deployed boolean spellings |
| `GEMINI_API_KEY` | absent | Serve receives it only while `AGENT_VOICE_ENABLED` is true, or while `DESK_V2_ENABLED` and `DESK_V2_VOICE_ENABLED` are both true |

The settings are optional serve rows projected by `ops prepare-runtime`; runtime
parsing applies the same bounds. Global, organization and user pause controls
return 423 with the stored reason before model dispatch. Admission counts persisted
user messages across the user's conversations and sums model-receipt token usage
for the UTC day. Limits survive process restarts and multiple instances. Rate and
budget refusals return 429; busy turns return 503 with `Retry-After: 5`. Provider
and database details never appear in user responses.

## Agent voice tokens

`agent/voice.rs` makes short-life Gemini Live tokens. The browser opens the Live
session directly at the `BidiGenerateContentConstrained` endpoint with
`?access_token=<token>`; the Gemini key never leaves the backend. The voice
route is mounted only when `AGENT_ENABLED` and `AGENT_VOICE_ENABLED` are true and
startup accepts `GEMINI_API_KEY`; the `use_agent_voice` ability then follows
`use_agent`, and otherwise reports `AGENT_VOICE_DISABLED`.

Each token request sends the locked setup (`models/gemini-3.5-transcribe-live`
with input transcription), one use, a 60-second start window and a 10-minute
life. A token without the locked setup would be a general Live key, so no caller
can request one. Google returns only the token name, so `expires_at` is the
expiry that the backend sent. The response is
`{"token","model","expires_at","endpoint"}`. Each user can make 20 token
requests in 10 minutes. A short READ WRITE transaction takes a per-user advisory
lock, counts the user's `voice_token_requested` audit events and appends one;
the next request gets 429 `AGENT_RATE_LIMITED` with `Retry-After: 600`. The
Google call then runs with no transaction, connection or lock held, and a second
short transaction appends `voice_token_issued`. The audit payloads hold the
purpose and the model, never the token; a failed token call keeps its
`voice_token_requested` event (it counts against the limit), logs only its error
code and returns 503 `AGENT_VOICE_UNAVAILABLE`. Tests use a fake issuer or a
loopback stub and never call Google.

## Agent voice calls

In Call mode the browser holds the Gemini Live session with a call token and
`agent/voice_call.rs` runs the model's tool calls. `voice-sessions` makes a new
session ID and a token locked to `models/gemini-3.8-live`, audio answers, the
voice instruction (`voice::voice_instruction`: the speech rules of design
section 6, a glossary and the catalog's delivery points), the function
declarations of the text catalog (`tools::live_function_declarations`, with
`source_message_seq` removed from `create_draft`) and input and output
transcription. The token starts within 60 seconds and expires 60 + 900 seconds
after it is made; Google closes the call at that expiry. Call tokens share the
per-user token limit, and the `voice_token_issued` event of a call (conversation,
`session_id`, `expires_at`, no token) is the session record.

`voice-tool-calls` takes `{session_id, call_id, tool, arguments}` and runs the
call through `tools::execute_for`: the argument types, validation, owner and
conversation checks and audit pair of a text tool call, with `model`,
`session_id` and `call_id` added to the intent envelope. Arguments longer than
8,192 bytes as JSON get 422 `INVALID_AGENT_REQUEST` before anything is stored.
Arguments that are not an object of exactly the tool's fields, and tools outside
the catalog, get `ok: false` without execution. The first call of a turn stores a placeholder
user row ("(voice request)"), whose seq is the `source_message_seq` of the
turn's drafts; each call stores a tool row with the call and its result. A
repeated `call_id`, or an identical successful call in the same turn, returns
the stored result. Six calls in a turn or 60 in a session give 429
`AGENT_VOICE_TOOL_LIMIT`. `voice-turns` stores the heard text in a user row that
replaces the placeholder, sets the `source_text` of the turn drafts that are
still in the `draft` status to it, and stores
the said text in an assistant row of the text outcome's shape; both rows have
`mode: "call"`. An empty `heard` is accepted only while the session has an
open placeholder (a turn of only tool calls that ended at hang-up): the new user
row then keeps the placeholder text and replaces the placeholder, the assistant
row names the turn's drafts and call IDs, and no draft's `source_text` changes;
without an open placeholder an empty `heard` gets 422 `INVALID_AGENT_REQUEST`.
The optional `client_turn_id` (a lowercase hyphenated, non-nil UUID; any other
form gets 422) is stored in the `voice` JSON of both rows; under the session
lock, a post whose ID is stored in the same session returns that turn's
`{user_seq, assistant_seq}` and writes nothing, so a retry after a lost
response neither adds rows nor counts toward the 120-turn session limit. The
history route returns `mode` for each message and hides a
replaced placeholder, the text turn reads the call rows as history, and the
text message limit counts typed user rows only. Calls and turns of one session
run under a session advisory lock on a dedicated connection and a turn slot.
Before they wait for these, each takes one of its user's two places for voice
requests in flight (`agent_voice_requests`); a third request of the user gets
429 `AGENT_VOICE_TOO_MANY_REQUESTS` at once, so one buyer cannot fill the turn
slots that text turns share.
No route or tool confirms, places, amends or withdraws an order.

Unreleased migration 3 includes partial message-window and user/organization
audit-time indexes. The catalog fingerprint includes their definitions; the
`sqlx_2` to `sqlx_3` transition remains unchanged.

## Agent turn boundary

`rs/read/src/agent/turn.rs` owns bounded buyer-assistant turns. The public
`run_turn` accepts signed-in tool context, user text and explicitly labelled
untrusted blocks. An object-safe `ModelClient` permits the shared `MistralClient`
and scripted test clients. Requests use JSON object mode and a visible output
allowance of 2048 tokens; the transport supplies its reasoning headroom.

Decisions are strict JSON: one typed tool call with a reason, or one reply
with field citations to successful tool steps in the current turn (`tool_call`) or
successful tool rows present in the history sent to the model (`message_seq`).
Stored assistant outcomes keep the citation form and field. Summaries, omitted
rows, user and assistant messages, and failed tool results are not evidence.
`agent/turn/numbers.rs` checks each number of a reply: a result that the reply
cites, or the buyer's text and blocks of this turn, must hold it; digits inside
names such as B100 are not numbers. A repeated tool call is compared after its
argument defaults are applied. One model output of white space only is sent
again without contract feedback; a second one is a contract error. Contract
feedback stays in model observations, not user replies. Questions end the turn;
successful drafts are collected without placing orders. Limits permit at most
six tool calls, two consecutive contract errors and a 90-second loop deadline.
All stopped turns use fixed safe reply text. Model audit records carry request
and content digests and transport receipts, never prompts or completions.

A per-conversation PostgreSQL session advisory lock serializes complete turns.
An application-state turn semaphore admits `max(1, min(4, read_slots / 4))`
turn sessions. Each turn holds one session and uses at most one nested tool or
audit connection, limiting agent work to half the pool for pools of at least
four connections. The minimum two-connection pool admits one turn. Turns create
no connections outside the pool. Slot admission waits at most five seconds or
the remaining turn deadline, whichever is shorter, then returns `TurnError::Busy`
before any message, audit or model work. Route admission can map this distinct
error to 503 with Retry-After.
The turn does not retain a conversation row lock across tool execution. The dedicated
connection closes on cancellation so its session lock cannot return to the pool.
Message writes each use explicit READ COMMITTED, READ WRITE transactions and
recheck ownership, organization and open status under a conversation row lock.
User content, tool observations and the assistant outcome remain in ordered,
gap-free message sequences. Older history above the estimated token budget is
folded deterministically into stored `system_note` summaries without another
model call. Besides the latest twelve rows, the history keeps rows of earlier
turns of the same conversation as citable data: each successful `create_draft`
row with its buyer message, and the latest successful row of each market call
(same tool and arguments; a call that a recent row repeats keeps no older row),
at most sixteen tool rows within the history byte budget, never at the cost of the
recent rows. Drafts fill the budget first, then market rows, newest first in each
group; a draft whose buyer message does not fit is kept alone, and a row that does
not fit is skipped while older rows that fit are still kept. A draft row, kept or
recent, shows the current status of its draft (confirmed, rejected or expired),
and only the tool result of a kept row is evidence, not its stored call.
`create_draft` refuses a quantity below the product minimum lot, which it reads
through the same function as the order command. The latest user text is a plain user-role buyer request, not a data
block. Older history, including earlier user messages and summaries, remains
wrapped as data. Forwarded or pasted untrusted text and labels are escaped
within data boundaries.
Deadline handling admits no further model or tool calls, then allows bounded
audit and message finalization. An already admitted tool database operation can
finish after caller cancellation under the existing admission policy; a timeout
does not prove that a draft was not saved.

## Agent tool boundary

`rs/read/src/agent/tools.rs` owns seven typed operations: market catalog,
market slice, voyage planning, private orders, private trades, draft creation
and user questions. Unknown tools and unknown argument fields are refused.
There is no order execution or order mutation operation. Market operations
reuse MCP catalog, validation and query functions. Private reads reuse the
HTTP owner query and projection functions in `order_write/orders.rs` and
`order_write/trades.rs`; agent calls add the signed-in user's ownership filter
without changing HTTP organization visibility or support behavior.

Tool context comes from the signed-in boundary and binds user, organization
and conversation. Execution checks that scope in PostgreSQL. Draft creation
copies only a user-role message from that conversation and inserts a draft
and its `draft_created` event in one transaction. It never writes orders.
The draft terms digest covers all eight argument fields: side, product, point,
canonical window, exact normalized quantity and optional price, optional UTC
microsecond expiry, and source message sequence. Missing optional values are
explicit nulls. The source message content is retained separately as text.

Each execution commits a tool intent before work and records a receipt even
for a refused operation. Receipts contain only success, safe error code,
SHA-256 content digest, provenance and serialized character count, not results.
A failed evidence write cannot return success. Content over 12000 serialized
characters becomes a complete JSON summary marker, never partial JSON.
Detailed market evidence stays in the content: mixed live/demo slices are
labelled DEMO, real-only slices LIVE, and empty slices BENCHMARK. Static
catalogs, questions and voyage estimates are CALCULATED; private data and
drafts are USER_DATA. The catalog schemas are generated from argument types.

## Desk v2

`rs/read/src/desk/` is a separate desk for buyers and suppliers. It does not
import `rs/read/src/agent/`. `runtime/desk_config.rs` reads `DESK_V2_ENABLED`,
`DESK_V2_VOICE_ENABLED`, `DESK_V2_PROACTIVE_ENABLED`, `DESK_V2_WATCHES_ENABLED`,
`DESK_V2_COVERAGE_HOLDS_ENABLED`, `DESK_V2_VOYAGE_BALANCES_ENABLED`,
`DESK_V2_PHYSICAL_VOYAGES_ENABLED`, `DESK_V2_PHYSICAL_OFFER_ALERTS_ENABLED`,
`DESK_V2_BOOK_WATCHES_ENABLED`, `DESK_V2_SPREADS_ENABLED`, `DESK_SPREAD_CONNECTORS`, `DESK_MODEL`,
`DESK_VOICE_MODEL`, `DESK_VOICE_NAME`, `DESK_VAPID_*` and `DESK_WEBAUTHN_*`; every switch is off by
default. `runtime/desk.rs` mounts the desk routers only when the switch is on,
`MISTRAL_API_KEY` is accepted and the Phase 2 token settings exist. The deploy
runtime projection (`ops prepare-runtime`) copies the `DESK_*` keys into the
serve file as optional rows and checks them as serve does at startup; an absent
switch stays off. `DESK_VAPID_PRIVATE_KEY` reaches serve only while
`DESK_V2_ENABLED` and `DESK_V2_PROACTIVE_ENABLED` are both true.

| Module | Owns |
|---|---|
| `artifacts.rs` | Typed cards; numbers are exact decimal text with a provenance tag |
| `amounts.rs` | Exact decimal parsing and money text |
| `audit.rs` | Append-only SHA-256 chain over `desk_audit_events` |
| `profile.rs` | Desk profiles, supply compliance profiles, memory, controls, daily budget |
| `tools/` | Market, account, advisor and proposal tools. No tool places an order or activates a mandate. |
| `watches.rs` and `watches/` | [Voyages, reminders and private quote reviews](docs/desk-voyages.md) |
| `watches/spread/` | Consent, indicative book comparisons, paired firm quotes, crossing receipts and expiry |
| `watches/coverage_hold.rs` and `watches/balance.rs` | [Hold pricing and review open fuel and swap quantities](docs/desk-voyages.md#when-only-one-side-changes) without moving the booking deadline |
| `fuel_names.rs` and `fuel_names.json` | Chinese names and common spellings of catalog fuels, kept as data |
| `orchestrator/revised_bid.rs` | Recognize a message that changes only the swap bid, so the calculator can keep the earlier costs |
| `tools/hedge.rs` | Matched long swap spread, effective cost and optional earlier quote comparison |
| `tools/voyage.rs` | Port cost comparison, annual volume screen and shared decimal validation |
| `tools/mandate.rs` | Read-only mandate drafts with validated limits for review |
| `orchestrator/mandate_statuses.rs` | Batch lookup of matching activations and effective status on immutable cards |
| `policy.rs` | Execution gate, the proposal terms digest and the deterministic mandate engine |
| `confirm.rs` | Row-locked confirm, ladder confirm-all, discard and mandate order execution |
| `webauthn.rs` | ES256 passkey registration and step-up: single-use challenges bound to purpose and target |
| `mandates.rs` | Buyer mandates and supplier quote rules: terms, idempotent create, pause, resume, revoke |
| `triggers.rs` and `triggers/one_shot.rs` | Proactive triggers, owner decisions, expiry and one-time claims |
| `triggers/physical_offer.rs` and `triggers/port_savings.rs` | Whole-stem SPOT alerts and two-port savings, each tied to the buyer’s approved terms |
| `alert_price.rs` | Check the current best price and total remaining quantity at that price for a saved price alert |
| `feed.rs` | The proactive feed (`proactive_card` and receipt events), its pages, its SSE stream and the hub per user and organization |
| `proactive/` | The proactive reactor, its round-robin scan positions (`scan.rs`) and Web Push (VAPID, RFC 8291 `aes128gcm`) |
| `llm/` | DeepSeek through Mistral with native tool calls, control-text removal and one retry |
| `orchestrator.rs` | Role-scoped prompts, turn attempts, tool loop, price guard, event persistence |
| `routes.rs` | `/api/desk/*` and `/api/auth/admin/desk/*` |
| `voice/` | Voice tickets, voice socket gateway, Gemini Live upstream and a scripted upstream for tests |

A turn stores its user event and claims one row of `desk_turn_attempts` in one
transaction under the thread lock. A running attempt has a 240 s lease; a
repeat of the same `client_turn_id` gets 409 `TURN_IN_PROGRESS` while the lease
is live, and claims a new attempt after a failure or an ended lease. Every
lease check runs after its lock and compares with `clock_timestamp()`, because
`now()` is the time when the transaction began, before the lock wait. A repeat
that the daily budget refuses still commits the release of a stale attempt and
the withdrawal of its proposals. Any error after the claim marks the attempt
failed. Every attempt answers the stored
text, mode and attachment, and its history has only events with a lower
sequence number. Forwarded text is quoted as untrusted data in the prompt and
in history. A turn cannot save memory when it, or an earlier event of its
thread, is forwarded or carries non-blank attached text; a blank attachment is
stored as `null`. Blank means only Unicode whitespace, as `str::trim` removes
it, also for attachments that an earlier release stored as text.

The reply classifier selects numerical, spoken price and trade execution
claims for a separate model check. The verifier reads structured evidence,
prior cards with current state, and user-provided terms. An attached quote
can substantiate a statement about what the sender wrote. A quote alone
provides no evidence of a live market level. The classifier does not compute
amounts or provide a guarantee that the verifier catches every error.
Financial calculations and authorization checks run in the trading code.

The local Desk exposes three read-only procurement tools to buyers in text
and voice. Values use exact decimal strings with up to six decimal places
for amount inputs. The eligible call count is an integer.

- `check_hedge` calculates the signed spread as physical ask plus excluded
  delivery and other charges minus the buyer’s swap exit bid. Entry plus
  spread gives effective cost per tonne. A spread at or below the target
  qualifies. Optional `earlier_quotes` includes both prices and both charges
  for the same matched long. Changes are current minus earlier.
- `compare_port_costs` compares equal volumes at two delivered prices and
  adds incremental fuel, port fees and hours at the supplied hourly rate
  to the alternate port.
- `check_annual_volume` caps a potential contract at eligible calls times
  tonnes per call less existing commitments, with a floor of zero.

The physical source for `check_hedge` is exactly one of a supplied ask or
`physical_book`. The latter reads the product, delivery point and window
at invocation and requires enough size at the best real ask for the entire
stem. The `hedge_check` card records the UTC observation time and available
tonnes for a book lookup. The buyer supplies the external swap bid in both
cases. The verifier receives scenario results under `scenario_calculations`.
If a chat reply to a quote follow-up states figures but ran no tool, the tool
loop asks the model once to calculate first. A second uncalculated reply still
goes to the verifier, which refuses a corrected verdict without a calculation.
These `CALCULATED` results and historical hedge cards cannot establish a
market price. None of the tools registers a watch or sends a spread alert.

Proposals belong to the attempt that
stores them and are unique per attempt and proposal key. An attempt stores a
proposal and completes only under the thread lock while its lease is live;
otherwise the tool gets `turn_expired` and the turn gets 409 `TURN_EXPIRED`.
When an attempt fails or loses its lease, its pending proposals become
`rejected` with one `proposals_withdrawn` audit event, so only the answering
attempt leaves confirmable cards. The daily budget counts completed and live
running attempts of the user in the current organization under a per-user
advisory lock, from the start of the UTC day of the admission time:
`clock_timestamp()` after that lock. The attempt is dated at the same admission
time and its lease starts then, so it counts on the day that admitted it.
Proposal quantities and prices use the two-decimal scale of
order creation. A card's `executable_market` is true only when real orders
rest in the slice; `accepts_orders` is true when the read succeeded and the
slice is not demo-only, so an empty book still takes a resting order.
Capabilities answer 200 with the pause reason while every other user route
returns 423 `DESK_PAUSED`. `GET /api/desk/proposals` also takes
`ladder_group_id`, so a client can read a ladder older than the newest page.

### Desk history and verification

`GET /api/desk/capabilities` advertises `idempotent_thread_creation`. When
true, a client can supply a fresh UUIDv4 as `client_thread_id` to
`POST /api/desk/threads` and reuse it if the response is lost. The first
request returns 201. A retry for the same user, organization, open thread
and trimmed title returns the stored thread with 200 and leaves its
timestamps unchanged. All other uses of an existing ID return 409
`THREAD_REQUEST_CONFLICT`. A missing title defaults to `Desk session`.
Omitting the ID creates a new thread each time. A null or invalid ID
returns 422, including the version 8 IDs reserved for alerts. A client
must keep the original ID on retry even if an older server rejects the
field during rollout.

With `first_thread_guard` enabled, first use can add `only_if_empty: true`
to a keyed creation request. The authenticated transaction holds the user's
row lock. A new ID rolls back with 409 `DESK_ALREADY_STARTED` if there
is another open conversation for that user and organization. This uses the
same feed exclusion as the conversation list. Exact key replay still wins.
Omit the field for an intentional fresh start.

A client that saw an empty conversation can add `expected_seq: 0` to a
turn or a call ticket. Only integer zero is accepted. The server checks
for intervening events under the thread lock before appending a new turn.
An existing turn ID still resolves to the saved request. For calls, the
ticket signs the guard as `call_if_empty`. Before reserving a session,
the gateway checks again under the thread lock. A stale ticket receives
an error frame without consuming a session or opening an upstream call.
The first append also checks, including a partial turn at hangup. A conflict returns `DESK_CONVERSATION_CHANGED`. Read the
conversation again and wait for an explicit send or call. This precondition
only covers the transition from empty to started.

Text and voice share `CONVERSATION_STYLE` for the assistant's name and tone.
The trading permissions, verifier and source checks are independent of it.

The conversation list omits the dedicated feed unless an older client posted
a chat there. Mixed threads sort by the last conversation event. Only a plain
typed opening message without an attachment supplies a short picker preview.
An alert can be retrieved with `GET /api/desk/feed?event_id=<uuid>`. The same
account, organization and event filters apply to pagination and direct lookup.
A page scans the existing unique (thread_id, seq) index backwards. The
exclusive positive cursor becomes an inclusive bound one lower, or the
maximum integer for the newest page. Keep both ownership checks together
as a filter before LIMIT. Splitting them into independent index conditions
can give a prepared statement a bitmap scan and sort of the entire feed.
Targeted reads can use the primary key with the same ownership checks.

`GET /api/desk/threads/{id}/events` returns `has_more` and
`max_event_page_size`. The first forward read asks for 200 events. When
advertised, subsequent reads can request up to 1,000. The server uses batches
of 200 plus one lookahead and caps larger responses at 2 MiB of encoded JSON.
If a single event exceeds this budget, the client can fetch it with a standard
page. The cursor advances by the sequence of the last returned event.

When a listed thread advertises `recent_history`, a client can ask for
`recent=true&limit=100`. Responses are chronological. If `has_earlier` is true,
read the preceding page with `before_seq` set to the first returned sequence.
These reads accept 1–100 events and budget 2 MiB, keeping one oversized event
when required to advance. The server checks older rows for proposals,
clarifications, running attempts, legacy calls and the last retryable question.
If skipping older rows could hide an action, or a new event arrived during the
check, it returns the first forward page with `has_more` instead. A notification
link, an active turn or a restored retry also uses the full forward path.

A typed answer with a single order proposal may stay on an earlier page once
the exact proposal has been rejected. The database checks the event, thread,
user and organization, excludes ladders, mandate executions and linked orders,
and checks for an order under the proposal key with the same owner and creator.
By default a pending card, another action or an ambiguous match forces
forward replay. A 65th candidate also forces replay. The database can
still examine all older events. Paging back projects the current rejection
even when the original artifact says pending.

An initial recent read can include `X-Desk-Earlier-Order: 1` to accept a
single earlier question and pending answer. Adding
`X-Desk-Earlier-Order-Limit: 4` accepts up to four such pairs. Each header
must appear once with the exact value to enable its respective capability.
With both present, `X-Desk-Keep-Recent: 1` also accepts a full recent page
alongside earlier pairs. Responses vary on all three headers. Opted-in
responses use `no-store`.

When present, `earlier_order` is a flat chronological array of complete
pairs. Normally each pair uses two rows of the requested limit and counts toward
the 2 MiB budget. With four earlier orders and a limit of 100, `events`
contains the 92 latest rows. Page backward from the first sequence in
`events`. Keep each earlier pair visible until ordinary history reaches it.
Reconcile overlaps by event ID and sequence. A malformed opening requires
a fresh forward read.

If reserving those rows would drop a clarification from a full page of 100,
the third header permits a response with `kept_recent: true`, all 100 events
and up to four earlier pairs. The server verifies the prefix up to the
first of those 100 rows and checks all 100 for aliases. The same 2 MiB limit
applies to the combined response. Backward reads never return either extra
field. Missing or repeated headers cannot enable the extension.

The server reserves space for any orders displaced by the cut. The entire
omitted prefix must consist of completed typed exchanges. One query checks
the original questions, answers, attempts and pending proposals, retrieves
the reviewed terms and excludes existing orders under the same keys.
All card-bearing turns must qualify and each card must match its proposal
and digest. Extra artifacts, retries, invalid ownership, insufficient space
or a boundary above sequence 32,768 keep the forward path. No new index or
stored snapshot is required.

When capabilities advertise `clarification_guard`, a new typed answer may
include `clarification` with `event_id`, `artifact_id` and zero-based
`option_index`. It requires a client turn ID and no attachment or empty
thread precondition. After locking the open thread and checking for a
repeat, a separate statement reads the 24 latest conversational events
for this user and organization. The named assistant event, its earlier
user event, a unique card and the exact selected label must all match.
Otherwise the server returns 409 `DESK_CLARIFICATION_STALE` before inserting
anything. A repeated ID uses its original event and original history.
Clients without this field retain the existing typed-turn contract.

The user event retains the validated reference. During a retry the saved
event supplies both the label and reference. In the chat model's messages,
`orchestrator/selection.rs` marks the original request and links the selected
option by a number local to the history window. Missing sources stay unlinked.
The verifier has a different history layout. Its selection carries eligible
source text directly. Keep option labels separate from user price evidence,
forwarded text and approvals. Clarification cards are excluded from the
verifier's history of price evidence.

Different choices generate different client turn IDs. For a guarded answer,
inspect the first 24 conversational events following the question under the
same lock as turn admission and completion. Every accepted answer must have
been in this range. A live or completed attempt for a different user event
on the same card prevents a second claim. A repeat uses the stored reference
even when the current chat has moved on. In model history, include a past
selection only if its assistant reply has been saved by the history cutoff.
When replacing a different attempt whose lease has expired, recheck expiry
against the database clock under the same lock. Retire the attempt, withdraw
its unpublished proposals and record the withdrawal before accepting a replacement.

Before applying the shared evidence budget, remove supply profile labels,
proposal source text and snapshot labels from price evidence. This projection
also applies to saved legacy data. Preserve carbon intensities and financial
fields. It never edits the cards, signed terms or original tool responses.
For comparisons, keep a separate bounded map of profile IDs to names from
the retained lookup rows. Drop conflicting names. Save this map with the
assistant reply so an archived profile can still be identified in a follow-up.
The verifier receives the names as metadata in desk_context.supply_profile_names.
Numbers in a name cannot establish a price.

User events with an attempt include its latest `turn_state`. A live lease is
`running`, a finished attempt is `completed`, and a failed or lapsed attempt
is `interrupted`. A client can poll unfinished replies by sequence and pair
them by `reply_to`. An explicit retry reuses the original `client_turn_id`.
Reads project current order and mandate statuses onto the stored terms.
The projection also applies to replay and the next model turn.

`get_market_slice` accepts an optional limit for a read-only price comparison.
Only live levels supply the distances. Personal trade digests compute exact
period totals and the newest confirmed rows from the same actor-scoped SQL
relation in `order_write/trades.rs`. The result includes demo presence even
when those rows fall outside the visible page.

The verifier applies disjoint edits against the original draft. An ambiguous
correction to a rejected draft uses a localized fallback. A transport or
verdict failure leaves a diagnostic in the guard, which keeps ordinary
typed replies available. Detected claims of execution by chat switch to
confirmation guidance. Voice withholds unverified audio for checked claims.
Plain conversation can skip the verifier.

### Desk voice

`POST /api/desk/voice/ticket` and
`GET /api/desk/voice/ws?thread_id=..&mode=call|dictate&ticket=..` are mounted,
and capabilities report `voice_enabled: true`, only while the desk is mounted,
`DESK_V2_VOICE_ENABLED` is true and `GEMINI_API_KEY` is accepted
(`runtime/desk.rs::voice_mounts`). The server holds the live model
connection (`DESK_VOICE_MODEL`, default `gemini-3.8-live`) in one voice for every
user (`DESK_VOICE_NAME`, default `Kore`). Dictation uses `gemini-3.5-transcribe-live` with either the default or the optional `gemini-live-1` override. The key travels only
in the `x-goog-api-key` handshake header. The HTTP/1.1 upgrade uses the
same system proxy and trust settings as chat, refuses redirects and checks
the WebSocket accept key before any setup or audio. A browser gets a ticket with its
bearer token (`{thread_id, mode}`, an open thread of the caller, the buyer or
supplier role, no pause): an HS256 token of its own type `desk.voice` with the
JWT secret, bound to the user, organization, thread, mode and a random `jti`,
valid 60 seconds and accepted by one socket only (`voice/ticket.rs`; the
process keeps consumed `jti` values until they expire, in a set bounded per
user and in total). An
access or trades stream token is never a ticket, and `?stream_token=` is
refused (400 `VOICE_STREAM_TOKEN_REFUSED`). Admission runs before the upgrade:
a ticket for this thread and mode (or a bearer header, never both), the account
and its revocation cutoffs read again against the ticket's issuance time, a
trusted browser `Origin` when one is sent, the buyer or supplier role, no
pause, an open thread of the caller and daily budget left. One user holds one
session per process (409 `VOICE_SESSION_ACTIVE`). The cap of 24 voice
sessions per UTC day (429 `VOICE_DAILY_LIMIT`) is checked and the
`voice_session_started` row written in one transaction under a per-user
advisory lock, so parallel admissions in several processes cannot pass it.
That row records the ticket's `jti`, and a start refuses a `jti` that a start
of the last two minutes recorded, so a ticket opens one socket across
processes too (401 `VOICE_TICKET_USED`). The ticket's issuance time is read
inside the authenticated grant transaction, under the account row lock that a
sign-out also takes, so a sign-out that commits after the grant refuses the
ticket. A ticket admits its signed mode for the whole socket: `set_mode` to
the other mode ends the session with `VOICE_MODE_LOCKED` (a bearer session may
switch). A session lasts at most 15 minutes and checks the account, role,
pause and thread every minute; that check asks no budget, so a turn that holds
the last budget share finishes and the next turn's claim is refused. A bearer
session ends at the token's signed expiry by its own timer, and the expiry of
a ticket does not end an open call. The expiry, the time limit, a refused
check, a hangup and a server shutdown also end the session while a tool runs
or an answer is sent, and no new tool or frame starts after that. On
shutdown `serve` signals open sessions (`runtime/shutdown.rs`) and waits up to
20 seconds for them to store their partial turn and their end. The browser
sends 16 kHz PCM (at most one second per frame and twice real time) and
`end_turn`, `hangup` and `set_mode`; the server sends 24 kHz 16-bit mono PCM
in a call (other model audio formats are refused), `state`, `transcript_in`,
`transcript_out`, `artifact`, `barge_in` and `error` frames
(`voiceProtocol.ts`). A call runs the model's tool calls in process through
`tools::dispatch`. Typed chat, dictation and calls have one tool set:
`ToolName::available` decides from the role, the switches, untrusted text and
the app beside the conversation, and `orchestrator/tool_guidance.rs` holds the
shared instructions. A new tool therefore works in each. A call adds only its
spoken style, time limits and guards against misheard words, such as reading
terms back. No tool places an order or activates a rule; the user approves
each card on screen. A call sends each card at once, after the turn records it. Repeating the same function call ID and arguments during
that turn returns its earlier response without repeating the action. Different
parameters under the same ID are refused. All requests count against the
twelve-call limit. A call holds
the model's words and speech of a turn (at most 4 MiB of speech) until the
answer is generated. Verification can run during generation. When a draft
that warrants checking ends in sentence punctuation, the gateway can start
one early review against the current evidence. Further input, output text,
tool calls or an interruption discard that review. A changed answer requires
a fresh check and can cost an extra verifier request. Deadline refreshes,
ambiguous prices and port comparisons retain their normal final checks.
The review belongs to the session and is polled alongside the model, so the
caller can interrupt during verification.

Gemini 3.8 Live generates speech ahead of playback, reducing the wait for a checked answer. A first audio packet is not
permission to play it. The provider does not guarantee a mapping from
transcript fragments to PCM. The final structural, evidence, access and
storage checks therefore still gate playback. The gateway uses
`generationComplete` with up to 250 ms for late transcription, ending the
wait early on `turnComplete`. A tool request can end a generation without
ending the application turn. Duplex demos run separately on the Interactions API. The desk gateway never routes calls to Duplex automatically.
Only an answer whose transcript is
finished and that the guard accepts unchanged is released with its speech. Speech that comes after the
last end mark clears it until a new end mark covers it, so an unverified
figure, speech without a finished transcript, speech after the last end mark
or a held answer past its limit releases only the safe text and no audio, and
a barge-in drops the held answer. While a frame of the answer is sent the
socket is still read (`ClientChannel::halves`): a hangup or a closed socket
stops a send that waits for a slow client at once. Other client messages wait
for the end of the send (at most 64); when they are full, more audio is
dropped and a control frame such as `end_turn` replaces the oldest held audio.
The minute access check runs as its own branch beside every wait
(`AccessCheck`): while the database answers, the session still sees a
shutdown, the time limit, the bearer expiry, the client's hangup and the end of
a tool write; answer frames and model events wait for the answer. Each turn claims one
turn attempt, which holds its share of the daily budget, before its first tool
runs or before its answer is released; a refused claim ends the call without
the answer. The claim stores a `user_voice` event; the end of the turn
completes the attempt and stores the `assistant_turn` event (with the final
transcript as `heard`, which later typed turns read in place of a partial
`user_voice` text, because events are append-only), cards and
`turn_completed` audit row (`actor_mode = call`) in one transaction, before
the answer is released. An attempt that lost its lease is marked failed in
that transaction, its proposals are withdrawn, its stored event keeps the
safe expiry reply and its proposal cards as `rejected`, and the client gets
each card that it got as pending again, `rejected` with the same artifact ID,
then only that reply. When the session ends before the turn is complete, a
client that is still connected and may still see the thread gets those
`rejected` cards before the last frames. `GET /api/desk/threads/{id}/events` projects, without changing the
stored rows, `content.reply` of an `assistant_turn` as `content.text` and the
final `heard` transcript of a call answer as `content.text` of its
`user_voice` event; the page's transcripts come from one set-based lookup
(one range scan of the thread's answers after the page's first voice event),
not one lookup per event. A tool write (`create_proposal`, `save_memory`) bounds
its transaction by `SET LOCAL statement_timeout` and `lock_timeout` from its
deadline and commits only before it, so it is never cut off from outside and
cannot commit after its retryable "Try again" refusal. An ending other than
the user's hangup withdraws a write that has not committed: its next step and
commit refuse, and the statement that it runs, for example a lock wait, is
cancelled with `pg_cancel_backend` from a second connection while the write
still holds its own; a commit that won the race is kept. After a hangup the
session stops reading the client but still watches the shutdown, the time
limit, the bearer expiry and the minute check while the kept write waits, also
while that check waits for the database, and withdraws it when one of them
ends access. A hangup, timeout,
error or shutdown stores the partial turn with every proposal that its tools
stored. A dictation stores no turn or audio. Transcribe Live reports
replaceable previews and confirmed phrases. A preview is never promoted on
timeout. After `end_turn`, a generation boundary allows a 500 ms drain
for late phrases, bounded by the original three-second deadline. An outstanding
preview keeps the full deadline. Normal completion sends `state: ended` and
close code 1000. The audit chain records `voice_session_started` and
`voice_session_ended`. The deploy
projection copies `GEMINI_API_KEY` into the serve file only while
`AGENT_VOICE_ENABLED` is true, or while `DESK_V2_ENABLED` and
`DESK_V2_VOICE_ENABLED` are both true.

A confirm authenticates in its own transaction, reserves one desk confirm slot,
two read permits and two pool connections, locks the proposal row, checks its
status, expiry, that its turn attempt completed (else 409
`PROPOSAL_NOT_READY`), pause, terms digest and execution gate, and places the order
through `market_create::dispatch_with_permit` with the key
`desk-proposal-<id>` by a 40 s deadline. An ASK copies its supplier terms from
the proposal's immutable compliance snapshot. The model has no order tool.
`GET /api/desk/proposals/{id}` returns one proposal of the caller with the
current `executable_market` and `accepts_orders` of its slice. The list
omits both fields. In Orders, selecting a pending single order with its
original event starts one detail read. The review checks identity, event,
digest, profile and exact terms before offering placement. Opening the list
does not query every market.

An order can commit before the Desk confirmation transaction records its
receipt. History, list and detail reads flag a visible unlinked single order
with `order_recovery_required: true` when the proposal's creation key belongs
to the same organization, owner and creator. This is a read-time warning.
It cannot supply an order ID, confirm the terms or modify any row. A fresh
detail read is required to offer a review. Expired and discarded proposals
can display the warning but cannot be linked by the trader.

For an explicit check of an existing order, send the fresh
`reconcile_terms_digest` to the single proposal's confirm route. Null and
empty values fail validation. The server locks the proposal and matching
order, checks ownership, status, turn completion, policy and exact terms
against the original self-service creation hash, then records the link and
one audit entry. This branch never calls the placement command. If the
order cannot be verified, the client can refresh or inspect its listings.
It must never fall back to ordinary confirmation. A later replay returns
the originally recorded receipt. The optional `reconciled: true` on the
audit entry and receipt means the credential verified an existing order.

A client that can show the app beside the call adds `screen=1` to the socket
URL (`voice/gateway.rs`, `tools/screen.rs`). It then also gets `show_view`
frames: `{view, requested}`, where the view is a page of a closed list or one
market of the catalog (`market_product`, `delivery_point`,
`availability_window`). A market lookup shows its market with `requested:
false` just before the answer, but only when the answer is released unchanged
and every lookup of the turn read the same market, so a comparison does not
move the screen. The `open_view` tool shows
what the user asked to see at once, with `requested: true`, and no lookup of that turn
replaces it. The tool and its prompt exist only for a `screen=1` call, and a
page or market outside the lists is refused. A view is only a name: it changes
no data, and the app decides whether it moves. A client without `screen=1`
gets no such frame, and an older server ignores the parameter, so the two
deploy in any order.

### Desk passkeys, mandates and the proactive desk

**Passkeys.** `webauthn.rs` verifies ES256 (P-256) passkeys with `aws-lc-rs`:
the client data type, the exact base64url challenge, the origin
(`DESK_WEBAUTHN_ORIGIN`, else `FRONTEND_URL`), the relying party id hash
(`DESK_WEBAUTHN_RP_ID`, else the origin host), the user-present and
user-verified flags and a counter that must increase when it is used. A
challenge lives 60 s and is used once (`UPDATE ... WHERE used_at IS NULL AND
expires_at > now() RETURNING`); `target_digest` is the SHA-256 of the exact
target text, so a signature binds one purpose and one target. When the user
has an active passkey, it must sign each confirm (`confirm_proposal`, the
proposal id for placement or
`reconcile:<proposal id>:<terms digest>` for verification), confirm-all (`confirm_ladder`, the ladder group id), mandate
create (`activate_mandate`, `create-mandate:<terms digest>`), resume
(`resume-mandate:<id>:<updated_at>`) and revoke (`revoke-mandate:<id>`), a second passkey
(`register`, `add-credential`) and a passkey removal (`register`,
`revoke-credential:<id>`). Only `register/start` can make the registration
challenge. A refusal is 403 (`WEBAUTHN_REQUIRED`, `WEBAUTHN_CHALLENGE_INVALID`,
`WEBAUTHN_ASSERTION_INVALID`), never 401.

**Resuming a mandate.** The client returns the reviewed row's exact
`updated_at` as `expected_updated_at` when changing a paused mandate to
active. Preserve all six UTC fractional digits. With or without a passkey,
the server compares that text under the row lock. A missing or stale
revision returns 409 `MANDATE_CHANGED`. An already active mandate is an
idempotent read. An older server can reject the new field with 422.
Refresh the review on either refusal. Never retry by omitting the field.

The active revision also dates the authority for automated orders. A
resume uses the database clock and requires a time later than the pause
and before expiry. A slow or reversed clock cannot stop a pause or revoke.
Drain old writers together and refresh clients when adopting this contract.
During a mixed rollout Resume can be unavailable.

**Drafting a mandate in chat.** When proactive features are enabled, a
trusted typed turn may request one `draft_mandate` card. The same eligibility
check controls the model schema and server dispatch. Voice, dictation and
threads containing forwarded or attached text cannot use this tool. The
server derives the role, checks the SPOT market and exact limits, and
generates the artifact ID. After a successful draft the model words the reply
and the verifier checks it. If that reply is missing or fails the check, a
short localized server line replaces it. Additional draft calls in the turn
are refused. This step creates no mandate. The user can review
and activate the terms through the ordinary mandate route, with the artifact
ID as the idempotency key. Passkey verification still applies. History matches
the actor, organization, derived ID and signed terms digest before showing an
activation. Draft limits are never evidence of a market quote.

**Mandates.** A buyer has buyer mandates and a supplier has supplier quote
rules, each for one catalog market (`rules`), with a largest order, a daily
total, an expiry within 366 days and an optional last-look size. A buyer
mandate needs a price cap and may add a spread over the index; a quote rule
sells at no less than the index plus its spread. A create is idempotent: the
mandate id is derived from the user and `client_request_id`, a retry with the
same terms returns the stored mandate and other terms get 409. The terms
digest is the SHA-256 of the canonical JSON of the terms as sent (keys sorted,
no request id), the same digest that the client signs. A pause needs no
passkey. Creation and resume require the matching role and an enabled
proactive engine. A replay of a successful create still returns the stored
mandate. The owner can read, pause or revoke a rule while the engine is off.

A new order, ladder or mandate requires a catalog lane whose qualification
profile is scalar. Desk cannot supply the extra fields required by the
other profiles. Their prices are still available for monitoring. The
smallest admissible caps are 0.01 MT and 0.01 USD/MT. Signed caps can have
additional decimals. The engine rechecks the mutable minimum lot at execution.

The mandate engine (`policy.rs`) runs only while
`DESK_V2_PROACTIVE_ENABLED` is true. It reads the best live order of the
mandate market (demo orders never count). A spread rule also requires a
real reference. A seed benchmark is display data only. The engine compares
the live price minus the index with the signed spread. This avoids rounding
a long fractional limit by adding it to the index. The decision also checks
pause, mandate state, kind, KYC (`KYC_EXECUTION_GATE_ENABLED`), market, price,
open work, the hourly order limit and cancel ratio of `desk_controls`, then
the size (the offer, the largest order and the rest of the UTC daily total, at
least the minimum lot, two decimals). Step 1 stores a pending proposal that
names the mandate (`executed_by_mandate_id`) under the mandate's row lock and
a cross-process advisory lock. The usage read and the reservation also hold
one advisory lock per user and organization. The hourly attempt limit and
the rolling cancellation ratio span that user's mandates. The engine compares
the ratio with the configured decimal digit by digit and checks the remainder.
The UTC daily quantity limit applies to one mandate. A pending proposal
reserves its quantity at once.
Step 2 places the order through the confirm reservation and order key, with
the mandate's activation time as the issuance time of the order access (a
later revocation of the user's credentials stops the mandate), and marks the
proposal `auto_executed` with a receipt event and `mandate_executed` evidence
(`actor_mode = 'mandate'`). The order commits on its own connection first, so
each engine pass begins by reconciling the automatic reservations (pending,
no order, no card `event_id`) by their key `desk-proposal-<id>`: an order
under the key with the request hash and creation method of the proposal's
self-service order records the proposal once (`reconciled: true` in the
evidence); an order with other terms is not attached and the reservation stays
unresolved (`PROPOSAL_ORDER_MISMATCH`). A reservation without an order is
withdrawn after its expiry. Until then the reservation keeps counting against
the mandate's limits, and a human confirm of it is refused with 409
`MANDATE_EXECUTION_SETTLING`. A pass reads at most 200 active mandates and
continues after the last one it evaluated.

When acting on a mandate fails, the engine increments the failure count.
The warning and the report’s `last_failure` field record a fixed error
category and HTTP status. They omit the underlying error text, account and
order details. Processing continues with the next mandate.

**Last look.** At or above the last-look size, the engine sends a feed card
and a push. Only a human can confirm it. A fresh confirmation takes the same
user and organization reservation lock. After any wait it checks that the
mandate is active and that both the mandate and card are unexpired. A pause or
revocation committed before this check prevents a new placement. An order
already admitted can finish. The order uses the fresh admission time. A
committed order can still be recorded after revocation by replaying its key.

Usage follows the UTC day of each placed order, including last-look orders.
A live or partially filled order holds the mandate. If the order committed
and the proposal update failed, an order under the same key, owner, actor,
operation and organization still contributes to usage. This lookup only
counts exposure. Recording an order requires the normal idempotency checks.

**Recovering interrupted receipts.** A separate process-local cursor
rotates through up to 50 unresolved reservations per pass in creation time
and ID order. The cursor advances for each attempted row, even if a busy
slot or a mismatch prevents settlement. On a stable queue, one process
that keeps completing passes will visit every row within the number of
pages. Restarts reset the position. Selection does not change the checks
for matching orders, expiry or budget usage.

**Older updates.** Each feed page rechecks the caller and pause state.
The cursor identifies a position only. A new alert can appear above that
position between reads. A targeted notification lookup leaves the position
unchanged. The page excludes legacy chat rows before applying the limit.

**Open order reviews.** The single-order worker publishes `proposal_updated`
to the actor's user and organization after the proposal transaction commits.
Each successfully placed ladder row does this independently. A disconnected
HTTP client cannot skip the publish once its worker has started. Busy rows,
failed attempts and already placed rows revisited by a group emit nothing.
An explicit single-order replay still publishes its stored outcome.
This in-process signal can reach other open tabs connected to the same
server. A separate process or a disconnected client still needs a status
read. The order record remains authoritative.

Automatic execution feed receipts may include `mandate_id`. The final
proposal update returns this reference only for the rule that reserved the
order, matching user, organization, rule kind, order side, product and port.
This works for recovered orders after a rule is paused or revoked. Missing
evidence leaves a complete receipt without the link. Human confirmations,
Last Look, push payloads and older receipts keep their existing formats.

For older receipts, `GET /api/desk/mandates?mandate_id=<uuid>` returns
zero or one row scoped to the actor and their organization, even when the
rule has expired or was revoked. This read takes no mutation lock. A
missing or inaccessible ID yields an empty list. Reject malformed or
repeated identifiers and mixing a filter with a page limit.

**Triggers, feed and reactor.** `triggers.rs` stores six recurring trigger
kinds with a cooldown of at least 60 s and a one-time `port_savings` alert.
The optional `DESK_V2_PORT_VOYAGE_SAVINGS_ENABLED` switch allows an
approved two-port comparison to follow a saved SPOT voyage up to its
booking deadline. The server binds the private source and coverage revision,
rechecks both at evaluation and push time, and retires pending alerts in
the same transaction as a hold or a revision change. Cancelling a port
alert leaves the voyage unchanged. The feed
lists the caller's proactive events (`proactive_card`, and `system_event` for
mandate receipts) newest first by the feed thread's `seq`, which writers take
under the thread lock and so follows the commit order, with an opaque `seq`
cursor; the stream (`stream_token` or bearer) sends `proactive_card`,
`execution_receipt` and `proposal_updated` from the hub of the admitted user
and organization, keepalives every 20 s, a revalidation every 30 s that comes
before any queued message once it is due, and `auth_expired` or
`auth_revoked` when access ends. Proactive events live in one feed thread per
user and organization ("Desk alerts"). The reactor (`proactive/reactor.rs`)
starts in `serve` while the desk and its proactive switch are on and stops at
shutdown, checking the stop between work items. It wakes on stream hub market
changes (after a 5 s pause) and every 60 s, runs the mandate engine and the
triggers, and sends the morning brief at the profile's brief time. Market and
scheduled triggers are read 200 at a time from separate round-robin
positions. Port alerts run first within each market page. A recurring
trigger claims its cooldown using `last_fired_at`. A port alert disables
itself in the same transaction that records its single feed card. Both
respect pauses and the daily wake cap, counted under one lock per user
and organization. Push delivery respects the user's quiet hours unless
the card needs the user. See [port savings alerts](docs/desk-voyages.md#one-time-port-savings-alerts)
for the activation, expiry and quote checks. A
`compliant_savings` trigger compares Total Compliant Cost (fuel, EU ETS and
FuelEU, as `evaluate_compliant_options` prices it) of the best live offer with
the benchmark index on the profile's voyage (`fleet_defaults.from_port` and
`to_port`), and stays silent without that voyage, reviewed fuel properties or
an index. The reactor makes no model call.

**Check a price alert.** The reactor claims the trigger version it evaluated.
If the owner edits the rule before the claim, the earlier result cannot use
the new rule's cooldown. New price cards keep the exact threshold, product,
delivery point, SPOT window, side, observed price and quantity. The feed
continues to serve older cards without those fields.

`GET /api/desk/feed/{event_id}/price` looks up one typed price card in the
active trader's own organization feed. It uses the recorded terms even after
a rule changes or is deleted. The public market visibility query selects
eligible REAL orders at the lowest offer or highest bid, adding quantities
only at that level. The result includes the check time and uses inclusive
thresholds. An empty side returns `current: null`. The observation has no
seller identity, reservation or promise of execution. A check leaves the
conversation, alert, cooldown and order state alone. Responses are private
and uncached.

**Web Push.** `proactive/push.rs` signs RFC 8292 VAPID tokens (ES256, the
endpoint origin, 12 h, `mailto:desk@verdaxis.exchange`) and encrypts every
payload with RFC 8291 `aes128gcm`. A subscription endpoint must be public
`https` on port 443 with a host name; the sender resolves it with a resolver
that refuses non-public addresses and follows no redirect. A 404 or 410 from
the push service revokes the subscription it was sent to, only while the row
still has that owner and those keys. The account cutoff
(`revoke_account_credentials`) and password reset revoke every push
subscription of the user in their transactions. A device logout also revokes
every subscription of each user whose session it ends, because a subscription
records no device. A device that is still signed in can register again.

Registration returns an opaque `subscription_binding`. Each encrypted
notice includes that value and `subscription_sha256`, the hash of the exact
endpoint. The binding is an HMAC over the user, organization, role,
subscription public key and endpoint, keyed by the subscription auth text.
It lets an updated worker recognize messages sent before a workspace
change. It grants no access. A matching endpoint alone does not establish
who should see the alert. The client checks its current registration again
on click.

Update registration and delivery together before updating the worker
and app. An earlier worker cannot enforce these checks. Existing browser
subscriptions without a verified local registration need another explicit
opt-in from Desk → Profile → Notifications. Until then an updated worker
can show only a generic legacy message without an event link. It suppresses
a personalized message whose registration cannot be verified.

## Schema and runtime identity

`rs/read/migrations/1_baseline.sql` is the native migration baseline.
Migration `2` removes the retired history table. Migration `3` adds agent
conversations, messages, order drafts, audit events and scoped controls.
Migration `4` adds the nullable draft columns `ladder_id` (a ladder group, with a
partial index) and `template_order_id` (a reference to the supply template, an
existing ask order). Migration `5` (`sqlx_5`) adds the Desk v2 tables: desk
profiles, supply compliance profiles, threads, events, memory, mandates,
turn attempts, proposals, proactive triggers, push subscriptions, WebAuthn credentials and
challenges, the desk audit chain and desk controls. Migration `6` adds voyage
requirements, manual watches, command receipts and reminder notices.
Migration `7` adds optional spread monitors and append-only crossing receipts.
Existing voyages keep their booking reminders and have monitoring off.
Migration `8` extends the existing trigger table for one-shot port savings
alerts. Existing rules retain their schedules and no account is enrolled.
Migration `9` adds one-shot full-size SPOT alerts linked to an active fuel requirement.
Migration `10` preserves booking cutoffs and records coverage holds and reviewed fuel and swap balances.
Upgrade from `sqlx_5`, `sqlx_6`, `sqlx_7`, `sqlx_8` or `sqlx_9`, or redeploy on `sqlx_10`.
Refresh grants before starting services. Keep monitoring disabled until all
replicas use the new release. To suspend monitoring, keep the schema and
receipts intact. Runtime admission accepts only `sqlx_10` and binds the environment, full source SHA and
verified binary identity. Agent audit events have runtime INSERT and SELECT
authority only; ACL convergence grants only USAGE on their sequence. Drafts do
not create orders. The frozen baseline and its catalog manifest stay unchanged.

`rs/read/src/agent/audit.rs` owns the global append-only audit chain. Appends
serialize under a transaction advisory lock and hash the previous head plus
sorted JSON with explicit UTC microsecond timestamps. Keys and string values
are redacted before storage; oversized payloads become truncation markers.
Committed intent handles bind model and tool receipts to their intent IDs.
Agent writes explicitly begin READ COMMITTED, READ WRITE transactions because
runtime pool sessions default to read-only; caller-owned audit appends use a
savepoint.
Read-only chain checks use a consistent snapshot and bounded batches. Range
checks trust the stored predecessor hash; external trusted heads are needed to
detect a privileged complete-chain rewrite or removal of the entire ledger.

`deploy/rust/` holds release policy and frozen data. The public-read cache
requires a separately published authority record and matching database identity.
Revocation and drain precede replacement. Listener and pool budgets remain bound
to prepared runtime artifacts; this deletion does not change their wire format.

## Deployment and host automation

Production and staging run the verified binary under systemd on loopback ports
8010 and 8011 respectively. Caddy routes public requests. `scripts/deploy.sh`
verifies immutable source, artifact provenance and reviewed policy; it runs native
migration and ACL convergence, publishes runtime identity, and restarts Rust.
Blocked startup state remains until bound signed acceptance succeeds.

`scripts/install_systemd_units.sh` and
`deploy/scripts/install-host-automation.sh` install reviewed units and automation.
Maintenance commands under `rs/read/src/cli/jobs/` cover news, auth maintenance,
analytics pruning, reminders, onboarding and demo activity. Monitor commands and
alert handoff preserve existing journal and ownership boundaries. The news job
holds its scheduler key on one dedicated PostgreSQL session. Fetch and labelling
run outside a transaction; the final inserts commit together before disconnect.

The shared-host external monitor uses a separately pinned CI binary at
`/usr/local/libexec/verdaxis/verdaxis-read-monitor`. Its selective installer is
`deploy/external_monitor/install.sh`; the operator procedure is
`outputs/external-monitor-install.md`. It replaces only two service units and
never activates the timer or recovery. Python diagnosis and masked recovery
remain; the Rust `recover` command has no execution implementation. The earlier
Python external monitor source and its tests are removed.

The source Python API, its schema engine, API container and backend test suites
are removed. Python remains for retained system-interpreter host tooling and
its tests. The pre-M rollback bundle and its reader gate are gone with the
closed rollback window. `requirements.txt` and `constraints.txt` stay
byte-identical for the installed M deploy helper.

## CI graph

CI uses standard free GitHub runners. Rust tests, release compilation and
PostgreSQL runner cells execute independently. Stable Cargo caches bind the
pinned toolchain, Cargo.lock and lane identity, not each source commit.
Publication waits for all remaining tests and validates the exact packaged
binary and archive digests before signing the same subjects as before.

The protected names `test` and `postgres-analytics` continue to report. The
former covers retained tooling; the latter aggregates Rust PostgreSQL cells.
The Python API requirements are not installed by normal CI. Tooling dependencies
are separate and bounded to retained script and monitor tests.

## Test ownership

`rs/read/tests/` and `rs/contract/tests/` retain independent Rust behavior tests.
Python-reference comparisons are removed; fixed expected Rust assertions remain
where the former comparison already provided them. PostgreSQL fixtures use the
native baseline and explicit SQL data, not the deleted application.
`rs/read/Cargo.toml` sets `autotests = false`: most test files are modules of
the `rs/read/tests/group_*.rs` binaries, so the crate is linked once per group,
and runners select a file with `--test group_<area> <file>::`. Files that must
be a crate root or own their process keep their own `[[test]]` target.
`scripts/check_test_groups.py` fails when a test file is in no binary.
`rs/read/tests/run_auth_streams_cache.sh` seeds and runs the auth, stream,
public-cache and alert targets whose database cases need their own variables.
`rs/read/tests/run_agent_audit.sh` runs `group_crud` audit-ledger cases with the
runtime role and production session options, plus explicit superuser tampering
in the disposable database. It requires eight passed cases and zero ignored cases
in the CI components cell.
`rs/read/tests/run_agent_tools_unit.sh` requires six library cases (content cap,
trade values and periods, and the Live declarations) and twenty-one typed
validation/catalog/digest cases. `run_agent_tools.sh` requires
six PostgreSQL cases under production session options for draft transactions,
source scope, private isolation, receipts and evidence-write failures. Both
runners reject failed or ignored cases and run in CI. `run_agent_turn_unit.sh`
requires seven pool-budget, prompt, history and strict-decision cases.
`run_agent_turn.sh` requires twenty-three scripted-model PostgreSQL cases under
production session options, including draft persistence, contract feedback,
stops, evidence-write failures, stored history summaries, concurrent-turn
serialization and bounded busy admission without writes or model dispatch.
`run_agent_routes.sh` requires fifty-five HTTP cases with an injected scripted
model, a fake voice token issuer and production session options. It covers buyer
and administrator access, conversation isolation, all pause scopes and resume,
durable limits, busy responses, safe history, strict body validation,
transactional control evidence, draft confirms and discards, including an order
retry on the reserved connection with no free pool connection, the voice token
lock, rate limit and audit, and voice call sessions, tool calls and turns.
`run_desk_unit.sh` requires 299 desk library cases, five
desk settings cases, six model-client cases against a loopback stub and the
fifty offline evaluation scenarios of `desk_eval_suite.rs` (flows, compliance
math, the price guard, refusals, mandates, passkeys, the reactor, Web Push and
voice tool safety). The
library cases include the voice protocol, the voice tickets, the session loop
against a scripted live model (held answers, expiry and shutdown during tool
calls, budget claims) and a loopback Live socket. `run_desk_postgres.sh`
requires 215 desk HTTP cases (every `desk_*_postgres` module) with a
scripted model on a migrated database with
deployed ACLs, including order placement through the real order command,
turn retries with changed terms, expired attempt leases, concurrent attempt
claims, budget reservations, the ladder filter and voice sockets on a
loopback listener with a scripted live model: single-use tickets, the daily
session cap across two processes, released and withheld speech, a spent
budget, a proposal write past its lock limit, a client that leaves during a
tool call and a server shutdown.
`run_agent_llm.sh` requires sixteen library transport cases, twelve voice token
and instruction cases, one runtime case and thirteen `serve_env_` projection cases.
`run_abilities.sh` requires nine ability cases.
`tests/tooling/` and
`tests/monitor/` cover retained host tools. Disposable test resources and temporary
logs are not committed.

Historical design and rollout records under `docs/` describe their dated
checkpoints, not current application entry points. Current gate results and
remaining release compatibility work are in `outputs/ci-faster-results.md`.
