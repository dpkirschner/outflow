//! Wire contract: one hand-written fixture per response DTO the API sends,
//! serialized exactly as the routes do and compared to a checked-in snapshot.
//!
//! The same test writes `app/src/contract.gen.ts`, which assigns each fixture
//! to its generated TS type, so the app's `tsc` run checks the real wire JSON
//! against `app/src/types.ts`. Both files regenerate with
//! `UPDATE_TYPES=1 cargo test -p outflow-server contract`.
//!
//! Every value here is invented. Keep it obviously synthetic: this repo is
//! public.

use std::path::PathBuf;

use chrono::NaiveDate;
use outflow_core::balances::{
    AccountBalance, BalancesView, DayTotals, Group, GroupBalance, HoldingRow, PositionPoint,
    PositionRow, Totals,
};
use outflow_core::earn::{CardEarn, EarnEvidence, Rate};
use outflow_core::find::{
    Evidence, FindReport, Finding, FindingKind, OfferEvidence, SubscriptionEvidence,
};
use outflow_core::model::{
    Account, AccountKind, CategorySource, MatchConfidence, MatchStatus, PlaidItem, SyncEntry,
    Transaction, TxnFlag, TxnMatch,
};
use outflow_core::perks::{Cap, CardStatus, Offer, Reward};
use outflow_core::query::{CategorySpend, FlowMonth, MerchantSpend, MovedFlow, MovedLane, TxnPage};
use outflow_core::recurring::{Change, PriceRise, RecurringMerchant, RecurringView};
use outflow_core::stock::{
    AccountChange, ChangeReason, ContributedPoint, ExcludedAccount, GainReason, NetWorthChange,
    PositionChange,
};
use outflow_core::subscriptions::StreamCadence;
use outflow_core::{ActivityRow, Money};
use serde::Serialize;

use crate::match_routes::MatchView;
use crate::plaid_routes::ExchangeResult;
use crate::routes::CategorizeResult;
use crate::sync::{LegReport, SyncReport};

/// 2026-01-15T00:00:00Z, the anchor every synthetic timestamp hangs off.
const T0: i64 = 1_768_435_200;
const DAY: i64 = 86_400;

fn m(cents: i64) -> Money {
    Money::from_cents(cents)
}

fn account() -> Account {
    Account {
        id: "acct-demo-card".into(),
        org: "Demo Bank".into(),
        name: "Demo Rewards Card (0000)".into(),
        kind: AccountKind::Credit,
        balance: m(-12_345),
        currency: "USD".into(),
        last_synced: T0,
        source: "plaid".into(),
        nickname: Some("Test card".into()),
        hidden: false,
        item_id: None,
        kind_from_bank: None,
    }
}

fn checking() -> Account {
    Account {
        id: "acct-demo-checking".into(),
        org: "Demo Bank".into(),
        name: "Demo Checking (1111)".into(),
        kind: AccountKind::Checking,
        balance: m(250_000),
        currency: "USD".into(),
        last_synced: T0,
        source: "plaid".into(),
        nickname: None,
        hidden: false,
        item_id: None,
        kind_from_bank: None,
    }
}

fn transaction() -> Transaction {
    Transaction {
        id: "txn-demo-001".into(),
        account_id: "acct-demo-card".into(),
        posted: T0,
        transacted_at: Some(T0 - DAY),
        amount: m(-1_234),
        description: "EXAMPLE COFFEE CO #42".into(),
        payee: Some("Example Coffee Co".into()),
        category: Some("Dining".into()),
        category_source: Some(CategorySource::Rule),
        pending: false,
        flag: TxnFlag::Spending,
        raw: "{}".into(),
        pfc_primary: None,
        pfc_detailed: None,
        source: "plaid".into(),
    }
}

fn payment_leg(id: &str, account_id: &str, cents: i64) -> Transaction {
    Transaction {
        id: id.into(),
        account_id: account_id.into(),
        posted: T0 + DAY,
        transacted_at: None,
        amount: m(cents),
        description: "DEMO CARD PAYMENT".into(),
        payee: None,
        category: None,
        category_source: None,
        pending: true,
        flag: TxnFlag::CardPayment,
        raw: "{}".into(),
        pfc_primary: None,
        pfc_detailed: None,
        source: "plaid".into(),
    }
}

fn txn_page() -> TxnPage {
    TxnPage {
        total: 2,
        total_cents: -1_234 - 50_000,
        items: vec![
            transaction().into(),
            payment_leg("txn-demo-002", "acct-demo-checking", -50_000).into(),
        ],
    }
}

fn category_spend() -> CategorySpend {
    CategorySpend {
        category: Some("Groceries".into()),
        total_cents: -45_600,
        count: 7,
    }
}

fn merchant_spend() -> MerchantSpend {
    MerchantSpend {
        merchant: "Sample Grocer".into(),
        total_cents: -45_600,
        count: 7,
    }
}

