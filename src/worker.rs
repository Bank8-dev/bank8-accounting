// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Accounting
// SPDX-License-Identifier: Apache-2.0

//! Accounting projection worker - the consumer that makes the declared
//! `project_journal_entry` trigger real (BUSINESS.md §5).
//!
//! `service-registration.json` declares a consumer on
//! `bank8:ledger:posting:created` (group `bank8:accounting:project`), but the
//! crate previously contained NO Bus consumer at all: a committed ledger
//! posting was accepted and then never projected, so the journal, the trial
//! balance and the statements stayed empty forever no matter how long a client
//! waited. This worker is the missing half of that contract.
//!
//! Shape (the WKR-MERGE embedded-worker precedent - risk/worker.rs):
//! an in-process SSE consumer on the `ledger` stream family, spawned from
//! `server::build_state`. For each `bank8:ledger:posting:created` event it:
//!
//!   1. reads the posting's instructions back from ledger's
//!      `GET /v1/postings/{id}/instructions` (the event carries only the ids -
//!      payload-completeness is NOT guaranteed for this stream);
//!   2. maps each instruction to a debit/credit GL account pair via
//!      `mapping_rules` (the same resolution the admin API exposes);
//!   3. inserts ONE journal entry (keyed on `ledger_posting_id`, so a
//!      redelivery is absorbed structurally by the unique constraint) plus its
//!      balanced lines and updates the per-account period totals.
//!
//! Idempotency is structural: `journal_entries (env_id, ledger_posting_id)` is
//! UNIQUE, so an at-least-once stream plus an idempotent consumer is
//! effectively-once.

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use rust_decimal::Decimal;
use sqlx::Row;
use uuid::Uuid;

use crate::handlers::{set_tenant_context, AppState};

/// Consumer group - matches `service-registration.json`'s declared group.
const CONSUMER_GROUP: &str = "bank8:accounting:project";

/// Reconnect delay when the Bus SSE connection drops.
const RECONNECT_DELAY: Duration = Duration::from_secs(2);

/// How often to re-scan for envs whose charts appeared after boot.
///
/// Kept short on purpose. A Valkey consumer group created with `XGROUP CREATE
/// ... $` starts at the stream TAIL, so an event published before the consumer
/// attaches is never delivered. A newly provisioned env gets its chart and
/// posts money within seconds, so a minute-long rescan window would miss the
/// very first - and in a test, the only - posting.
const ENV_RESCAN_INTERVAL: Duration = Duration::from_secs(5);

/// The `accounting-worker` M2M workload (`auth.m2m_scope_grants`):
/// `sentin8:bus:consume` + `bank8:ledger:journal:read`.
const WORKLOAD: &str = "accounting-worker";

struct WorkerState {
    state: AppState,
    bus: sentin8::bus::client::BusClient,
    family: String,
    /// The tenant env this consumer reads the `bus:{env}:{family}` stream of.
    env: Uuid,
}

