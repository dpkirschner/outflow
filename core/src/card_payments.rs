//! Card payments: each card's next payment, what it will likely pull, and
//! whether the checking account that pays it can cover it (ho-bfv).
//!
//! Plaid gives no statement balance or due date here, so both are learned
//! from what's already stored:
//!
//! - **Past payments** pair a bank debit with the card credit of the same
//!   amount (either may post first, by up to `PAIR_DAYS`). A payment's day is
//!   its first leg to post. A card needs `MIN_PAYMENTS` recent ones, else it
//!   is listed in `not_checked`.
//! - **Due day**: the median day of the last `HISTORY` payments, moved to the
//!   month in question.
//! - **Statement close**: how many days before a payment the card's balance
//!   equalled it (within `MATCH_PER_MILLE`), voted over those payments.
//! - **Estimate**: what the card owed at the close, less payments since,
//!   never more than it owes now. With no close learned, what it owes now is
//!   an upper bound: enough to say `covered`, never enough to warn.
//! - **Cover**: the bank balance less pending debits, taken by each payment
//!   in due order. Pay that may land before then isn't counted.
//!
//! Everything is computed as of a day, from rows and snapshots up to it, so
//! a past day can be replayed. A replay is slightly kind: it sees rows by
//! their posting day, and a bank may deliver them a day or two later.

use crate::model::{
    account_display_label, Account, AccountKind, BalanceSnapshot, MatchStatus, Transaction, TxnFlag,
};
use crate::period::{local_day, Period, PeriodKind};
use crate::store::Store;
use crate::subscriptions::normalize_payee;
use chrono::{Days, Months, NaiveDate};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};

/// Warn about a payment due within this many days.
pub const WARN_DAYS: i64 = 7;
/// Tight: less than this % of what's due is in the account.
const TIGHT_PCT: i128 = 125;
/// Payments read for the due day and the close.
const HISTORY: usize = 6;
const MIN_PAYMENTS: usize = 2;
/// Past this many days without a payment, the pattern no longer holds.
const ACTIVE_DAYS: i64 = 75;
/// Max days between the two legs' posting.
const PAIR_DAYS: i64 = 5;
/// A payment this close to a due day is that month's payment.
const SAME_DUE_DAYS: i64 = 10;
/// How long a due day stays open, and one posted leg waits for the other.
const SETTLE_DAYS: i64 = 7;
/// Days from statement close to payment to look at, and the usual gap that
/// breaks a tie (an idle card shows the statement amount for days on end).
const LAG_DAYS: std::ops::RangeInclusive<i64> = 10..=35;
const USUAL_LAG: i64 = 25;
const MATCH_PER_MILLE: i64 = 10;
/// How old a snapshot may be and still stand for the close day.
const CLOSE_SNAPSHOT_DAYS: i64 = 3;
/// Rows and snapshots older than this are not read.
const LOOKBACK_DAYS: u64 = 260;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum CoverState {
    /// The account holds the payment with room to spare.
    Covered,
    /// It holds the payment, with less than 25% to spare.
    Tight,
    /// It doesn't hold the payment.
    Short,
    /// Not enough to say: the statement hasn't closed, or there's no
    /// history or balance to judge from.
    Unknown,
}

/// Where `cents` comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum PaymentBasis {
    /// The card already shows the payment; the bank debit is still to post.
    Credited,
    /// What the card owed when its statement closed, less payments since.
    Statement,
    /// What the card owes now: an upper bound.
    Balance,
}

/// One card's next payment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct CardPayment {
    pub card_id: String,
    pub card: String,
    /// The account that pays it.
    pub bank_id: String,
    pub bank: String,
    /// Expected day, `YYYY-MM-DD`, and days from the as-of day (negative
    /// when the day has passed and the payment hasn't posted).
    pub due: String,
    pub days_until: i64,
    /// Expected amount, positive; None before the statement closes.
    pub cents: Option<i64>,
    pub basis: Option<PaymentBasis>,
    /// Estimated statement close, `YYYY-MM-DD`.
    pub closes: Option<String>,
    /// What's in the bank account for this payment: its balance less pending
    /// debits and the payments due before this one. None without a balance.
    pub available_cents: Option<i64>,
    pub state: CoverState,
    /// Short or tight, and due within `warn_days`.
    pub warn: bool,
}

