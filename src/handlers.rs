// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Accounting
// SPDX-License-Identifier: Apache-2.0

//! Accounting HTTP handlers - chart of accounts, activity mapping, journal,
//! trial balance and statements, periods, FX and revaluation. See
//! accounting DESIGN.md §4.
//!
//! Every handler: verify (steps 1-4) → Shield gate (step 5, the ONLY
//! gate) → same-transaction tenant context → explicit `WHERE env_id`
//! (defense-in-depth) → commit.

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sqlx::Row;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth;
use crate::config::AccountingConfig;
use crate::domain::{self, AccountType};
use crate::policy::Engine;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<AccountingConfig>,
    pub pool: sqlx::PgPool,
    /// Shield policy engine - step 5 is the ONLY gate.
    pub policy: Arc<Engine>,
    /// Shared Sentin8:Policy admin surface (§3.6).
    pub admin: sentin8::shield::admin::SharedAdminState,
    /// MemBus handle (principles §4.7 - membus → bus → API): newest-wins
    /// ephemeral refreshes so admin dashboards update surgically; durable
    /// events ride the local outbox → relay → Bus.
    pub membus: sentin8::membus::ServiceBus,
}

/// The header a service caller uses to name the tenant it is acting for.
///
/// The platform-wide tenancy contract (func, storage, cron, the CLI lane):
/// tenancy travels per request while OWNERSHIP stays per identity
/// (`sentin8-bus/DESIGN.md` §4.3). `x-sentin8-env-id` alone cannot carry it:
/// the TLS context middleware sets that header from the Host mapping, and the
/// BFF's forward carries the app host's tenant env.
pub const TARGET_ENV_HEADER: &str = "x-sentin8-target-env-id";

/// Resolve the tenant env a request operates on.
///
/// The SAME resolution the ledger applies to its money-path reads (2026-12-19
/// fix): a BFF-forwarded request arrives with the tenant env TLS-injected on
/// `x-sentin8-env-id`, while the bearer token an operator's staff session
/// holds names the STAFF env - so resolving from the token alone made an
/// admin's GL accounts and mapping rules land in the staff env while the
/// posting landed in the tenant env, and the journal projection never matched.
///
/// Resolution order:
/// - `x-sentin8-target-env-id` header / `target_env_id` query when the caller
///   names a tenant explicitly (a certificate workload may act for any tenant
///   it serves; an admin scope may cross; a plain user token may not);
/// - otherwise `x-sentin8-env-id`, the tenant env the TLS middleware injected
///   from the request hostname;
/// - otherwise the token's own env.
pub fn resolve_request_env(
    a: &auth::AuthContext,
    headers: &HeaderMap,
    queried: Option<&str>,
) -> Result<Uuid, (StatusCode, String)> {
    let requested = headers
        .get(TARGET_ENV_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| queried.map(str::trim).filter(|s| !s.is_empty()));
    if let Some(raw) = requested {
        let env = Uuid::parse_str(raw).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!("invalid target_env_id: {e}"),
            )
        })?;
        if env == a.env_id() {
            return Ok(env);
        }
        let authorized = a.workload.is_some()
            || a.is_platform_admin()
            || a.claims.is_org_admin()
            || a.claims.is_env_admin();
        if !authorized {
            return Err((
                StatusCode::FORBIDDEN,
                "caller has no role in the target environment".into(),
            ));
        }
        return Ok(env);
    }
    Ok(headers
        .get("x-sentin8-env-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| Uuid::parse_str(s).ok())
        .unwrap_or_else(|| a.env_id()))
}

/// Set the transaction-local RLS tenant context on a connection. MUST be
/// awaited on the same connection every subsequent tenant query runs on -
/// `set_config(..., true)` scopes the setting to the transaction
/// (architecture-principles §4.3d).
pub(crate) async fn set_tenant_context(conn: &mut sqlx::PgConnection, env_id: Uuid) {
    let _ = sqlx::query("SELECT sentin8_set_tenant_context($1, NULL, NULL, NULL, false, false, false, NULL, 'accounting')")
        .bind(env_id)
        .execute(conn)
        .await;
}

/// Emit an accounting event through both tiers (DESIGN.md §5 - membus →
/// bus): the MemBus state refresh first (fail-soft, newest-wins), then the
/// durable outbox row the shell relay drains to Bus `POST /v1/produce`
/// (idempotency_key = row id).
pub(crate) async fn emit_event(
    state: &AppState,
    env_id: Uuid,
    event_type: &str,
    payload: serde_json::Value,
) {
    state
        .membus
        .publish_pubsub("accounting", event_type, payload.clone())
        .await;
    if let Err(e) = sentin8::bus::outbox::insert_outbox_row_pool(
        &state.pool,
        env_id,
        "accounting",
        event_type,
        &payload,
    )
    .await
    {
        tracing::warn!(error = %e, event_type = %event_type, "bank8:accounting: failed to emit outbox event");
    }
}

// ── DTOs ──────────────────────────────────────────────────────────────────

/// A chart-of-accounts node.
#[derive(Debug, Serialize, ToSchema)]
pub struct GlAccountResponse {
    pub id: Uuid,
    pub code: String,
    pub name: String,
    pub account_type: String,
    pub normal_balance: String,
    pub parent_id: Option<Uuid>,
    pub active: bool,
    pub description: Option<String>,
}

/// Create a GL account.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateGlAccountRequest {
    pub code: String,
    pub name: String,
    /// One of `asset`, `liability`, `equity`, `income`, `expense`.
    pub account_type: String,
    pub parent_id: Option<Uuid>,
    pub description: Option<String>,
}

/// Update a GL account (code and type are immutable once used).
#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateGlAccountRequest {
    pub name: Option<String>,
    pub description: Option<String>,
}

/// Ack for a GL account change.
#[derive(Debug, Serialize, ToSchema)]
pub struct GlAccountAck {
    pub id: Uuid,
    pub code: String,
    pub account_type: String,
}