fn in_source() -> outflow_core::InSource {
    outflow_core::InSource {
        merchant: "sample employer payroll".into(),
        name: "Sample Employer Payroll".into(),
        total_cents: 310_000,
        count: 2,
        uncategorized_cents: 0,
    }
}

fn chart_view() -> outflow_core::ChartView {
    use outflow_core::{ChartHeadline, ChartMetric, ChartPoint, ChartStep, ChartView};
    let point = |key: &str, cents: i64, highlighted: bool| ChartPoint {
        key: key.into(),
        cents,
        highlighted,
        usual_cents: None,
        change: None,
    };
    ChartView {
        metric: ChartMetric::Spending,
        step: ChartStep::Month,
        title: "Spending".into(),
        range_label: "Last 3 months".into(),
        points: vec![
            point("2026-09", 210_000, false),
            point("2026-10", 245_000, true),
            point("2026-11", 80_000, false),
        ],
        partial_key: Some("2026-11".into()),
        headline: ChartHeadline {
            label: "Oct 2026".into(),
            cents: Some(245_000),
            change_cents: None,
            change_label: None,
        },
    }
}

fn series_month() -> outflow_core::SeriesMonth {
    outflow_core::SeriesMonth {
        year: 2026,
        month: 10,
        cents: -48_250,
    }
}

fn flow_month() -> FlowMonth {
    FlowMonth {
        year: 2026,
        month: 1,
        in_cents: 500_000,
        in_uncategorized_cents: 15_000,
        out_cents: 310_000,
        refunds_cents: 2_500,
        moved: MovedLane {
            card_payment_cents: 120_000,
            card_payment_bank_cents: 120_000,
            card_payment_card_cents: 118_000,
            invest: MovedFlow {
                out_cents: 50_000,
                in_cents: 0,
            },
            save: MovedFlow {
                out_cents: 20_000,
                in_cents: 5_000,
            },
            loan_paydown: MovedFlow {
                out_cents: 30_000,
                in_cents: 0,
            },
            between: MovedFlow {
                out_cents: 10_000,
                in_cents: 10_000,
            },
        },
        earned_minus_spent_cents: 190_000,
        saved_cents: 95_000,
        gap_cents: 95_000,
    }
}

fn recurring_merchant() -> RecurringMerchant {
    RecurringMerchant {
        merchant: "example coffee co".into(),
        name: "Example Coffee Co".into(),
        cadence: StreamCadence::FewPerWeek,
        count: 36,
        median_cents: 650,
        monthly_cents: 7_800,
        change: Change::Up,
        change_pct: Some(31.5),
        change_base_cents: Some(7_605),
        late_since: None,
        year_cents: 88_900,
        prior_year_cents: Some(71_200),
        recent_charges: Vec::new(),
        gap_days: 2,
        first_seen: T0 - 330 * DAY,
        last_seen: T0,
        spark_cents: vec![7_100, 7_400, 7_900, 7_600, 10_000, 3_200],
        category: Some("Dining".into()),
        account_id: "acct-demo-card".into(),
        steady_cents: None,
        price_rise: None,
    }
}

fn recurring_view() -> RecurringView {
    let mut ignored = recurring_merchant();
    ignored.merchant = "sample parking".into();
    ignored.name = "SAMPLE PARKING 0042".into();
    ignored.change = Change::Steady;
    ignored.change_pct = None;
    ignored.change_base_cents = None;
    ignored.category = None;
    ignored.cadence = StreamCadence::Monthly;
    ignored.steady_cents = Some(2_000);
    let mut slow = recurring_merchant();
    slow.merchant = "sample groomer".into();
    slow.name = "Sample Groomer".into();
    slow.cadence = StreamCadence::EveryFewMonths;
    slow.gap_days = 61;
    slow.count = 6;
    slow.median_cents = 8_000;
    slow.monthly_cents = 4_000;
    slow.change = Change::Late;
    slow.change_pct = Some(12.5);
    slow.change_base_cents = Some(8_000);
    slow.late_since = Some(T0 - 5 * DAY);
    slow.prior_year_cents = None;
    slow.year_cents = 49_000;
    slow.recent_charges = (0..6)
        .map(|i| outflow_core::recurring::Charge {
            at: T0 - (100 + (5 - i) * 61) * DAY,
            cents: 8_000 + i * 200,
        })
        .collect();
    slow.spark_cents = vec![0, 9_000, 0, 0, 0, 0];
    slow.category = Some("Pets".into());
    RecurringView {
        month: "2026-11".into(),
        since: NaiveDate::from_ymd_opt(2025, 12, 1).unwrap(),
        until: NaiveDate::from_ymd_opt(2026, 11, 30).unwrap(),
        in_progress: true,
        monthly_total_cents: 7_800,
        items: vec![recurring_merchant(), slow],
        ignored: vec![ignored],
    }
}

