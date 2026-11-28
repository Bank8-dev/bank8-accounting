// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Accounting
// SPDX-License-Identifier: Apache-2.0

//! Sentin8:Policy wiring for Bank8:Accounting.
//!
//! The policy contract itself lives in `bank8-policy-harness` so it is written
//! and fixed once rather than eight times. What stays here is the part that is
//! genuinely service-specific: **the list of actions this service's handlers
//! declare**. That list is the claim the coverage check verifies, so sharing it
//! would defeat its purpose.
//!
//! If a handler starts requiring a new action, add it below - the harness fails
//! until the declared scope-mirror permits it.

use bank8_accounting_server::registration::SCOPE_MIRROR_POLICIES;

const SERVICE: &str = "bank8:accounting";

/// Every action a handler in this service requires. Keep in sync with the
/// `EvalTarget::new(...)` calls in `src/handlers.rs`.
const HANDLER_ACTIONS: &[&str] = &[
    "bank8:accounting:fx:read",
    "bank8:accounting:fx:write",
    "bank8:accounting:gl:read",
    "bank8:accounting:gl:write",
    "bank8:accounting:journal:read",
    "bank8:accounting:mapping:read",
    "bank8:accounting:mapping:write",
    "bank8:accounting:periods:read",
    "bank8:accounting:periods:write",
    "bank8:accounting:revaluation:write",
    "bank8:accounting:statements:read",
];

#[test]
fn the_service_satisfies_the_platform_policy_contract() {
    bank8_policy_harness::assert_policy_contract(SERVICE, SCOPE_MIRROR_POLICIES, HANDLER_ACTIONS);
}