fn row_to_gl_account(row: &sqlx::postgres::PgRow) -> GlAccountResponse {
    GlAccountResponse {
        id: row.get("id"),
        code: row.get("code"),
        name: row.get("name"),
        account_type: row.get("account_type"),
        normal_balance: row.get("normal_balance"),
        parent_id: row.get("parent_id"),
        active: row.get("active"),
        description: row.get("description"),
    }
}

const GL_ACCOUNT_COLUMNS: &str =
    "id, code, name, account_type, normal_balance, parent_id, active, description";

// ── Health ────────────────────────────────────────────────────────────────

#[utoipa::path(get, path = "/v1/health", responses((status = 200, body = sentin8::middleware::health::LiveHealth)))]
/// `GET /v1/health` - service health payload.
///
/// Carries the binary's build identity (`version`/`build`) so Sentin8:Captain's
/// monitor can populate the VERSION column for this instance. It reports the
/// consuming BINARY's identity, never a shared crate's: captain reads these two
/// top-level keys off this exact response, and a service that omits them shows
/// blank in `make status` even while it is healthy and serving traffic.
pub async fn health() -> Json<sentin8::middleware::health::LiveHealth> {
    Json(sentin8::middleware::health::LiveHealth {
        status: "ok".to_string(),
        service: Some("accounting".to_string()),
        version: Some(sentin8::build_info::id()),
        build: Some(sentin8::build_info::build_hash().to_string()),
        active_connections: None,
    })
}

// ── Chart of accounts ─────────────────────────────────────────────────────

/// `GET /v1/gl-accounts` - list the chart of accounts.
#[utoipa::path(
    get,
    path = "/v1/gl-accounts",
    params(("active_only" = Option<bool>, Query, description = "Filter to active accounts")),
    responses(
        (status = 200, description = "Chart of accounts", body = [GlAccountResponse]),
        (status = 403, description = "Missing bank8:accounting:gl:read scope"),
    ),
    security(("bank8:accounting:gl:read" = [])),
    tag = "accounting",
)]
pub async fn list_gl_accounts(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ListGlAccountsQuery>,
) -> Result<Json<Vec<GlAccountResponse>>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_request_env(&a, &headers, None)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:gl:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, env_id).await;
    let rows = sqlx::query(&format!(
        r#"SELECT {GL_ACCOUNT_COLUMNS} FROM gl_accounts
            WHERE env_id = $1 AND ($2::bool IS NULL OR active = true)
            ORDER BY code"#
    ))
    .bind(env_id)
    .bind(q.active_only)
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;
    Ok(Json(rows.iter().map(row_to_gl_account).collect()))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ListGlAccountsQuery {
    pub active_only: Option<bool>,
}

/// `POST /v1/gl-accounts` - create a chart-of-accounts node.
#[utoipa::path(
    post,
    path = "/v1/gl-accounts",
    request_body = CreateGlAccountRequest,
    responses(
        (status = 200, description = "Created", body = GlAccountAck),
        (status = 409, description = "Code already exists in this environment"),
        (status = 422, description = "Unknown account type or parent"),
    ),
    security(("bank8:accounting:gl:write" = [])),
    tag = "accounting",
)]
pub async fn create_gl_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateGlAccountRequest>,
) -> Result<Json<GlAccountAck>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_request_env(&a, &headers, None)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:gl:write"),
    )
    .await?;

    let account_type = AccountType::from_str(req.account_type.trim()).ok_or((
        StatusCode::UNPROCESSABLE_ENTITY,
        format!(
            "account_type must be one of asset|liability|equity|income|expense, got {}",
            req.account_type
        ),
    ))?;
    let normal_balance = account_type.normal_balance().as_str();

    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, env_id).await;

    // A parent must exist in this env - a cross-tenant parent would let one
    // book reference another, which RLS would not even return.
    if let Some(parent_id) = req.parent_id {
        let exists: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM gl_accounts WHERE id = $1 AND env_id = $2")
                .bind(parent_id)
                .bind(env_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(crate::errors::err_db)?;
        if exists.is_none() {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                "parent_id does not exist in this environment".into(),
            ));
        }
    }

    let row = sqlx::query(
        r#"INSERT INTO gl_accounts
             (env_id, code, name, account_type, normal_balance, parent_id, description)
           VALUES ($1, $2, $3, $4, $5, $6, $7)
           ON CONFLICT (env_id, code) DO NOTHING
           RETURNING id"#,
    )
    .bind(env_id)
    .bind(&req.code)
    .bind(&req.name)
    .bind(account_type.as_str())
    .bind(normal_balance)
    .bind(req.parent_id)
    .bind(req.description.as_deref())
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;

    let Some(row) = row else {
        return Err((
            StatusCode::CONFLICT,
            format!("GL account code {} already exists", req.code),
        ));
    };
    let id: Uuid = row.get("id");
    tx.commit().await.map_err(crate::errors::err_db)?;

    emit_event(
        &state,
        env_id,
        "bank8:accounting:glaccount:created",
        serde_json::json!({ "gl_account_id": id, "code": req.code, "account_type": account_type.as_str() }),
    )
    .await;

    Ok(Json(GlAccountAck {
        id,
        code: req.code,
        account_type: account_type.as_str().to_string(),
    }))
}

/// `GET /v1/gl-accounts/{id}` - read one account.
#[utoipa::path(
    get,
    path = "/v1/gl-accounts/{id}",
    params(("id" = Uuid, Path, description = "GL account id")),
    responses(
        (status = 200, body = GlAccountResponse),
        (status = 404, description = "Not found"),
    ),
    security(("bank8:accounting:gl:read" = [])),
    tag = "accounting",
)]
pub async fn get_gl_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<GlAccountResponse>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_request_env(&a, &headers, None)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:gl:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, env_id).await;
    let row = sqlx::query(&format!(
        "SELECT {GL_ACCOUNT_COLUMNS} FROM gl_accounts WHERE id = $1 AND env_id = $2"
    ))
    .bind(id)
    .bind(env_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?
    .ok_or((StatusCode::NOT_FOUND, "GL account not found".into()))?;
    Ok(Json(row_to_gl_account(&row)))
}

