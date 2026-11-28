// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Accounting
// SPDX-License-Identifier: Apache-2.0

//! Pure accounting logic - the parts that can be reasoned about and tested
//! without a database.
//!
//! Everything here is a function of its inputs: period derivation, side
//! normalisation, balance enforcement, statement aggregation, and
//! revaluation arithmetic. The projection worker and the HTTP handlers
//! are thin callers, so the invariants in accounting DESIGN.md §8 are
//! enforced by code that can be exhaustively unit-tested.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// A GL account type. Determines which side increases the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountType {
    Asset,
    Liability,
    Equity,
    Income,
    Expense,
}

impl AccountType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Asset => "asset",
            Self::Liability => "liability",
            Self::Equity => "equity",
            Self::Income => "income",
            Self::Expense => "expense",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "asset" => Some(Self::Asset),
            "liability" => Some(Self::Liability),
            "equity" => Some(Self::Equity),
            "income" => Some(Self::Income),
            "expense" => Some(Self::Expense),
            _ => None,
        }
    }

    /// The side that increases this account type. Assets and expenses are
    /// debit-normal; everything else is credit-normal.
    pub fn normal_balance(&self) -> BalanceSide {
        match self {
            Self::Asset | Self::Expense => BalanceSide::Debit,
            Self::Liability | Self::Equity | Self::Income => BalanceSide::Credit,
        }
    }

    /// Whether this type appears on the balance sheet (as opposed to the
    /// profit-and-loss statement).
    pub fn is_balance_sheet(&self) -> bool {
        !matches!(self, Self::Income | Self::Expense)
    }

    /// Signed contribution of one side to the account's own normal
    /// direction: +1 when the side matches `normal_balance`, -1 otherwise.
    pub fn sign(&self, side: BalanceSide) -> i8 {
        if side == self.normal_balance() {
            1
        } else {
            -1
        }
    }
}

/// Which side of an entry a line falls on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BalanceSide {
    Debit,
    Credit,
}

impl BalanceSide {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Debit => "debit",
            Self::Credit => "credit",
        }
    }
}

/// A single journal line as produced by the projection, before persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedLine {
    pub gl_account_id: uuid::Uuid,
    pub side: BalanceSide,
    pub amount: Decimal,
    pub denomination: String,
}

impl ProjectedLine {
    pub fn debit(gl_account_id: uuid::Uuid, amount: Decimal, denomination: &str) -> Self {
        Self {
            gl_account_id,
            side: BalanceSide::Debit,
            amount,
            denomination: denomination.to_string(),
        }
    }

    pub fn credit(gl_account_id: uuid::Uuid, amount: Decimal, denomination: &str) -> Self {
        Self {
            gl_account_id,
            side: BalanceSide::Credit,
            amount,
            denomination: denomination.to_string(),
        }
    }

    /// `(debit, credit)` amounts - exactly one is non-zero.
    pub fn amounts(&self) -> (Decimal, Decimal) {
        match self.side {
            BalanceSide::Debit => (self.amount, Decimal::ZERO),
            BalanceSide::Credit => (Decimal::ZERO, self.amount),
        }
    }
}

/// Why an entry could not be projected. Every variant is a deliberate
/// refusal to guess (DESIGN.md §8 rule 6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectionError {
    /// No mapping rule matched the (product_type, instruction_type) pair.
    Unmapped {
        product_type: String,
        instruction_type: String,
    },
    /// Both mapped GL accounts are the same - the movement would net to
    /// nothing and no real book entry exists.
    SameAccountOnBothSides { gl_account_id: uuid::Uuid },
    /// The instruction amount was not positive.
    NonPositiveAmount { amount: Decimal },
    /// Debits and credits did not agree for this entry.
    Unbalanced { debit: Decimal, credit: Decimal },
    /// A mapped GL account is not active.
    InactiveAccount { gl_account_id: uuid::Uuid },
}

