-- A reported lift or swap close puts pricing on hold without disturbing
-- its booking deadline. Existing voyages have no hold and no open review.
ALTER TABLE public.desk_spread_watches
    ADD COLUMN coverage_hold_id uuid,
    ADD COLUMN coverage_confirmed_at timestamptz,
    ADD COLUMN balance_review_id uuid,
    ADD COLUMN fuel_needed_mt numeric,
    ADD COLUMN swap_open_mt numeric,
    ADD CONSTRAINT desk_watches_coverage_check CHECK (
        coverage_confirmed_at IS NULL OR coverage_hold_id IS NOT NULL
    ),
    ADD CONSTRAINT desk_watches_balance_review_check CHECK (
        balance_review_id IS NULL OR
        (coverage_hold_id IS NOT NULL AND coverage_confirmed_at IS NULL)
    ),
    -- Unequal balances never replace the matched requirement. Both
    -- legs must be known, even if one is zero. Matched amendments use
    -- a new immutable requirement and the existing watch's revision.
    ADD CONSTRAINT desk_watches_unmatched_balance_check CHECK (
        (fuel_needed_mt IS NULL AND swap_open_mt IS NULL) OR
        (fuel_needed_mt IS NOT NULL AND swap_open_mt IS NOT NULL
         AND coverage_hold_id IS NOT NULL AND coverage_confirmed_at IS NULL
         AND fuel_needed_mt BETWEEN 0 AND 100000 AND scale(fuel_needed_mt) <= 6
         AND swap_open_mt BETWEEN 0 AND 100000 AND scale(swap_open_mt) <= 6
         AND fuel_needed_mt <> swap_open_mt)
    );

ALTER TABLE public.desk_watch_commands
    DROP CONSTRAINT desk_watch_commands_operation_check,
    ADD CONSTRAINT desk_watch_commands_operation_check CHECK (
        operation IN ('create', 'pause', 'resume', 'stop', 'confirm_balance')
    );