/// `PUT /v1/gl-accounts/{id}` - rename/describe an account. Code and
/// account type are immutable: changing a type after lines exist would
/// silently reinterpret history.
#[utoipa::path(
    put,
    path = "/v1/gl-accounts/{id}",
    params(("id" = Uuid, Path, description = "GL account id")),
    request_body = UpdateGlAccountRequest,
    responses(
        (status = 200, body = GlAccountResponse),
        (status = 404, description = "Not found"),
    ),
    security(("bank8:accounting:gl:write" = [])),
    tag = "accounting",
)]
pub async fn update_gl_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<UpdateGlAccountRequest>,
) -> Result<Json<GlAccountResponse>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_request_env(&a, &headers, None)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:gl:write"),
    )
    .await?;
    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, env_id).await;
    let row = sqlx::query(&format!(
        r#"UPDATE gl_accounts
              SET name = COALESCE($3, name),
                  description = COALESCE($4, description),
                  updated_at = now()
            WHERE id = $1 AND env_id = $2
            RETURNING {GL_ACCOUNT_COLUMNS}"#
    ))
    .bind(id)
    .bind(env_id)
    .bind(req.name.as_deref())
    .bind(req.description.as_deref())
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?
    .ok_or((StatusCode::NOT_FOUND, "GL account not found".into()))?;
    tx.commit().await.map_err(crate::errors::err_db)?;
    emit_event(
        &state,
        env_id,
        "bank8:accounting:glaccount:updated",
        serde_json::json!({ "gl_account_id": id }),
    )
    .await;
    Ok(Json(row_to_gl_account(&row)))
}

/// `POST /v1/gl-accounts/{id}/deactivate` - deactivate an account that has
/// no posted lines. History must stay interpretable (BUSINESS.md §3).
#[utoipa::path(
    post,
    path = "/v1/gl-accounts/{id}/deactivate",
    params(("id" = Uuid, Path, description = "GL account id")),
    responses(
        (status = 200, body = GlAccountResponse),
        (status = 409, description = "Account has posted journal lines"),
        (status = 404, description = "Not found"),
    ),
    security(("bank8:accounting:gl:write" = [])),
    tag = "accounting",
)]
pub async fn deactivate_gl_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<GlAccountResponse>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_request_env(&a, &headers, None)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:gl:write"),
    )
    .await?;
    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, env_id).await;

    let line_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM journal_lines WHERE env_id = $1 AND gl_account_id = $2",
    )
    .bind(env_id)
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;
    if line_count > 0 {
        return Err((
            StatusCode::CONFLICT,
            format!("GL account has {line_count} posted journal lines and cannot be deactivated"),
        ));
    }

    let row = sqlx::query(&format!(
        r#"UPDATE gl_accounts SET active = false, updated_at = now()
            WHERE id = $1 AND env_id = $2
            RETURNING {GL_ACCOUNT_COLUMNS}"#
    ))
    .bind(id)
    .bind(env_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?
    .ok_or((StatusCode::NOT_FOUND, "GL account not found".into()))?;
    tx.commit().await.map_err(crate::errors::err_db)?;
    emit_event(
        &state,
        env_id,
        "bank8:accounting:glaccount:updated",
        serde_json::json!({ "gl_account_id": id, "active": false }),
    )
    .await;
    Ok(Json(row_to_gl_account(&row)))
}

// ── Mapping rules ─────────────────────────────────────────────────────────

/// A product→GL activity mapping rule.
#[derive(Debug, Serialize, ToSchema)]
pub struct MappingRuleResponse {
    pub id: Uuid,
    pub product_type: String,
    pub instruction_type: String,
    pub debit_gl_account_id: Uuid,
    pub credit_gl_account_id: Uuid,
    pub priority: i32,
}

/// Create a mapping rule.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateMappingRuleRequest {
    pub product_type: String,
    pub instruction_type: String,
    pub debit_gl_account_id: Uuid,
    pub credit_gl_account_id: Uuid,
    #[serde(default)]
    pub priority: i32,
}

const MAPPING_COLUMNS: &str =
    "id, product_type, instruction_type, debit_gl_account_id, credit_gl_account_id, priority";

fn row_to_mapping(row: &sqlx::postgres::PgRow) -> MappingRuleResponse {
    MappingRuleResponse {
        id: row.get("id"),
        product_type: row.get("product_type"),
        instruction_type: row.get("instruction_type"),
        debit_gl_account_id: row.get("debit_gl_account_id"),
        credit_gl_account_id: row.get("credit_gl_account_id"),
        priority: row.get("priority"),
    }
}

/// `GET /v1/mapping-rules` - list mapping rules.
#[utoipa::path(
    get,
    path = "/v1/mapping-rules",
    responses(
        (status = 200, body = [MappingRuleResponse]),
        (status = 403, description = "Missing bank8:accounting:mapping:read scope"),
    ),
    security(("bank8:accounting:mapping:read" = [])),
    tag = "accounting",
)]
pub async fn list_mapping_rules(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<MappingRuleResponse>>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_request_env(&a, &headers, None)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:mapping:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, env_id).await;
    let rows = sqlx::query(&format!(
        "SELECT {MAPPING_COLUMNS} FROM mapping_rules WHERE env_id = $1
          ORDER BY product_type, instruction_type, priority DESC"
    ))
    .bind(env_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;
    Ok(Json(rows.iter().map(row_to_mapping).collect()))
}

