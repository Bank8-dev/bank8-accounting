// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Accounting
// SPDX-License-Identifier: Apache-2.0

//! Service self-registration data for Bank8:Accounting.
//! Output via `--print-registration` flag. See
//! `sentin8/design/sentin8-service-self-registration-design.md`.

use sentin8::registration::{
    AdminScope, AdminUi, AdminUiPage, AuditFinding, ErrorCode, M2mGrant, PgRole, PolicySetDecl,
    Registration, RelationDecl, ServiceActionEntry, SqlMigration,
};

const PG_ROLES: &[PgRole] = &[PgRole {
    scope: "bank8:accounting:read,bank8:accounting:write",
    role: "bank8_accounting_service",
    bypass_rls: false,
    // Grants live in the bank8 vertical database only (DBX §6.6
    // database-per-vertical, schema-per-service).
    database: "bank8",
    // Accounting owns all its reads - ledger data arrives through the
    // ledger's PUBLIC journal read API and posting events, never
    // cross-schema grants (accounting DESIGN.md §8).
    cross_schema_grants: &[],
}];

/// Workload scope grants (self-registration design §3.11). One entry per
/// workload this service presents a certificate for.
const M2M_GRANTS: &[M2mGrant] = &[
    M2mGrant {
        workload: "bank8:accounting",
        scopes: &[
            "sentin8:bus:produce",
            "sentin8:bus:consume",
            "sentin8:stat:measure",
        ],
    },
    M2mGrant {
        workload: "bank8:accounting-policy",
        scopes: &["sentin8:bus:consume", "sentin8:stat:measure"],
    },
    M2mGrant {
        workload: "accounting",
        scopes: &[
            "sentin8:bus:produce",
            "sentin8:bus:consume",
            "sentin8:stat:measure",
        ],
    },
    M2mGrant {
        workload: "accounting-audit",
        scopes: &["sentin8:sys:audit:write"],
    },
    // The projection worker: SSE consume on the ledger family, and the
    // ledger public journal read it backfills from.
    M2mGrant {
        workload: "accounting-worker",
        // `bank8:ledger:postings:read` is what the projection worker needs to
        // read a posting's instructions back from ledger
        // (`GET /v1/postings/{id}/instructions`) before mapping it to GL
        // accounts. Without it the read is refused by policy and every event
        // nacks forever, so the journal never fills.
        scopes: &[
            "sentin8:bus:consume",
            "bank8:ledger:journal:read",
            "bank8:ledger:postings:read",
        ],
    },

    // (design/sentin8-vertical-data-plane-contract.md §VDC.7): the embedded
    // `sentin8-tls` DomainResolver resolves a hostname on a cache miss via Sys
    // `GET /v1/resolve/hostname`, which is Shield-gated on
    // `sentin8:sys:instances:read`. Without this grant the workload presents a
    // valid certificate, sys answers 401, and EVERY non-health route on the
    // service returns 421 Misdirected Request - so the service looks
    // "unreachable" while `/v1/health` still answers 200.
    M2mGrant {
        workload: "bank8-accounting-tls",
        scopes: &["sentin8:sys:instances:read"],
    },
];

const ADMIN_SCOPES: &[AdminScope] = &[
    AdminScope::Typed {
        role: "bank8:accounting:admin",
        scope: "bank8:accounting:gl:read",
    },
    AdminScope::Typed {
        role: "bank8:accounting:admin",
        scope: "bank8:accounting:gl:write",
    },
    AdminScope::Typed {
        role: "bank8:accounting:admin",
        scope: "bank8:accounting:mapping:read",
    },
    AdminScope::Typed {
        role: "bank8:accounting:admin",
        scope: "bank8:accounting:mapping:write",
    },
    AdminScope::Typed {
        role: "bank8:accounting:admin",
        scope: "bank8:accounting:journal:read",
    },
    AdminScope::Typed {
        role: "bank8:accounting:admin",
        scope: "bank8:accounting:statements:read",
    },
    AdminScope::Typed {
        role: "bank8:accounting:admin",
        scope: "bank8:accounting:periods:read",
    },
    AdminScope::Typed {
        role: "bank8:accounting:admin",
        scope: "bank8:accounting:periods:write",
    },
    AdminScope::Typed {
        role: "bank8:accounting:admin",
        scope: "bank8:accounting:fx:read",
    },
    AdminScope::Typed {
        role: "bank8:accounting:admin",
        scope: "bank8:accounting:fx:write",
    },
    AdminScope::Typed {
        role: "bank8:accounting:admin",
        scope: "bank8:accounting:revaluation:read",
    },
    AdminScope::Typed {
        role: "bank8:accounting:admin",
        scope: "bank8:accounting:revaluation:write",
    },
    // Policy-admin surface (policy design §3.6).
    AdminScope::Typed {
        role: "bank8:accounting:admin",
        scope: "bank8:accounting:policy:read",
    },
    AdminScope::Typed {
        role: "bank8:accounting:admin",
        scope: "bank8:accounting:policy:write",
    },
];