fn categories_vs_usual() -> outflow_core::CategoriesVsUsual {
    use outflow_core::checkin::*;
    use outflow_core::{Period, PeriodKind};
    let row = |category: Option<&str>, total_cents, count, usual_cents, change| CategoryVsUsual {
        category: category.map(Into::into),
        total_cents,
        count,
        usual_cents,
        change,
    };
    CategoriesVsUsual {
        period: Period::containing(
            PeriodKind::Month,
            NaiveDate::from_ymd_opt(2026, 10, 1).unwrap(),
        ),
        label: "2026-10".into(),
        periods: 12,
        to_date: None,
        items: vec![
            row(
                Some("Home Demo"),
                42_000,
                3,
                Some(6_000),
                Some(CategoryChange::Up),
            ),
            row(
                Some("Dining Demo"),
                6_000,
                4,
                Some(19_200),
                Some(CategoryChange::Down),
            ),
            row(Some("Groceries Demo"), 38_200, 4, Some(38_200), None),
            row(None, 1_500, 1, None, None),
        ],
    }
}

fn checkin() -> outflow_core::CheckIn {
    use outflow_core::checkin::*;
    let mut up = Unusual {
        kind: UnusualKind::RecurringUp,
        label: "SAMPLE STREAMING".into(),
        cents: Some(2_299),
        usual_cents: Some(1_549),
        change_pct: Some(48.4),
        merchant: Some("sample streaming".into()),
        txn_id: None,
        account_id: Some("acct-demo-checking".into()),
        day: None,
        month: Some("2026-10".into()),
        item_id: None,
        status: None,
        bank: None,
        available_cents: None,
        count: None,
        gap_days: Some(30),
        per_charge: false,
        impact_cents: Some(750),
        minor: true,
        finding_kind: None,
        finding_key: None,
        action: None,
    };
    let mut late = up.clone();
    late.kind = UnusualKind::Late;
    late.label = "SAMPLE GROOMER".into();
    late.cents = Some(8_000);
    late.usual_cents = None;
    late.change_pct = None;
    late.merchant = Some("sample groomer".into());
    late.day = Some("2026-07-14".into());
    late.month = None;
    late.gap_days = Some(61);
    late.impact_cents = Some(4_000);
    late.minor = false;
    late.change_pct = Some(-40.0);
    late.month = Some("2026-07".into());
    let mut large = up.clone();
    large.kind = UnusualKind::LargeCharge;
    large.label = "SAMPLE FURNITURE".into();
    large.cents = Some(120_000);
    large.usual_cents = Some(18_250);
    large.change_pct = None;
    large.merchant = Some("sample furniture".into());
    large.txn_id = Some("txn-demo-1".into());
    large.day = Some("2026-10-12".into());
    large.month = None;
    large.gap_days = None;
    large.impact_cents = Some(120_000);
    large.minor = false;
    up.account_id = None;
    let mut found = large.clone();
    found.kind = UnusualKind::Finding;
    found.label = "Sample Outfitters".into();
    found.cents = Some(3_000);
    found.usual_cents = None;
    found.merchant = None;
    found.txn_id = None;
    found.account_id = None;
    found.day = Some("2026-10-20".into());
    found.impact_cents = Some(3_000);
    found.finding_kind = Some(outflow_core::FindingKind::WrongCard);
    found.finding_key = Some("wrong_card:0000:sample-outfitters".into());
    found.action = Some(
        "Charge Sample Outfitters to the Demo Issuer card ending 0000 until 2027-01-31".into(),
    );
    let p = outflow_core::Period::parse("2026-10", NaiveDate::from_ymd_opt(2026, 11, 7).unwrap())
        .unwrap();
    CheckIn {
        period: p,
        label: "2026-10".into(),
        in_progress: false,
        net_worth: NetWorthSummary {
            start_cents: Some(17_105_698),
            end_cents: Some(18_288_775),
            start_at: Some(1_790_794_800),
            end_at: Some(1_793_473_200),
            change_cents: Some(1_183_077),
            change_bp: Some(691),
            reason: None,
            markets_cents: Some(713_884),
            moved_in_cents: Some(0),
            earned_minus_spent_cents: Some(300_000),
            other_cents: Some(169_193),
            excluded: vec!["Demo 401(k)".into()],
            partial_start: false,
        },
        flow: FlowSummary {
            in_cents: 600_000,
            out_cents: 412_345,
            earned_minus_spent_cents: 187_655,
            saved_cents: 100_000,
            gap_cents: 87_655,
        },
        usual: Usual {
            periods: 12,
            in_cents: Some(600_000),
            out_cents: Some(380_000),
            earned_minus_spent_cents: Some(220_000),
            saved_cents: Some(100_000),
            net_worth_periods: 1,
            net_worth_change_cents: None,
            to_date: None,
        },
        versus: Some(Versus {
            figure: VersusFigure::EarnedMinusSpent,
            cents: 187_655,
            usual_cents: 220_000,
            diff_cents: -32_345,
            far: false,
            outside: false,
            worse: true,
            in_diff_cents: Some(0),
            contributors: vec![],
        }),
        unusual: vec![large, late, found, up],
        not_checked: vec![NotChecked {
            check: Check::LargeCharges,
            reason: NotCheckedReason::ShortHistory,
        }],
        months: vec![
            MonthMark {
                month: "2026-08".into(),
                outside: true,
                worse: true,
            },
            MonthMark {
                month: "2026-09".into(),
                outside: false,
                worse: false,
            },
        ],
    }
}

