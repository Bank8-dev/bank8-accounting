// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Accounting
// SPDX-License-Identifier: Apache-2.0

//! Bank8:Accounting Admin UI handlers - SDUI (Server-Driven UI)
//! definitions for the book-of-account admin pages. Icons are Material
//! Icons code points (hex strings), per principles §4.15.

use axum::{
    extract::{Path, Query, State},
    http::HeaderMap,
    Json,
};
use sentin8::sdui::page::*;
use sentin8::sdui::response::AdminUiResponse;
use sentin8::sdui::widget::*;
use sqlx::Row;

use crate::auth;
use crate::handlers::{set_tenant_context, AppState};

/// GET /v1/admin/ui/{page} - return the SDUI definition for the requested
/// admin page.
#[utoipa::path(
    get,
    path = "/v1/admin/ui/{page}",
    params(
        ("page" = String, Path, description = "SDUI page name"),
        ("target_env_id" = String, Query, description = "Target env (RLS context)")
    ),
    responses(
        (status = 200, description = "SDUI page definition", body = sentin8::sdui::AdminUiResponse),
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
        p if sentin8::sdui::policy_page("bank8:accounting", p).is_some() => {
            sentin8::sdui::policy_page("bank8:accounting", p)
                .expect("policy_page checked in guard")
                .build()
        }
        // ── Relations (ReBAC) + attributes (ABAC) - shared vertical pages ──
        "relations" => bank8::sdui::relations_page(),
        "attributes" => bank8::sdui::attributes_page(),
        _ => {
            return Err((
                axum::http::StatusCode::NOT_FOUND,
                format!("Unknown admin UI page: {page}"),
            ))
        }
    };

    Ok(Json(AdminUiResponse::page(page_def)))
}

fn text_card(title: &str, body: &str) -> SduiWidget {
    SduiWidget::Card(WidgetCard {
        title: Some(title.into()),
        subtitle: None,
        children: vec![SduiWidget::Text(WidgetText {
            text: body.into(),
            text_type: WidgetTextType::Body,
            align: TextAlign::Left,
            max_lines: None,
        })],
        actions: vec![],
    })
}

/// One non-formatted table column.
///
/// The renderer reads `key` straight off the row map, so every key here MUST
/// be a field the data endpoint actually returns - a typo renders an empty
/// column rather than an error, which is exactly the kind of silent gap this
/// admin surface exists to avoid.
fn column(key: &str, label: &str, sortable: bool) -> WidgetDataTableColumn {
    WidgetDataTableColumn {
        key: key.into(),
        label: label.into(),
        sortable,
        width: None,
        format: None,
    }
}

fn overview_page() -> AdminUiPage {
    AdminPage::new("Accounting Overview")
        .widget(text_card(
            "Book of account",
            "The book is a deterministic projection of committed ledger postings - rebuildable from the journal at any time. A broken mapping parks the entry and emits gl:imbalance rather than presenting a number that is merely plausible.",
        ))
        .widget(SduiWidget::DataTable(WidgetDataTable {
            columns: vec![
                column("gl_accounts", "GL accounts", false),
                column("mapping_rules", "Mapping rules", false),
                column("journal_entries", "Journal entries", false),
                column("unmapped_entries", "Unmapped", false),
            ],
            data_endpoint: "/overview".into(),
            sortable: false,
            filterable: false,
            page_size: 1,
            empty_message: Some("No book counters.".into()),
            row_link: None,
            row_actions: vec![],
        }))
        .build()
}

fn coa_page() -> AdminUiPage {
    AdminPage::new("Chart of Accounts")
        .action(AdminUiAction {
            label: "Deactivate account".into(),
            action_type: AdminUiActionType::Link,
            route: Some("coa".into()),
            endpoint: None,
            icon: Some("0xe8ef".into()),
        })
        .widget(text_card(
            "GL accounts",
            "A governed tree of asset, liability, equity, income and expense accounts. An account with posted lines cannot be deactivated: history must remain interpretable.",
        ))
        .widget(SduiWidget::DataTable(WidgetDataTable {
            columns: vec![
                column("code", "Code", true),
                column("name", "Name", true),
                column("account_type", "Type", true),
                column("normal_balance", "Normal balance", true),
                column("parent_id", "Parent", false),
                column("active", "Active", true),
            ],
            data_endpoint: "/gl-accounts".into(),
            sortable: true,
            filterable: true,
            page_size: 50,
            empty_message: Some("No GL accounts yet - the chart is built, not seeded.".into()),
            row_link: None,
            row_actions: vec![],
        }))
        .build()
}

fn mapping_page() -> AdminUiPage {
    AdminPage::new("Activity Mapping")
        .widget(text_card(
            "Product to GL",
            "Declarative rules bind a product type and instruction type to a debit and a credit account. A product cannot activate until its mappings resolve to active accounts, so misconfiguration surfaces at launch rather than at a customer's first posting.",
        ))
        .widget(SduiWidget::DataTable(WidgetDataTable {
            columns: vec![
                column("product_type", "Product type", true),
                column("instruction_type", "Instruction", true),
                column("debit_gl_account_id", "Debit GL", false),
                column("credit_gl_account_id", "Credit GL", false),
                column("priority", "Priority", true),
            ],
            data_endpoint: "/mapping-rules".into(),
            sortable: true,
            filterable: true,
            page_size: 50,
            empty_message: Some("No mapping rules - every posting would land unmapped.".into()),
            row_link: None,
            row_actions: vec![],
        }))
        .build()
}

