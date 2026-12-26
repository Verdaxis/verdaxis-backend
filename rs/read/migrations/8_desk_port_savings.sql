-- One-shot port savings alerts use the existing owner, user limit, audit and
-- feed. Existing rules keep their cooldown and have no expiry.
ALTER TABLE public.desk_proactive_triggers
    DROP CONSTRAINT desk_proactive_triggers_kind_check,
    ADD COLUMN expires_at timestamptz,
    ADD CONSTRAINT desk_proactive_triggers_kind_check CHECK (kind IN (
        'price_below', 'price_above', 'compliant_savings', 'bid_demand',
        'match_approval', 'morning_brief', 'port_savings'
    )),
    ADD CONSTRAINT desk_proactive_triggers_port_expiry CHECK (
        CASE WHEN kind = 'port_savings' THEN
            expires_at IS NOT NULL AND expires_at > created_at
            AND expires_at <= created_at + interval '24 hours'
            AND (NOT enabled OR last_fired_at IS NULL)
        ELSE expires_at IS NULL END
    );

-- Terminal decisions remain available for an exact retry. Normal owner lists
-- and new saves only count active one-shots alongside the other trigger kinds.
CREATE INDEX desk_live_triggers_owner_idx
    ON public.desk_proactive_triggers(user_id, organization_id, created_at DESC, id DESC)
    WHERE enabled OR kind <> 'port_savings';