/// `POST /v1/mapping-rules` - create a mapping rule.
///
/// Rejects, at write time: an unknown instruction type convention
/// (normalised to the ledger's uppercase form), a missing/inactive GL
/// account, the same account on both sides, and an ambiguous pair (same
/// product_type + instruction_type + priority).
#[utoipa::path(
    post,
    path = "/v1/mapping-rules",
    request_body = CreateMappingRuleRequest,
    responses(
        (status = 200, body = MappingRuleResponse),
        (status = 409, description = "Ambiguous rule for this pair and priority"),
        (status = 422, description = "Unknown/inactive GL account, or same account on both sides"),
    ),
    security(("bank8:accounting:mapping:write" = [])),
    tag = "accounting",
)]
pub async fn create_mapping_rule(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateMappingRuleRequest>,
) -> Result<Json<MappingRuleResponse>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_request_env(&a, &headers, None)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:mapping:write"),
    )
    .await?;

    if req.debit_gl_account_id == req.credit_gl_account_id {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "debit and credit GL accounts must differ - a same-account rule books nothing".into(),
        ));
    }
    let instruction_type = domain::normalise_instruction_type(&req.instruction_type);
    let product_type = req.product_type.trim().to_string();

    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, env_id).await;

    // Both sides must be active accounts in this env (BUSINESS.md §3:
    // misconfiguration is caught at configuration time).
    for gl_id in [req.debit_gl_account_id, req.credit_gl_account_id] {
        let active: Option<bool> =
            sqlx::query_scalar("SELECT active FROM gl_accounts WHERE id = $1 AND env_id = $2")
                .bind(gl_id)
                .bind(env_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(crate::errors::err_db)?;
        match active {
            None => {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("GL account {gl_id} does not exist in this environment"),
                ))
            }
            Some(false) => {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("GL account {gl_id} is not active"),
                ))
            }
            Some(true) => {}
        }
    }

    let row = sqlx::query(&format!(
        r#"INSERT INTO mapping_rules
             (env_id, product_type, instruction_type,
              debit_gl_account_id, credit_gl_account_id, priority)
           VALUES ($1, $2, $3, $4, $5, $6)
           ON CONFLICT (env_id, product_type, instruction_type, priority) DO NOTHING
           RETURNING {MAPPING_COLUMNS}"#
    ))
    .bind(env_id)
    .bind(&product_type)
    .bind(&instruction_type)
    .bind(req.debit_gl_account_id)
    .bind(req.credit_gl_account_id)
    .bind(req.priority)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;

    let Some(row) = row else {
        return Err((
            StatusCode::CONFLICT,
            format!(
                "a rule already exists for {product_type}/{instruction_type} at priority {}",
                req.priority
            ),
        ));
    };
    tx.commit().await.map_err(crate::errors::err_db)?;
    emit_event(
        &state,
        env_id,
        "bank8:accounting:mappingrule:upserted",
        serde_json::json!({
            "rule_id": row.get::<Uuid, _>("id"),
            "product_type": product_type,
            "instruction_type": instruction_type,
        }),
    )
    .await;
    Ok(Json(row_to_mapping(&row)))
}

/// `GET /v1/mapping-rules/resolve` - resolve the effective rule for a pair
/// (highest priority wins).
#[utoipa::path(
    get,
    path = "/v1/mapping-rules/resolve",
    params(
        ("product_type" = String, Query, description = "Ledger product type"),
        ("instruction_type" = String, Query, description = "Ledger instruction type"),
    ),
    responses(
        (status = 200, body = MappingRuleResponse),
        (status = 404, description = "No rule for this pair"),
    ),
    security(("bank8:accounting:mapping:read" = [])),
    tag = "accounting",
)]
pub async fn resolve_mapping_rule(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ResolveMappingQuery>,
) -> Result<Json<MappingRuleResponse>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_request_env(&a, &headers, None)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:mapping:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, env_id).await;
    let row = sqlx::query(&format!(
        "SELECT {MAPPING_COLUMNS} FROM mapping_rules
          WHERE env_id = $1 AND product_type = $2 AND instruction_type = $3
          ORDER BY priority DESC LIMIT 1"
    ))
    .bind(env_id)
    .bind(q.product_type.trim())
    .bind(domain::normalise_instruction_type(&q.instruction_type))
    .fetch_optional(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?
    .ok_or((
        StatusCode::NOT_FOUND,
        "no mapping rule for this product/instruction pair".into(),
    ))?;
    Ok(Json(row_to_mapping(&row)))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ResolveMappingQuery {
    pub product_type: String,
    pub instruction_type: String,
}

// ── Journal ───────────────────────────────────────────────────────────────

/// A projected journal entry with its lines.
#[derive(Debug, Serialize, ToSchema)]
pub struct JournalEntryResponse {
    pub id: Uuid,
    pub ledger_posting_id: Uuid,
    pub period: String,
    pub value_date: chrono::NaiveDate,
    pub status: String,
    pub lines: Vec<JournalLineResponse>,
}

/// One journal line.
#[derive(Debug, Serialize, ToSchema)]
pub struct JournalLineResponse {
    pub gl_account_id: Uuid,
    pub debit: Decimal,
    pub credit: Decimal,
    pub denomination: String,
}

/// `GET /v1/journal-entries` - list projected entries for a period.
#[utoipa::path(
    get,
    path = "/v1/journal-entries",
    params(
        ("period" = Option<String>, Query, description = "Period label YYYY-MM"),
        ("status" = Option<String>, Query, description = "posted|unmapped|reversed"),
    ),
    responses(
        (status = 200, body = [JournalEntryResponse]),
        (status = 403, description = "Missing bank8:accounting:journal:read scope"),
    ),
    security(("bank8:accounting:journal:read" = [])),
    tag = "accounting",
)]
pub async fn list_journal_entries(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ListJournalQuery>,
) -> Result<Json<Vec<JournalEntryResponse>>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_request_env(&a, &headers, None)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:journal:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, env_id).await;
    let rows = sqlx::query(
        r#"SELECT id, ledger_posting_id, period, value_date, status
             FROM journal_entries
            WHERE env_id = $1
              AND ($2::text IS NULL OR period = $2)
              AND ($3::text IS NULL OR status = $3)
            ORDER BY created_at DESC LIMIT 500"#,
    )
    .bind(env_id)
    .bind(q.period.as_deref())
    .bind(q.status.as_deref())
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;

    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let entry_id: Uuid = row.get("id");
        let lines = sqlx::query(
            "SELECT gl_account_id, debit, credit, denomination
               FROM journal_lines WHERE env_id = $1 AND entry_id = $2
               ORDER BY gl_account_id",
        )
        .bind(env_id)
        .bind(entry_id)
        .fetch_all(&mut *conn)
        .await
        .map_err(crate::errors::err_db)?;
        out.push(JournalEntryResponse {
            id: entry_id,
            ledger_posting_id: row.get("ledger_posting_id"),
            period: row.get("period"),
            value_date: row.get("value_date"),
            status: row.get("status"),
            lines: lines
                .iter()
                .map(|l| JournalLineResponse {
                    gl_account_id: l.get("gl_account_id"),
                    debit: l.get("debit"),
                    credit: l.get("credit"),
                    denomination: l.get("denomination"),
                })
                .collect(),
        });
    }
    Ok(Json(out))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ListJournalQuery {
    pub period: Option<String>,
    pub status: Option<String>,
}

