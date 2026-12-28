-- Central declarative ACL policy for the runtime roles: the application role
-- first, then the trusted-ingestion operator role (end of file).
-- Extension objects remain outside governed application
-- objects. Seed, quarantine, and organization approval control tables are
-- intentionally read-only to the app when those integration-owned tables
-- exist. Unknown
-- tables and sequences receive no app authority. Audit/status history is
-- append-only. organizations.verification_status stays absent from the INSERT
-- column policy (signup relies on the model server_default); the security
-- checkpoint added exactly one runtime write path — the admin organization
-- admission review endpoints — so it carries a single UPDATE column grant.
-- users keeps its blanket table-level DML grant, which covers the security
-- token-hash/KYC-review/admission columns; no per-column users entries exist.
-- organization_join_requests has no app DELETE path: requests are reviewed in
-- place, never removed by the app role. Undeclared columns remain denied.

CREATE TEMP TABLE app_table_policy (
    table_name text PRIMARY KEY,
    privileges text[] NOT NULL,
    CHECK (privileges <@ ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']::text[])
);

INSERT INTO app_table_policy (table_name, privileges) VALUES
    ('agent_audit_events', ARRAY['SELECT', 'INSERT']),
    ('agent_controls', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    ('agent_conversations', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    ('agent_messages', ARRAY['SELECT', 'INSERT']),
    ('order_drafts', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    -- Desk v2 (sqlx_5). Events and audit rows are append-only from the app.
    ('desk_audit_events', ARRAY['SELECT', 'INSERT']),
    ('desk_controls', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    ('desk_events', ARRAY['SELECT', 'INSERT']),
    ('desk_mandates', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    ('desk_memory_items', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    ('desk_proactive_triggers', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('desk_proposals', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    ('desk_push_subscriptions', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    ('desk_threads', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    ('desk_turn_attempts', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    -- Manual voyage watches (sqlx_6). Preserve command and notice history.
    ('desk_requirements', ARRAY['SELECT', 'INSERT']),
    ('desk_spread_watches', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    ('desk_watch_commands', ARRAY['SELECT', 'INSERT']),
    ('desk_watch_notices', ARRAY['SELECT', 'INSERT']),
    -- Only the latest spread-monitor state is mutable. Preserve crossing receipts.
    ('desk_spread_monitors', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    ('desk_spread_crossings', ARRAY['SELECT', 'INSERT']),
    ('desk_webauthn_challenges', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    ('desk_webauthn_credentials', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    ('supply_compliance_profiles', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    ('trader_desk_profiles', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    ('audit_logs', ARRAY['SELECT', 'INSERT']),
    ('benchmarks', ARRAY['SELECT']),
    ('commissions', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('compliance_ledger', ARRAY['SELECT']),
    ('contracts', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('delivery_points', ARRAY['SELECT']),
    ('demand_profiles', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('direct_order_offers', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('direct_orders', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('fair_price_bands', ARRAY['SELECT']),
    -- Feedback is append-only from the app; admins read, never edit.
    ('feedback_entries', ARRAY['SELECT', 'INSERT']),
    -- Individual offboarding history is append-only from the app: the runtime
    -- reads and adds rows and never rewrites or removes them. The marker column
    -- on users is covered by the existing table-level users grant.
    ('individual_offboardings', ARRAY['SELECT', 'INSERT']),
    ('inventory_items', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('kyc_documents', ARRAY['SELECT', 'INSERT']),
    ('kyc_execution_grace', ARRAY['SELECT']),
    ('kyc_grace_notices', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    ('live_slice_benchmarks', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('market_command_results', ARRAY['SELECT', 'INSERT']),
    -- Includes nullable producer_evidence. The shared writer/sequencer keeps
    -- INSERT/UPDATE; the producer consumer uses SELECT only. No DELETE.
    ('market_event_outbox', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    -- Phase 6 replay state and retention ownership are migration-owned; the
    -- application may read the barrier and the owner record, never change them.
    ('market_event_replay_state', ARRAY['SELECT']),
    ('market_event_retention_control', ARRAY['SELECT']),
    ('market_indications', ARRAY['SELECT']),
    ('market_row_quarantines', ARRAY['SELECT']),
    ('market_signal_ingestion_runs', ARRAY['SELECT']),
    -- Identity, economic terms, and evidence are insert-only. Lifecycle
    -- transitions are granted below as explicit update columns.
    ('market_support_authorizations', ARRAY['SELECT', 'INSERT']),
    ('market_support_contexts', ARRAY['SELECT', 'INSERT']),
    ('match_suggestions', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('negotiation_rounds', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('negotiations', ARRAY['SELECT', 'INSERT', 'DELETE']),
    ('news_items', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('notifications', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('orderbook_orders', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('orders', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    -- Integration-owned approval control table: read-only to the app
    -- (policy header rule; previously undeclared entirely).
    ('organization_market_approvals', ARRAY['SELECT']),
    ('organization_join_requests', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    ('organizations', ARRAY['SELECT', 'DELETE']),
    -- Rust-owned reset tokens: whole-row reads and deletes here; inserts and
    -- updates name their columns below, so a later column gets no write
    -- authority until it is declared.
    ('password_reset_tokens', ARRAY['SELECT', 'DELETE']),
    ('pending_registrations', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('physical_stems', ARRAY['SELECT']),
    ('port_intelligence', ARRAY['SELECT']),
    ('ports', ARRAY['SELECT']),
    ('price_alerts', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('producer_projects', ARRAY['SELECT']),
    ('products', ARRAY['SELECT']),
    ('public_read_cache_generations', ARRAY['SELECT']),
    ('public_read_cache_events', ARRAY['SELECT']),
    ('public_read_cache_incarnation', ARRAY['SELECT']),
    ('public_listings', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('referrals', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('refresh_sessions', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('rfq_quotes', ARRAY['SELECT', 'DELETE']),
    ('rfqs', ARRAY['SELECT', 'DELETE']),
    ('seed_runs', ARRAY['SELECT']),
    ('subscriptions', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('staff_capability_assignments', ARRAY['SELECT', 'INSERT']),
    ('supplier_offers', ARRAY['SELECT']),
    ('supply_listings', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('traceability_events', ARRAY['SELECT']),
    ('trade_freezes', ARRAY['SELECT', 'INSERT']),
    ('trades', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('user_login_days', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('user_preferences', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('user_status_transitions', ARRAY['SELECT', 'INSERT']),
    ('users', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('vessels', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('watchlist_entries', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    -- Producer identity columns use the existing event insertion authority.
    ('watchlist_events', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('watchlist_producer_state', ARRAY['SELECT', 'INSERT', 'UPDATE']),
    ('watchlist_targets', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('watchlists', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']);

CREATE TEMP TABLE app_column_policy (
    table_name text NOT NULL,
    column_name text NOT NULL,
    privilege_type text NOT NULL CHECK (privilege_type IN ('INSERT', 'UPDATE')),
    PRIMARY KEY (table_name, column_name, privilege_type),
    FOREIGN KEY (table_name) REFERENCES app_table_policy (table_name)
);

-- Negotiation fuel snapshots and assisted authorization terms are insert-only.
-- RFQ terms and offer revisions have explicit write authority. New columns
-- cannot silently inherit mutable contract authority.
INSERT INTO app_column_policy (table_name, column_name, privilege_type) VALUES
    ('negotiations', 'id', 'UPDATE'),
    ('negotiations', 'bid_order_id', 'UPDATE'),
    ('negotiations', 'ask_order_id', 'UPDATE'),
    ('negotiations', 'initiator_org_id', 'UPDATE'),
    ('negotiations', 'counterparty_org_id', 'UPDATE'),
    ('negotiations', 'initiator_user_id', 'UPDATE'),
    ('negotiations', 'counterparty_user_id', 'UPDATE'),
    ('negotiations', 'accepted_by_user_id', 'UPDATE'),
    ('negotiations', 'initiator_side', 'UPDATE'),
    ('negotiations', 'product_id', 'UPDATE'),
    ('negotiations', 'delivery_point_id', 'UPDATE'),
    ('negotiations', 'availability_window', 'UPDATE'),
    ('negotiations', 'quantity_mt', 'UPDATE'),
    ('negotiations', 'current_price', 'UPDATE'),
    ('negotiations', 'status', 'UPDATE'),
    ('negotiations', 'last_actor_org_id', 'UPDATE'),
    ('negotiations', 'trade_id', 'UPDATE'),
    ('negotiations', 'expires_at', 'UPDATE'),
    ('negotiations', 'created_at', 'UPDATE'),
    ('negotiations', 'updated_at', 'UPDATE'),
    ('supplier_offers', 'id', 'INSERT'),
    ('supplier_offers', 'supplier_org_id', 'INSERT'),
    ('supplier_offers', 'supplier_user_id', 'INSERT'),
    ('supplier_offers', 'product_id', 'INSERT'),
    ('supplier_offers', 'delivery_point_id', 'INSERT'),
    ('supplier_offers', 'quantity_mt', 'INSERT'),
    ('supplier_offers', 'min_fill_mt', 'INSERT'),
    ('supplier_offers', 'price_per_mt_usd', 'INSERT'),
    ('supplier_offers', 'availability_window', 'INSERT'),
    ('supplier_offers', 'listing_terms', 'INSERT'),
    ('supplier_offers', 'status', 'INSERT'),
    ('supplier_offers', 'revision', 'INSERT'),
    ('supplier_offers', 'expires_at', 'INSERT'),
    ('supplier_offers', 'created_at', 'INSERT'),
    ('supplier_offers', 'updated_at', 'INSERT'),
    ('supplier_offers', 'idempotency_key', 'INSERT'),
    ('supplier_offers', 'idempotency_request_hash', 'INSERT'),
    ('supplier_offers', 'quantity_mt', 'UPDATE'),
    ('supplier_offers', 'min_fill_mt', 'UPDATE'),
    ('supplier_offers', 'price_per_mt_usd', 'UPDATE'),
    ('supplier_offers', 'availability_window', 'UPDATE'),
    ('supplier_offers', 'listing_terms', 'UPDATE'),
    ('supplier_offers', 'status', 'UPDATE'),
    ('supplier_offers', 'revision', 'UPDATE'),
    ('supplier_offers', 'expires_at', 'UPDATE'),
    ('supplier_offers', 'updated_at', 'UPDATE'),
    ('rfqs', 'source_offer_id', 'INSERT'),
    ('rfqs', 'target_supplier_org_id', 'INSERT'),
    ('rfqs', 'source_offer_snapshot', 'INSERT'),
    ('rfqs', 'id', 'INSERT'),
    ('rfqs', 'buyer_org_id', 'INSERT'),
    ('rfqs', 'buyer_user_id', 'INSERT'),
    ('rfqs', 'product_id', 'INSERT'),
    ('rfqs', 'delivery_point_id', 'INSERT'),
    ('rfqs', 'quantity_mt', 'INSERT'),
    ('rfqs', 'target_price_per_mt', 'INSERT'),
    ('rfqs', 'availability_window', 'INSERT'),
    ('rfqs', 'notes', 'INSERT'),
    ('rfqs', 'contract_terms', 'INSERT'),
    ('rfqs', 'is_anonymous', 'INSERT'),
    ('rfqs', 'status', 'INSERT'),
    ('rfqs', 'accepted_quote_id', 'INSERT'),
    ('rfqs', 'trade_id', 'INSERT'),
    ('rfqs', 'expires_at', 'INSERT'),
    ('rfqs', 'created_at', 'INSERT'),
    ('rfqs', 'status', 'UPDATE'),
    ('rfqs', 'accepted_quote_id', 'UPDATE'),
    ('rfqs', 'trade_id', 'UPDATE'),
    ('rfq_quotes', 'id', 'INSERT'),
    ('rfq_quotes', 'rfq_id', 'INSERT'),
    ('rfq_quotes', 'seller_org_id', 'INSERT'),
    ('rfq_quotes', 'seller_user_id', 'INSERT'),
    ('rfq_quotes', 'price_per_mt_usd', 'INSERT'),
    ('rfq_quotes', 'notes', 'INSERT'),
    ('rfq_quotes', 'offer_terms', 'INSERT'),
    ('rfq_quotes', 'expires_at', 'INSERT'),
    ('rfq_quotes', 'revision', 'INSERT'),
    ('rfq_quotes', 'status', 'INSERT'),
    ('rfq_quotes', 'created_at', 'INSERT'),
    ('rfq_quotes', 'price_per_mt_usd', 'UPDATE'),
    ('rfq_quotes', 'notes', 'UPDATE'),
    ('rfq_quotes', 'status', 'UPDATE'),
    ('rfq_quotes', 'offer_terms', 'UPDATE'),
    ('rfq_quotes', 'expires_at', 'UPDATE'),
    ('rfq_quotes', 'revision', 'UPDATE'),
    ('trade_freezes', 'status', 'UPDATE'),
    ('trade_freezes', 'cleared_at', 'UPDATE'),
    ('trade_freezes', 'cleared_by_user_id', 'UPDATE'),
    ('trade_freezes', 'clear_note', 'UPDATE'),
    ('trade_freezes', 'version', 'UPDATE'),
    ('market_support_contexts', 'status', 'UPDATE'),
    ('market_support_contexts', 'ended_at', 'UPDATE'),
    ('market_support_contexts', 'version', 'UPDATE'),
    ('market_support_authorizations', 'status', 'UPDATE'),
    ('market_support_authorizations', 'consumed_at', 'UPDATE'),
    ('market_support_authorizations', 'revoked_at', 'UPDATE'),
    ('market_support_authorizations', 'revoked_by_actor_user_id', 'UPDATE'),
    ('market_support_authorizations', 'revocation_reason', 'UPDATE'),
    ('staff_capability_assignments', 'reason', 'UPDATE'),
    ('staff_capability_assignments', 'granted_by_user_id', 'UPDATE'),
    ('staff_capability_assignments', 'granted_at', 'UPDATE'),
    ('staff_capability_assignments', 'expires_at', 'UPDATE'),
    ('staff_capability_assignments', 'revoked_at', 'UPDATE'),
    ('staff_capability_assignments', 'revoked_by_user_id', 'UPDATE'),
    ('staff_capability_assignments', 'revocation_reason', 'UPDATE'),
    ('organizations', 'id', 'INSERT'),
    ('organizations', 'name', 'INSERT'),
    ('organizations', 'domain', 'INSERT'),
    ('organizations', 'type', 'INSERT'),
    ('organizations', 'supplier_tier', 'INSERT'),
    ('organizations', 'tax_id', 'INSERT'),
    ('organizations', 'country_code', 'INSERT'),
    ('organizations', 'created_at', 'INSERT'),
    ('organizations', 'provenance', 'INSERT'),
    ('organizations', 'name', 'UPDATE'),
    ('organizations', 'domain', 'UPDATE'),
    ('organizations', 'type', 'UPDATE'),
    ('organizations', 'supplier_tier', 'UPDATE'),
    ('organizations', 'tax_id', 'UPDATE'),
    ('organizations', 'country_code', 'UPDATE'),
    ('organizations', 'verification_status', 'UPDATE'),
    ('password_reset_tokens', 'user_id', 'INSERT'),
    ('password_reset_tokens', 'token_hash', 'INSERT'),
    ('password_reset_tokens', 'expires_at', 'INSERT'),
    ('password_reset_tokens', 'created_at', 'INSERT'),
    ('password_reset_tokens', 'used_at', 'INSERT'),
    ('password_reset_tokens', 'token_hash', 'UPDATE'),
    ('password_reset_tokens', 'expires_at', 'UPDATE'),
    ('password_reset_tokens', 'created_at', 'UPDATE'),
    ('password_reset_tokens', 'used_at', 'UPDATE');

CREATE TEMP TABLE app_sequence_policy (
    sequence_name text PRIMARY KEY,
    privileges text[] NOT NULL,
    CHECK (privileges <@ ARRAY['USAGE', 'SELECT', 'UPDATE']::text[])
);

-- Stage 5 (shared SSE transport): the in-worker sequencer assigns durable
-- stream sequence numbers via nextval(); USAGE only, never SELECT/UPDATE.
INSERT INTO app_sequence_policy (sequence_name, privileges) VALUES
    ('agent_audit_events_id_seq', ARRAY['USAGE']),
    ('desk_audit_events_id_seq', ARRAY['USAGE']),
    ('market_event_stream_seq', ARRAY['USAGE']),
    ('orderbook_acceptance_ordinal_seq', ARRAY['USAGE']);

-- Operator-role policy (Phase 10 Task 21), after every app row.
-- The operator role runs trusted market-signal ingestion (`ops ingest signals`)
-- and the GENA producer-project import (`ops import gena`), and nothing else.
-- It reads the catalog it resolves against, owns the ingestion run records,
-- appends signal rows, and inserts producer projects (an import never
-- updates one, so there is no UPDATE grant). Every other table, and every
-- column grant, stays denied; it never receives an app, migrator or backup
-- privilege. Signal tables have UUID keys, so there is no sequence grant.

CREATE TEMP TABLE operator_table_policy (
    table_name text PRIMARY KEY,
    privileges text[] NOT NULL,
    CHECK (privileges <@ ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']::text[])
);

INSERT INTO operator_table_policy (table_name, privileges) VALUES
    ('delivery_points', ARRAY['SELECT']),
    ('fair_price_bands', ARRAY['SELECT', 'INSERT']),
    ('market_indications', ARRAY['SELECT', 'INSERT']),
    ('market_signal_ingestion_runs', ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']),
    ('physical_stems', ARRAY['SELECT', 'INSERT']),
    ('ports', ARRAY['SELECT']),
    ('producer_projects', ARRAY['SELECT', 'INSERT']),
    ('products', ARRAY['SELECT']);