/// A card that owes money but has no payment pattern to go by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct UncheckedCard {
    pub card_id: String,
    pub card: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct CardPayments {
    /// The day this is judged from, `YYYY-MM-DD`.
    pub as_of: String,
    pub warn_days: i64,
    /// Soonest first.
    pub payments: Vec<CardPayment>,
    pub not_checked: Vec<UncheckedCard>,
}

/// The next payment of every visible card, as of `as_of`.
pub fn card_payments(store: &Store, as_of: NaiveDate) -> rusqlite::Result<CardPayments> {
    let since = day_start(as_of - Days::new(LOOKBACK_DAYS));
    let rejected: HashSet<(String, String)> = store
        .matches(Some(MatchStatus::Rejected))?
        .into_iter()
        .map(|m| (m.bank_txn_id, m.card_txn_id))
        .collect();
    Ok(forecast(
        &store.accounts()?,
        &store.transactions_since(since)?,
        &store.balance_snapshots(Some(since), None)?,
        &rejected,
        as_of,
    ))
}

/// Both legs of a past payment.
struct Paid<'a> {
    first: NaiveDate,
    bank: &'a Transaction,
    card: &'a Transaction,
}

fn day_start(d: NaiveDate) -> i64 {
    Period::containing(PeriodKind::Custom, d).bounds().0
}

fn label(a: &Account) -> String {
    account_display_label(&a.name, a.nickname.as_deref())
}

fn day(t: &Transaction) -> NaiveDate {
    local_day(t.posted)
}

fn days(from: NaiveDate, to: NaiveDate) -> i64 {
    (to - from).num_days()
}

/// Equal, give or take a rounding or a stray cent-sized charge.
fn close_to(a: i64, b: i64) -> bool {
    (a - b).abs() * 1000 <= b.abs() * MATCH_PER_MILLE
}