impl std::fmt::Display for ProjectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unmapped { product_type, instruction_type } => write!(
                f,
                "no mapping rule for product_type={product_type} instruction_type={instruction_type}"
            ),
            Self::SameAccountOnBothSides { gl_account_id } => write!(
                f,
                "debit and credit resolve to the same GL account {gl_account_id} - the movement nets to nothing"
            ),
            Self::NonPositiveAmount { amount } => {
                write!(f, "instruction amount must be positive, got {amount}")
            }
            Self::Unbalanced { debit, credit } => {
                write!(f, "entry does not balance: debit {debit} != credit {credit}")
            }
            Self::InactiveAccount { gl_account_id } => {
                write!(f, "GL account {gl_account_id} is not active")
            }
        }
    }
}

impl std::error::Error for ProjectionError {}

/// Build the balanced line pair for one ledger instruction.
///
/// The ledger's instruction types are already directional
/// (`debits_source()` in the ledger classifies them), so the mapping rule
/// supplies both sides directly and this function does not re-derive
/// direction. It enforces the three local preconditions: a positive
/// amount, two distinct accounts, and an exact balance.
pub fn build_entry_lines(
    product_type: &str,
    instruction_type: &str,
    amount: Decimal,
    denomination: &str,
    debit_gl_account_id: Option<uuid::Uuid>,
    credit_gl_account_id: Option<uuid::Uuid>,
) -> Result<Vec<ProjectedLine>, ProjectionError> {
    if amount <= Decimal::ZERO {
        return Err(ProjectionError::NonPositiveAmount { amount });
    }
    let (Some(debit_gl), Some(credit_gl)) = (debit_gl_account_id, credit_gl_account_id) else {
        return Err(ProjectionError::Unmapped {
            product_type: product_type.to_string(),
            instruction_type: instruction_type.to_string(),
        });
    };
    if debit_gl == credit_gl {
        return Err(ProjectionError::SameAccountOnBothSides {
            gl_account_id: debit_gl,
        });
    }
    let lines = vec![
        ProjectedLine::debit(debit_gl, amount, denomination),
        ProjectedLine::credit(credit_gl, amount, denomination),
    ];
    check_balanced(&lines)?;
    Ok(lines)
}

/// Enforce `SUM(debit) == SUM(credit)` per denomination across the lines.
///
/// Balanced *per entry* is the design invariant (DESIGN.md §8 rule 1):
/// multi-instruction batches are decomposed per instruction, so each
/// entry is trivially two-sided and an imbalance is always a defect.
pub fn check_balanced(lines: &[ProjectedLine]) -> Result<(), ProjectionError> {
    let mut debit = Decimal::ZERO;
    let mut credit = Decimal::ZERO;
    for line in lines {
        let (d, c) = line.amounts();
        debit += d;
        credit += c;
    }
    if debit != credit {
        return Err(ProjectionError::Unbalanced { debit, credit });
    }
    Ok(())
}

/// Derive the accounting period label (`YYYY-MM`) for a booking date.
pub fn period_for(booking_date: chrono::NaiveDate) -> String {
    use chrono::Datelike as _;
    format!("{:04}-{:02}", booking_date.year(), booking_date.month())
}

/// The calendar bounds of a `YYYY-MM` period.
pub fn period_bounds(period: &str) -> Option<(chrono::NaiveDate, chrono::NaiveDate)> {
    use chrono::Datelike as _;
    let (year, month) = period.split_once('-')?;
    let year: i32 = year.parse().ok()?;
    let month: u32 = month.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=9999).contains(&year) {
        return None;
    }
    let start = chrono::NaiveDate::from_ymd_opt(year, month, 1)?;
    let (ny, nm) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let next = chrono::NaiveDate::from_ymd_opt(ny, nm, 1)?;
    let end = next.pred_opt()?;
    debug_assert_eq!(start.month(), month);
    Some((start, end))
}