const ERROR_CODES: &[ErrorCode] = &[
    ErrorCode {
        enum_name: "AccountingValidationFailed",
        error_code: "accounting_validation_failed",
        status_code: 422,
    },
    ErrorCode {
        enum_name: "AccountingBookImbalanced",
        error_code: "accounting_book_imbalanced",
        status_code: 409,
    },
    ErrorCode {
        enum_name: "AccountingNotFound",
        error_code: "accounting_not_found",
        status_code: 404,
    },
];

const ADMIN_UI_PAGES: &[AdminUiPage] = &[
    AdminUiPage {
        route: "overview",
        label: "Overview",
        ui_endpoint: "/v1/admin/ui/overview",
        data_endpoint: "/v1/admin/overview",
        icon: "0xe1b1",
    },
    AdminUiPage {
        route: "coa",
        label: "Chart of Accounts",
        ui_endpoint: "/v1/admin/ui/coa",
        data_endpoint: "/v1/gl-accounts",
        icon: "0xe8ef",
    },
    AdminUiPage {
        route: "mapping",
        label: "Activity Mapping",
        ui_endpoint: "/v1/admin/ui/mapping",
        data_endpoint: "/v1/mapping-rules",
        icon: "0xe8c8",
    },
    AdminUiPage {
        route: "journal",
        label: "Journal",
        ui_endpoint: "/v1/admin/ui/journal",
        data_endpoint: "/v1/journal-entries",
        icon: "0xe85d",
    },
    AdminUiPage {
        route: "trial-balance",
        label: "Trial Balance",
        ui_endpoint: "/v1/admin/ui/trial-balance",
        data_endpoint: "/v1/trial-balance",
        icon: "0xe0e5",
    },
    AdminUiPage {
        route: "statements",
        label: "Statements",
        ui_endpoint: "/v1/admin/ui/statements",
        data_endpoint: "/v1/statements/profit-loss",
        icon: "0xe8a5",
    },
    AdminUiPage {
        route: "periods",
        label: "Periods",
        ui_endpoint: "/v1/admin/ui/periods",
        data_endpoint: "/v1/periods",
        icon: "0xe8df",
    },
    AdminUiPage {
        route: "fx",
        label: "FX Catalogue",
        ui_endpoint: "/v1/admin/ui/fx",
        data_endpoint: "/v1/fx-rates",
        icon: "0xe263",
    },
    AdminUiPage {
        route: "revaluation",
        label: "Revaluation",
        ui_endpoint: "/v1/admin/ui/revaluation",
        data_endpoint: "/v1/revaluation/runs",
        icon: "0xe430",
    },
    // Policy Studio pages (design §3.7) - shared constructors.
    AdminUiPage {
        route: "policy-sets",
        label: "Policy Sets",
        ui_endpoint: "/v1/admin/ui/policy-sets",
        data_endpoint: "/v1/admin/policy-sets",
        icon: "0xe8b8",
    },
    AdminUiPage {
        route: "policy-decisions",
        label: "Policy Decisions",
        ui_endpoint: "/v1/admin/ui/policy-decisions",
        data_endpoint: "/v1/admin/policy-decisions",
        icon: "0xf070",
    },
    AdminUiPage {
        route: "relations",
        label: "Relations",
        ui_endpoint: "/v1/admin/ui/relations",
        data_endpoint: "/v1/admin/relations",
        icon: "0xe572",
    },
    AdminUiPage {
        route: "attributes",
        label: "Attributes",
        ui_endpoint: "/v1/admin/ui/attributes",
        data_endpoint: "/v1/admin/attributes",
        icon: "0xe8d3",
    },
];