/// Spawn the projection worker (called once from `server::build_state`).
///
/// Bus streams are PER ENV (`bus:{env_id}:{family}`), so a consumer must name
/// its env. Accounting serves an env only once it has a chart, so the set of
/// envs with at least one `gl_accounts` row IS the set worth consuming - a
/// posting in an env with no chart projects nowhere.
pub async fn spawn(state: &AppState) {
    // Cert-presenting Bus client (CERTFREE-4V): the `accounting-worker`
    // workload CERTIFICATE is the identity - no DCR, no token; the mint
    // retries while the fleet boots.
    let bus = loop {
        match sentin8::bus::client::BusClient::for_workload(
            &state.config.sentin8_bus_url,
            &state.config.sentin8_auth_issuer,
            WORKLOAD,
        )
        .await
        {
            Ok(c) => break c,
            Err(e) => {
                tracing::debug!(error = %e, "accounting projection worker: bus client certificate not ready yet");
                tokio::time::sleep(RECONNECT_DELAY).await;
            }
        }
    };

    // Refresh the env set on a timer. This MUST NOT block boot: `spawn` is
    // awaited from `build_state`, so a loop here would keep the router from
    // ever binding (the service ran with no listening socket at all). The
    // rescan therefore lives in its own task.
    let state_for_scan = state.clone();
    let bus_for_scan = bus.clone();
    tokio::spawn(async move {
        // Envs whose consumers are already running - spawning a second
        // consumer for the same (family, env) would just duplicate work.
        let mut attached: std::collections::HashSet<(String, Uuid)> =
            std::collections::HashSet::new();
        loop {
            let envs = discover_envs(&state_for_scan).await;
            for family in state_for_scan.config.consume_families.clone() {
                for env in envs.clone() {
                    if !attached.insert((family.clone(), env)) {
                        continue;
                    }
                    // Converge the derived balance totals for this env before
                    // its consumer starts. `gl_account_balances` is a
                    // projection of `journal_lines`, and the SSE consumer
                    // reads NEW messages only - so entries projected before
                    // balances were maintained would never be summarised, and
                    // the trial balance would stay empty for a book that is
                    // fully in the journal. This is idempotent (`SET`, not an
                    // increment) and cheap, so running it per attach is safe.
                    if let Err(e) = backfill_balances(&state_for_scan, env).await {
                        tracing::warn!(env = %env, error = %e,
                            "accounting projection worker: balance backfill failed");
                    }
                    let ws = Arc::new(WorkerState {
                        state: state_for_scan.clone(),
                        bus: bus_for_scan.clone(),
                        family: family.clone(),
                        env,
                    });
                    tokio::spawn(async move {
                        sse_consume_loop(ws).await;
                    });
                }
            }
            tokio::time::sleep(ENV_RESCAN_INTERVAL).await;
        }
    });
}

/// The envs this service projects for: every env that has a chart of
/// accounts, read through `accounting.projection_envs()`.
///
/// The function is SECURITY DEFINER because `gl_accounts` is FORCE-RLS: a
/// cross-tenant read under the service role sees nothing (the SYSTEM context
/// returns zero rows, a single-env context returns only that env), so the
/// consumer could never discover the streams it must attach to. The function
/// exposes ONLY env ids, which is all the routing needs.
async fn discover_envs(state: &AppState) -> Vec<Uuid> {
    match sqlx::query_scalar("SELECT env_id FROM accounting.projection_envs()")
        .fetch_all(&state.pool)
        .await
    {
        Ok(rows) => {
            tracing::info!(
                envs = rows.len(),
                "accounting projection worker: env scan found charts"
            );
            rows
        }
        Err(e) => {
            tracing::warn!(error = %e, "accounting projection worker: env scan failed");
            Vec::new()
        }
    }
}

/// SSE consume loop for one stream family - connect, process events, ack on
/// success, nack on failure (Bus tracks retries/DLQ), reconnect with backoff.
async fn sse_consume_loop(ws: Arc<WorkerState>) {
    let family = ws.family.clone();
    tracing::info!(
        stream_family = %family,
        consumer_group = CONSUMER_GROUP,
        env = %ws.env,
        "accounting projection worker: bus SSE consumer starting"
    );

    loop {
        let resp = match ws
            .bus
            .sse_consume_env(&family, CONSUMER_GROUP, Some(ws.env))
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "accounting projection worker: sse_consume failed; retrying in 2s");
                tokio::time::sleep(RECONNECT_DELAY).await;
                continue;
            }
        };
        tracing::info!(stream_family = %family, "accounting projection worker: bus SSE connected");

        let mut buffer = String::new();
        let mut stream = resp.bytes_stream();

        while let Some(chunk_result) = stream.next().await {
            let chunk = match chunk_result {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(error = %e, "accounting projection worker: SSE stream error");
                    break;
                }
            };
            buffer.push_str(&String::from_utf8_lossy(&chunk));

            // Process complete events (separated by \n\n).
            while let Some(pos) = buffer.find("\n\n") {
                let event_text = buffer[..pos].to_string();
                buffer.drain(..pos + 2);

                let mut data_line = String::new();
                for line in event_text.lines() {
                    if let Some(d) = line.strip_prefix("data:").map(|s| s.trim_start()) {
                        data_line = d.to_string();
                    }
                }
                if data_line.is_empty() {
                    continue;
                }

                let msg: serde_json::Value = match serde_json::from_str(&data_line) {
                    Ok(v) => v,
                    Err(_) => continue,
                };

                let message_id = msg["message_id"].as_str().unwrap_or("").to_string();
                let env_id = msg["env_id"].as_str().unwrap_or("").to_string();
                let event_type = msg["event_type"].as_str().unwrap_or("").to_string();
                let payload = msg["payload"].clone();

                match process_event(&ws.state, &env_id, &event_type, &payload).await {
                    Ok(()) => {
                        settle(ws.as_ref(), &family, &message_id, true).await;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, message_id = %message_id, "accounting projection worker: event failed; nacking for retry/DLQ");
                        // Nack (Bus tracks retries) then ack so the poison
                        // message does not block the group forever; the DLQ
                        // holds it.
                        settle(ws.as_ref(), &family, &message_id, false).await;
                        settle(ws.as_ref(), &family, &message_id, true).await;
                    }
                }
            }
        }

        tracing::info!(stream_family = %family, "accounting projection worker: bus SSE disconnected - reconnecting");
        tokio::time::sleep(RECONNECT_DELAY).await;
    }
}