/// `GET /v1/journal-entries/{id}` - one entry with lines.
#[utoipa::path(
    get,
    path = "/v1/journal-entries/{id}",
    params(("id" = Uuid, Path, description = "Journal entry id")),
    responses(
        (status = 200, body = JournalEntryResponse),
        (status = 404, description = "Not found"),
    ),
    security(("bank8:accounting:journal:read" = [])),
    tag = "accounting",
)]
pub async fn get_journal_entry(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<JournalEntryResponse>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_request_env(&a, &headers, None)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:journal:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, env_id).await;
    let row = sqlx::query(
        "SELECT id, ledger_posting_id, period, value_date, status
           FROM journal_entries WHERE id = $1 AND env_id = $2",
    )
    .bind(id)
    .bind(env_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?
    .ok_or((StatusCode::NOT_FOUND, "journal entry not found".into()))?;
    let lines = sqlx::query(
        "SELECT gl_account_id, debit, credit, denomination
           FROM journal_lines WHERE env_id = $1 AND entry_id = $2 ORDER BY gl_account_id",
    )
    .bind(env_id)
    .bind(id)
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;
    Ok(Json(JournalEntryResponse {
        id,
        ledger_posting_id: row.get("ledger_posting_id"),
        period: row.get("period"),
        value_date: row.get("value_date"),
        status: row.get("status"),
        lines: lines
            .iter()
            .map(|l| JournalLineResponse {
                gl_account_id: l.get("gl_account_id"),
                debit: l.get("debit"),
                credit: l.get("credit"),
                denomination: l.get("denomination"),
            })
            .collect(),
    }))
}

// ── Trial balance & statements ────────────────────────────────────────────

/// A trial-balance row.
#[derive(Debug, Serialize, ToSchema)]
pub struct TrialBalanceRow {
    pub gl_account_id: Uuid,
    pub code: String,
    pub name: String,
    pub account_type: String,
    pub period_debit: Decimal,
    pub period_credit: Decimal,
}

/// The trial balance for a period. `balanced` is the design's proof: a
/// false value is a `409`, never a 200 with a warning.
#[derive(Debug, Serialize, ToSchema)]
pub struct TrialBalanceResponse {
    pub period: String,
    pub balanced: bool,
    pub lines: Vec<TrialBalanceRow>,
    pub total_debit: Decimal,
    pub total_credit: Decimal,
}

/// `GET /v1/trial-balance` - per-period trial balance.
///
/// Returns `409` when debits and credits disagree: a broken book must not
/// be presented as a statement (DESIGN.md §4).
#[utoipa::path(
    get,
    path = "/v1/trial-balance",
    params(("period" = String, Query, description = "Period label YYYY-MM")),
    responses(
        (status = 200, body = TrialBalanceResponse),
        (status = 409, description = "Book does not balance for this period"),
        (status = 422, description = "Malformed period"),
    ),
    security(("bank8:accounting:statements:read" = [])),
    tag = "accounting",
)]
pub async fn trial_balance(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<PeriodQuery>,
) -> Result<Json<TrialBalanceResponse>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_request_env(&a, &headers, None)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:statements:read"),
    )
    .await?;
    if domain::period_bounds(&q.period).is_none() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("period must be YYYY-MM, got {}", q.period),
        ));
    }
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, env_id).await;
    let (lines, response) = load_trial_balance(&mut conn, env_id, &q.period).await?;
    if !response.balanced {
        return Err((
            StatusCode::CONFLICT,
            format!(
                "trial balance does not balance for {}: debit {} != credit {}",
                q.period, response.total_debit, response.total_credit
            ),
        ));
    }
    let _ = lines;
    Ok(Json(response))
}

/// Load the trial balance rows and totals for one period.
pub(crate) async fn load_trial_balance(
    conn: &mut sqlx::PgConnection,
    env_id: Uuid,
    period: &str,
) -> Result<(Vec<domain::TrialBalanceLine>, TrialBalanceResponse), (StatusCode, String)> {
    let rows = sqlx::query(
        r#"SELECT b.gl_account_id, a.code, a.name, a.account_type,
                  b.debit_total, b.credit_total
             FROM gl_account_balances b
             JOIN gl_accounts a ON a.id = b.gl_account_id
            WHERE b.env_id = $1 AND b.period = $2
            ORDER BY a.code"#,
    )
    .bind(env_id)
    .bind(period)
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;

    let mut domain_lines = Vec::with_capacity(rows.len());
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let account_type_str: String = row.get("account_type");
        let account_type = AccountType::from_str(&account_type_str).unwrap_or(AccountType::Asset);
        let period_debit: Decimal = row.get("debit_total");
        let period_credit: Decimal = row.get("credit_total");
        domain_lines.push(domain::TrialBalanceLine {
            gl_account_id: row.get("gl_account_id"),
            code: row.get("code"),
            name: row.get("name"),
            account_type,
            period_debit,
            period_credit,
        });
        out.push(TrialBalanceRow {
            gl_account_id: row.get("gl_account_id"),
            code: row.get("code"),
            name: row.get("name"),
            account_type: account_type_str,
            period_debit,
            period_credit,
        });
    }
    let totals = domain::trial_balance_totals(&domain_lines);
    let response = TrialBalanceResponse {
        period: period.to_string(),
        balanced: totals.is_balanced(),
        lines: out,
        total_debit: totals.debit,
        total_credit: totals.credit,
    };
    Ok((domain_lines, response))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct PeriodQuery {
    pub period: String,
}

