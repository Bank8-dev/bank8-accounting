-- SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
-- SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
-- SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Accounting
-- SPDX-License-Identifier: Apache-2.0

-- Bank8:Accounting - the service's own schema `accounting`
-- (schema-per-service): domain tables + accounting.outbox /
-- accounting.audit_journal producer tables, all FORCE-RLS env-scoped,
-- per services/accounting/DESIGN.md §3.
-- No FKs or joins into ledger.* / payments.* - the journal is projected
-- from the ledger's public journal read API and posting events
-- (DESIGN.md §8 invariant).

CREATE SCHEMA IF NOT EXISTS accounting;

-- ── Chart of accounts ────────────────────────────────────────────────────

-- A governed GL account tree. `normal_balance` fixes whether a debit or a
-- credit increases the account, which is what makes one signed ledger
-- movement interpretable as either an asset or an income entry.
CREATE TABLE IF NOT EXISTS accounting.gl_accounts (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    code            TEXT NOT NULL,
    name            TEXT NOT NULL,
    account_type    TEXT NOT NULL
        CHECK (account_type IN ('asset', 'liability', 'equity', 'income', 'expense')),
    normal_balance  TEXT NOT NULL CHECK (normal_balance IN ('debit', 'credit')),
    parent_id       UUID REFERENCES accounting.gl_accounts(id),
    active          BOOLEAN NOT NULL DEFAULT true,
    description     TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- Codes are unique per environment so an institution can shape its own
    -- numbering without colliding across tenants.
    UNIQUE (env_id, code)
);
CREATE INDEX IF NOT EXISTS idx_accounting_gl_accounts_env
    ON accounting.gl_accounts (env_id);
CREATE INDEX IF NOT EXISTS idx_accounting_gl_accounts_parent
    ON accounting.gl_accounts (parent_id) WHERE parent_id IS NOT NULL;

-- ── Product -> GL activity mapping ───────────────────────────────────────

-- Declarative binding of a ledger movement to its two GL sides. The
-- projection resolves (product_type, instruction_type) here; a product
-- cannot activate until every mapping it needs resolves to an ACTIVE
-- account (BUSINESS.md §3).
CREATE TABLE IF NOT EXISTS accounting.mapping_rules (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id              UUID NOT NULL,
    product_type        TEXT NOT NULL,
    instruction_type    TEXT NOT NULL,
    debit_gl_account_id  UUID NOT NULL REFERENCES accounting.gl_accounts(id),
    credit_gl_account_id UUID NOT NULL REFERENCES accounting.gl_accounts(id),
    -- Higher priority wins when several rules match a (product_type,
    -- instruction_type) pair; equal priority on the same pair is rejected
    -- at write time so ambiguity can never reach the projection.
    priority            INT NOT NULL DEFAULT 0,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (env_id, product_type, instruction_type, priority)
);
CREATE INDEX IF NOT EXISTS idx_accounting_mapping_lookup
    ON accounting.mapping_rules (env_id, product_type, instruction_type);

-- ── Journal (projection) ─────────────────────────────────────────────────

-- Accounting periods. A closed period accepts no new entries; the
-- projection routes a late posting forward and records the remap.
CREATE TABLE IF NOT EXISTS accounting.gl_periods (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    period          TEXT NOT NULL,             -- 'YYYY-MM'
    period_start    DATE NOT NULL,
    period_end      DATE NOT NULL,
    status          TEXT NOT NULL DEFAULT 'open'
        CHECK (status IN ('open', 'closed')),
    closed_at       TIMESTAMPTZ,
    closed_by       TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (env_id, period)
);
CREATE INDEX IF NOT EXISTS idx_accounting_periods_env
    ON accounting.gl_periods (env_id, period DESC);

-- One journal entry per projected ledger posting. `ledger_posting_id` is
-- the idempotency key: a replayed or re-delivered posting collides here
-- and is absorbed (BUSINESS.md §5 rule 1).
CREATE TABLE IF NOT EXISTS accounting.journal_entries (
    id                UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id            UUID NOT NULL,
    ledger_posting_id UUID NOT NULL,
    ledger_batch_id   TEXT,
    period            TEXT NOT NULL,
    value_date        DATE NOT NULL,
    booking_date      DATE NOT NULL,
    source            TEXT NOT NULL DEFAULT 'ledger',
    status            TEXT NOT NULL DEFAULT 'posted'
        CHECK (status IN ('posted', 'unmapped', 'reversed')),
    correlation_id    TEXT,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (env_id, ledger_posting_id)
);
CREATE INDEX IF NOT EXISTS idx_accounting_entries_period
    ON accounting.journal_entries (env_id, period, status);