fn forecast(
    accounts: &[Account],
    txns: &[Transaction],
    snapshots: &[BalanceSnapshot],
    rejected: &HashSet<(String, String)>,
    as_of: NaiveDate,
) -> CardPayments {
    let by_id: HashMap<&str, &Account> = accounts.iter().map(|a| (a.id.as_str(), a)).collect();
    let kind = |t: &Transaction| by_id.get(t.account_id.as_str()).map(|a| a.kind);
    let known: Vec<&Transaction> = txns.iter().filter(|t| day(t) <= as_of).collect();

    // Each account's last balance of each day (snapshots come oldest first).
    let mut daily: HashMap<&str, BTreeMap<NaiveDate, i64>> = HashMap::new();
    for s in snapshots {
        let d = local_day(s.taken_at);
        if d <= as_of {
            daily
                .entry(&s.account_id)
                .or_default()
                .insert(d, s.balance.cents());
        }
    }
    let latest = |id: &str| daily.get(id)?.values().next_back().copied();

    let bank_legs: Vec<&Transaction> = known
        .iter()
        .copied()
        .filter(|t| {
            !t.pending
                && t.amount.cents() < 0
                && matches!(t.flag, TxnFlag::CardPayment | TxnFlag::Spending)
                && matches!(
                    kind(t),
                    Some(AccountKind::Checking) | Some(AccountKind::Savings)
                )
        })
        .collect();
    let card_legs: Vec<&Transaction> = known
        .iter()
        .copied()
        .filter(|t| {
            !t.pending
                && t.amount.cents() > 0
                && t.flag == TxnFlag::CardPayment
                && kind(t) == Some(AccountKind::Credit)
        })
        .collect();
    let paid = pair(&bank_legs, &card_legs, rejected);
    let used: HashSet<&str> = paid
        .iter()
        .flat_map(|p| [p.bank.id.as_str(), p.card.id.as_str()])
        .collect();

    let mut payments = Vec::new();
    let mut not_checked = Vec::new();
    for card in accounts.iter().filter(|a| a.kind == AccountKind::Credit) {
        let owed_now = latest(&card.id).map(|b| (-b).max(0));
        let all: Vec<&Paid> = paid
            .iter()
            .filter(|p| p.card.account_id == card.id)
            .collect();
        let past = &all[all.len().saturating_sub(HISTORY)..];
        let active = past
            .last()
            .is_some_and(|p| days(p.first, as_of) <= ACTIVE_DAYS);
        if past.len() < MIN_PAYMENTS || !active {
            if owed_now.unwrap_or(0) > 0 {
                not_checked.push(UncheckedCard {
                    card_id: card.id.clone(),
                    card: label(card),
                });
            }
            continue;
        }
        let empty = BTreeMap::new();
        let balances = daily.get(card.id.as_str()).unwrap_or(&empty);
        let payer = payer(past);
        let Some(bank) = by_id.get(payer) else {
            continue;
        };
        let lag = close_lag(past, balances);
        // What the card owed at a close, less payments since.
        let at_close = |close: NaiveDate| -> Option<i64> {
            let (_, b) = balances
                .range(close - Days::new(CLOSE_SNAPSHOT_DAYS as u64)..=close)
                .next_back()?;
            let since: i64 = card_legs
                .iter()
                .filter(|t| t.account_id == card.id && day(t) > close)
                .map(|t| t.amount.cents())
                .sum();
            let owed = (-b - since).max(0);
            Some(owed_now.map_or(owed, |now| owed.min(now)))
        };
        let near = |t: &Transaction, due: NaiveDate| days(day(t), due).abs() <= SAME_DUE_DAYS;

        let typical = typical_day(past);
        for due in (0..=4).map(|m| typical + Months::new(m)) {
            if days(due, as_of) > SETTLE_DAYS
                || all
                    .iter()
                    .any(|p| days(p.first, due).abs() <= SAME_DUE_DAYS)
            {
                continue;
            }
            let closes = lag.map(|l| due - Days::new(l as u64));
            // One leg in: the card's credit, waiting for the debit.
            let credit = card_legs
                .iter()
                .filter(|t| t.account_id == card.id && !used.contains(t.id.as_str()))
                .find(|t| near(t, due));
            if credit.is_some_and(|t| days(day(t), as_of) > SETTLE_DAYS) {
                continue; // paid, from an account outflow can't see
            }
            let (cents, basis) = match (credit, closes) {
                (Some(t), _) => (Some(t.amount.cents()), Some(PaymentBasis::Credited)),
                (None, Some(c)) if c > as_of => (None, None),
                (None, c) => match c.and_then(at_close) {
                    Some(v) => (Some(v), Some(PaymentBasis::Statement)),
                    None => (owed_now, owed_now.map(|_| PaymentBasis::Balance)),
                },
            };
            // Or the bank's debit, waiting for the card's credit.
            let payees: HashSet<String> = past
                .iter()
                .map(|p| normalize_payee(p.bank.merchant()))
                .collect();
            let debited = credit.is_none()
                && bank_legs.iter().any(|t| {
                    t.account_id == bank.id
                        && !used.contains(t.id.as_str())
                        && near(t, due)
                        && payees.contains(&normalize_payee(t.merchant()))
                        && cents.is_some_and(|c| close_to(-t.amount.cents(), c))
                });
            if debited {
                continue;
            }
            payments.push(CardPayment {
                card_id: card.id.clone(),
                card: label(card),
                bank_id: bank.id.clone(),
                bank: label(bank),
                due: due.to_string(),
                days_until: days(as_of, due),
                cents,
                basis,
                closes: closes.map(|c| c.to_string()),
                available_cents: None,
                state: CoverState::Unknown,
                warn: false,
            });
            break;
        }
    }
    payments.sort_by(|a, b| (&a.due, &a.card_id).cmp(&(&b.due, &b.card_id)));

    let banks: HashSet<String> = payments.iter().map(|p| p.bank_id.clone()).collect();
    for bank in banks {
        let mut due: Vec<&mut CardPayment> =
            payments.iter_mut().filter(|p| p.bank_id == bank).collect();
        let Some(balance) = latest(&bank) else {
            continue;
        };
        let mut pending: Vec<i64> = known
            .iter()
            .filter(|t| t.pending && t.account_id == bank && t.amount.cents() < 0)
            .map(|t| -t.amount.cents())
            .collect();
        // A payment already pending at the bank is one debit, not two.
        for c in due.iter().filter_map(|p| p.cents).filter(|c| *c > 0) {
            if let Some(i) = pending.iter().position(|v| close_to(*v, c)) {
                pending.swap_remove(i);
            }
        }
        cover(&mut due, balance - pending.iter().sum::<i64>());
    }

    CardPayments {
        as_of: as_of.to_string(),
        warn_days: WARN_DAYS,
        payments,
        not_checked,
    }
}

