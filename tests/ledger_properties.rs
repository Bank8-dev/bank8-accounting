// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Accounting
// SPDX-License-Identifier: Apache-2.0

//! Property-style tests for the general-ledger projection logic.
//!
//! The unit tests in `src/domain.rs` pin worked examples. This file asserts
//! the properties a book of account must satisfy for *any* input, because a
//! general ledger that is "usually" balanced is worthless:
//!
//! * double entry is structurally enforced - no single-sided entry can exist,
//! * a period aggregates exactly the postings that fall inside it,
//! * net movement is sign-correct for every account type,
//! * the balance sheet identity holds (assets = liabilities + equity + result),
//! * revaluation is linear and symmetric in the rate,
//! * instruction types normalise so a valid mapping can never silently miss.
//!
//! These complement the DB invariant tests: those prove the schema refuses
//! bad data, these prove the arithmetic never produces it.

use bank8_accounting_server::domain::{
    balance_sheet_totals, build_entry_lines, check_balanced, net_for, normalise_instruction_type,
    period_bounds, period_for, period_result, revaluation_amount, trial_balance_totals,
    AccountType, BalanceSide, ProjectedLine, ProjectionError, TrialBalanceLine,
};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use uuid::Uuid;

fn d(s: &str) -> Decimal {
    s.parse().expect("decimal literal")
}

fn date(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).expect("valid date")
}

fn line(
    code: &str,
    account_type: AccountType,
    period_debit: Decimal,
    period_credit: Decimal,
) -> TrialBalanceLine {
    TrialBalanceLine {
        gl_account_id: Uuid::new_v4(),
        code: code.to_string(),
        name: code.to_string(),
        account_type,
        period_debit,
        period_credit,
    }
}

// ── Double entry ──────────────────────────────────────────────────────────

#[test]
fn a_projection_always_produces_two_opposite_sides_of_equal_value() {
    let debit_gl = Uuid::new_v4();
    let credit_gl = Uuid::new_v4();

    for amount in ["0.01", "1", "12345.67", "99999999.9999999999"] {
        let lines = build_entry_lines(
            "dda",
            "WITHDRAWAL",
            d(amount),
            "USD",
            Some(debit_gl),
            Some(credit_gl),
        )
        .expect("projection");

        assert_eq!(lines.len(), 2, "double entry is exactly two lines");
        assert_eq!(lines[0].side, BalanceSide::Debit);
        assert_eq!(lines[1].side, BalanceSide::Credit);
        assert_eq!(
            lines[0].amount, lines[1].amount,
            "both sides carry the same amount"
        );
        assert!(
            check_balanced(&lines).is_ok(),
            "a projected entry is balanced for every amount"
        );
    }
}

#[test]
fn a_non_positive_amount_is_never_projected() {
    let debit_gl = Uuid::new_v4();
    let credit_gl = Uuid::new_v4();
    for amount in ["0", "-0.01", "-1000"] {
        let err = build_entry_lines(
            "dda",
            "WITHDRAWAL",
            d(amount),
            "USD",
            Some(debit_gl),
            Some(credit_gl),
        )
        .expect_err("must refuse");
        assert!(
            matches!(err, ProjectionError::NonPositiveAmount { .. }),
            "expected NonPositiveAmount, got {err:?}"
        );
    }
}

#[test]
fn an_unmapped_instruction_is_refused_rather_than_guessed() {
    // Missing one side, both sides, in every combination.
    let gl = Uuid::new_v4();
    for (debit, credit) in [(None, Some(gl)), (Some(gl), None), (None, None)] {
        let err = build_entry_lines("dda", "WITHDRAWAL", d("10"), "USD", debit, credit)
            .expect_err("must refuse to guess");
        assert!(
            matches!(err, ProjectionError::Unmapped { .. }),
            "expected Unmapped, got {err:?}"
        );
    }
}

#[test]
fn a_self_referencing_entry_is_refused() {
    // Debit and credit pointing at the same GL account nets to nothing but
    // would still be recorded as activity, so it must be refused outright.
    let gl = Uuid::new_v4();
    let err = build_entry_lines("dda", "WITHDRAWAL", d("10"), "USD", Some(gl), Some(gl))
        .expect_err("must refuse");
    assert!(matches!(
        err,
        ProjectionError::SameAccountOnBothSides { .. }
    ));
}