/// Default declarative policy set: action-granular scope permits over the
/// LIVE effective scope set - the exact mirror of the gates this service's
/// handlers evaluate in step 5. Step 5 is the only gate.
pub const SCOPE_MIRROR_POLICIES: &str = "\
permit(principal, action == Action::\"bank8:accounting:gl:read\", resource) when { principal.scopes.contains(\"bank8:accounting:gl:read\") };\n\
permit(principal, action == Action::\"bank8:accounting:gl:read\", resource) when { principal.scopes.contains(\"bank8:accounting:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:gl:read\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:gl:write\", resource) when { principal.scopes.contains(\"bank8:accounting:gl:write\") };\n\
permit(principal, action == Action::\"bank8:accounting:gl:write\", resource) when { principal.scopes.contains(\"bank8:accounting:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:gl:write\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:mapping:read\", resource) when { principal.scopes.contains(\"bank8:accounting:mapping:read\") };\n\
permit(principal, action == Action::\"bank8:accounting:mapping:read\", resource) when { principal.scopes.contains(\"bank8:accounting:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:mapping:write\", resource) when { principal.scopes.contains(\"bank8:accounting:mapping:write\") };\n\
permit(principal, action == Action::\"bank8:accounting:mapping:write\", resource) when { principal.scopes.contains(\"bank8:accounting:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:journal:read\", resource) when { principal.scopes.contains(\"bank8:accounting:journal:read\") };\n\
permit(principal, action == Action::\"bank8:accounting:journal:read\", resource) when { principal.scopes.contains(\"bank8:accounting:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:journal:read\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:statements:read\", resource) when { principal.scopes.contains(\"bank8:accounting:statements:read\") };\n\
permit(principal, action == Action::\"bank8:accounting:statements:read\", resource) when { principal.scopes.contains(\"bank8:accounting:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:statements:read\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:periods:read\", resource) when { principal.scopes.contains(\"bank8:accounting:periods:read\") };\n\
permit(principal, action == Action::\"bank8:accounting:periods:read\", resource) when { principal.scopes.contains(\"bank8:accounting:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:periods:write\", resource) when { principal.scopes.contains(\"bank8:accounting:periods:write\") };\n\
permit(principal, action == Action::\"bank8:accounting:periods:write\", resource) when { principal.scopes.contains(\"bank8:accounting:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:fx:read\", resource) when { principal.scopes.contains(\"bank8:accounting:fx:read\") };\n\
permit(principal, action == Action::\"bank8:accounting:fx:read\", resource) when { principal.scopes.contains(\"bank8:accounting:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:fx:write\", resource) when { principal.scopes.contains(\"bank8:accounting:fx:write\") };\n\
permit(principal, action == Action::\"bank8:accounting:fx:write\", resource) when { principal.scopes.contains(\"bank8:accounting:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:revaluation:read\", resource) when { principal.scopes.contains(\"bank8:accounting:revaluation:read\") };\n\
permit(principal, action == Action::\"bank8:accounting:revaluation:read\", resource) when { principal.scopes.contains(\"bank8:accounting:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:revaluation:write\", resource) when { principal.scopes.contains(\"bank8:accounting:revaluation:write\") };\n\
permit(principal, action == Action::\"bank8:accounting:revaluation:write\", resource) when { principal.scopes.contains(\"bank8:accounting:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:admin\", resource) when { principal.scopes.contains(\"bank8:accounting:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:admin\", resource) when { principal.scopes.contains(\"sentin8:sys:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:admin\", resource) when { principal.scopes.contains(\"sentin8:sys:org:admin\") };\n\
permit(principal, action == Action::\"bank8:accounting:admin\", resource) when { principal.scopes.contains(\"sentin8:sys:env:admin\") };\n\
";

const POLICIES: &[PolicySetDecl] = &[PolicySetDecl {
    policy_set_name: "scope-mirror",
    description: "Action-granular scope permits for bank8:accounting over the LIVE effective scope set (design §3.1d). Step 5 is the only gate.",
    policies: SCOPE_MIRROR_POLICIES,
    schema: None,
    mode: "enforced",
    default_enabled: true,
}];

/// Default ReBAC relation tuples - none declared by this service today.
const RELATIONS: &[RelationDecl] = &[];

const SQL_1_INIT: &str = include_str!("../sql/init.sql");

const AUDIT_FINDINGS: &[AuditFinding] = &[AuditFinding {
    finding: "Journal projection writes a plausible entry when a mapping is missing",
    recommendation: "An unresolved mapping must park the entry as `unmapped` and emit `gl:imbalance` (accounting DESIGN.md §8 rule 6): a visible gap is auditable, a guessed side is not.",
}];

const SERVICE_ACTIONS: &[ServiceActionEntry] = &[ServiceActionEntry {
    action: "accounting_trial_balance",
    service_type: "bank8:accounting",
    platform_domain_key: "bank8:accounting",
    method: "GET",
    endpoint: "/v1/trial-balance",
    scope: "bank8:accounting:statements:read",
}];

/// Print the registration JSON to stdout.
pub fn print(section: Option<String>) -> anyhow::Result<()> {
    // The utoipa dump lives OUTSIDE this file (OPENAPI_DUMP static in
    // main.rs/lib.rs): test harnesses embedding this file via #[path] carry
    // neither the static nor the openapi module and never print a spec.
    #[cfg(not(test))]
    let dump: fn() -> serde_json::Value = crate::OPENAPI_DUMP;
    #[cfg(test)]
    let dump: fn() -> serde_json::Value = || serde_json::Value::Null;

    let reg = Registration {
        service_type: "bank8:accounting",
        subdomain: "bank8-accounting",
        health_path: "/v1/health",
        exposure: "internal",
        admin_scopes: ADMIN_SCOPES,
        error_codes: ERROR_CODES,
        consent_providers: &[],
        consent_flows: &[],
        policies: POLICIES,
        relations: RELATIONS,
        event_triggers: &[],
        schedules: &[],
        admin_ui: Some(AdminUi {
            label: "Accounting",
            icon: "0xe0e5",
            service_flag: "accounting",
            pages: ADMIN_UI_PAGES,
        }),
        sql_migrations: vec![SqlMigration {
            version: 1,
            name: "init",
            sql: SQL_1_INIT,
        }],
        audit_findings: Some(AUDIT_FINDINGS),
        service_actions: Some(SERVICE_ACTIONS),
        m2m_grants: Some(M2M_GRANTS),
        pg_roles: PG_ROLES,
        openapi_url: "/openapi.json",
        openapi: dump,
    };
    sentin8::registration::print_registration(section, &reg, dump)
}