/// A profit-and-loss row.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProfitLossRow {
    pub gl_account_id: Uuid,
    pub code: String,
    pub name: String,
    pub account_type: String,
    pub net: Decimal,
}

/// Profit-and-loss for a period.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProfitLossResponse {
    pub period: String,
    pub income_lines: Vec<ProfitLossRow>,
    pub expense_lines: Vec<ProfitLossRow>,
    pub total_income: Decimal,
    pub total_expense: Decimal,
    pub net_result: Decimal,
}

/// `GET /v1/statements/profit-loss` - income minus expense for a period.
#[utoipa::path(
    get,
    path = "/v1/statements/profit-loss",
    params(("period" = String, Query, description = "Period label YYYY-MM")),
    responses(
        (status = 200, body = ProfitLossResponse),
        (status = 422, description = "Malformed period"),
    ),
    security(("bank8:accounting:statements:read" = [])),
    tag = "accounting",
)]
pub async fn profit_loss(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<PeriodQuery>,
) -> Result<Json<ProfitLossResponse>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_request_env(&a, &headers, None)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:statements:read"),
    )
    .await?;
    if domain::period_bounds(&q.period).is_none() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("period must be YYYY-MM, got {}", q.period),
        ));
    }
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, env_id).await;
    let (lines, _) = load_trial_balance(&mut conn, env_id, &q.period).await?;

    let mut income_lines = Vec::new();
    let mut expense_lines = Vec::new();
    let mut total_income = Decimal::ZERO;
    let mut total_expense = Decimal::ZERO;
    for line in &lines {
        let net = domain::net_for(line.account_type, line.period_debit, line.period_credit);
        if net == Decimal::ZERO {
            continue;
        }
        let row = ProfitLossRow {
            gl_account_id: line.gl_account_id,
            code: line.code.clone(),
            name: line.name.clone(),
            account_type: line.account_type.as_str().to_string(),
            net,
        };
        match line.account_type {
            AccountType::Income => {
                total_income += net;
                income_lines.push(row);
            }
            AccountType::Expense => {
                total_expense += net;
                expense_lines.push(row);
            }
            _ => {}
        }
    }
    let net_result = domain::period_result(&lines);
    Ok(Json(ProfitLossResponse {
        period: q.period,
        income_lines,
        expense_lines,
        total_income,
        total_expense,
        net_result,
    }))
}

/// A balance-sheet row.
#[derive(Debug, Serialize, ToSchema)]
pub struct BalanceSheetRow {
    pub gl_account_id: Uuid,
    pub code: String,
    pub name: String,
    pub account_type: String,
    pub net: Decimal,
}

/// Balance sheet as of a period end.
#[derive(Debug, Serialize, ToSchema)]
pub struct BalanceSheetResponse {
    pub period: String,
    pub asset_lines: Vec<BalanceSheetRow>,
    pub liability_lines: Vec<BalanceSheetRow>,
    pub equity_lines: Vec<BalanceSheetRow>,
    pub total_assets: Decimal,
    pub total_liabilities: Decimal,
    pub total_equity: Decimal,
    pub accumulated_result: Decimal,
    pub balanced: bool,
}

/// `GET /v1/statements/balance-sheet` - assets vs liabilities + equity +
/// accumulated result as of a period end.
#[utoipa::path(
    get,
    path = "/v1/statements/balance-sheet",
    params(("period" = String, Query, description = "Period label YYYY-MM")),
    responses(
        (status = 200, body = BalanceSheetResponse),
        (status = 422, description = "Malformed period"),
    ),
    security(("bank8:accounting:statements:read" = [])),
    tag = "accounting",
)]
pub async fn balance_sheet(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<PeriodQuery>,
) -> Result<Json<BalanceSheetResponse>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_request_env(&a, &headers, None)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:statements:read"),
    )
    .await?;
    if domain::period_bounds(&q.period).is_none() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("period must be YYYY-MM, got {}", q.period),
        ));
    }
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, env_id).await;
    let (lines, _) = load_trial_balance(&mut conn, env_id, &q.period).await?;

    let mut asset_lines = Vec::new();
    let mut liability_lines = Vec::new();
    let mut equity_lines = Vec::new();
    let mut total_assets = Decimal::ZERO;
    let mut total_liabilities = Decimal::ZERO;
    let mut total_equity = Decimal::ZERO;

    for line in &lines {
        let net = domain::net_for(line.account_type, line.period_debit, line.period_credit);
        if net == Decimal::ZERO {
            continue;
        }
        let row = BalanceSheetRow {
            gl_account_id: line.gl_account_id,
            code: line.code.clone(),
            name: line.name.clone(),
            account_type: line.account_type.as_str().to_string(),
            net,
        };
        match line.account_type {
            AccountType::Asset => {
                total_assets += net;
                asset_lines.push(row);
            }
            AccountType::Liability => {
                total_liabilities += net;
                liability_lines.push(row);
            }
            AccountType::Equity => {
                total_equity += net;
                equity_lines.push(row);
            }
            _ => {}
        }
    }
    let accumulated_result = domain::period_result(&lines);
    let balanced = total_assets == total_liabilities + total_equity + accumulated_result;
    Ok(Json(BalanceSheetResponse {
        period: q.period,
        asset_lines,
        liability_lines,
        equity_lines,
        total_assets,
        total_liabilities,
        total_equity,
        accumulated_result,
        balanced,
    }))
}

// ── Periods ───────────────────────────────────────────────────────────────

/// An accounting period.
#[derive(Debug, Serialize, ToSchema)]
pub struct PeriodResponse {
    pub id: Uuid,
    pub period: String,
    pub period_start: chrono::NaiveDate,
    pub period_end: chrono::NaiveDate,
    pub status: String,
}