#[test]
fn an_unbalanced_line_set_is_detected() {
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    let lines = vec![
        ProjectedLine::debit(a, d("100"), "USD"),
        ProjectedLine::credit(b, d("99.99"), "USD"),
    ];
    assert!(matches!(
        check_balanced(&lines),
        Err(ProjectionError::Unbalanced { .. })
    ));
}

#[test]
fn check_balanced_handles_multi_leg_entries() {
    let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    // One debit of 100 split across two credits of 60 and 40.
    let lines = vec![
        ProjectedLine::debit(a, d("100"), "USD"),
        ProjectedLine::credit(b, d("60"), "USD"),
        ProjectedLine::credit(c, d("40"), "USD"),
    ];
    assert!(check_balanced(&lines).is_ok(), "multi-leg entry balances");

    let broken = vec![
        ProjectedLine::debit(a, d("100"), "USD"),
        ProjectedLine::credit(b, d("60"), "USD"),
        ProjectedLine::credit(c, d("39"), "USD"),
    ];
    assert!(check_balanced(&broken).is_err(), "one cent short is caught");
}

#[test]
fn an_empty_line_set_is_balanced() {
    assert!(check_balanced(&[]).is_ok(), "no lines cannot be unbalanced");
}

// ── Periods ───────────────────────────────────────────────────────────────

#[test]
fn a_period_label_round_trips_through_its_bounds() {
    for (y, m) in [(2026, 1), (2026, 2), (2026, 12), (2025, 6)] {
        let period = format!("{y}-{m:02}");
        let (start, end) = period_bounds(&period).expect("bounds");
        assert_eq!(period_for(start), period);
        assert_eq!(period_for(end), period);
        assert!(start <= end, "bounds are ordered");
    }
}

#[test]
fn period_bounds_cover_exactly_the_month() {
    // February in a non-leap and a leap year.
    let (start, end) = period_bounds("2026-02").expect("bounds");
    assert_eq!(start, date(2026, 2, 1));
    assert_eq!(end, date(2026, 2, 28), "2026 is not a leap year");
    assert_eq!(
        period_for(date(2026, 3, 1)),
        "2026-03",
        "the next day is out"
    );

    let (start, end) = period_bounds("2028-02").expect("bounds");
    assert_eq!(start, date(2028, 2, 1));
    assert_eq!(end, date(2028, 2, 29), "2028 is a leap year");
}

#[test]
fn every_day_of_a_month_maps_to_that_month() {
    let (start, end) = period_bounds("2026-04").expect("bounds");
    let mut day = start;
    while day <= end {
        assert_eq!(period_for(day), "2026-04", "{day} belongs to April");
        day += chrono::Duration::days(1);
    }
}

// ── Net movement and sign conventions ─────────────────────────────────────

#[test]
fn net_movement_is_signed_in_each_accounts_natural_direction() {
    // Debit-normal accounts: a debit increases them.
    for t in [AccountType::Asset, AccountType::Expense] {
        assert_eq!(t.normal_balance(), BalanceSide::Debit);
        assert_eq!(net_for(t, d("100"), d("40")), d("60"));
        assert_eq!(net_for(t, d("40"), d("100")), d("-60"));
    }
    // Credit-normal accounts: a credit increases them.
    for t in [
        AccountType::Liability,
        AccountType::Equity,
        AccountType::Income,
    ] {
        assert_eq!(t.normal_balance(), BalanceSide::Credit);
        assert_eq!(net_for(t, d("40"), d("100")), d("60"));
        assert_eq!(net_for(t, d("100"), d("40")), d("-60"));
    }
}

#[test]
fn period_result_is_income_minus_expense() {
    let lines = vec![
        line("4000", AccountType::Income, d("0"), d("1000")),
        line("5000", AccountType::Expense, d("300"), d("0")),
        // Balance-sheet accounts must not affect the period result.
        line("1000", AccountType::Asset, d("5000"), d("0")),
        line("2000", AccountType::Liability, d("0"), d("5000")),
    ];
    assert_eq!(
        period_result(&lines),
        d("700"),
        "1000 income less 300 expense, ignoring balance-sheet accounts"
    );
}

#[test]
fn a_loss_makes_the_period_result_negative() {
    let lines = vec![
        line("4000", AccountType::Income, d("0"), d("100")),
        line("5000", AccountType::Expense, d("250"), d("0")),
    ];
    assert_eq!(period_result(&lines), d("-150"), "a loss is negative");
}