/// Judge one account's payments, soonest first, against what it holds.
fn cover(due: &mut [&mut CardPayment], holds: i64) {
    let mut before = 0;
    for p in due {
        p.available_cents = Some(holds - before);
        let Some(cents) = p.cents else { continue };
        let needed = before + cents;
        let judged = if cents == 0 {
            CoverState::Covered
        } else if holds < needed {
            CoverState::Short
        } else if i128::from(holds) * 100 < i128::from(needed) * TIGHT_PCT {
            CoverState::Tight
        } else {
            CoverState::Covered
        };
        if p.basis == Some(PaymentBasis::Balance) {
            // An upper bound can clear a payment, not raise an alarm, and
            // doesn't count against the payments after it.
            if judged == CoverState::Covered {
                p.state = judged;
            }
            continue;
        }
        before = needed;
        p.state = judged;
        p.warn =
            matches!(judged, CoverState::Short | CoverState::Tight) && p.days_until <= WARN_DAYS;
    }
}

/// Pair bank debits with card credits: same amount, nearest days first, each
/// leg once. Oldest first.
fn pair<'a>(
    bank_legs: &[&'a Transaction],
    card_legs: &[&'a Transaction],
    rejected: &HashSet<(String, String)>,
) -> Vec<Paid<'a>> {
    let mut by_amount: HashMap<i64, Vec<&'a Transaction>> = HashMap::new();
    for c in card_legs {
        by_amount.entry(c.amount.cents()).or_default().push(c);
    }
    let mut candidates: Vec<(i64, bool, &'a Transaction, &'a Transaction)> = Vec::new();
    for b in bank_legs {
        for c in by_amount.get(&-b.amount.cents()).into_iter().flatten() {
            let gap = days(day(b), day(c)).abs();
            if gap <= PAIR_DAYS && !rejected.contains(&(b.id.clone(), c.id.clone())) {
                candidates.push((gap, b.flag != TxnFlag::CardPayment, b, c));
            }
        }
    }
    candidates.sort_by_key(|(gap, unflagged, b, c)| (*gap, *unflagged, &b.id, &c.id));
    let mut used: HashSet<&str> = HashSet::new();
    let mut out = Vec::new();
    for (_, _, bank, card) in candidates {
        if used.contains(bank.id.as_str()) || used.contains(card.id.as_str()) {
            continue;
        }
        used.extend([bank.id.as_str(), card.id.as_str()]);
        out.push(Paid {
            first: day(bank).min(day(card)),
            bank,
            card,
        });
    }
    out.sort_by_key(|p| p.first);
    out
}

/// The account that paid most of the last 3; the latest one on a tie.
fn payer<'a>(past: &[&Paid<'a>]) -> &'a str {
    let recent: Vec<&'a str> = past
        .iter()
        .rev()
        .take(3)
        .map(|p| p.bank.account_id.as_str())
        .collect();
    let votes = |id: &str| recent.iter().filter(|r| **r == id).count();
    let mut best = recent[0];
    for id in &recent {
        if votes(id) > votes(best) {
            best = id;
        }
    }
    best
}

/// The usual payment day in the last payment's month: every payment moved
/// there by whole months, and the (earlier) median taken.
fn typical_day(past: &[&Paid]) -> NaiveDate {
    let anchor = past[past.len() - 1].first;
    let mut moved: Vec<NaiveDate> = past
        .iter()
        .map(|p| {
            // Nearest whole number of months (30.4 days each).
            let months = (days(p.first, anchor) * 10 + 152) / 304;
            p.first + Months::new(months as u32)
        })
        .collect();
    moved.sort_unstable();
    moved[(moved.len() - 1) / 2]
}

/// Days from statement close to payment: the gap at which the most past
/// payments equalled the card's balance, the closest match winning a tie,
/// then the usual gap. None when none ever did.
fn close_lag(past: &[&Paid], balances: &BTreeMap<NaiveDate, i64>) -> Option<i64> {
    LAG_DAYS
        .filter_map(|lag| {
            let misses: Vec<i64> = past
                .iter()
                .filter_map(|p| {
                    let owed = -balances.get(&(p.first - Days::new(lag as u64)))?;
                    let paid = p.card.amount.cents();
                    close_to(owed, paid).then_some((owed - paid).abs())
                })
                .collect();
            (!misses.is_empty()).then(|| (misses.len(), misses.iter().sum::<i64>(), lag))
        })
        .max_by_key(|(votes, miss, lag)| (*votes, -miss, -(lag - USUAL_LAG).abs()))
        .map(|(_, _, lag)| lag)
}

