// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Accounting
// SPDX-License-Identifier: Apache-2.0

//! Accounting configuration.
//!
//! URLs only - no tokens. The journal is projected from the ledger's
//! public journal read API and posting events, and events leave through
//! the local outbox → shell relay (accounting DESIGN.md §5). The only
//! outbound identity is the projection worker's certificate-presenting
//! Bus client (CERTFREE-4V - single identity plane, principles §4.1): a
//! failed certificate mint fails the consume closed; there is no
//! static-token fallback.

use std::env;

use sentin8::auth::client::{Client as AuthClient, ClientOptions};

/// Accounting configuration.
#[derive(Clone)]
pub struct AccountingConfig {
    pub port: u16,
    pub database_url: String,
    pub sentin8_auth_issuer: String,
    pub sentin8_auth_jwks_url: String,
    /// Ledger service base URL - the only source of postings to project.
    pub sentin8_ledger_url: String,
    /// Bus base URL for the projection worker's SSE consume.
    pub sentin8_bus_url: String,
    /// Bus stream families the projection worker consumes (`ledger`).
    pub consume_families: Vec<String>,
    /// Default presentation currency for statements that do not filter.
    pub default_denomination: String,
    /// Retained-earnings GL account code rolled at period close.
    pub retained_earnings_code: String,
    /// Shared Auth client - constructed once so the discovery and JWKS
    /// caches are reused across every request.
    pub sentin8_auth_client: AuthClient,
}

impl AccountingConfig {
    pub fn from_env() -> Self {
        let cfg = sentin8::config::Sentin8Config::from_env();
        Self {
            port: env::var("BANK8_ACCOUNTING_PORT")
                .expect("BANK8_ACCOUNTING_PORT must be set by captain")
                .parse()
                .expect("BANK8_ACCOUNTING_PORT must be a valid u16"),
            database_url: env::var("BANK8_ACCOUNTING_DATABASE_URL").unwrap_or_else(|_| {
                env::var("DATABASE_URL").unwrap_or_else(|_| {
                    sentin8::config::Sentin8Config::default_database_url().to_string()
                })
            }),
            sentin8_auth_issuer: env::var("SENTIN8_AUTH_ISSUER")
                .unwrap_or_else(|_| cfg.sentin8_auth_issuer()),
            sentin8_auth_jwks_url: env::var("SENTIN8_AUTH_JWKS_URL")
                .unwrap_or_else(|_| cfg.sentin8_auth_jwks_url()),
            // Derive the fully-qualified ledger host from the platform
            // domain, the way Payments does (`cfg.platform_domain`). A bare
            // `https://bank8-ledger` is not resolvable: every posting fails
            // with "error sending request for url", which surfaces as a 502
            // and reads like ledger being down.
            sentin8_ledger_url: env::var("SENTIN8_LEDGER_URL").unwrap_or_else(
                |_| format!("https://{}", cfg.platform_domain("bank8:ledger")),
            ),
            sentin8_bus_url: env::var("SENTIN8_BUS_URL")
                .unwrap_or_else(|_| cfg.sentin8_bus_url()),
            consume_families: env::var("BANK8_ACCOUNTING_CONSUME_FAMILIES")
                .map(|s| {
                    s.split(',')
                        .map(|f| f.trim().to_string())
                        .filter(|f| !f.is_empty())
                        .collect()
                })
                .unwrap_or_else(|_| vec!["ledger".into()]),
            default_denomination: env::var("BANK8_ACCOUNTING_DEFAULT_DENOMINATION")
                .unwrap_or_else(|_| "CAD".into()),
            retained_earnings_code: env::var("BANK8_ACCOUNTING_RETAINED_EARNINGS_CODE")
                .unwrap_or_else(|_| "3100".into()),
            sentin8_auth_client: AuthClient::new(ClientOptions {
                base_url: env::var("SENTIN8_AUTH_ISSUER")
                    .unwrap_or_else(|_| cfg.sentin8_auth_issuer()),
                ..Default::default()
            }),
        }
    }
}