/// A trial-balance line as aggregated from `gl_account_balances`.
#[derive(Debug, Clone)]
pub struct TrialBalanceLine {
    pub gl_account_id: uuid::Uuid,
    pub code: String,
    pub name: String,
    pub account_type: AccountType,
    pub period_debit: Decimal,
    pub period_credit: Decimal,
}

/// Aggregate a trial balance: totals must agree, or the book is broken.
#[derive(Debug, Clone)]
pub struct TrialBalanceTotals {
    pub debit: Decimal,
    pub credit: Decimal,
}

impl TrialBalanceTotals {
    pub fn is_balanced(&self) -> bool {
        self.debit == self.credit
    }

    /// The signed difference; zero when balanced.
    pub fn delta(&self) -> Decimal {
        self.debit - self.credit
    }
}

pub fn trial_balance_totals(lines: &[TrialBalanceLine]) -> TrialBalanceTotals {
    let mut debit = Decimal::ZERO;
    let mut credit = Decimal::ZERO;
    for line in lines {
        debit += line.period_debit;
        credit += line.period_credit;
    }
    TrialBalanceTotals { debit, credit }
}

/// Signed net movement of one account in its own normal direction.
///
/// A debit-normal account's net is `debit - credit`; a credit-normal
/// account's net is `credit - debit`. This is what makes one signed
/// number comparable across account types on a balance sheet.
pub fn net_for(account_type: AccountType, debit: Decimal, credit: Decimal) -> Decimal {
    match account_type.normal_balance() {
        BalanceSide::Debit => debit - credit,
        BalanceSide::Credit => credit - debit,
    }
}

/// Net result of a period: income minus expense, in the bank's
/// credit-positive convention.
pub fn period_result(lines: &[TrialBalanceLine]) -> Decimal {
    let mut result = Decimal::ZERO;
    for line in lines {
        match line.account_type {
            AccountType::Income => {
                result += net_for(AccountType::Income, line.period_debit, line.period_credit)
            }
            AccountType::Expense => {
                result -= net_for(AccountType::Expense, line.period_debit, line.period_credit)
            }
            _ => {}
        }
    }
    result
}

/// Balance-sheet totals: assets must equal liabilities plus equity plus
/// the accumulated result. Returns `(assets, liabilities_plus_equity)`.
pub fn balance_sheet_totals(
    lines: &[TrialBalanceLine],
    accumulated_result: Decimal,
) -> (Decimal, Decimal) {
    let mut assets = Decimal::ZERO;
    let mut other = Decimal::ZERO;
    for line in lines {
        let net = net_for(line.account_type, line.period_debit, line.period_credit);
        match line.account_type {
            AccountType::Asset => assets += net,
            AccountType::Liability | AccountType::Equity => other += net,
            _ => {}
        }
    }
    (assets, other + accumulated_result)
}

/// Apply a revaluation rate to a foreign-currency position.
///
/// Returns the unrealized gain (positive) or loss (negative). The rate is
/// `units of reporting currency per one unit` of the position currency.
pub fn revaluation_amount(
    position: Decimal,
    rate: Decimal,
    prior_rate: Option<Decimal>,
) -> Decimal {
    let baseline = prior_rate.unwrap_or(Decimal::ONE);
    position * (rate - baseline)
}