#[cfg(test)]
#[allow(clippy::inconsistent_digit_grouping)] // dollars_cents literals
mod tests {
    use super::*;
    use crate::money::Money;
    use crate::period::parse_day;

    fn d(s: &str) -> NaiveDate {
        parse_day(s).unwrap()
    }

    fn at(s: &str) -> i64 {
        day_start(d(s)) + 12 * 3600
    }

    fn acct(id: &str, kind: AccountKind) -> Account {
        Account {
            id: id.into(),
            org: "Demo Bank".into(),
            name: format!("Demo {id}"),
            kind,
            balance: Money::from_cents(0),
            currency: "USD".into(),
            last_synced: 0,
            source: "plaid".into(),
            nickname: None,
            hidden: false,
            item_id: None,
            kind_from_bank: None,
        }
    }

    /// Synthetic world: rows and snapshots, judged as of any day.
    struct World {
        accounts: Vec<Account>,
        txns: Vec<Transaction>,
        snaps: Vec<BalanceSnapshot>,
    }

    impl World {
        fn new() -> World {
            World {
                accounts: vec![
                    acct("chk", AccountKind::Checking),
                    acct("card", AccountKind::Credit),
                ],
                txns: vec![],
                snaps: vec![],
            }
        }

        fn row(&mut self, account: &str, on: &str, cents: i64) -> &mut Transaction {
            let id = format!("t{}", self.txns.len());
            self.txns.push(Transaction {
                id,
                account_id: account.into(),
                posted: at(on),
                transacted_at: None,
                amount: Money::from_cents(cents),
                description: "DEMO CARD AUTOPAY".into(),
                payee: None,
                category: None,
                category_source: None,
                pending: false,
                flag: TxnFlag::CardPayment,
                raw: "{}".into(),
                source: "plaid".into(),
                pfc_primary: None,
                pfc_detailed: None,
            });
            self.txns.last_mut().unwrap()
        }

        fn pay(&mut self, card: &str, on: &str, cents: i64) {
            self.row("chk", on, -cents);
            self.row(card, on, cents);
        }

        fn snap(&mut self, account: &str, on: &str, cents: i64) {
            self.snaps.push(BalanceSnapshot {
                taken_at: at(on),
                account_id: account.into(),
                balance: Money::from_cents(cents),
                cash: Money::from_cents(cents),
            });
            self.snaps.sort_by_key(|s| s.taken_at);
        }

        fn run(&self, as_of: &str) -> CardPayments {
            forecast(
                &self.accounts,
                &self.txns,
                &self.snaps,
                &HashSet::new(),
                d(as_of),
            )
        }

        fn one(&self, as_of: &str) -> CardPayment {
            let mut c = self.run(as_of);
            assert_eq!(c.payments.len(), 1, "{c:?}");
            c.payments.remove(0)
        }
    }

    /// Paid on the 15th, statement closing 25 days earlier, next due
    /// 2026-10-15 for $800.00 while the card now owes $950.00.
    fn learned(checking: i64) -> World {
        let mut w = World::new();
        w.pay("card", "2026-08-15", 500_00);
        w.pay("card", "2026-09-15", 600_00);
        w.snap("card", "2026-07-21", -500_00);
        w.snap("card", "2026-08-21", -600_00);
        w.snap("card", "2026-09-19", -700_00);
        w.snap("card", "2026-09-20", -800_00);
        w.snap("card", "2026-10-09", -950_00);
        w.snap("chk", "2026-10-09", checking);
        w
    }

    #[test]
    fn estimates_the_statement_not_the_balance() {
        let p = learned(2_000_00).one("2026-10-10");
        assert_eq!(p.due, "2026-10-15");
        assert_eq!(p.days_until, 5);
        assert_eq!(p.closes.as_deref(), Some("2026-09-20"));
        assert_eq!(p.cents, Some(800_00));
        assert_eq!(p.basis, Some(PaymentBasis::Statement));
        assert_eq!(p.available_cents, Some(2_000_00));
        assert_eq!((p.state, p.warn), (CoverState::Covered, false));
    }