/// Settle a delivered entry: ack (or nack) it on the stream it CAME FROM.
///
/// The SDK's `ack`/`nack` have no env-aware form at the pinned `sdk-v1.1.5`
/// tag, so they name the CALLER'S token env (the system env) while this worker
/// consumes a tenant stream. The bus then XACKs/updates a different key, the
/// tenant stream's entry stays pending forever, and the 60s XAUTOCLAIM sweep
/// redelivers it on every pass - the consumer looks connected and never
/// advances past its first message. Calling the documented endpoint directly
/// with `env_id` is what `ack_env` does in the SDK main line.
async fn settle(ws: &WorkerState, family: &str, message_id: &str, ack: bool) {
    let endpoint = if ack { "ack" } else { "nack" };
    let url = format!(
        "{}/v1/{endpoint}",
        ws.state.config.sentin8_bus_url.trim_end_matches('/')
    );
    let mut body = serde_json::json!({
        "stream_family": family,
        "consumer_group": CONSUMER_GROUP,
        "message_id": message_id,
        "env_id": ws.env,
    });
    if !ack {
        body["retry_after_secs"] = serde_json::Value::Null;
    }
    let Ok(cert) = sentin8::auth::m2m::ensure_workload_certificate(
        &ws.state.config.sentin8_auth_issuer,
        WORKLOAD,
        &sentin8::auth::m2m::platform_ca_path(),
    )
    .await
    else {
        return;
    };
    let mtls = sentin8::middleware::mtls::MtlsConfig::new(
        &cert.ca_cert_path,
        &cert.cert_path,
        &cert.key_path,
    );
    let Ok(client) = sentin8::middleware::mtls::build_mtls_client(&mtls) else {
        return;
    };
    if let Err(e) = client.post(&url).json(&body).send().await {
        tracing::debug!(error = %e, %endpoint, "accounting projection worker: settle failed");
    }
}