fn holding_row() -> HoldingRow {
    HoldingRow {
        security_id: "sec-demo-fund".into(),
        label: "DEMO".into(),
        name: "Demo Total Market Fund".into(),
        sec_type: "etf".into(),
        is_cash: false,
        quantity: "12.3456".into(),
        price: "101.25".into(),
        value: m(125_000),
        cost_basis: Some(m(100_000)),
        gain: Some(m(25_000)),
        share_bp: 8_000,
    }
}

fn balances_view() -> BalancesView {
    let brokerage = Account {
        id: "acct-demo-brokerage".into(),
        org: "Demo Brokerage".into(),
        name: "Demo Brokerage (2222)".into(),
        kind: AccountKind::Investment,
        balance: m(156_250),
        currency: "USD".into(),
        last_synced: T0,
        source: "plaid".into(),
        nickname: None,
        hidden: false,
        item_id: None,
        kind_from_bank: None,
    };
    let cash_row = HoldingRow {
        security_id: "sec-demo-mmf".into(),
        label: "Demo Money Market".into(),
        name: "Demo Money Market".into(),
        sec_type: "cash".into(),
        is_cash: true,
        quantity: "31250".into(),
        price: "1".into(),
        value: m(31_250),
        cost_basis: None,
        gain: None,
        share_bp: 2_000,
    };
    BalancesView {
        totals: Totals {
            net_worth: m(393_905),
            cash: m(250_000),
            invested: m(156_250),
            uninvested: m(31_250),
            credit: m(-12_345),
            loans: m(0),
            other: m(0),
        },
        groups: vec![
            GroupBalance {
                group: Group::Investments,
                total: m(156_250),
                accounts: vec![AccountBalance {
                    account: brokerage,
                    group: Group::Investments,
                    cash: m(31_250),
                    invested: m(125_000),
                    cash_bp: 2_000,
                    idle_cash: true,
                    holdings: vec![holding_row(), cash_row],
                }],
            },
            GroupBalance {
                group: Group::Credit,
                total: m(-12_345),
                accounts: vec![AccountBalance {
                    account: account(),
                    group: Group::Credit,
                    cash: m(0),
                    invested: m(0),
                    cash_bp: 0,
                    idle_cash: false,
                    holdings: vec![],
                }],
            },
        ],
    }
}

fn net_worth_change() -> NetWorthChange {
    let start = Totals {
        net_worth: m(380_000),
        cash: m(240_000),
        invested: m(150_000),
        uninvested: m(30_000),
        credit: m(-10_000),
        loans: m(0),
        other: m(0),
    };
    let row =
        |id: &str, group: Group, s: i64, e: i64, gain: Option<i64>, reason: Option<GainReason>| {
            AccountChange {
                account_id: id.into(),
                account: format!("Demo {id} (0000)"),
                group,
                start: m(s),
                end: m(e),
                start_at: T0,
                end_at: T0 + 30 * DAY,
                partial_start: false,
                change: Some(m(e - s)),
                change_reason: None,
                contributions: gain.map(|_| m(2_500)),
                gain: gain.map(m),
                gain_reason: reason,
            }
        };
    NetWorthChange {
        start,
        end: day_totals_breakdown(),
        start_at: Some(T0),
        end_at: Some(T0 + 30 * DAY),
        partial_start: false,
        change: Some(m(13_905)),
        change_bp: Some(365),
        reason: None,
        markets: Some(m(3_750)),
        moved_in: Some(m(1_000)),
        earned_minus_spent: Some(m(8_000)),
        other: Some(m(1_155)),
        excluded: vec![ExcludedAccount {
            account_id: "k401".into(),
            account: "Demo k401 (0000)".into(),
            change: m(0),
            reason: GainReason::ContributionsUnknown,
        }],
        accounts: vec![
            row(
                "brk",
                Group::Investments,
                150_000,
                156_250,
                Some(3_750),
                None,
            ),
            row(
                "k401",
                Group::Investments,
                0,
                0,
                None,
                Some(GainReason::ContributionsUnknown),
            ),
            AccountChange {
                change: None,
                change_reason: Some(ChangeReason::OneSnapshot),
                ..row("chk", Group::Cash, 250_000, 250_000, None, None)
            },
        ],
        contributed: vec![ContributedPoint {
            day: "2026-01-15".into(),
            invested: m(156_250),
            contributed: m(152_500),
        }],
        contributed_complete: false,
    }
}

