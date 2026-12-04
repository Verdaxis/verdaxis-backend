-- Verdaxis Proactive Desk v2 schema (sqlx_5).
-- Runtime grants are declared in deploy/postgres/app_acl_policy.sql.

CREATE TABLE public.trader_desk_profiles (
    user_id uuid PRIMARY KEY REFERENCES public.users(id),
    organization_id uuid NOT NULL REFERENCES public.organizations(id),
    role text NOT NULL CHECK (role IN ('BUYER', 'SUPPLIER')),
    fleet_defaults jsonb NOT NULL DEFAULT '{}'::jsonb,
    preferred_hubs text[] NOT NULL DEFAULT ARRAY[]::text[],
    preferred_products text[] NOT NULL DEFAULT ARRAY[]::text[],
    compliance_posture jsonb NOT NULL DEFAULT '{}'::jsonb,
    brief_schedule jsonb NOT NULL DEFAULT '{"enabled":false,"hour_utc":23,"minute_utc":40}'::jsonb,
    quiet_hours jsonb NOT NULL DEFAULT '{"enabled":false,"start_hour_utc":14,"end_hour_utc":22}'::jsonb,
    daily_budget_cents integer NOT NULL DEFAULT 500 CHECK (daily_budget_cents >= 0 AND daily_budget_cents <= 50000),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX trader_desk_profiles_org_idx ON public.trader_desk_profiles(organization_id);

CREATE TABLE public.supply_compliance_profiles (
    id uuid PRIMARY KEY,
    organization_id uuid NOT NULL REFERENCES public.organizations(id),
    owner_user_id uuid NOT NULL REFERENCES public.users(id),
    label text NOT NULL CHECK (char_length(btrim(label)) BETWEEN 1 AND 120),
    market_product text NOT NULL,
    default_delivery_point text,
    certification_declared boolean NOT NULL DEFAULT true,
    certification_scheme text NOT NULL CHECK (char_length(btrim(certification_scheme)) BETWEEN 1 AND 120),
    specification_standard text NOT NULL CHECK (char_length(btrim(specification_standard)) BETWEEN 1 AND 120),
    feedstock text NOT NULL CHECK (char_length(btrim(feedstock)) BETWEEN 1 AND 120),
    origin text NOT NULL CHECK (char_length(btrim(origin)) BETWEEN 1 AND 120),
    carbon_intensity_gco2_mj numeric NOT NULL CHECK (carbon_intensity_gco2_mj >= 0 AND carbon_intensity_gco2_mj < 'Infinity'::numeric),
    msds_available boolean NOT NULL DEFAULT true,
    archived_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX supply_compliance_profiles_owner_idx
    ON public.supply_compliance_profiles(organization_id, owner_user_id)
    WHERE archived_at IS NULL;

CREATE TABLE public.desk_threads (
    id uuid PRIMARY KEY,
    user_id uuid NOT NULL REFERENCES public.users(id),
    organization_id uuid NOT NULL REFERENCES public.organizations(id),
    title text NOT NULL DEFAULT 'Desk session',
    status text NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'archived')),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX desk_threads_user_idx ON public.desk_threads(user_id, updated_at DESC);

CREATE TABLE public.desk_events (
    id uuid PRIMARY KEY,
    thread_id uuid NOT NULL REFERENCES public.desk_threads(id),
    user_id uuid NOT NULL REFERENCES public.users(id),
    organization_id uuid NOT NULL REFERENCES public.organizations(id),
    seq integer NOT NULL CHECK (seq > 0),
    kind text NOT NULL CHECK (kind IN (
        'user_text', 'user_voice', 'user_forwarded',
        'assistant_turn', 'artifact', 'proactive_card', 'system_event'
    )),
    mode text NOT NULL CHECK (mode IN ('type', 'dictate', 'call', 'proactive')),
    client_turn_id uuid,
    content jsonb NOT NULL DEFAULT '{}'::jsonb,
    artifacts jsonb NOT NULL DEFAULT '[]'::jsonb,
    model_id text,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (thread_id, seq)
);
CREATE UNIQUE INDEX desk_events_client_turn_idx
    ON public.desk_events(thread_id, client_turn_id)
    WHERE client_turn_id IS NOT NULL;
CREATE INDEX desk_events_user_recent_idx ON public.desk_events(user_id, created_at DESC);

-- One try to answer one user event. A claim runs under the thread lock; a
-- running attempt holds its user event until its lease ends. Completed and
-- live running attempts count against the daily budget.
CREATE TABLE public.desk_turn_attempts (
    id uuid PRIMARY KEY,
    user_event_id uuid NOT NULL REFERENCES public.desk_events(id),
    thread_id uuid NOT NULL REFERENCES public.desk_threads(id),
    user_id uuid NOT NULL REFERENCES public.users(id),
    organization_id uuid NOT NULL REFERENCES public.organizations(id),
    attempt integer NOT NULL CHECK (attempt > 0),
    status text NOT NULL DEFAULT 'running' CHECK (status IN ('running', 'failed', 'completed')),
    lease_expires_at timestamptz NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz,
    CHECK ((status = 'running') = (finished_at IS NULL)),
    UNIQUE (user_event_id, attempt)
);
CREATE UNIQUE INDEX desk_turn_attempts_running_idx
    ON public.desk_turn_attempts(user_event_id)
    WHERE status = 'running';
CREATE INDEX desk_turn_attempts_budget_idx
    ON public.desk_turn_attempts(user_id, organization_id, created_at DESC);

CREATE TABLE public.desk_memory_items (
    id uuid PRIMARY KEY,
    user_id uuid NOT NULL REFERENCES public.users(id),
    organization_id uuid NOT NULL REFERENCES public.organizations(id),
    category text NOT NULL CHECK (category IN ('fleet', 'preference', 'constraint', 'compliance', 'note')),
    fact_key text NOT NULL CHECK (char_length(btrim(fact_key)) BETWEEN 1 AND 80),
    fact_value jsonb NOT NULL,
    source_event_id uuid REFERENCES public.desk_events(id),
    confidence text NOT NULL DEFAULT 'user_stated' CHECK (confidence IN ('user_stated', 'inferred')),
    created_at timestamptz NOT NULL DEFAULT now(),
    deleted_at timestamptz
);
CREATE UNIQUE INDEX desk_memory_active_key_idx
    ON public.desk_memory_items(user_id, category, fact_key)
    WHERE deleted_at IS NULL;

CREATE TABLE public.desk_mandates (
    id uuid PRIMARY KEY,
    user_id uuid NOT NULL REFERENCES public.users(id),
    organization_id uuid NOT NULL REFERENCES public.organizations(id),
    kind text NOT NULL CHECK (kind IN ('buyer_mandate', 'supplier_quote_rule')),
    label text NOT NULL CHECK (char_length(btrim(label)) BETWEEN 1 AND 120),
    rules jsonb NOT NULL,
    max_order_qty_mt numeric NOT NULL CHECK (max_order_qty_mt > 0 AND max_order_qty_mt <= 100000),
    max_daily_qty_mt numeric NOT NULL CHECK (max_daily_qty_mt > 0 AND max_daily_qty_mt <= 500000),
    max_price_usd numeric CHECK (max_price_usd > 0 AND max_price_usd <= 100000),
    spread_over_index_usd numeric,
    last_look_threshold_mt numeric CHECK (last_look_threshold_mt IS NULL OR last_look_threshold_mt > 0),
    expires_at timestamptz NOT NULL,
    status text NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'paused', 'revoked', 'expired')),
    terms_digest text NOT NULL,
    passkey_challenge_hash text,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX desk_mandates_active_idx
    ON public.desk_mandates(organization_id, user_id, status)
    WHERE status = 'active';