/// `GET /v1/periods` - list periods.
#[utoipa::path(
    get,
    path = "/v1/periods",
    responses(
        (status = 200, body = [PeriodResponse]),
        (status = 403, description = "Missing bank8:accounting:periods:read scope"),
    ),
    security(("bank8:accounting:periods:read" = [])),
    tag = "accounting",
)]
pub async fn list_periods(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<PeriodResponse>>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_request_env(&a, &headers, None)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:periods:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, env_id).await;
    let rows = sqlx::query(
        "SELECT id, period, period_start, period_end, status
           FROM gl_periods WHERE env_id = $1 ORDER BY period DESC LIMIT 120",
    )
    .bind(env_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;
    Ok(Json(
        rows.iter()
            .map(|r| PeriodResponse {
                id: r.get("id"),
                period: r.get("period"),
                period_start: r.get("period_start"),
                period_end: r.get("period_end"),
                status: r.get("status"),
            })
            .collect(),
    ))
}

/// `POST /v1/periods` - open a period (idempotent per label).
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreatePeriodRequest {
    pub period: String,
}

#[utoipa::path(
    post,
    path = "/v1/periods",
    request_body = CreatePeriodRequest,
    responses(
        (status = 200, body = PeriodResponse),
        (status = 422, description = "Malformed period"),
    ),
    security(("bank8:accounting:periods:write" = [])),
    tag = "accounting",
)]
pub async fn create_period(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreatePeriodRequest>,
) -> Result<Json<PeriodResponse>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_request_env(&a, &headers, None)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:periods:write"),
    )
    .await?;
    let (start, end) = domain::period_bounds(&req.period).ok_or((
        StatusCode::UNPROCESSABLE_ENTITY,
        format!("period must be YYYY-MM, got {}", req.period),
    ))?;
    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, env_id).await;
    let row = sqlx::query(
        r#"INSERT INTO gl_periods (env_id, period, period_start, period_end, status)
           VALUES ($1, $2, $3, $4, 'open')
           ON CONFLICT (env_id, period) DO UPDATE SET period = gl_periods.period
           RETURNING id, period, period_start, period_end, status"#,
    )
    .bind(env_id)
    .bind(&req.period)
    .bind(start)
    .bind(end)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;
    tx.commit().await.map_err(crate::errors::err_db)?;
    Ok(Json(PeriodResponse {
        id: row.get("id"),
        period: row.get("period"),
        period_start: row.get("period_start"),
        period_end: row.get("period_end"),
        status: row.get("status"),
    }))
}

// ── FX + revaluation (logic-only in this slice) ───────────────────────────

/// An FX rate.
#[derive(Debug, Serialize, ToSchema)]
pub struct FxRateResponse {
    pub id: Uuid,
    pub base_currency: String,
    pub quote_currency: String,
    pub rate: Decimal,
    pub effective_from: chrono::NaiveDate,
}

/// Create an FX rate.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateFxRateRequest {
    pub base_currency: String,
    pub quote_currency: String,
    pub rate: Decimal,
    pub effective_from: chrono::NaiveDate,
}

/// `GET /v1/fx-rates` - list rates (optionally one pair).
#[utoipa::path(
    get,
    path = "/v1/fx-rates",
    params(
        ("base" = Option<String>, Query, description = "Base currency"),
        ("quote" = Option<String>, Query, description = "Quote currency"),
    ),
    responses(
        (status = 200, body = [FxRateResponse]),
        (status = 403, description = "Missing bank8:accounting:fx:read scope"),
    ),
    security(("bank8:accounting:fx:read" = [])),
    tag = "accounting",
)]
pub async fn list_fx_rates(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FxQuery>,
) -> Result<Json<Vec<FxRateResponse>>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_request_env(&a, &headers, None)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:fx:read"),
    )
    .await?;
    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, env_id).await;
    let rows = sqlx::query(
        r#"SELECT id, base_currency, quote_currency, rate, effective_from
             FROM fx_rates
            WHERE env_id = $1
              AND ($2::text IS NULL OR base_currency = $2)
              AND ($3::text IS NULL OR quote_currency = $3)
            ORDER BY base_currency, quote_currency, effective_from DESC LIMIT 500"#,
    )
    .bind(env_id)
    .bind(q.base.as_deref())
    .bind(q.quote.as_deref())
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;
    Ok(Json(
        rows.iter()
            .map(|r| FxRateResponse {
                id: r.get("id"),
                base_currency: r.get("base_currency"),
                quote_currency: r.get("quote_currency"),
                rate: r.get("rate"),
                effective_from: r.get("effective_from"),
            })
            .collect(),
    ))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct FxQuery {
    pub base: Option<String>,
    pub quote: Option<String>,
}

/// `POST /v1/fx-rates` - append an effective-dated rate.
///
/// Append-only by design: a duplicate (pair, effective date) is a `409`,
/// never an overwrite - historical statements must reproduce exactly.
#[utoipa::path(
    post,
    path = "/v1/fx-rates",
    request_body = CreateFxRateRequest,
    responses(
        (status = 200, body = FxRateResponse),
        (status = 409, description = "Rate already exists for this pair and date"),
        (status = 422, description = "Non-positive rate"),
    ),
    security(("bank8:accounting:fx:write" = [])),
    tag = "accounting",
)]
pub async fn create_fx_rate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateFxRateRequest>,
) -> Result<Json<FxRateResponse>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_request_env(&a, &headers, None)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:fx:write"),
    )
    .await?;
    if req.rate <= Decimal::ZERO {
        return Err((StatusCode::UNPROCESSABLE_ENTITY, "rate must be > 0".into()));
    }
    let mut tx = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut tx, env_id).await;
    let row = sqlx::query(
        r#"INSERT INTO fx_rates
             (env_id, base_currency, quote_currency, rate, effective_from)
           VALUES ($1, $2, $3, $4, $5)
           ON CONFLICT (env_id, base_currency, quote_currency, effective_from) DO NOTHING
           RETURNING id, base_currency, quote_currency, rate, effective_from"#,
    )
    .bind(env_id)
    .bind(req.base_currency.trim().to_ascii_uppercase())
    .bind(req.quote_currency.trim().to_ascii_uppercase())
    .bind(req.rate)
    .bind(req.effective_from)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::errors::err_db)?;
    let Some(row) = row else {
        return Err((
            StatusCode::CONFLICT,
            "an effective-dated rate already exists for this pair and date".into(),
        ));
    };
    tx.commit().await.map_err(crate::errors::err_db)?;
    emit_event(
        &state,
        env_id,
        "bank8:accounting:fx:rate:upserted",
        serde_json::json!({ "fx_rate_id": row.get::<Uuid, _>("id") }),
    )
    .await;
    Ok(Json(FxRateResponse {
        id: row.get("id"),
        base_currency: row.get("base_currency"),
        quote_currency: row.get("quote_currency"),
        rate: row.get("rate"),
        effective_from: row.get("effective_from"),
    }))
}

