// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Accounting
// SPDX-License-Identifier: Apache-2.0

//! Axum server setup for Accounting - shell boot composition.
//! See `services/accounting/DESIGN.md` §2.

use crate::handlers::{self, AppState};
use axum::routing::{get, post};
use std::sync::Arc;

pub async fn build_state(core: sentin8::shell::ServiceCore) -> anyhow::Result<AppState> {
    let config = Arc::new(crate::config::AccountingConfig::from_env());

    // ── Sentin8:Policy (§4.2b - shell-owned boot): consume the engine the
    // shell booted in step 8 - no second engine, consumer, or credential
    // registration here. Step 5 is the ONLY gate.
    let policy_engine = core.admin.policy.clone();

    // ── MemBus (principles §4.7 - membus → bus → API): the newest-wins
    // state-refresh tier. Fail-soft by contract.
    let membus =
        sentin8::membus::ServiceBus::connect("bank8:accounting", &core.config.valkey_url).await;

    let state = AppState {
        config,
        pool: core.pool.clone(),
        policy: policy_engine.clone(),
        admin: sentin8::shield::admin::SharedAdminState {
            service: "bank8:accounting".to_string(),
            pool: core.pool.clone(),
            policy: policy_engine,
            auth_client: Arc::new(core.config.sentin8_auth_client.clone()),
        },
        membus,
    };

    // Spawn the projection worker: consumes `bank8:ledger:posting:created`
    // off the `ledger` family and projects journal entries. This is the
    // implementation of the `project_journal_entry` trigger declared in
    // `service-registration.json` - without it the declared consumer does
    // nothing and the journal stays empty (see src/worker.rs).
    crate::worker::spawn(&state).await;

    Ok(state)
}

/// Add this service's routes onto the shell-provided router. The shell
/// owns the boot sequence, state binding, OpenAPI merge and the standard
/// middleware stack; this adds ONLY routes (including the service's own
/// `/v1/health`).
pub fn routes(router: axum::Router<AppState>, state: AppState) -> axum::Router<AppState> {
    router
        .route("/v1/health", get(handlers::health))
        // ── Chart of accounts ──────────────────────────────────────────
        .route(
            "/v1/gl-accounts",
            get(handlers::list_gl_accounts).post(handlers::create_gl_account),
        )
        .route(
            "/v1/gl-accounts/{id}",
            get(handlers::get_gl_account).put(handlers::update_gl_account),
        )
        .route(
            "/v1/gl-accounts/{id}/deactivate",
            post(handlers::deactivate_gl_account),
        )
        // ── Mapping rules ──────────────────────────────────────────────
        .route(
            "/v1/mapping-rules",
            get(handlers::list_mapping_rules).post(handlers::create_mapping_rule),
        )
        .route(
            "/v1/mapping-rules/resolve",
            get(handlers::resolve_mapping_rule),
        )
        // ── Journal ────────────────────────────────────────────────────
        .route("/v1/journal-entries", get(handlers::list_journal_entries))
        .route("/v1/journal-entries/{id}", get(handlers::get_journal_entry))
        // ── Statements ─────────────────────────────────────────────────
        .route("/v1/trial-balance", get(handlers::trial_balance))
        .route("/v1/statements/profit-loss", get(handlers::profit_loss))
        .route("/v1/statements/balance-sheet", get(handlers::balance_sheet))
        // ── Periods ────────────────────────────────────────────────────
        .route(
            "/v1/periods",
            get(handlers::list_periods).post(handlers::create_period),
        )
        // ── FX + revaluation ───────────────────────────────────────────
        .route(
            "/v1/fx-rates",
            get(handlers::list_fx_rates).post(handlers::create_fx_rate),
        )
        .route("/v1/revaluation/run", post(handlers::run_revaluation))
        // ── Admin UI (SDUI) + policy admin (§3.6 - shared implementation) ─
        .route("/v1/admin/ui/{*page}", get(crate::admin_ui::get_admin_ui))
        .route("/v1/admin/overview", get(crate::admin_ui::admin_overview))
        // Admin DATA endpoints the SDUI DataTable widgets fetch (the renderer
        // calls `/v1/admin{data_endpoint}`). Without these the pages had
        // nothing to render, so an operator saw a paragraph of prose and no
        // book at all - the "Server-Driven UI" was driven by nothing.
        // They are thin aliases over the public list handlers, so the UI and
        // the API can never disagree about the shape of an account.
        .route("/v1/admin/gl-accounts", get(handlers::list_gl_accounts))
        .route("/v1/admin/mapping-rules", get(handlers::list_mapping_rules))
        .route(
            "/v1/admin/journal-entries",
            get(handlers::list_journal_entries),
        )
        .route(
            "/v1/admin/trial-balance",
            get(crate::admin_ui::admin_trial_balance),
        )
        .route("/v1/admin/periods", get(handlers::list_periods))
        .route("/v1/admin/fx-rates", get(handlers::list_fx_rates))
        .route(
            "/v1/admin/policy-sets",
            get(sentin8::shield::admin::list_policy_sets::<AppState>),
        )
        .route(
            "/v1/admin/policy-sets/{name}",
            get(sentin8::shield::admin::get_policy_set::<AppState>)
                .put(sentin8::shield::admin::put_policy_set::<AppState>)
                .delete(sentin8::shield::admin::delete_policy_set::<AppState>),
        )
        .route(
            "/v1/admin/policy-sets/{name}/test",
            post(sentin8::shield::admin::test_policy_set::<AppState>),
        )
        .route(
            "/v1/admin/policy-sets/enforce",
            post(sentin8::shield::admin::admin_enforce_policy_set::<AppState>),
        )
        .route(
            "/v1/admin/policy-sets/shadow",
            post(sentin8::shield::admin::admin_shadow_policy_set::<AppState>),
        )
        .route(
            "/v1/admin/policy-sets/disable",
            post(sentin8::shield::admin::admin_disable_policy_set::<AppState>),
        )
        .route(
            "/v1/admin/relations",
            get(sentin8::shield::admin::list_relations::<AppState>)
                .put(sentin8::shield::admin::put_relation::<AppState>)
                .delete(sentin8::shield::admin::delete_relation::<AppState>),
        )
        .route(
            "/v1/admin/relations/check",
            get(sentin8::shield::admin::check_relation::<AppState>),
        )
        .route(
            "/v1/admin/attributes",
            get(sentin8::shield::admin::list_attributes::<AppState>)
                .put(sentin8::shield::admin::put_attribute::<AppState>)
                .delete(sentin8::shield::admin::delete_attribute::<AppState>),
        )
        .with_state(state)
}

/// Shared policy-admin surface accessor (§3.6) - the shared handlers
/// extract this service's admin state via [`HasPolicyAdmin`].
impl sentin8::shield::admin::HasPolicyAdmin for AppState {
    fn policy_admin(&self) -> &sentin8::shield::admin::SharedAdminState {
        &self.admin
    }
}