CREATE TABLE public.desk_proposals (
    id uuid PRIMARY KEY,
    thread_id uuid NOT NULL REFERENCES public.desk_threads(id),
    event_id uuid REFERENCES public.desk_events(id),
    user_id uuid NOT NULL REFERENCES public.users(id),
    organization_id uuid NOT NULL REFERENCES public.organizations(id),
    kind text NOT NULL CHECK (kind IN ('single_order', 'order_ladder', 'mandate_change')),
    ladder_group_id uuid,
    ladder_row_index integer CHECK (ladder_row_index IS NULL OR ladder_row_index >= 0),
    side text NOT NULL CHECK (side IN ('BID', 'ASK')),
    market_product text NOT NULL,
    delivery_point text NOT NULL,
    availability_window text NOT NULL,
    quantity_mt numeric NOT NULL CHECK (quantity_mt > 0 AND quantity_mt <= 100000),
    limit_price_usd numeric CHECK (limit_price_usd > 0 AND limit_price_usd <= 100000),
    expires_at timestamptz,
    compliance_profile_id uuid REFERENCES public.supply_compliance_profiles(id),
    compliance_snapshot jsonb,
    terms_digest text NOT NULL,
    source_text text NOT NULL,
    status text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'confirmed', 'rejected', 'expired', 'auto_executed')),
    order_id uuid,
    executed_by_mandate_id uuid REFERENCES public.desk_mandates(id),
    -- The user event and the attempt of the turn that made the proposal, and
    -- the proposal's key in that attempt: a repeated call in one attempt gets
    -- the stored proposal. A failed attempt's pending proposals are rejected.
    user_event_id uuid REFERENCES public.desk_events(id),
    attempt_id uuid REFERENCES public.desk_turn_attempts(id),
    proposal_key text,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CHECK ((user_event_id IS NULL) = (proposal_key IS NULL)),
    CHECK ((attempt_id IS NULL) = (proposal_key IS NULL))
);
CREATE UNIQUE INDEX desk_proposals_attempt_key_idx
    ON public.desk_proposals(attempt_id, proposal_key)
    WHERE attempt_id IS NOT NULL;