/// Process one event. Only `bank8:ledger:posting:created` projects; anything
/// else on the family is acknowledged without work (an unrecognised event on
/// the stream is not an error).
async fn process_event(
    state: &AppState,
    env_id: &str,
    event_type: &str,
    payload: &serde_json::Value,
) -> Result<(), String> {
    if event_type != "bank8:ledger:posting:created" {
        return Ok(());
    }
    let env_uuid = Uuid::parse_str(env_id).map_err(|_| format!("unparsable env_id: {env_id}"))?;

    let posting_id = payload["posting_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| "posting_id missing from event payload".to_string())?;
    let batch_id = payload["batch_id"].as_str().map(String::from);

    // The producer stamps its own tenant host on the event. The consumer
    // cannot derive it (`bank8-ledger.{env-slug}.{org-domain}` depends on the
    // env's org, and the platform `ops.sys` host resolves to the SYSTEM env),
    // so a guessed host would read a different tenant's ledger and report the
    // posting as missing.
    //
    // Events produced BEFORE the stamp existed carry no host. They cannot be
    // projected correctly (the only guess available is the platform host,
    // which is the wrong tenant), so skip them and let the group advance
    // instead of retrying them forever - a poison message that never settles
    // blocks every later event behind it.
    let Some(ledger_host) = payload["ledger_host"]
        .as_str()
        .filter(|h| !h.is_empty())
        .map(String::from)
    else {
        tracing::debug!(
            posting_id = %posting_id,
            "accounting projection worker: event predates the ledger_host stamp - skipped"
        );
        return Ok(());
    };

    // Read the posting back from ledger: the event carries only the ids, and
    // the GL projection needs the full instructions.
    let instructions =
        fetch_posting_instructions(state, env_uuid, posting_id, &ledger_host).await?;
    tracing::info!(
        posting_id = %posting_id,
        instructions = instructions.len(),
        "accounting projection worker: instructions fetched"
    );
    if instructions.is_empty() {
        tracing::debug!(posting_id = %posting_id, "accounting projection worker: posting has no instructions");
        return Ok(());
    }

    project_posting(
        state,
        env_uuid,
        posting_id,
        batch_id.as_deref(),
        &instructions,
    )
    .await
}

/// One ledger instruction, read back from the ledger API.
struct PostingInstruction {
    instruction_type: String,
    amount: Decimal,
    denomination: String,
}

/// Fetch a posting's instructions from ledger's read API.
///
/// The `accounting-worker` certificate holds `bank8:ledger:postings:read`, so
/// the ledger accepts the call.
///
/// The HOST must be the TENANT's ledger host
/// (`bank8-ledger.{env-slug}.{org-domain}`), never the platform-wide
/// `bank8-ledger.ops.sys...`. The ops host resolves to the SYSTEM env, so a
/// lookup there finds no posting - it answers for a different tenant than the
/// event's, which reads as "posting not found" for money that plainly exists.
async fn fetch_posting_instructions(
    state: &AppState,
    env_id: Uuid,
    posting_id: Uuid,
    tenant_host: &str,
) -> Result<Vec<PostingInstruction>, String> {
    let url = format!(
        "https://{}/v1/postings/{}/instructions",
        tenant_host, posting_id
    );

    // Cert-presenting client: same workload identity as the Bus lane.
    let http = sentin8::auth::m2m::ensure_workload_certificate(
        &state.config.sentin8_auth_issuer,
        WORKLOAD,
        &sentin8::auth::m2m::platform_ca_path(),
    )
    .await
    .map_err(|e| format!("accounting-worker certificate: {e}"))?;
    let mtls = sentin8::middleware::mtls::MtlsConfig::new(
        &http.ca_cert_path,
        &http.cert_path,
        &http.key_path,
    );
    let client = sentin8::middleware::mtls::build_mtls_client(&mtls)
        .map_err(|e| format!("accounting-worker transport: {e}"))?;

    let resp = client
        .get(&url)
        .header("x-sentin8-env-id", env_id.to_string())
        .query(&[("env_id", env_id.to_string())])
        .send()
        .await
        .map_err(|e| format!("ledger instructions fetch failed: {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("ledger read body: {e}"))?;
    if !status.is_success() {
        return Err(format!(
            "ledger instructions fetch returned {status}: {text}"
        ));
    }
    let body: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("ledger instructions json: {e}"))?;
    let rows = body
        .as_array()
        .ok_or_else(|| "ledger instructions response is not an array".to_string())?;

    Ok(rows
        .iter()
        .filter_map(|r| {
            Some(PostingInstruction {
                instruction_type: r.get("instruction_type")?.as_str()?.to_string(),
                amount: Decimal::from_str_exact(r.get("amount")?.as_str()?).ok()?,
                denomination: r.get("denomination")?.as_str()?.to_string(),
            })
        })
        .collect())
}

/// Project one posting: ONE journal entry (structurally idempotent), one
/// debit line and one credit line per instruction, then the per-account
/// period totals that feed the trial balance.
async fn project_posting(
    state: &AppState,
    env_id: Uuid,
    posting_id: Uuid,
    batch_id: Option<&str>,
    instructions: &[PostingInstruction],
) -> Result<(), String> {
    let mut tx = state
        .pool
        .begin()
        .await
        .map_err(|e| format!("begin: {e}"))?;
    set_tenant_context(&mut tx, env_id).await;

    let today = chrono::Utc::now().date_naive();
    let period = today.format("%Y-%m").to_string();

    // Structural idempotency: the (env_id, ledger_posting_id) unique
    // constraint absorbs a redelivery. No read-then-insert race.
    let inserted = sqlx::query(
        r#"INSERT INTO journal_entries
               (env_id, ledger_posting_id, ledger_batch_id, period,
                value_date, booking_date, source, status)
           VALUES ($1, $2, $3, $4, $5, $5, 'ledger', 'posted')
           ON CONFLICT (env_id, ledger_posting_id) DO NOTHING
           RETURNING id"#,
    )
    .bind(env_id)
    .bind(posting_id)
    .bind(batch_id)
    .bind(&period)
    .bind(today)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| format!("journal entry insert: {e}"))?;

    let Some(entry_row) = inserted else {
        // Already projected: the LINES exist, so only the derived totals may
        // be missing (entries projected before balances were maintained).
        // Recompute them here too, which heals an older book on replay
        // without ever adding a second journal entry.
        let existing: Option<(Uuid, String)> = sqlx::query_as(
            "SELECT id, period FROM journal_entries
              WHERE env_id = $1 AND ledger_posting_id = $2",
        )
        .bind(env_id)
        .bind(posting_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| format!("journal entry lookup: {e}"))?;
        if let Some((entry_id, period)) = existing {
            let denominations: Vec<String> = sqlx::query_scalar(
                "SELECT DISTINCT denomination FROM journal_lines
                  WHERE env_id = $1 AND entry_id = $2",
            )
            .bind(env_id)
            .bind(entry_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| format!("journal line denominations: {e}"))?;
            for denomination in denominations {
                recompute_balance(&mut tx, env_id, &period, &denomination).await?;
            }
            tx.commit().await.map_err(|e| format!("commit: {e}"))?;
            tracing::debug!(posting_id = %posting_id, "accounting projection worker: posting already projected - balances refreshed");
        }
        return Ok(());
    };
    let entry_id: Uuid = entry_row.get("id");

    for instr in instructions {
        // Resolve the instruction to a debit/credit GL account pair. No rule
        // means the entry cannot be classified - the row still lands (with
        // status 'unmapped' by the caller's bookkeeping) but the LINES need
        // accounts, so record the gap and keep the stream moving rather than
        // nacking forever on an operator-configurable problem.
        let rule = resolve_mapping(&mut tx, env_id, &instr.instruction_type).await?;
        let (debit_gl, credit_gl) = match rule {
            Some((d, c)) => (d, c),
            None => {
                tracing::warn!(
                    instruction_type = %instr.instruction_type,
                    "accounting projection worker: no mapping rule - entry left unmapped"
                );
                let _ = sqlx::query("UPDATE journal_entries SET status = 'unmapped' WHERE id = $1")
                    .bind(entry_id)
                    .execute(&mut *tx)
                    .await;
                continue;
            }
        };

        sqlx::query(
            r#"INSERT INTO journal_lines
                   (env_id, entry_id, gl_account_id, debit, credit, denomination)
               VALUES ($1, $2, $3, $4, 0, $5)"#,
        )
        .bind(env_id)
        .bind(entry_id)
        .bind(debit_gl)
        .bind(instr.amount)
        .bind(&instr.denomination)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("journal debit line insert: {e}"))?;

        sqlx::query(
            r#"INSERT INTO journal_lines
                   (env_id, entry_id, gl_account_id, debit, credit, denomination)
               VALUES ($1, $2, $3, 0, $4, $5)"#,
        )
        .bind(env_id)
        .bind(entry_id)
        .bind(credit_gl)
        .bind(instr.amount)
        .bind(&instr.denomination)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("journal credit line insert: {e}"))?;

        // Maintain the per-account period totals the trial balance reads.
        //
        // The trial balance aggregates `gl_account_balances`, and NOTHING
        // maintained that table: the projection wrote journal lines and
        // stopped, so a perfectly projected book still answered an empty (or
        // 409 imbalanced) trial balance forever.
        recompute_balance(&mut tx, env_id, &period, &instr.denomination).await?;
    }

    tx.commit().await.map_err(|e| format!("commit: {e}"))?;
    tracing::info!(
        posting_id = %posting_id,
        entry_id = %entry_id,
        lines = instructions.len(),
        "accounting projection worker: posting projected to journal"
    );
    Ok(())
}