// ── Trial balance and the balance-sheet identity ──────────────────────────

#[test]
fn a_balanced_book_reports_zero_delta() {
    let lines = vec![
        line("1000", AccountType::Asset, d("100"), d("0")),
        line("2000", AccountType::Liability, d("0"), d("100")),
    ];
    let totals = trial_balance_totals(&lines);
    assert!(totals.is_balanced());
    assert_eq!(totals.delta(), Decimal::ZERO);
}

#[test]
fn an_imbalance_is_reported_as_a_non_zero_delta() {
    let lines = vec![
        line("1000", AccountType::Asset, d("100"), d("0")),
        line("2000", AccountType::Liability, d("0"), d("99")),
    ];
    let totals = trial_balance_totals(&lines);
    assert!(!totals.is_balanced());
    assert_eq!(totals.delta(), d("1"), "the one-cent hole is visible");
}

#[test]
fn the_balance_sheet_identity_holds_for_a_balanced_book() {
    // Assets 10 000 = Liabilities 6 000 + Equity 3 000 + result 1 000.
    let lines = vec![
        line("1000", AccountType::Asset, d("10000"), d("0")),
        line("2000", AccountType::Liability, d("0"), d("6000")),
        line("3000", AccountType::Equity, d("0"), d("3000")),
    ];
    let (assets, liabilities_plus_equity) = balance_sheet_totals(&lines, d("1000"));
    assert_eq!(assets, d("10000"));
    assert_eq!(liabilities_plus_equity, d("10000"));
    assert_eq!(
        assets, liabilities_plus_equity,
        "assets must equal liabilities + equity + accumulated result"
    );
}

#[test]
fn the_balance_sheet_identity_breaks_when_the_book_does() {
    let lines = vec![
        line("1000", AccountType::Asset, d("10000"), d("0")),
        line("2000", AccountType::Liability, d("0"), d("6000")),
        line("3000", AccountType::Equity, d("0"), d("3000")),
    ];
    let (assets, liabilities_plus_equity) = balance_sheet_totals(&lines, d("0"));
    assert_ne!(
        assets, liabilities_plus_equity,
        "a 1 000 hole must be detectable from the balance sheet alone"
    );
}

// ── Revaluation ───────────────────────────────────────────────────────────

#[test]
fn revaluation_is_linear_in_the_rate_and_zero_at_the_baseline() {
    let position = d("1000");

    assert_eq!(
        revaluation_amount(position, d("1.30"), Some(d("1.30"))),
        Decimal::ZERO,
        "no rate change, no revaluation"
    );
    assert_eq!(
        revaluation_amount(position, d("1.35"), Some(d("1.30"))),
        d("50"),
        "a stronger quote is a gain of position x delta"
    );
    assert_eq!(
        revaluation_amount(position, d("1.25"), Some(d("1.30"))),
        d("-50"),
        "a weaker quote is a loss, symmetric to the gain"
    );
    assert_eq!(
        revaluation_amount(d("2000"), d("1.35"), Some(d("1.30"))),
        d("100"),
        "doubling the position doubles the revaluation"
    );
}

#[test]
fn revaluation_without_a_prior_rate_uses_parity() {
    assert_eq!(
        revaluation_amount(d("1000"), d("1.25"), None),
        d("250"),
        "with no prior rate the baseline is 1.0"
    );
    assert_eq!(
        revaluation_amount(d("-1000"), d("1.25"), None),
        d("-250"),
        "a short position revalues in the opposite direction"
    );
}

// ── Instruction normalisation ─────────────────────────────────────────────

#[test]
fn instruction_types_normalise_so_a_valid_mapping_always_matches() {
    // The ledger classifies instructions case-insensitively, so a mapping
    // rule stored one way must match a handler passing another.
    for raw in ["WITHDRAWAL", "withdrawal", "Withdrawal", "  withdrawal  "] {
        assert_eq!(
            normalise_instruction_type(raw),
            "WITHDRAWAL",
            "{raw:?} must normalise to the stored key"
        );
    }
}

#[test]
fn normalising_is_idempotent() {
    for raw in ["deposit", "TRANSFER", "Internal Transfer"] {
        let once = normalise_instruction_type(raw);
        let twice = normalise_instruction_type(&once);
        assert_eq!(once, twice, "normalising twice changes nothing");
    }
}
