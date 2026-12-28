-- Owner-scoped voyage requirements and manual booking reminders (sqlx_6).
-- No access to trading or broker credentials is needed by the watch worker.
CREATE TABLE public.desk_requirements (
    id uuid PRIMARY KEY,
    user_id uuid NOT NULL REFERENCES public.users(id),
    organization_id uuid NOT NULL REFERENCES public.organizations(id),
    terms jsonb NOT NULL CHECK (jsonb_typeof(terms) = 'object'),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (user_id, organization_id, id)
);

CREATE TABLE public.desk_spread_watches (
    id uuid PRIMARY KEY,
    user_id uuid NOT NULL,
    organization_id uuid NOT NULL,
    requirement_id uuid NOT NULL,
    revision integer NOT NULL DEFAULT 1 CHECK (revision > 0),
    status text NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'paused', 'stopped')),
    cutoff_at timestamptz NOT NULL,
    reminder_at timestamptz NOT NULL CHECK (reminder_at < cutoff_at),
    -- Already processed this cutoff, including any suppressed notice.
    reminder_sent boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (user_id, organization_id, requirement_id)
        REFERENCES public.desk_requirements(user_id, organization_id, id),
    UNIQUE (user_id, organization_id, id)
);
CREATE UNIQUE INDEX desk_watches_one_open_idx ON public.desk_spread_watches(requirement_id)
    WHERE status IN ('active', 'paused');
CREATE INDEX desk_watches_owner_idx
    ON public.desk_spread_watches(user_id, organization_id, cutoff_at, id);
CREATE INDEX desk_watches_due_idx ON public.desk_spread_watches(reminder_at, id)
    WHERE status = 'active' AND NOT reminder_sent;

-- The exact command response records the reviewed terms of that revision and
-- supports a lost-response retry even if a different device edited the watch.
CREATE TABLE public.desk_watch_commands (
    user_id uuid NOT NULL,
    organization_id uuid NOT NULL,
    command_id uuid NOT NULL,
    watch_id uuid NOT NULL,
    revision integer NOT NULL CHECK (revision > 0),
    operation text NOT NULL CHECK (operation IN ('create', 'pause', 'resume', 'stop')),
    request_digest bytea NOT NULL CHECK (octet_length(request_digest) = 32),
    response jsonb NOT NULL CHECK (jsonb_typeof(response) = 'object'),
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, organization_id, command_id),
    FOREIGN KEY (user_id, organization_id, watch_id)
        REFERENCES public.desk_spread_watches(user_id, organization_id, id),
    UNIQUE (watch_id, revision)
);

-- A reminder belongs to the booking cutoff. Pausing and resuming a watch
-- cannot duplicate a processed reminder.
CREATE TABLE public.desk_watch_notices (
    watch_id uuid NOT NULL,
    user_id uuid NOT NULL,
    organization_id uuid NOT NULL,
    cutoff_at timestamptz NOT NULL,
    event_id uuid UNIQUE REFERENCES public.desk_events(id),
    suppression_reason text,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (watch_id, cutoff_at),
    FOREIGN KEY (user_id, organization_id, watch_id)
        REFERENCES public.desk_spread_watches(user_id, organization_id, id),
    CHECK ((event_id IS NULL) <> (suppression_reason IS NULL))
);