fn position_change() -> PositionChange {
    PositionChange {
        account_ids: vec!["acct-brokerage".into(), "acct-ira".into()],
        account: "Demo Brokerage (0000), Demo IRA (1111)".into(),
        security_id: "sec-vti".into(),
        ticker: Some("VTI".into()),
        label: "VTI".into(),
        name: "Demo Total Market ETF".into(),
        is_cash: false,
        start_quantity: "14".into(),
        end_quantity: "14.5".into(),
        price: Some("260".into()),
        priced_at: Some(T0 + 30 * DAY),
        price_as_of: Some("2026-02-13".into()),
        start_value: m(350_000),
        end_value: m(377_000),
        contributions: Some(m(12_500)),
        gain: Some(m(14_500)),
        gain_bp: Some(400),
        gain_reason: None,
        change_reason: None,
        partial_start: false,
        sold: false,
        cost_basis: None,
        unrealized_gain: None,
        unrealized_bp: None,
    }
}

fn day_totals_breakdown() -> Totals {
    Totals {
        net_worth: m(393_905),
        cash: m(250_000),
        invested: m(156_250),
        uninvested: m(31_250),
        credit: m(-12_345),
        loans: m(0),
        other: m(0),
    }
}

fn day_totals() -> DayTotals {
    DayTotals {
        day: "2026-01-15".into(),
        net_worth: m(393_905),
        cash: m(250_000),
        invested: m(156_250),
        uninvested: m(31_250),
        credit: m(-12_345),
        loans: m(0),
        other: m(0),
    }
}

fn position_row() -> PositionRow {
    PositionRow {
        account_id: "acct-demo-brokerage".into(),
        account: "Demo Brokerage (2222)".into(),
        security_id: "sec-demo-fund".into(),
        ticker: Some("DEMO".into()),
        label: "DEMO".into(),
        name: "Demo Total Market Fund".into(),
        sec_type: "etf".into(),
        is_cash: false,
        cusip: Some("000000000".into()),
        isin: None,
        currency: Some("USD".into()),
        quantity: "12.3456".into(),
        price: "101.25".into(),
        price_as_of: Some("2026-01-14".into()),
        close_price: Some("101.10".into()),
        close_price_as_of: Some("2026-01-14".into()),
        value: m(125_000),
        cost_basis: Some(m(100_000)),
        unit_cost: Some("81.0005".into()),
        gain: Some(m(25_000)),
        gain_bp: Some(2_500),
        share_bp: 8_000,
        synced_at: Some(T0),
    }
}

fn position_point() -> PositionPoint {
    PositionPoint {
        taken_at: T0,
        day: "2026-01-15".into(),
        account_id: "acct-demo-brokerage".into(),
        account: "Demo Brokerage (2222)".into(),
        security_id: "sec-demo-fund".into(),
        label: "DEMO".into(),
        quantity: "12.3456".into(),
        price: Some("101.25".into()),
        value: m(125_000),
        cost_basis: None,
        gain: None,
    }
}

fn activity_row() -> ActivityRow {
    ActivityRow {
        id: "inv-demo-001".into(),
        date: "2026-01-10".into(),
        account_id: "acct-demo-brokerage".into(),
        account: "Demo Brokerage (2222)".into(),
        security_id: Some("sec-demo-fund".into()),
        ticker: Some("DEMO".into()),
        label: "DEMO".into(),
        name: "BUY DEMO TOTAL MARKET FUND".into(),
        txn_type: "buy".into(),
        subtype: "buy".into(),
        quantity: "2.5".into(),
        price: "100.00".into(),
        amount: m(-25_000),
        fees: Some(m(0)),
        currency: Some("USD".into()),
        cancel_txn_id: None,
    }
}

fn offer(reward: Reward, cap: Cap) -> Offer {
    Offer {
        merchant: "Sample Outfitters".into(),
        reward,
        min: Some(m(5_000)),
        uses: Some(1),
        cap,
        single: true,
        per_year: false,
        added: false,
        starts: Some(T0 - 2 * DAY),
        expires: T0 + 30 * DAY,
        patterns: vec!["SAMPLE OUTFITTERS".into()],
        note: None,
    }
}