CREATE INDEX IF NOT EXISTS idx_accounting_entries_unmapped
    ON accounting.journal_entries (env_id, created_at) WHERE status = 'unmapped';

-- Balanced debit/credit lines. Numeric(28,10) matches the ledger's
-- transaction scale - rounding happens once, at presentation.
CREATE TABLE IF NOT EXISTS accounting.journal_lines (
    id            UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id        UUID NOT NULL,
    entry_id      UUID NOT NULL REFERENCES accounting.journal_entries(id) ON DELETE CASCADE,
    gl_account_id UUID NOT NULL REFERENCES accounting.gl_accounts(id),
    debit         NUMERIC(28,10) NOT NULL DEFAULT 0,
    credit        NUMERIC(28,10) NOT NULL DEFAULT 0,
    denomination  TEXT NOT NULL,
    description   TEXT,
    -- A line is exactly one side: never both, never neither.
    CONSTRAINT journal_line_one_side CHECK (
        (debit > 0 AND credit = 0) OR (credit > 0 AND debit = 0)
    )
);
CREATE INDEX IF NOT EXISTS idx_accounting_lines_entry
    ON accounting.journal_lines (entry_id);
CREATE INDEX IF NOT EXISTS idx_accounting_lines_account
    ON accounting.journal_lines (env_id, gl_account_id);

-- Pre-bucketed per (period, account, currency) totals - the trial-balance
-- and statement hot read. Maintained by the projection in the same
-- transaction as the entry.
CREATE TABLE IF NOT EXISTS accounting.gl_account_balances (
    id            UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id        UUID NOT NULL,
    period        TEXT NOT NULL,
    gl_account_id UUID NOT NULL REFERENCES accounting.gl_accounts(id),
    denomination  TEXT NOT NULL,
    debit_total   NUMERIC(28,10) NOT NULL DEFAULT 0,
    credit_total  NUMERIC(28,10) NOT NULL DEFAULT 0,
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (env_id, period, gl_account_id, denomination)
);
CREATE INDEX IF NOT EXISTS idx_accounting_balances_period
    ON accounting.gl_account_balances (env_id, period);

-- ── Period close ─────────────────────────────────────────────────────────

-- Close executions, idempotent per period: a re-run cannot double-roll
-- retained earnings.
CREATE TABLE IF NOT EXISTS accounting.close_runs (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id              UUID NOT NULL,
    period              TEXT NOT NULL,
    period_result       NUMERIC(28,10) NOT NULL DEFAULT 0,
    retained_earnings_id UUID REFERENCES accounting.gl_accounts(id),
    status              TEXT NOT NULL DEFAULT 'completed'
        CHECK (status IN ('completed', 'failed', 'reopened')),
    closed_by           TEXT,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (env_id, period)
);
CREATE INDEX IF NOT EXISTS idx_accounting_close_runs_env
    ON accounting.close_runs (env_id, period DESC);

-- ── FX catalogue ─────────────────────────────────────────────────────────

-- Effective-dated, append-only rates. No UPDATE/DELETE policy is created
-- below, so the app role cannot rewrite history - corrections are new
-- rows (BUSINESS.md §5 rule 4).
CREATE TABLE IF NOT EXISTS accounting.fx_rates (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    base_currency   TEXT NOT NULL,
    quote_currency  TEXT NOT NULL,
    rate            NUMERIC(28,10) NOT NULL CHECK (rate > 0),
    effective_from  DATE NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (env_id, base_currency, quote_currency, effective_from)
);
CREATE INDEX IF NOT EXISTS idx_accounting_fx_lookup
    ON accounting.fx_rates (env_id, base_currency, quote_currency, effective_from DESC);

-- Period-end revaluation runs, idempotent per (period, account, currency).
CREATE TABLE IF NOT EXISTS accounting.revaluation_runs (
    id                UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id            UUID NOT NULL,
    period            TEXT NOT NULL,
    ledger_account_id UUID NOT NULL,
    denomination      TEXT NOT NULL,
    rate_used         NUMERIC(28,10) NOT NULL,
    revaluation_amount NUMERIC(28,10) NOT NULL,
    ledger_posting_id UUID,
    status            TEXT NOT NULL DEFAULT 'completed'
        CHECK (status IN ('completed', 'failed')),
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (env_id, period, ledger_account_id, denomination)
);
CREATE INDEX IF NOT EXISTS idx_accounting_revaluation_env
    ON accounting.revaluation_runs (env_id, period DESC);