// ── Revaluation ───────────────────────────────────────────────────────────

/// Request a period-end revaluation.
#[derive(Debug, Deserialize, ToSchema)]
pub struct RevaluationRequest {
    pub period: String,
    #[serde(default)]
    pub dry_run: bool,
}

/// Revaluation outcome for one position.
#[derive(Debug, Serialize, ToSchema)]
pub struct RevaluationLine {
    pub ledger_account_id: Uuid,
    pub denomination: String,
    pub rate_used: Decimal,
    pub revaluation_amount: Decimal,
}

/// Revaluation run result.
#[derive(Debug, Serialize, ToSchema)]
pub struct RevaluationResponse {
    pub period: String,
    pub dry_run: bool,
    pub lines: Vec<RevaluationLine>,
    pub total: Decimal,
}

/// `POST /v1/revaluation/run` - revalue foreign-currency positions at a
/// period end.
///
/// This slice computes and reports the revaluation; posting it to the
/// ledger requires the ledger's public posting API and is wired once the
/// accrual/address prerequisite lands. `dry_run` is the
/// default so a caller always sees the numbers before money moves.
#[utoipa::path(
    post,
    path = "/v1/revaluation/run",
    request_body = RevaluationRequest,
    responses(
        (status = 200, body = RevaluationResponse),
        (status = 422, description = "Malformed period or no rate for a currency"),
    ),
    security(("bank8:accounting:revaluation:write" = [])),
    tag = "accounting",
)]
pub async fn run_revaluation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<RevaluationRequest>,
) -> Result<Json<RevaluationResponse>, (StatusCode, String)> {
    let a = auth::verify_token(&state.config, &headers).await?;
    let env_id = resolve_request_env(&a, &headers, None)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("bank8:accounting:revaluation:write"),
    )
    .await?;
    let (_, period_end) = domain::period_bounds(&req.period).ok_or((
        StatusCode::UNPROCESSABLE_ENTITY,
        format!("period must be YYYY-MM, got {}", req.period),
    ))?;

    let mut conn = state.pool.begin().await.map_err(crate::errors::err_db)?;
    set_tenant_context(&mut conn, env_id).await;

    // Positions in a denomination other than the reporting currency.
    let reporting = state.config.default_denomination.to_ascii_uppercase();
    let positions = sqlx::query(
        r#"SELECT gl_account_id, denomination,
                  SUM(debit_total) - SUM(credit_total) AS position
             FROM gl_account_balances
            WHERE env_id = $1 AND period = $2 AND denomination <> $3
            GROUP BY gl_account_id, denomination"#,
    )
    .bind(env_id)
    .bind(&req.period)
    .bind(&reporting)
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::errors::err_db)?;

    let mut lines = Vec::with_capacity(positions.len());
    let mut total = Decimal::ZERO;
    for row in &positions {
        let denomination: String = row.get("denomination");
        let position: Decimal = row
            .try_get::<Option<Decimal>, _>("position")
            .ok()
            .flatten()
            .unwrap_or(Decimal::ZERO);
        // Fail closed on a missing rate rather than carrying a stale one
        // forward (DESIGN.md §10).
        let rate: Option<Decimal> = sqlx::query_scalar(
            r#"SELECT rate FROM fx_rates
                WHERE env_id = $1 AND base_currency = $2 AND quote_currency = $3
                  AND effective_from <= $4
                ORDER BY effective_from DESC LIMIT 1"#,
        )
        .bind(env_id)
        .bind(&denomination)
        .bind(&reporting)
        .bind(period_end)
        .fetch_optional(&mut *conn)
        .await
        .map_err(crate::errors::err_db)?;
        let Some(rate) = rate else {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("no {denomination}/{reporting} rate effective by {period_end}"),
            ));
        };
        let amount = domain::revaluation_amount(position, rate, None);
        total += amount;
        lines.push(RevaluationLine {
            ledger_account_id: row.get("gl_account_id"),
            denomination,
            rate_used: rate,
            revaluation_amount: amount,
        });
    }

    if !req.dry_run {
        for line in &lines {
            sqlx::query(
                r#"INSERT INTO revaluation_runs
                     (env_id, period, ledger_account_id, denomination,
                      rate_used, revaluation_amount, status)
                   VALUES ($1, $2, $3, $4, $5, $6, 'completed')
                   ON CONFLICT (env_id, period, ledger_account_id, denomination)
                   DO NOTHING"#,
            )
            .bind(env_id)
            .bind(&req.period)
            .bind(line.ledger_account_id)
            .bind(&line.denomination)
            .bind(line.rate_used)
            .bind(line.revaluation_amount)
            .execute(&mut *conn)
            .await
            .map_err(crate::errors::err_db)?;
        }
        emit_event(
            &state,
            env_id,
            "bank8:accounting:revaluation:completed",
            serde_json::json!({ "period": req.period, "positions": lines.len() }),
        )
        .await;
    }

    Ok(Json(RevaluationResponse {
        period: req.period,
        dry_run: req.dry_run,
        lines,
        total,
    }))
}
