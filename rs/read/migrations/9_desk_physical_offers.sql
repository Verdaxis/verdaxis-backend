-- Both one-shots are private, owner-scoped decisions. A physical offer
-- expires at the saved voyage's booking cutoff, which may be over a day away.
ALTER TABLE public.desk_proactive_triggers
    DROP CONSTRAINT desk_proactive_triggers_kind_check,
    DROP CONSTRAINT desk_proactive_triggers_port_expiry,
    ADD CONSTRAINT desk_proactive_triggers_kind_check CHECK (kind IN (
        'price_below', 'price_above', 'compliant_savings', 'bid_demand',
        'match_approval', 'morning_brief', 'port_savings', 'physical_offer'
    )),
    ADD CONSTRAINT desk_proactive_triggers_expiry CHECK (
        CASE WHEN kind IN ('port_savings', 'physical_offer') THEN
            expires_at IS NOT NULL AND expires_at > created_at
            AND (kind <> 'port_savings' OR expires_at <= created_at + interval '24 hours')
            AND (NOT enabled OR last_fired_at IS NULL)
        ELSE expires_at IS NULL END
    );

DROP INDEX public.desk_live_triggers_owner_idx;
CREATE INDEX desk_live_triggers_owner_idx
    ON public.desk_proactive_triggers(user_id, organization_id, created_at DESC, id DESC)
    WHERE enabled OR kind NOT IN ('port_savings', 'physical_offer');