-- ── Env-scoped RLS (every table) ─────────────────────────────────────────
ALTER TABLE accounting.gl_accounts ENABLE ROW LEVEL SECURITY;
ALTER TABLE accounting.gl_accounts FORCE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS gl_accounts_dml ON accounting.gl_accounts;
CREATE POLICY gl_accounts_dml ON accounting.gl_accounts
    USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id())
    WITH CHECK (sentin8_context_initialized() AND env_id = sentin8_current_env_id());

ALTER TABLE accounting.mapping_rules ENABLE ROW LEVEL SECURITY;
ALTER TABLE accounting.mapping_rules FORCE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS mapping_rules_dml ON accounting.mapping_rules;
CREATE POLICY mapping_rules_dml ON accounting.mapping_rules
    USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id())
    WITH CHECK (sentin8_context_initialized() AND env_id = sentin8_current_env_id());

ALTER TABLE accounting.gl_periods ENABLE ROW LEVEL SECURITY;
ALTER TABLE accounting.gl_periods FORCE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS gl_periods_dml ON accounting.gl_periods;
CREATE POLICY gl_periods_dml ON accounting.gl_periods
    USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id())
    WITH CHECK (sentin8_context_initialized() AND env_id = sentin8_current_env_id());

ALTER TABLE accounting.journal_entries ENABLE ROW LEVEL SECURITY;
ALTER TABLE accounting.journal_entries FORCE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS journal_entries_dml ON accounting.journal_entries;
CREATE POLICY journal_entries_dml ON accounting.journal_entries
    USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id())
    WITH CHECK (sentin8_context_initialized() AND env_id = sentin8_current_env_id());

ALTER TABLE accounting.journal_lines ENABLE ROW LEVEL SECURITY;
ALTER TABLE accounting.journal_lines FORCE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS journal_lines_dml ON accounting.journal_lines;
CREATE POLICY journal_lines_dml ON accounting.journal_lines
    USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id())
    WITH CHECK (sentin8_context_initialized() AND env_id = sentin8_current_env_id());

ALTER TABLE accounting.gl_account_balances ENABLE ROW LEVEL SECURITY;
ALTER TABLE accounting.gl_account_balances FORCE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS gl_account_balances_dml ON accounting.gl_account_balances;
CREATE POLICY gl_account_balances_dml ON accounting.gl_account_balances
    USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id())
    WITH CHECK (sentin8_context_initialized() AND env_id = sentin8_current_env_id());

ALTER TABLE accounting.close_runs ENABLE ROW LEVEL SECURITY;
ALTER TABLE accounting.close_runs FORCE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS close_runs_dml ON accounting.close_runs;
CREATE POLICY close_runs_dml ON accounting.close_runs
    USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id())
    WITH CHECK (sentin8_context_initialized() AND env_id = sentin8_current_env_id());

ALTER TABLE accounting.fx_rates ENABLE ROW LEVEL SECURITY;
ALTER TABLE accounting.fx_rates FORCE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS fx_rates_dml ON accounting.fx_rates;
CREATE POLICY fx_rates_dml ON accounting.fx_rates
    USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id())
    WITH CHECK (sentin8_context_initialized() AND env_id = sentin8_current_env_id());

ALTER TABLE accounting.revaluation_runs ENABLE ROW LEVEL SECURITY;
ALTER TABLE accounting.revaluation_runs FORCE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS revaluation_runs_dml ON accounting.revaluation_runs;
CREATE POLICY revaluation_runs_dml ON accounting.revaluation_runs
    USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id())
    WITH CHECK (sentin8_context_initialized() AND env_id = sentin8_current_env_id());

-- ── Producer tables (DBX §6.7 outbox, §6.8 audit journal) ───────────────