    #[test]
    fn a_near_match_finds_the_close_and_the_nearest_wins() {
        let mut w = World::new();
        w.pay("card", "2026-08-15", 500_00);
        w.pay("card", "2026-09-15", 1_000_00);
        w.snap("card", "2026-08-21", -1_005_20); // 25 days before, 0.52% off
        w.snap("card", "2026-08-24", -1_008_00); // 22 days before, 0.8% off
        w.snap("card", "2026-09-20", -800_00);
        w.snap("chk", "2026-10-09", 700_00);
        let p = w.one("2026-10-10");
        assert_eq!(p.closes.as_deref(), Some("2026-09-20"));
        assert_eq!((p.cents, p.warn), (Some(800_00), true));
        // Past 1% it's no match at all.
        w.snaps.retain(|s| s.account_id == "chk");
        w.snap("card", "2026-08-21", -1_011_00);
        assert_eq!(w.one("2026-10-10").closes, None);
    }

    #[test]
    fn short_tight_and_covered_meet_at_their_edges() {
        for (checking, state) in [
            (799_99, CoverState::Short),
            (800_00, CoverState::Tight),
            (999_99, CoverState::Tight),
            (1_000_00, CoverState::Covered),
        ] {
            let p = learned(checking).one("2026-10-10");
            assert_eq!(p.state, state, "{checking}");
            assert_eq!(p.warn, state != CoverState::Covered);
        }
    }

    #[test]
    fn warns_only_within_seven_days() {
        let w = learned(100_00);
        let early = w.one("2026-10-07");
        assert_eq!((early.days_until, early.warn), (8, false));
        // No snapshot of checking by the 8th: nothing to judge from.
        assert_eq!(early.state, CoverState::Unknown);
        let mut w = learned(100_00);
        w.snap("chk", "2026-10-01", 100_00);
        let early = w.one("2026-10-07");
        assert_eq!((early.state, early.warn), (CoverState::Short, false));
        assert!(w.one("2026-10-08").warn);
    }

    #[test]
    fn a_payment_since_the_close_lowers_the_estimate() {
        let mut w = learned(2_000_00);
        w.pay("card", "2026-10-02", 300_00);
        // The off-day payment is 13 days out, so October's is still due.
        let p = w.one("2026-10-10");
        assert_eq!(p.due, "2026-10-15");
        assert_eq!(p.cents, Some(500_00));
    }

    #[test]
    fn never_more_than_the_card_owes_now() {
        let mut w = learned(2_000_00);
        w.snap("card", "2026-10-10", -120_00); // a big refund
        assert_eq!(w.one("2026-10-10").cents, Some(120_00));
    }

    #[test]
    fn before_the_close_there_is_no_amount() {
        let mut w = learned(1_00);
        w.pay("card", "2026-10-15", 800_00);
        let p = w.one("2026-10-16");
        assert_eq!(p.due, "2026-11-15");
        assert_eq!(p.closes.as_deref(), Some("2026-10-21"));
        assert_eq!((p.cents, p.state), (None, CoverState::Unknown));
    }

    #[test]
    fn an_upper_bound_clears_but_never_warns() {
        let mut w = learned(5_000_00);
        w.snaps.retain(|s| s.account_id == "chk");
        w.snap("card", "2026-10-09", -950_00);
        let p = w.one("2026-10-10");
        assert_eq!((p.cents, p.closes), (Some(950_00), None));
        assert_eq!(p.basis, Some(PaymentBasis::Balance));
        assert_eq!(p.state, CoverState::Covered);
        w.snap("chk", "2026-10-10", 10_00);
        let p = w.one("2026-10-10");
        assert_eq!((p.state, p.warn), (CoverState::Unknown, false));
    }

    #[test]
    fn card_credited_first_still_waits_for_the_debit() {
        let mut w = learned(700_00);
        w.row("card", "2026-10-14", 812_34);
        let p = w.one("2026-10-15");
        assert_eq!(p.basis, Some(PaymentBasis::Credited));
        assert_eq!(p.cents, Some(812_34));
        assert!(p.warn);
        // The debit posts: this month is done.
        w.row("chk", "2026-10-16", -812_34);
        assert_eq!(w.one("2026-10-16").due, "2026-11-15");
    }

    #[test]
    fn bank_debited_first_is_paid() {
        let mut w = learned(700_00);
        w.row("chk", "2026-10-14", -800_00);
        assert_eq!(w.one("2026-10-15").due, "2026-11-15");
    }