/// Converge `gl_account_balances` for one env from the journal.
///
/// `gl_account_balances` is DERIVED: every row must equal the sum of the
/// journal lines it summarises, and nothing else may write it. The SSE
/// consumer sees NEW messages only, so a book projected before the totals
/// were maintained has journal lines with no balances - and the trial balance
/// reads balances, not lines, so it answered "empty" for a complete journal.
/// This runs once per env at attach time and is idempotent (`SET`, never an
/// increment), so it both heals an old book and cannot double-count.
async fn backfill_balances(state: &AppState, env_id: Uuid) -> Result<(), String> {
    let mut tx = state
        .pool
        .begin()
        .await
        .map_err(|e| format!("begin: {e}"))?;
    set_tenant_context(&mut tx, env_id).await;
    // One recompute per (period, denomination) present in this env's journal.
    let keys: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT e.period, l.denomination
           FROM journal_lines l
           JOIN journal_entries e ON e.id = l.entry_id
          WHERE l.env_id = $1",
    )
    .bind(env_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| format!("balance backfill key scan: {e}"))?;
    for (period, denomination) in &keys {
        recompute_balance(&mut tx, env_id, period, denomination).await?;
    }
    tx.commit().await.map_err(|e| format!("commit: {e}"))?;
    if !keys.is_empty() {
        tracing::info!(
            env = %env_id,
            buckets = keys.len(),
            "accounting projection worker: balances converged from the journal"
        );
    }
    Ok(())
}