CREATE TABLE IF NOT EXISTS accounting.outbox (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    event_type      TEXT NOT NULL,
    aggregate_type  TEXT,
    aggregate_id    TEXT,
    stream_family   TEXT NOT NULL,
    payload         JSONB NOT NULL,
    publisher_id_token  TEXT,
    publisher_subject   TEXT,
    relayed         BOOLEAN NOT NULL DEFAULT false,
    relayed_at      TIMESTAMPTZ,
    relay_attempts  INT NOT NULL DEFAULT 0,
    next_retry_at   TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_accounting_outbox_unrelayed
    ON accounting.outbox (created_at) WHERE relayed = false;
ALTER TABLE accounting.outbox ENABLE ROW LEVEL SECURITY;
ALTER TABLE accounting.outbox FORCE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS outbox_select ON accounting.outbox;
CREATE POLICY outbox_select ON accounting.outbox FOR SELECT
    USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id());
DROP POLICY IF EXISTS outbox_insert ON accounting.outbox;
CREATE POLICY outbox_insert ON accounting.outbox FOR INSERT
    WITH CHECK (sentin8_context_initialized() AND env_id = sentin8_current_env_id());
DROP POLICY IF EXISTS outbox_update ON accounting.outbox;
CREATE POLICY outbox_update ON accounting.outbox FOR UPDATE
    USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id());
CREATE OR REPLACE FUNCTION accounting.accounting_notify_outbox() RETURNS TRIGGER
LANGUAGE plpgsql AS $fn$
BEGIN
    PERFORM pg_notify('accounting_outbox_changed', '');
    RETURN NEW;
END;
$fn$;
DROP TRIGGER IF EXISTS accounting_outbox_notify_trigger ON accounting.outbox;
CREATE TRIGGER accounting_outbox_notify_trigger
    AFTER INSERT ON accounting.outbox
    FOR EACH ROW
    EXECUTE FUNCTION accounting.accounting_notify_outbox();

CREATE TABLE IF NOT EXISTS accounting.audit_journal (
    id              UUID PRIMARY KEY,
    env_id          UUID NOT NULL,
    action          TEXT NOT NULL,
    target_resource_type TEXT,
    target_resource_id    TEXT,
    actor_user_id   TEXT,
    actor_subject_type TEXT,
    severity        TEXT NOT NULL DEFAULT 'info',
    correlation_id  TEXT,
    before_state    JSONB,
    after_state     JSONB,
    details         JSONB,
    pushed          BOOLEAN NOT NULL DEFAULT false,
    pushed_at       TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_accounting_audit_journal_unpushed
    ON accounting.audit_journal (created_at) WHERE pushed = false;
ALTER TABLE accounting.audit_journal ENABLE ROW LEVEL SECURITY;
ALTER TABLE accounting.audit_journal FORCE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS audit_journal_dml ON accounting.audit_journal;
CREATE POLICY audit_journal_dml ON accounting.audit_journal
    USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id())
    WITH CHECK (sentin8_context_initialized() AND env_id = sentin8_current_env_id());

-- ── Per-service role grants + search_path (F1 - §4.3e) ──────────────────
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'bank8_accounting_service') THEN
        ALTER ROLE bank8_accounting_service SET search_path = accounting, public;
        GRANT USAGE ON SCHEMA accounting TO bank8_accounting_service;
        GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA accounting TO bank8_accounting_service;
        GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA accounting TO bank8_accounting_service;
    END IF;
END $$;

-- ── Projection worker: env discovery ─────────────────────────────────────
-- The journal projection consumer reads one bus stream PER ENV
-- (`bus:{env_id}:ledger`), so it must know which envs this service
-- projects for. It cannot ask `SELECT DISTINCT env_id FROM gl_accounts`
-- directly: the table is FORCE-RLS and a cross-tenant read sees nothing
-- under the service role (a single-env context returns only that env, and
-- the SYSTEM context returns zero rows).
--
-- SECURITY DEFINER is the same tool the platform uses for its own
-- cross-tenant drain helpers (`sentin8_outbox_unrelayed_envs`): it exposes
-- ONLY the env ids that already have a chart of accounts - no balances, no
-- journal content - which is exactly the routing information the consumer
-- needs and nothing more.
CREATE OR REPLACE FUNCTION accounting.projection_envs()
RETURNS TABLE(env_id UUID)
LANGUAGE sql
SECURITY DEFINER
SET search_path = accounting, public
AS $$
    SELECT DISTINCT ga.env_id FROM accounting.gl_accounts ga;
$$;
REVOKE ALL ON FUNCTION accounting.projection_envs() FROM PUBLIC;
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'bank8_accounting_service') THEN
        GRANT EXECUTE ON FUNCTION accounting.projection_envs() TO bank8_accounting_service;
    END IF;
END $$;