fn find_report() -> FindReport {
    FindReport {
        window: outflow_core::Period {
            kind: outflow_core::PeriodKind::Custom,
            start: chrono::NaiveDate::from_ymd_opt(2025, 2, 1).unwrap(),
            end: chrono::NaiveDate::from_ymd_opt(2026, 2, 1).unwrap(),
        },
        cards: vec![
            CardStatus {
                issuer: "Demo Issuer".into(),
                mask: "0000".into(),
                account_id: Some("acct-demo-card".into()),
                problem: None,
                offers: 2,
                added: 1,
                expired: 0,
                earn: true,
            },
            CardStatus {
                issuer: "Demo Issuer".into(),
                mask: "9999".into(),
                account_id: None,
                problem: Some("no account name ends in (9999)".into()),
                offers: 0,
                added: 0,
                expired: 0,
                earn: false,
            },
        ],
        notes: vec!["card choice leaves out cards with no [earn] table: 9999".into()],
        findings: vec![
            Finding {
                kind: FindingKind::CardChoice,
                key: "card_choice::food-and-drink-groceries".into(),
                subject: "Food and drink groceries".into(),
                card_mask: Some("0000".into()),
                est_cents_per_year: 4_500,
                est_points_per_year: 0,
                est_value_cents_per_year: 4_500,
                txn_ids: vec!["txn-demo-006".into()],
                action: "Charge food and drink groceries to the Demo Issuer card ending 0000"
                    .into(),
                evidence: Evidence::Earn(EarnEvidence {
                    category: "FOOD_AND_DRINK_GROCERIES".into(),
                    cards: vec![
                        CardEarn {
                            issuer: "Demo Issuer".into(),
                            mask: "0000".into(),
                            spend_cents: 0,
                            charges: 0,
                            rate: Rate::from_thousandths(4_000),
                            cents_per_point: Some(Rate::from_thousandths(1_250)),
                            return_bp: 500,
                            cap_left_cents: Some(2_500_000),
                            earned_cents: 0,
                        },
                        CardEarn {
                            issuer: "Demo Bank".into(),
                            mask: "1111".into(),
                            spend_cents: 150_000,
                            charges: 1,
                            rate: Rate::from_thousandths(2_000),
                            cents_per_point: None,
                            return_bp: 200,
                            cap_left_cents: None,
                            earned_cents: 3_000,
                        },
                    ],
                }),
            },
            Finding {
                kind: FindingKind::AddOffer,
                key: "add_offer:0000:sample-outfitters".into(),
                subject: "Sample Outfitters".into(),
                card_mask: Some("0000".into()),
                est_cents_per_year: 3_000,
                est_points_per_year: 0,
                est_value_cents_per_year: 3_000,
                txn_ids: vec!["txn-demo-004".into(), "txn-demo-005".into()],
                action: "Add the Sample Outfitters offer to the Demo Issuer card ending 0000 \
                         (expires 2026-02-14)"
                    .into(),
                evidence: Evidence::Offer(OfferEvidence {
                    issuer: "Demo Issuer".into(),
                    offer: offer(Reward::Back(m(3_000)), Cap::None),
                    days_left: 30,
                    charges: 2,
                    last_charge: Some(T0 - 10 * DAY),
                    typical_charge_cents: Some(6_000),
                    matched_merchants: vec!["SAMPLE OUTFITTERS".into()],
                }),
            },
            Finding {
                kind: FindingKind::Expiring,
                key: "expiring:0000:sample-outfitters".into(),
                subject: "Sample Outfitters".into(),
                card_mask: Some("0000".into()),
                est_cents_per_year: 0,
                est_points_per_year: 3_000,
                est_value_cents_per_year: 3_750,
                txn_ids: vec!["txn-demo-004".into()],
                action: "Use the Sample Outfitters offer on the Demo Issuer card ending 0000 \
                         by 2026-01-19"
                    .into(),
                evidence: Evidence::Offer(OfferEvidence {
                    issuer: "Demo Issuer".into(),
                    offer: offer(Reward::PtsPerDollar(3), Cap::Points(3_000)),
                    days_left: 4,
                    charges: 1,
                    last_charge: Some(T0 - 10 * DAY),
                    typical_charge_cents: Some(6_000),
                    matched_merchants: vec!["SAMPLE OUTFITTERS".into()],
                }),
            },
            subscription_finding(
                FindingKind::Subscription,
                "sample stream",
                "Sample Stream",
                1_599,
                None,
                None,
            ),
            subscription_finding(
                FindingKind::PriceRise,
                "sample music",
                "Sample Music",
                1_499,
                Some(PriceRise {
                    from_cents: 1_099,
                    to_cents: 1_499,
                    since: T0 - 5 * DAY,
                }),
                None,
            ),
        ],
        dismissed: vec![],
        reviewed: vec![subscription_finding(
            FindingKind::Subscription,
            "sample news",
            "Sample News",
            1_000,
            None,
            Some(T0 - 30 * DAY),
        )],
    }
}

fn subscription_finding(
    kind: FindingKind,
    merchant: &str,
    name: &str,
    charge_cents: i64,
    price_rise: Option<PriceRise>,
    reviewed_at: Option<i64>,
) -> Finding {
    let est = match price_rise {
        Some(p) => 12 * (p.to_cents - p.from_cents),
        None => 12 * charge_cents,
    };
    Finding {
        kind,
        key: format!(
            "{}::{}{}",
            kind.as_str(),
            merchant.replace(' ', "-"),
            // A price rise's key carries the day it began (T0 - 5 days).
            if price_rise.is_some() {
                ":2026-01-10"
            } else {
                ""
            }
        ),
        subject: name.into(),
        card_mask: Some("0000".into()),
        est_cents_per_year: est,
        est_points_per_year: 0,
        est_value_cents_per_year: est,
        txn_ids: vec!["txn-demo-007".into()],
        action: match price_rise {
            Some(_) => format!("{name} went up: check the plan is still worth it"),
            None => format!("Review {name}: still worth it?"),
        },
        evidence: Evidence::Subscription(SubscriptionEvidence {
            merchant: merchant.into(),
            name: name.into(),
            cadence: StreamCadence::Monthly,
            charge_cents,
            per_year: 12,
            price_rise,
            last_charge: T0 - 5 * DAY,
            account_id: "acct-demo-card".into(),
            reviewed_at,
        }),
    }
}