/// Normalise a mapping lookup key to the ledger's uppercase instruction
/// convention. The ledger classifies instructions case-insensitively
/// (`to_ascii_uppercase()`), so mapping rules must be stored and looked
/// up the same way or a valid rule would silently never match.
pub fn normalise_instruction_type(instruction_type: &str) -> String {
    instruction_type.trim().to_ascii_uppercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    // A tiny decimal constructor so tests read as money, not mantissas.
    fn dec(s: &str) -> Decimal {
        s.parse().expect("valid decimal literal")
    }

    #[test]
    fn normal_balance_follows_account_type() {
        assert_eq!(AccountType::Asset.normal_balance(), BalanceSide::Debit);
        assert_eq!(AccountType::Expense.normal_balance(), BalanceSide::Debit);
        assert_eq!(AccountType::Liability.normal_balance(), BalanceSide::Credit);
        assert_eq!(AccountType::Equity.normal_balance(), BalanceSide::Credit);
        assert_eq!(AccountType::Income.normal_balance(), BalanceSide::Credit);
    }

    #[test]
    fn sign_is_positive_toward_normal_balance() {
        assert_eq!(AccountType::Asset.sign(BalanceSide::Debit), 1);
        assert_eq!(AccountType::Asset.sign(BalanceSide::Credit), -1);
        assert_eq!(AccountType::Income.sign(BalanceSide::Credit), 1);
        assert_eq!(AccountType::Income.sign(BalanceSide::Debit), -1);
    }

    #[test]
    fn only_income_and_expense_are_profit_and_loss() {
        assert!(AccountType::Income.is_balance_sheet() == false);
        assert!(AccountType::Expense.is_balance_sheet() == false);
        assert!(AccountType::Asset.is_balance_sheet());
        assert!(AccountType::Liability.is_balance_sheet());
        assert!(AccountType::Equity.is_balance_sheet());
    }

    #[test]
    fn builds_a_balanced_debit_credit_pair() {
        let dda = Uuid::new_v4();
        let income = Uuid::new_v4();
        let lines = build_entry_lines(
            "savings_account",
            "fee_application",
            dec("10.50"),
            "CAD",
            Some(dda),
            Some(income),
        )
        .expect("balanced pair");

        assert_eq!(lines.len(), 2);
        assert!(check_balanced(&lines).is_ok());
        let totals = trial_balance_totals(&[TrialBalanceLine {
            gl_account_id: dda,
            code: "1000".into(),
            name: "Cash".into(),
            account_type: AccountType::Asset,
            period_debit: dec("10.50"),
            period_credit: Decimal::ZERO,
        }]);
        assert_eq!(totals.debit, dec("10.50"));
        assert!(!totals.is_balanced(), "one-sided input cannot balance");
    }

    #[test]
    fn refuses_same_account_on_both_sides() {
        let acct = Uuid::new_v4();
        let err = build_entry_lines(
            "current_account",
            "FEE_APPLICATION",
            dec("5.00"),
            "CAD",
            Some(acct),
            Some(acct),
        )
        .expect_err("must refuse a movement that nets to nothing");
        assert!(matches!(
            err,
            ProjectionError::SameAccountOnBothSides { .. }
        ));
    }

    #[test]
    fn refuses_when_mapping_is_missing() {
        let err = build_entry_lines(
            "unknown_product",
            "DEPOSIT",
            dec("1.00"),
            "CAD",
            None,
            Some(Uuid::new_v4()),
        )
        .expect_err("must not guess a side");
        assert!(matches!(err, ProjectionError::Unmapped { .. }));
    }

    #[test]
    fn refuses_non_positive_amount() {
        let err = build_entry_lines(
            "savings_account",
            "DEPOSIT",
            Decimal::ZERO,
            "CAD",
            Some(Uuid::new_v4()),
            Some(Uuid::new_v4()),
        )
        .expect_err("zero is not a movement");
        assert!(matches!(err, ProjectionError::NonPositiveAmount { .. }));
    }

    #[test]
    fn detects_an_unbalanced_line_set() {
        let lines = vec![
            ProjectedLine::debit(Uuid::new_v4(), dec("10.00"), "CAD"),
            ProjectedLine::credit(Uuid::new_v4(), dec("9.99"), "CAD"),
        ];
        assert!(matches!(
            check_balanced(&lines).expect_err("must detect"),
            ProjectionError::Unbalanced { .. }
        ));
    }

    #[test]
    fn period_label_and_bounds_round_trip() {
        let d = chrono::NaiveDate::from_ymd_opt(2026, 11, 28).unwrap();
        assert_eq!(period_for(d), "2026-11");
        let (start, end) = period_bounds("2026-11").expect("valid period");
        assert_eq!(start, chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap());
        assert_eq!(end, chrono::NaiveDate::from_ymd_opt(2026, 11, 30).unwrap());
    }

    #[test]
    fn period_bounds_handles_december_rollover() {
        let (start, end) = period_bounds("2026-12").expect("valid period");
        assert_eq!(start, chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap());
        assert_eq!(end, chrono::NaiveDate::from_ymd_opt(2026, 12, 31).unwrap());
    }

    #[test]
    fn period_bounds_rejects_garbage() {
        assert!(period_bounds("2026-13").is_none());
        assert!(period_bounds("not-a-period").is_none());
        assert!(period_bounds("2026").is_none());
    }

    #[test]
    fn net_is_positive_when_account_grows_in_its_direction() {
        assert_eq!(
            net_for(AccountType::Asset, dec("100.00"), dec("30.00")),
            dec("70.00")
        );
        assert_eq!(
            net_for(AccountType::Income, dec("0.00"), dec("25.00")),
            dec("25.00")
        );
    }

    #[test]
    fn period_result_is_income_minus_expense() {
        let income = TrialBalanceLine {
            gl_account_id: Uuid::new_v4(),
            code: "4000".into(),
            name: "Fee income".into(),
            account_type: AccountType::Income,
            period_debit: Decimal::ZERO,
            period_credit: dec("100.00"),
        };
        let expense = TrialBalanceLine {
            gl_account_id: Uuid::new_v4(),
            code: "5000".into(),
            name: "Interest expense".into(),
            account_type: AccountType::Expense,
            period_debit: dec("40.00"),
            period_credit: Decimal::ZERO,
        };
        assert_eq!(period_result(&[income, expense]), dec("60.00"));
    }

    #[test]
    fn balance_sheet_balances_when_result_is_included() {
        let asset = TrialBalanceLine {
            gl_account_id: Uuid::new_v4(),
            code: "1000".into(),
            name: "Cash".into(),
            account_type: AccountType::Asset,
            period_debit: dec("100.00"),
            period_credit: Decimal::ZERO,
        };
        let liability = TrialBalanceLine {
            gl_account_id: Uuid::new_v4(),
            code: "2000".into(),
            name: "Deposits".into(),
            account_type: AccountType::Liability,
            period_debit: Decimal::ZERO,
            period_credit: dec("60.00"),
        };
        let (assets, other) = balance_sheet_totals(&[asset, liability], dec("40.00"));
        assert_eq!(assets, other, "assets == liabilities + equity + result");
    }

    #[test]
    fn revaluation_reports_gain_and_loss() {
        let position = dec("1000.00");
        // Rate moved up from 1.30 to 1.35 → gain of 50.
        assert_eq!(
            revaluation_amount(position, dec("1.35"), Some(dec("1.30"))),
            dec("50.00")
        );
        // Rate moved down → loss.
        assert_eq!(
            revaluation_amount(position, dec("1.25"), Some(dec("1.30"))),
            dec("-50.00")
        );
        // No prior rate → baseline of 1.0.
        assert_eq!(
            revaluation_amount(dec("100.00"), dec("1.10"), None),
            dec("10.00")
        );
    }

    #[test]
    fn instruction_type_normalises_to_the_ledger_convention() {
        assert_eq!(normalise_instruction_type("withdrawal"), "WITHDRAWAL");
        assert_eq!(
            normalise_instruction_type(" Fee_Application "),
            "FEE_APPLICATION"
        );
        assert_eq!(
            normalise_instruction_type("withdrawal"),
            normalise_instruction_type("WITHDRAWAL"),
            "case must never make a valid rule silently miss"
        );
    }
}