/// Recompute one period's per-account totals for one denomination.
///
/// The trial balance reads `gl_account_balances`, which is a DERIVED table:
/// it must always equal the sum of the journal lines it summarises. This
/// recomputes from `journal_lines` and writes the result with `SET`, not with
/// an increment, so the projection is convergent - replaying a posting
/// refreshes the totals instead of adding them a second time.
/// Test-facing entry point for the derived-balance recompute.
///
/// `gl_account_balances` is the table the trial balance reads, and it is a
/// DERIVED projection of `journal_lines`. Its correctness is a property of
/// the whole service, not of one private call site, so the invariant is
/// asserted directly against this function in `tests/db_invariants.rs`
/// (including that a second pass does not double the totals).
///
/// Reachable only from the test suite (via the lib crate); the bin target
/// therefore sees it as unused, so the allow is scoped to this one item.
#[allow(dead_code)]
pub async fn recompute_balance_for_test(
    conn: &mut sqlx::PgConnection,
    env_id: Uuid,
    period: &str,
    denomination: &str,
) -> Result<(), String> {
    recompute_balance(conn, env_id, period, denomination).await
}

async fn recompute_balance(
    tx: &mut sqlx::PgConnection,
    env_id: Uuid,
    period: &str,
    denomination: &str,
) -> Result<(), String> {
    sqlx::query(
        r#"INSERT INTO gl_account_balances
               (env_id, gl_account_id, period, denomination,
                debit_total, credit_total)
           SELECT $1, l.gl_account_id, $2, $3,
                  COALESCE(SUM(l.debit), 0),
                  COALESCE(SUM(l.credit), 0)
             FROM journal_lines l
             JOIN journal_entries e ON e.id = l.entry_id
            WHERE l.env_id = $1
              AND e.period = $2
              AND l.denomination = $3
            GROUP BY l.gl_account_id
           ON CONFLICT (env_id, period, gl_account_id, denomination)
           DO UPDATE
              SET debit_total  = EXCLUDED.debit_total,
                  credit_total = EXCLUDED.credit_total"#,
    )
    .bind(env_id)
    .bind(period)
    .bind(denomination)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("gl balance recompute: {e}"))?;
    Ok(())
}

/// Resolve an instruction_type to a (debit, credit) GL account pair.
///
/// Uses the SAME `mapping_rules` table the admin API resolves through, so the
/// operator's configuration is the only source of truth for where money
/// books. The ledger posting event does not name a product, so the lookup is
/// by instruction type across products, highest priority first - the same
/// order the admin `resolve` endpoint applies.
async fn resolve_mapping(
    tx: &mut sqlx::PgConnection,
    env_id: Uuid,
    instruction_type: &str,
) -> Result<Option<(Uuid, Uuid)>, String> {
    let normalised = crate::domain::normalise_instruction_type(instruction_type);
    let row = sqlx::query(
        r#"SELECT debit_gl_account_id, credit_gl_account_id
             FROM mapping_rules
            WHERE env_id = $1 AND instruction_type = $2
            ORDER BY priority DESC LIMIT 1"#,
    )
    .bind(env_id)
    .bind(&normalised)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| format!("mapping rule lookup: {e}"))?;
    Ok(row.map(|r| (r.get("debit_gl_account_id"), r.get("credit_gl_account_id"))))
}