    #[test]
    fn a_pending_payment_counts_once_and_other_debits_count() {
        let mut w = learned(1_100_00);
        w.row("chk", "2026-10-10", -800_00).pending = true;
        let p = w.one("2026-10-10");
        assert_eq!(p.available_cents, Some(1_100_00));
        assert_eq!(p.state, CoverState::Covered);
        w.row("chk", "2026-10-10", -400_00).pending = true;
        let p = w.one("2026-10-10");
        assert_eq!(p.available_cents, Some(700_00));
        assert_eq!(p.state, CoverState::Short);
    }

    #[test]
    fn cards_on_one_account_share_its_balance_in_due_order() {
        let mut w = learned(1_100_00);
        w.accounts.push(acct("card2", AccountKind::Credit));
        w.pay("card2", "2026-08-12", 200_00);
        w.pay("card2", "2026-09-12", 250_00);
        w.snap("card2", "2026-08-18", -250_00);
        w.snap("card2", "2026-09-17", -400_00);
        w.snap("card2", "2026-10-09", -400_00);
        let c = w.run("2026-10-10");
        let got: Vec<_> = c
            .payments
            .iter()
            .map(|p| (p.card_id.as_str(), p.available_cents, p.state))
            .collect();
        assert_eq!(
            got,
            [
                ("card2", Some(1_100_00), CoverState::Covered),
                ("card", Some(700_00), CoverState::Short),
            ]
        );
    }

    #[test]
    fn due_day_wraps_the_month_end() {
        let mut w = World::new();
        for (on, cents) in [
            ("2026-06-30", 100_00),
            ("2026-07-31", 110_00),
            ("2026-08-31", 120_00),
            ("2026-10-01", 130_00),
        ] {
            w.pay("card", on, cents);
        }
        w.snap("card", "2026-10-20", -90_00);
        assert_eq!(w.one("2026-10-20").due, "2026-10-30");
    }

    #[test]
    fn an_unposted_payment_stays_open_a_week() {
        let w = learned(100_00);
        let p = w.one("2026-10-22");
        assert_eq!((p.days_until, p.warn), (-7, true));
        assert_eq!(w.one("2026-10-23").due, "2026-11-15");
    }

    #[test]
    fn a_card_without_a_pattern_is_named() {
        let mut w = World::new();
        w.pay("card", "2026-09-15", 600_00);
        w.snap("card", "2026-10-09", -50_00);
        let c = w.run("2026-10-10");
        assert!(c.payments.is_empty());
        assert_eq!(c.not_checked[0].card_id, "card");
        // Nothing owed, nothing to say.
        w.snap("card", "2026-10-10", 0);
        assert!(w.run("2026-10-10").not_checked.is_empty());
    }

    #[test]
    fn rejected_pairs_are_not_payments() {
        let w = learned(100_00);
        let rejected = HashSet::from([("t0".to_string(), "t1".to_string())]);
        let c = forecast(&w.accounts, &w.txns, &w.snaps, &rejected, d("2026-10-10"));
        assert!(c.payments.is_empty());
    }

    #[test]
    fn reads_the_store() {
        let s = Store::open_in_memory().unwrap();
        let w = learned(100_00);
        s.upsert_accounts(&w.accounts).unwrap();
        s.upsert_transactions(&w.txns).unwrap();
        for snap in &w.snaps {
            let mut a = w
                .accounts
                .iter()
                .find(|a| a.id == snap.account_id)
                .unwrap()
                .clone();
            a.balance = snap.balance;
            s.record_item_snapshot(&[a], None, snap.taken_at).unwrap();
        }
        let c = card_payments(&s, d("2026-10-10")).unwrap();
        assert_eq!(c, w.run("2026-10-10"));
        assert!(c.payments[0].warn);

        // Upkeep lists it without counting it, and the check-in shows it.
        let up = crate::upkeep::summary(&s, d("2026-10-10")).unwrap();
        assert_eq!((up.card_payments.len(), up.total), (1, 0));
        let checkin = crate::checkin::checkin(
            &s,
            Period::parse("2026-09", d("2026-10-10")).unwrap(),
            d("2026-10-10"),
            at("2026-10-10"),
            None,
            &crate::find::FindOptions { expiring_days: 14 },
        )
        .unwrap();
        let u = &checkin.unusual[0];
        assert_eq!(u.kind, crate::checkin::UnusualKind::CardPayment);
        assert_eq!(u.status.as_deref(), Some("short"));
        assert_eq!((u.cents, u.available_cents), (Some(800_00), Some(100_00)));
        assert_eq!(u.day.as_deref(), Some("2026-10-15"));
    }
}