CREATE INDEX desk_proposals_turn_pending_idx
    ON public.desk_proposals(user_event_id)
    WHERE user_event_id IS NOT NULL AND status = 'pending';
CREATE INDEX desk_proposals_user_idx ON public.desk_proposals(user_id, created_at DESC);
CREATE INDEX desk_proposals_ladder_idx ON public.desk_proposals(ladder_group_id, ladder_row_index) WHERE ladder_group_id IS NOT NULL;

CREATE TABLE public.desk_proactive_triggers (
    id uuid PRIMARY KEY,
    user_id uuid NOT NULL REFERENCES public.users(id),
    organization_id uuid NOT NULL REFERENCES public.organizations(id),
    kind text NOT NULL CHECK (kind IN (
        'price_below', 'price_above', 'compliant_savings',
        'bid_demand', 'match_approval', 'morning_brief'
    )),
    config jsonb NOT NULL,
    enabled boolean NOT NULL DEFAULT true,
    cooldown_seconds integer NOT NULL DEFAULT 1800 CHECK (cooldown_seconds >= 60),
    last_fired_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX desk_proactive_triggers_enabled_idx
    ON public.desk_proactive_triggers(kind, enabled)
    WHERE enabled = true;

CREATE TABLE public.desk_push_subscriptions (
    id uuid PRIMARY KEY,
    user_id uuid NOT NULL REFERENCES public.users(id),
    endpoint text NOT NULL UNIQUE,
    p256dh text NOT NULL,
    auth text NOT NULL,
    user_agent text,
    created_at timestamptz NOT NULL DEFAULT now(),
    revoked_at timestamptz
);
CREATE INDEX desk_push_subscriptions_user_idx
    ON public.desk_push_subscriptions(user_id)
    WHERE revoked_at IS NULL;

CREATE TABLE public.desk_webauthn_credentials (
    id uuid PRIMARY KEY,
    user_id uuid NOT NULL REFERENCES public.users(id),
    credential_id bytea NOT NULL UNIQUE,
    public_key_cose bytea NOT NULL,
    sign_count bigint NOT NULL DEFAULT 0,
    label text NOT NULL DEFAULT 'Device passkey',
    created_at timestamptz NOT NULL DEFAULT now(),
    last_used_at timestamptz,
    revoked_at timestamptz
);
CREATE INDEX desk_webauthn_credentials_user_idx
    ON public.desk_webauthn_credentials(user_id)
    WHERE revoked_at IS NULL;

CREATE TABLE public.desk_webauthn_challenges (
    id uuid PRIMARY KEY,
    user_id uuid NOT NULL REFERENCES public.users(id),
    purpose text NOT NULL CHECK (purpose IN ('register', 'confirm_proposal', 'confirm_ladder', 'activate_mandate', 'withdraw_order')),
    target_digest text NOT NULL,
    challenge bytea NOT NULL,
    expires_at timestamptz NOT NULL,
    used_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE public.desk_audit_events (
    id bigserial PRIMARY KEY,
    at timestamptz NOT NULL DEFAULT now(),
    user_id uuid,
    organization_id uuid,
    thread_id uuid,
    kind text NOT NULL,
    actor_mode text NOT NULL CHECK (actor_mode IN ('type', 'dictate', 'call', 'proactive', 'user_click', 'mandate', 'admin')),
    payload jsonb NOT NULL,
    prev_hash text NOT NULL,
    hash text NOT NULL
);
CREATE INDEX desk_audit_events_at_idx ON public.desk_audit_events(at DESC);
CREATE INDEX desk_audit_events_org_idx ON public.desk_audit_events(organization_id, at DESC) WHERE organization_id IS NOT NULL;
CREATE INDEX desk_audit_events_user_idx ON public.desk_audit_events(user_id, at DESC) WHERE user_id IS NOT NULL;

CREATE TABLE public.desk_controls (
    scope text NOT NULL CHECK (scope IN ('global', 'organization', 'user')),
    scope_id uuid,
    paused boolean NOT NULL DEFAULT false,
    reason text NOT NULL DEFAULT '',
    max_daily_proactive_wakes integer NOT NULL DEFAULT 24 CHECK (max_daily_proactive_wakes >= 0),
    max_mandate_orders_per_hour integer NOT NULL DEFAULT 10 CHECK (max_mandate_orders_per_hour >= 0),
    max_cancel_ratio numeric NOT NULL DEFAULT 0.50 CHECK (max_cancel_ratio >= 0 AND max_cancel_ratio <= 1),
    updated_by uuid NOT NULL REFERENCES public.users(id),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CHECK ((scope = 'global') = (scope_id IS NULL)),
    UNIQUE NULLS NOT DISTINCT (scope, scope_id)
);
