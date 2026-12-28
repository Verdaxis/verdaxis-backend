-- Opt-in monitoring is independent of the voyage's booking reminders.
-- Existing watches get no monitor, subscription or quote on upgrade.
CREATE TABLE public.desk_spread_monitors (
    watch_id uuid PRIMARY KEY,
    organization_id uuid NOT NULL,
    user_id uuid NOT NULL,
    subscription_id uuid NOT NULL UNIQUE,
    watch_revision integer NOT NULL CHECK (watch_revision > 0),
    enabled boolean NOT NULL DEFAULT false,
    mode text NOT NULL DEFAULT 'firm' CHECK (mode IN ('firm', 'book')),
    reference_terms jsonb CHECK (jsonb_typeof(reference_terms) = 'object'),
    reference_until timestamptz,
    checked_at timestamptz,
    -- First check schedules the watch cutoff or reference expiry. A new
    -- quote moves this to the earliest effective leg expiry, if sooner.
    purge_at timestamptz NOT NULL DEFAULT now(),
    version integer NOT NULL DEFAULT 1 CHECK (version > 0),
    swap_seq bigint NOT NULL DEFAULT 0 CHECK (swap_seq >= 0),
    supply_seq bigint NOT NULL DEFAULT 0 CHECK (supply_seq >= 0),
    swap_quote jsonb CHECK (jsonb_typeof(swap_quote) = 'object'),
    supply_quote jsonb CHECK (jsonb_typeof(supply_quote) = 'object'),
    latched boolean NOT NULL DEFAULT false,
    episode bigint NOT NULL DEFAULT 0 CHECK (episode >= 0),
    last_event_at timestamptz,
    last_suppressed_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    -- Disabling a book monitor clears the buyer's hypothetical inputs.
    CHECK (CASE WHEN enabled AND mode = 'book'
        THEN reference_terms IS NOT NULL AND reference_until IS NOT NULL
        ELSE reference_terms IS NULL AND reference_until IS NULL
    END),
    FOREIGN KEY (user_id, organization_id, watch_id)
        REFERENCES public.desk_spread_watches(user_id, organization_id, id)
);
CREATE INDEX desk_spread_monitors_enabled_owner_idx
    ON public.desk_spread_monitors(organization_id, user_id, subscription_id)
    WHERE enabled;
CREATE INDEX desk_spread_monitors_book_scan_idx
    ON public.desk_spread_monitors(checked_at NULLS FIRST, watch_id)
    WHERE enabled AND mode = 'book';
CREATE INDEX desk_spread_monitors_purge_idx
    ON public.desk_spread_monitors(purge_at, watch_id)
    WHERE enabled;

-- Retain the receipt when a new subscription replaces the old one on the
-- same watch. The immutable owner reference is to the watch. Neither quote
-- belongs in this ledger.
CREATE TABLE public.desk_spread_crossings (
    watch_id uuid NOT NULL,
    user_id uuid NOT NULL,
    organization_id uuid NOT NULL,
    watch_revision integer NOT NULL CHECK (watch_revision > 0),
    subscription_id uuid NOT NULL,
    mode text NOT NULL DEFAULT 'firm' CHECK (mode IN ('firm', 'book')),
    episode bigint NOT NULL CHECK (episode > 0),
    swap_seq bigint NOT NULL CHECK (swap_seq >= 0),
    supply_seq bigint NOT NULL CHECK (supply_seq >= 0),
    event_id uuid UNIQUE REFERENCES public.desk_events(id),
    suppression_reason text,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (subscription_id, episode),
    FOREIGN KEY (user_id, organization_id, watch_id)
        REFERENCES public.desk_spread_watches(user_id, organization_id, id),
    CHECK ((event_id IS NULL) <> (suppression_reason IS NULL))
);