fn sync_report() -> SyncReport {
    SyncReport {
        legs: vec![
            LegReport {
                source: "plaid:Demo Bank".into(),
                added: 12,
                updated: 3,
                error: None,
                warning: Some("holdings: demo warning".into()),
            },
            LegReport {
                source: "plaid:Demo Brokerage".into(),
                added: 0,
                updated: 0,
                error: Some("ITEM_LOGIN_REQUIRED: demo error".into()),
                warning: None,
            },
        ],
        flags_applied: 4,
        categorized: 9,
        matches_auto: 1,
        matches_proposed: 2,
    }
}

fn sync_entry() -> SyncEntry {
    SyncEntry {
        id: 7,
        started: T0,
        finished: Some(T0 + 5),
        source: "plaid:Demo Bank".into(),
        added: Some(12),
        updated: Some(3),
        note: None,
    }
}

fn plaid_item() -> PlaidItem {
    PlaidItem {
        item_id: "item-demo-001".into(),
        institution: "Demo Bank".into(),
        cursor: Some("cursor-demo".into()),
        status: "login_required".into(),
        created: T0 - 90 * DAY,
        last_synced: None,
        investments_consent: true,
    }
}

fn match_view() -> MatchView {
    MatchView {
        m: TxnMatch {
            id: 3,
            bank_txn_id: "txn-demo-002".into(),
            card_txn_id: "txn-demo-006".into(),
            status: MatchStatus::Proposed,
            confidence: MatchConfidence::Medium,
            reason: Some("same amount, 1 day apart".into()),
            created: T0 + DAY,
        },
        bank: Some(payment_leg("txn-demo-002", &checking().id, -50_000)),
        card: None,
    }
}

fn card_payment() -> outflow_core::CardPayment {
    outflow_core::CardPayment {
        card_id: "acct-demo-card".into(),
        card: "Demo Card".into(),
        bank_id: checking().id,
        bank: "Demo Checking".into(),
        due: "2026-10-15".into(),
        days_until: 5,
        cents: Some(80_000),
        basis: Some(outflow_core::PaymentBasis::Statement),
        closes: Some("2026-09-20".into()),
        available_cents: Some(70_000),
        state: outflow_core::CoverState::Short,
        warn: true,
    }
}

fn card_payments() -> outflow_core::CardPayments {
    outflow_core::CardPayments {
        as_of: "2026-10-10".into(),
        warn_days: 7,
        payments: vec![card_payment()],
        not_checked: vec![outflow_core::UncheckedCard {
            card_id: "acct-demo-card-2".into(),
            card: "Demo Store Card".into(),
        }],
    }
}

fn upkeep() -> outflow_core::Upkeep {
    outflow_core::Upkeep {
        connections: vec![outflow_core::ConnectionIssue {
            item_id: "item-demo-001".into(),
            institution: "Demo Bank".into(),
            status: "login_required".into(),
        }],
        proposed_matches: 2,
        card_payments: vec![card_payment()],
        last_synced: Some(T0 + DAY),
        total: 3,
    }
}

fn category_edit() -> outflow_core::CategoryEdit {
    outflow_core::CategoryEdit {
        rule_id: Some(12),
        past: 14,
        undo: outflow_core::CategoryUndo {
            category: "Coffee".into(),
            prev_category: Some("Dining".into()),
            prev_source: Some(CategorySource::Plaid),
            rule: Some(outflow_core::RuleUndo {
                id: 12,
                prev_category: None,
            }),
        },
    }
}

fn past_edit() -> outflow_core::PastEdit {
    outflow_core::PastEdit {
        changed: 1,
        undo: outflow_core::PastUndo {
            category: "Coffee".into(),
            rows: vec![outflow_core::CategoryPrior {
                txn_id: "txn-demo-002".into(),
                category: Some("Dining".into()),
                source: Some(CategorySource::Plaid),
            }],
        },
    }
}

fn group_edit() -> outflow_core::GroupEdit {
    outflow_core::GroupEdit {
        changed: 2,
        rule_id: Some(7),
        undo: outflow_core::GroupUndo {
            flag: TxnFlag::Save,
            rows: vec![outflow_core::FlagPrior {
                txn_id: "txn-demo-002".into(),
                flag: TxnFlag::Invest,
                overridden: false,
            }],
            rule: Some(outflow_core::FlagRuleUndo {
                id: 7,
                prev_flag: None,
            }),
        },
    }
}

fn reset_preview() -> outflow_core::ResetPreview {
    outflow_core::ResetPreview {
        transactions: 1_200,
        oldest_day: Some("2024-01-15".into()),
        refetch_days: 90,
        refetch_from: "2025-10-17".into(),
        lost_for_good: 1_050,
        manual_categories: 14,
        decided_matches: 6,
        accounts: 4,
        nicknamed_accounts: 1,
        hidden_accounts: 1,
    }
}