fn journal_page() -> AdminUiPage {
    AdminPage::new("Journal")
        .widget(text_card(
            "Projected entries",
            "One entry per ledger posting, idempotent by posting id. Entries that cannot be mapped stay visible as unmapped - a gap is cheaper than silent skew.",
        ))
        .widget(SduiWidget::DataTable(WidgetDataTable {
            columns: vec![
                column("period", "Period", true),
                column("value_date", "Value date", true),
                column("ledger_posting_id", "Ledger posting", false),
                column("status", "Status", true),
            ],
            data_endpoint: "/journal-entries".into(),
            sortable: true,
            filterable: true,
            page_size: 50,
            empty_message: Some(
                "No journal entries yet - nothing has been posted and projected.".into(),
            ),
            row_link: Some("/accounting/journal/{id}".into()),
            row_actions: vec![],
        }))
        .build()
}

fn trial_balance_page() -> AdminUiPage {
    AdminPage::new("Trial Balance")
        .widget(text_card(
            "Period trial balance",
            "Debits must equal credits. A period that does not balance returns a conflict rather than a statement.",
        ))
        .widget(SduiWidget::DataTable(WidgetDataTable {
            columns: vec![
                column("code", "Code", true),
                column("name", "Account", true),
                column("period_debit", "Debit", true),
                column("period_credit", "Credit", true),
                column("period", "Period", true),
            ],
            data_endpoint: "/trial-balance".into(),
            sortable: true,
            filterable: true,
            page_size: 50,
            empty_message: Some("No trial balance for this period.".into()),
            row_link: None,
            row_actions: vec![],
        }))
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
    // The tenant this counts for: the request env (the TLS-injected
    // `x-sentin8-env-id` a tenant host carries), not the staff token's env.
    let env_id = crate::handlers::resolve_request_env(&a, &headers, None)?;
    set_tenant_context(&mut conn, env_id).await;

    let gl_accounts: i64 = sqlx::query("SELECT count(*) AS n FROM gl_accounts WHERE env_id = $1")
        .bind(env_id)
        .fetch_one(&mut *conn)
        .await
        .map_err(crate::errors::err_db)?
        .get("n");
    let mapping_rules: i64 =
        sqlx::query("SELECT count(*) AS n FROM mapping_rules WHERE env_id = $1")
            .bind(env_id)
            .fetch_one(&mut *conn)
            .await
            .map_err(crate::errors::err_db)?
            .get("n");
    let journal_entries: i64 =
        sqlx::query("SELECT count(*) AS n FROM journal_entries WHERE env_id = $1")
            .bind(env_id)
            .fetch_one(&mut *conn)
            .await
            .map_err(crate::errors::err_db)?
            .get("n");
    let unmapped_entries: i64 = sqlx::query(
        "SELECT count(*) AS n FROM journal_entries WHERE env_id = $1 AND status = 'unmapped'",
    )
    .bind(env_id)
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

/// `GET /v1/admin/trial-balance` - the trial balance as TABLE ROWS.
///
/// The public `/v1/trial-balance` route requires a `period` query parameter
/// and answers a single object (`{period, balanced, lines, totals}`), which
/// the SDUI renderer would draw as one meaningless row. The admin table wants
/// the line items, so this defaults to the CURRENT period (what an operator
/// opens the page to see) and flattens `lines` into rows, stamping the period
/// on each so the column is not blank.
#[utoipa::path(
    get,
    path = "/v1/admin/trial-balance",
    params(
        ("period" = Option<String>, Query, description = "Period label YYYY-MM (default: current)"),
    ),
    responses(
        (status = 200, description = "Trial-balance rows for the period"),
        (status = 409, description = "The period does not balance"),
    ),
    security(("bank8:accounting:statements:read" = [])),
    tag = "admin-ui",
)]
pub async fn admin_trial_balance(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let period = q
        .get("period")
        .cloned()
        .unwrap_or_else(|| chrono::Utc::now().format("%Y-%m").to_string());
    let Json(tb) = crate::handlers::trial_balance(
        State(state),
        headers,
        Query(crate::handlers::PeriodQuery {
            period: period.clone(),
        }),
    )
    .await?;
    let rows: Vec<serde_json::Value> = tb
        .lines
        .iter()
        .map(|l| {
            serde_json::json!({
                "period": tb.period,
                "gl_account_id": l.gl_account_id,
                "code": l.code,
                "name": l.name,
                "account_type": l.account_type,
                "period_debit": l.period_debit,
                "period_credit": l.period_credit,
                "balanced": tb.balanced,
            })
        })
        .collect();
    Ok(Json(serde_json::Value::Array(rows)))
}
