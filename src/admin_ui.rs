// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Accounting
// SPDX-License-Identifier: Apache-2.0

//! Bank8:Accounting Admin UI handlers - RFW (Remote Flutter Widget)
//! definitions for the book-of-account admin pages. Icons are Material
//! Icons code points (hex strings), per principles §4.15.

use axum::{
    extract::{Path, State},
    http::HeaderMap,
    Json,
};
use sentin8::rfw::page::*;
use sentin8::rfw::response::AdminUiResponse;
use sentin8::rfw::widget::*;
use sqlx::Row;

use crate::auth;
use crate::handlers::{set_tenant_context, AppState};

/// GET /v1/admin/ui/{page} - return the RFW definition for the requested
/// admin page.
#[utoipa::path(
    get,
    path = "/v1/admin/ui/{page}",
    params(
        ("page" = String, Path, description = "RFW page name"),
        ("target_env_id" = String, Query, description = "Target env (RLS context)")
    ),
    responses(
        (status = 200, description = "RFW page definition", body = sentin8::rfw::AdminUiResponse),
        (status = 403, description = "Caller lacks the admin scope"),
    ),
    security(("bank8:accounting:admin" = [])),
    tag = "admin-ui",
)]
pub async fn get_admin_ui(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(page): Path<String>,
) -> Result<Json<AdminUiResponse>, (axum::http::StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:admin"),
    )
    .await?;

    let page_def = match page.as_str() {
        "overview" => overview_page(),
        "coa" => coa_page(),
        "mapping" => mapping_page(),
        "journal" => journal_page(),
        "trial-balance" => trial_balance_page(),
        "statements" => statements_page(),
        "periods" => periods_page(),
        "fx" => fx_page(),
        "revaluation" => revaluation_page(),
        p if sentin8::rfw::policy_page("bank8:accounting", p).is_some() => {
            sentin8::rfw::policy_page("bank8:accounting", p)
                .expect("policy_page checked in guard")
                .build()
        }
        _ => {
            return Err((
                axum::http::StatusCode::NOT_FOUND,
                format!("Unknown admin UI page: {page}"),
            ))
        }
    };

    Ok(Json(AdminUiResponse::page(page_def)))
}

fn text_card(title: &str, body: &str) -> RemoteWidget {
    RemoteWidget::Card(WidgetCard {
        title: Some(title.into()),
        subtitle: None,
        children: vec![RemoteWidget::Text(WidgetText {
            text: body.into(),
            text_type: WidgetTextType::Body,
            align: TextAlign::Left,
            max_lines: None,
        })],
        actions: vec![],
    })
}

fn overview_page() -> AdminUiPage {
    AdminPage::new("Accounting Overview")
        .widget(text_card(
            "Book of account",
            "The book is a deterministic projection of committed ledger postings - rebuildable from the journal at any time. A broken mapping parks the entry and emits gl:imbalance rather than presenting a number that is merely plausible.",
        ))
        .build()
}

fn coa_page() -> AdminUiPage {
    AdminPage::new("Chart of Accounts")
        .widget(text_card(
            "GL accounts",
            "A governed tree of asset, liability, equity, income and expense accounts. An account with posted lines cannot be deactivated: history must remain interpretable.",
        ))
        .build()
}

fn mapping_page() -> AdminUiPage {
    AdminPage::new("Activity Mapping")
        .widget(text_card(
            "Product to GL",
            "Declarative rules bind a product type and instruction type to a debit and a credit account. A product cannot activate until its mappings resolve to active accounts, so misconfiguration surfaces at launch rather than at a customer's first posting.",
        ))
        .build()
}

fn journal_page() -> AdminUiPage {
    AdminPage::new("Journal")
        .widget(text_card(
            "Projected entries",
            "One entry per ledger posting, idempotent by posting id. Entries that cannot be mapped stay visible as unmapped - a gap is cheaper than silent skew.",
        ))
        .build()
}

fn trial_balance_page() -> AdminUiPage {
    AdminPage::new("Trial Balance")
        .widget(text_card(
            "Period trial balance",
            "Debits must equal credits. A period that does not balance returns a conflict rather than a statement.",
        ))
        .build()
}

fn statements_page() -> AdminUiPage {
    AdminPage::new("Statements")
        .widget(text_card(
            "Profit and loss / balance sheet",
            "Profit and loss for a period; balance sheet as of a date. Both derive from the same projected journal, so they can never disagree with each other.",
        ))
        .build()
}

fn periods_page() -> AdminUiPage {
    AdminPage::new("Periods")
        .widget(text_card(
            "Close and reopen",
            "Closing rolls the period result into retained earnings and locks the period. A re-run cannot double-roll; reopening is an audited act.",
        ))
        .build()
}

fn fx_page() -> AdminUiPage {
    AdminPage::new("FX Catalogue")
        .widget(text_card(
            "Rates",
            "Effective-dated and append-only: a historical rate is never rewritten, because prior statements must reproduce exactly.",
        ))
        .build()
}

fn revaluation_page() -> AdminUiPage {
    AdminPage::new("Revaluation")
        .widget(text_card(
            "Period-end revaluation",
            "Unrealized revaluation of foreign-currency positions, idempotent per period, account and currency. A missing rate fails closed rather than carrying a stale one forward.",
        ))
        .build()
}

/// Overview counters for the accounting admin landing page.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct AdminOverviewStats {
    /// GL accounts defined.
    pub gl_accounts: i64,
    /// Mapping rules defined.
    pub mapping_rules: i64,
    /// Projected journal entries.
    pub journal_entries: i64,
    /// Entries that could not be mapped (must trend to zero).
    pub unmapped_entries: i64,
    /// The service identifier.
    pub service: String,
}

#[utoipa::path(
    get,
    path = "/v1/admin/overview",
    params(("target_env_id" = String, Query, description = "Target env (RLS context)")),
    responses(
        (status = 200, description = "chart/mapping/journal counts", body = AdminOverviewStats),
        (status = 403, description = "Caller lacks the admin scope"),
    ),
    security(("bank8:accounting:admin" = [])),
    tag = "admin-ui",
)]
pub async fn admin_overview(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<AdminOverviewStats>, (axum::http::StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:admin"),
    )
    .await?;

    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, a.env_id()).await;

    let gl_accounts: i64 =
        sqlx::query("SELECT count(*) AS n FROM gl_accounts WHERE env_id = $1")
            .bind(a.env_id())
            .fetch_one(&mut *conn)
            .await
            .map_err(crate::errors::err_db)?
            .get("n");
    let mapping_rules: i64 =
        sqlx::query("SELECT count(*) AS n FROM mapping_rules WHERE env_id = $1")
            .bind(a.env_id())
            .fetch_one(&mut *conn)
            .await
            .map_err(crate::errors::err_db)?
            .get("n");
    let journal_entries: i64 =
        sqlx::query("SELECT count(*) AS n FROM journal_entries WHERE env_id = $1")
            .bind(a.env_id())
            .fetch_one(&mut *conn)
            .await
            .map_err(crate::errors::err_db)?
            .get("n");
    let unmapped_entries: i64 = sqlx::query(
        "SELECT count(*) AS n FROM journal_entries WHERE env_id = $1 AND status = 'unmapped'",
    )
    .bind(a.env_id())
    .fetch_one(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?
    .get("n");

    Ok(Json(AdminOverviewStats {
        gl_accounts,
        mapping_rules,
        journal_entries,
        unmapped_entries,
        service: "bank8:accounting".into(),
    }))
}