fn categorize_result() -> CategorizeResult {
    CategorizeResult {
        rule: 18,
        remaining: 5,
    }
}

fn exchange_result() -> ExchangeResult {
    ExchangeResult {
        item_id: "item-demo-002".into(),
        institution: "Demo Credit Union".into(),
        added: 40,
        updated: 0,
        sync_error: None,
    }
}

/// `(TS type name, pretty JSON)` for every response DTO, in snapshot order.
/// Array routes (`Vec<T>`) are covered by one `T`.
fn entries() -> Vec<(&'static str, String)> {
    fn j<T: Serialize>(v: T) -> String {
        serde_json::to_string_pretty(&v).expect("serialize fixture")
    }
    vec![
        // routes.rs
        ("Account", j(account())),
        ("Transaction", j(transaction())),
        ("TxnPage", j(txn_page())),
        ("CategorySpend", j(category_spend())),
        ("MerchantSpend", j(merchant_spend())),
        ("FlowMonth", j(flow_month())),
        ("InSource", j(in_source())),
        ("SeriesMonth", j(series_month())),
        ("ChartView", j(chart_view())),
        ("CheckIn", j(checkin())),
        ("CategoriesVsUsual", j(categories_vs_usual())),
        ("RecurringView", j(recurring_view())),
        ("BalancesView", j(balances_view())),
        ("DayTotals", j(day_totals())),
        ("NetWorthChange", j(net_worth_change())),
        ("PositionChange", j(position_change())),
        ("PositionRow", j(position_row())),
        ("PositionPoint", j(position_point())),
        ("ActivityRow", j(activity_row())),
        ("SyncEntry", j(sync_entry())),
        ("SyncReport", j(sync_report())),
        ("Upkeep", j(upkeep())),
        ("CardPayments", j(card_payments())),
        (
            "BuildInfo",
            j(outflow_core::BuildInfo {
                version: Some("v2026.11.0".into()),
            }),
        ),
        ("ResetPreview", j(reset_preview())),
        ("CategorizeResult", j(categorize_result())),
        ("CategoryEdit", j(category_edit())),
        ("PastEdit", j(past_edit())),
        ("GroupEdit", j(group_edit())),
        // find_routes.rs
        ("FindReport", j(find_report())),
        // plaid_routes.rs
        ("PlaidItem", j(plaid_item())),
        ("ExchangeResult", j(exchange_result())),
        // match_routes.rs
        ("MatchView", j(match_view())),
    ]
}

fn indent(json: &str, by: &str) -> String {
    json.lines()
        .enumerate()
        .map(|(i, l)| {
            if i == 0 {
                l.to_owned()
            } else {
                format!("{by}{l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_json(entries: &[(&str, String)]) -> String {
    let body = entries
        .iter()
        .map(|(name, json)| format!("  \"{name}\": {}", indent(json, "  ")))
        .collect::<Vec<_>>()
        .join(",\n");
    format!("{{\n{body}\n}}\n")
}

fn lower_camel(name: &str) -> String {
    let mut c = name.chars();
    match c.next() {
        Some(f) => f.to_ascii_lowercase().to_string() + c.as_str(),
        None => String::new(),
    }
}

fn render_ts(entries: &[(&str, String)]) -> String {
    let mut names: Vec<&str> = entries.iter().map(|(n, _)| *n).collect();
    names.sort_unstable();
    let mut out = String::from(
        "// GENERATED by server/src/contract.rs from server/contract/responses.json.\n\
         // Do not edit. Regenerate: UPDATE_TYPES=1 cargo test -p outflow-server contract\n\
         //\n\
         // Each constant is a synthetic fixture exactly as the API serializes it,\n\
         // typed with the generated DTO type, so `tsc` fails when the two drift.\n\n",
    );
    out.push_str("import type {\n");
    for n in &names {
        out.push_str(&format!("  {n},\n"));
    }
    out.push_str("} from \"./types\";\n");
    for (name, json) in entries {
        out.push_str(&format!(
            "\nexport const {}: {name} = {json};\n",
            lower_camel(name)
        ));
    }
    out
}

fn repo_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel)
}

#[test]
fn contract_snapshot() {
    let entries = entries();
    let files = [
        (repo_path("contract/responses.json"), render_json(&entries)),
        (repo_path("../app/src/contract.gen.ts"), render_ts(&entries)),
    ];
    if std::env::var_os("UPDATE_TYPES").is_some() {
        for (path, want) in &files {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).expect("create snapshot dir");
            }
            std::fs::write(path, want).expect("write contract snapshot");
        }
        return;
    }
    for (path, want) in &files {
        let have = std::fs::read_to_string(path).unwrap_or_default();
        assert!(
            &have == want,
            "{} is stale: a response DTO's wire shape changed. Review the diff, \
             then regenerate with:\n  UPDATE_TYPES=1 cargo test -p outflow-server contract",
            path.display()
        );
    }
}
