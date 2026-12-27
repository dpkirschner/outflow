# Data model

## Money

**Always `i64` minor units (cents). Never floats.** Sign convention: **outflows
are negative**, inflows positive. Parse decimal strings with
`Money::from_decimal_str` (rounds the 3rd decimal). Plaid amounts arrive as
JSON doubles — they go through `serde_json::Number::to_string()` (shortest
round-trip representation, exact for bank decimals) into the same parser, then
**negate** (Plaid positive = money out). `Money` is a serde-transparent
newtype, so it serializes as a bare JSON **number** — the frontend receives
every amount as integer cents. See `core/src/money.rs`, `core/src/plaid.rs`.

## Domain types (`core/src/model.rs`)

```rust
Account { id, org, name, kind: AccountKind, balance: Money, currency,
          last_synced, source }        // source: provenance ("plaid")
AccountKind = Checking | Savings | Credit | Investment | Loan | Other
// Real Plaid type/subtype mapping — credit/* → Credit and loan/* → Loan (both
// balances negated: Plaid reports positive-owed), depository/checking → Checking,
// depository/savings|cd|money market → Savings, investment/* → Investment
// (IRA, 401k, brokerage), and every HSA (depository or investment) →
// Investment so its cash reads as idle. Unknown types → Other. Kind is
// rewritten on every sync, so a mapping change needs no data migration.

Security { security_id, ticker: Option<String>, name, sec_type,
           is_cash }   // is_cash = Plaid is_cash_equivalent || type "cash"
Holding { account_id, security_id, quantity: String, price: String,
          value: Money, cost_basis: Option<Money> }
          // quantity/price are EXACT decimal text (4+ share decimals, sub-cent
          // prices); only value/cost_basis are money
BalanceSnapshot { taken_at, account_id, balance: Money, cash: Money }
```

**The signed breakdown** (`balances::Totals`, also each `DayTotals` of the
trend). Every account adds its balance to exactly one term, by kind:

```
cash (Checking+Savings) + invested (Investment) + credit (Credit)
  + loans (Loan) + other (Other) == net_worth        // exact, to the cent
uninvested = account_cash summed over Investment accounts  // a PART of invested
```

Credit and loans are negative when owed (the UI shows "− Credit owed $410").
Each term equals the total of the balances group of the same name (`Group`:
cash, investments, credit, loans, other), so groups and breakdown agree.
Brokerage cash counts under invested, never under cash.

```rust

Transaction {
    id,               // provider transaction id — the dedup key (stored raw)
    account_id,
    posted: i64,      // epoch seconds — when the bank booked it
    transacted_at: Option<i64>,  // when the purchase happened, if known
                      // (Plaid authorized_date)
    amount: Money,    // outflow negative
    description,      // Plaid name
    payee: Option<String>,       // Plaid merchant_name
    category: Option<String>,
    category_source: Option<CategorySource>, // Plaid | Rule | Llm | Manual
    pending: bool,
    flag: TxnFlag,    // EFFECTIVE flag: the override if set, else Plaid's
                      // (see "Flags: Plaid's classification + overrides")
    raw: String,      // original provider JSON, retained (full Plaid payload)
    source: String,   // provenance ("plaid"; "simplefin" on retired-era rows)
    pfc_primary: Option<String>,   // Plaid personal_finance_category.primary
    pfc_detailed: Option<String>,  // ... .detailed; None off Plaid / when absent
}
TxnFlag = Spending | Transfer | CardPayment | Invest | Save | LoanPaydown
          // Spending = In/Out lanes; every other value is a Moved group.
          // Transfer = between own accounts (or moved, group unknown).

PlaidItem { item_id, institution, cursor: Option<String>, status, created,
            last_synced, investments_consent }   // NON-secret metadata; access token lives in the
                            // 0600 tokens file, never here
TxnMatch { id, bank_txn_id, card_txn_id, status: Proposed|Accepted|Rejected,
           confidence: High|Medium, reason, created }
SyncEntry { id, started, finished, source, added, updated, note }
```

`Transaction::merchant()` returns `payee` if non-empty, else `description`.
`Transaction::effective_date()` returns `transacted_at` if present, else
`posted` — the **behavioral basis date** all month bucketing and cadence math
keys off. Plaid calendar dates (`YYYY-MM-DD`) are anchored at **local noon** so
they never straddle a month boundary. All enums have `as_str`/`from_str` for
string round-tripping in SQLite.

## SQLite schema (`core/src/store.rs`, SCHEMA_VERSION = 15)

| Table | Role | Key notes |
|---|---|---|
| `accounts` | latest account snapshot | upsert by `id`; `source` column; user-owned `nickname` + `hidden` (never overwritten by a re-pull); `item_id` = the Plaid connection it last synced through (set by the sync, kept by a fixture pull; NULL until a v14+ sync); `kind` = the bank's type, `kind_override` = the owner's (v15; reads return `COALESCE(kind_override, kind)` as `Account.kind`, with `kind_from_bank` set when overridden; only within assets or within debts, since the balance sign follows the bank's type) |
| `transactions` | the durable archive | grows past the providers' pull windows; this is the permanent history; `source` column; `pfc_primary`/`pfc_detailed` (Plaid's category, refreshed on re-sync) and `flag_overridden` (0/1, see below) |
| `category_rules` | learned/manual rules | `match_type` (exact/contains), `pattern` (lowercased), `category` |
| `flag_rules` | learned/manual suppression rules | same shape but carries a `flag` — an independent axis |
| `categories` | the vocabulary | seeded on first open; constrains the LLM |
| `merchant_overrides` | the per-merchant Ignored mark | `pattern` = normalized merchant, `mark` = `ignored` (the only value since v13) |
| `finding_marks` | the Dismissed mark on a Finding | `key` = `Finding::key`, `mark` = `dismissed`, the estimate (cash, points) it had and `marked_at` |
| `reviewed_merchants` | the Reviewed mark on a merchant | `merchant` = normalized merchant, `charge_cents` = the charge it had, `marked_at`; `find::apply_reviewed` lets it lapse after 365 days or a charge more than 5% above it |
| `sync_log` | sync history | one row per source leg per run |
| `plaid_items` | linked Plaid connections | item_id PK, institution, **cursor**, status (`ok`/`login_required`/`error`), created, last_synced, investments_consent (refreshed from `/accounts/get`'s `item` each sync) — no secrets |
| `securities` | instruments seen in holdings | security_id PK; ticker, name, type, is_cash, cusip, isin, close_price (decimal text) + close_price_as_of |
| `holdings` | **current** positions | PK(account_id, security_id); replaced per item each sync (sold positions drop); quantity/price as decimal text, price_as_of, currency, synced_at (the sync that last wrote the row) |
| `balance_snapshots` | **append-only** history | PK(taken_at, account_id); every account, every successful item sync; `cash_cents` from `balances::account_cash` |
| `holding_snapshots` | **append-only** history | PK(taken_at, account_id, security_id); one row per position per sync; quantity, value, cost basis, price (NULL before v8) |
| `investment_transactions` | **archive** of investment activity | id PK (Plaid `investment_transaction_id`); account_id, security_id (nullable), date (`YYYY-MM-DD`), name, type, subtype, quantity/price (decimal text), amount_cents (cash effect, domain sign: out < 0), fees_cents, currency, cancel_txn_id, synced_at. Upserted by id each sync; never deleted (`reset_data` keeps it) |
| `txn_matches` | card-payment pair decisions | UNIQUE(bank_txn_id, card_txn_id); status proposed/accepted/rejected; decided pairs are never re-proposed; `retired_by` = the accepted pair that retired this proposal; `bank_`/`card_prev_flag` + `_prev_overridden` = each leg's flag before the accept (NULL for pairs accepted before v14) |

Indexes on `transactions(account_id)`, `(posted)`, `(pending)`.

Schema changes run through the `PRAGMA user_version` migration runner
(`store::migrate`): v1 `transacted_at`+`flag`, v2 `merchant_overrides`, v3
`source` on accounts+transactions (+ new tables), v4 `accounts.nickname`, v5
`accounts.hidden`, v6 `plaid_items.investments_consent`, v7 `securities` +
`holdings` + `balance_snapshots` + `holding_snapshots` (new tables), v8 holdings detail
(securities cusip/isin/close_price/close_price_as_of, holdings
price_as_of/currency/synced_at, holding_snapshots.price), v9
`investment_transactions` (new table), v10 data-only: loan payments still
`spending` re-flagged to `transfer` once (`reflag_loan_payments`), v11
data-only: `transfer` rows split into the Moved groups (`split_moved_groups`),
v12 `transactions.pfc_primary`/`pfc_detailed`/`flag_overridden`, backfilled
once from `raw` (`backfill_pfc_columns`; a row is marked overridden when its
stored flag differs from what its category gives, so no effective flag
changes), v13 data-only: `merchant_overrides` keeps one mark — the ledger's
`dismissed` became `ignored`, `committed`/`kept` rows were deleted, v14
`accounts.item_id` + `txn_matches.retired_by` and the legs' prior flags, v15
`accounts.kind_override`, v16 `finding_marks` (new table), v17
`reviewed_merchants` (new table). The v10
and v11 backfills still parse `raw`; nothing after v12 does.
Column lists are positional
(`TXN_COLUMNS` / `row_to_txn` / upsert INSERT) — **append only**.

## Write invariants (these govern every upsert)

1. **Dedup key = the provider transaction id** (+ `source` for provenance).
   Live syncs commit through `apply_plaid_batch`: Plaid reports pending
   lifecycle explicitly, so the batch carries explicit deletions (its `removed`
   list plus the `pending_transaction_id`s superseded by posted rows) and
   everything — account upserts, txn upserts, deletions, **cursor advance** —
   commits in one SQLite transaction. `upsert_transactions` is the plain
   id-keyed path for offline fixture ingest. `UpsertResult` counts only posted
   adds/updates.

2. **One merchant normalizer everywhere: `subscriptions::normalize_payee`.**
   Lowercases, strips processor prefixes (`SQ *`, `TST*`, `PYPL*`, …), drops
   mostly-numeric noise tokens. **Never introduce a second normalizer.**

3. **Boundary parsing.** External JSON → domain with explicit validation;
   malformed data returns `SourceError`, never leaks defaults. Plaid signs flip
   here (amounts negate; credit and loan balances negate). Plaid
   `personal_finance_category` seeds `flag` (LOAN_PAYMENTS_CREDIT_CARD_PAYMENT →
   CardPayment; *_INVESTMENT_AND_RETIREMENT_FUNDS → Invest; *_SAVINGS → Save;
   other LOAN_PAYMENTS → LoanPaydown, since paying down a loan counts as
   saving; other TRANSFER_IN/OUT → Transfer) and a conservative category
   (`CategorySource::Plaid`) at parse time. The category is also kept as the
   `pfc_primary`/`pfc_detailed` columns; see below for how the flag follows it.

## Flags: Plaid's classification + overrides

The flag Plaid's category gives (`plaid::flag_from_pfc` over the two PFC
columns) is worked out **on every read**, so changing that mapping (a new
Moved group, say) reclassifies history with no data migration. The stored
`flag` column counts only when `flag_overridden = 1`: a user's flag
(`Store::set_flag`), a flag rule (`apply_flags`) or an accepted card-payment
match. Undoing an accepted match drops the override (`Store::clear_flag`), so
each leg goes back to Plaid's flag. On re-sync the PFC columns refresh and an
un-overridden row follows them; an override is never touched. A row inserted
with a flag other than its category's (fixture or test rows) is stored as an
override, so what goes in reads back. For un-overridden rows the stored `flag`
just mirrors the last seed and is ignored on read.

Code reads Plaid's category from the columns, never by searching `raw`
(`transfers::has_payment_signal` reads `pfc_detailed`; a test fails on any
`.raw.contains(` in `core` production code).

## Periods (`core/src/period.rs`)

`Period { kind: Week|Month|Quarter|Year|Custom, start, end }` is a half-open
range of **local** calendar days `[start, end)`: ISO weeks (Monday first),
months, quarters, years, or a custom range. `Period::parse` reads one spelling
(`2026-11`, `2026-W45`, `2026-Q4`, `2026`, `this-`/`last-` + unit);
`Period::resolve` adds `since`/`until` (`YYYY-MM-DD`, both inclusive).
`bounds()` turns it into epoch seconds at local midnight, so DST weeks are an
hour short or long. API, CLI and future screens all filter through it; see
API.md **Dates**.

## Read / analysis layer

`query` and `recurring` load all transactions and aggregate in memory over
a `TxnFilter { since, until, include_pending, include_non_spending }` — since
inclusive, until exclusive, both against `effective_date()`. Every aggregation
**excludes non-`Spending` transactions** unless `include_non_spending` is set.

- `spend_by_category` — outflows grouped by category, **refunds netted** in
  their own category (so it sums to Out); uncategorized under `None`.
- `top_merchants` — sum of **outflows only**, grouped by `normalize_payee`.
- `lane_of(txn, account_kind) -> Option<Lane>` — the one lane classifier.
  `Lane` = `In`, `Out` (refunds included), `CardPayment`, `Invest`, `Save`,
  `LoanPaydown`, `Between`; `None` = counted nowhere (the far leg of a move,
  or a card-payment leg that is neither money out of checking nor money into
  a card). `flow_lanes` and the `lane` filter both call it, so every lane
  figure is the signed sum of its rows.
- `flow_lanes` — the Flow lanes per month (GLOSSARY), bucketed on
  `effective_date()` in local time:
  - **In**: positive Spending rows whose `pfc_primary` is `INCOME`, or
    `TRANSFER_IN` re-flagged as Spending by the user; with no PFC, a positive
    on any account but credit. The user's `category` never decides the lane.
    `in_uncategorized_cents` is the part of In with no category yet.
  - **Out**: Spending outflows minus **refunds** (every other positive
    Spending row: any other PFC, or no PFC on a credit account), netted in
    their category (uncategorized under `None`).
  - **Moved** by group, from the **spending-side** accounts (checking +
    credit) only: the far leg of a move on a savings/investment/loan account
    isn't summed, so a move counts once whether or not the far account is
    linked. Card payments are the larger of the bank and card sides per
    month (never double-counted, still counted when one leg is missing);
    both sides are reported (`card_payment_bank_cents`,
    `card_payment_card_cents`).
  - **Earned − spent** = In − Out; **gap** = earned − spent − saved; **Saved** = Invest + Save + LoanPaydown out
    of the spending side, minus what came back.
- `search_transactions(store, TxnQuery) -> TxnPage` — the Flow screen and
  CLI `txns` query: case-insensitive text over payee/description/category/
  normalized merchant, filters (account, category, source, flag, amount band,
  `merchant` = exact normalized key, `lane`, `uncategorized`, `direction` = out|in by sign; a lane reads Moved
  rows by itself; on a card payment, out = bank side, in = card side),
  stable sort (date/amount/merchant/category + direction, tie-broken by date
  then id), offset/limit pagination. `TxnPage.total_cents` sums ALL matches,
  not just the page.
- `subscriptions::detect_rhythms(txns)` — the one recurring detector: Spending
  outflows grouped by `normalize_payee`, at least 3 charges, spacing regular
  (most gaps within 0.5×–2× the median gap). Amounts may vary. Returns each
  merchant's charges and its cadence class (Daily…Monthly for median gaps up
  to 45 days, `EveryFewMonths` up to 300, then Yearly; `is_slow()` = the
  last two).
- `recurring(store, through, now) -> RecurringView` — the recurring list
  (GLOSSARY: Recurring) over the 12 calendar months ending with the month that
  contains `through`; `now` decides which months are complete. Per merchant:
  usual monthly cost = mean of the completed months since its first charge in
  the window (months with no charge count as $0; with none complete, median
  charge × frequency); a 6-month spark ending at that month; the change marker
  — **New** if the first charge falls in the last 3 months and the archive has
  older rows, else **Late** when there's been no charge for `LATE_FACTOR`
  (1.5) × the median gap, at least `LATE_MIN_DAYS` (31), as of the chosen
  month's end or now (`late_since` = when), else **Up**/**Down** when the last
  completed month is more than 25% (`CHANGE_PCT`) from the mean of up to 3
  completed months before it (a month with no charge is never Down). Slower
  merchants (`is_slow`) compare charges instead: the latest charge against
  the median of up to `CHARGE_BASE` (4) before it, a "charge" being one local
  day's charges summed; their spark is `recent_charges` (last 6).
  `change_base_cents` is whatever `change_pct` compared with. `year_cents` /
  `prior_year_cents`: the merchant's spend over the 12 completed months ending
  with the chosen month (or the one before, in progress) and the 12 before
  those, read from the whole archive; prior is None until the archive reaches
  back that far.
  Ignored merchants (`merchant_overrides`) are split into `ignored`. A yearly
  charge can't qualify inside 12 months. The `merchant` filter on
  `search_transactions` (exact normalized key) returns the rows behind a
  merchant.

### Net worth change (`core/src/stock.rs`)

`net_worth_change(accounts, securities, balance_snaps, holding_snaps,
activity, since, until)` serves `GET /api/net-worth/change` and `outflow
change`. Visible accounts only.

- **Snapshots per account.** Start = last balance snapshot at or before the
  period start, else the first inside it (`partial_start`, per account and
  overall). End = last snapshot inside the period. Start == end →
  `change: None, change_reason: one_snapshot`, but its balance still counts
  on both ends, so a newly linked account never reads as a gain.
  `change = end.net_worth − start.net_worth` (both are `Totals`
  breakdowns), which equals the sum of the per-account changes.
- **Values come from balance snapshots**, never positions (positions and
  balance differ by ~0.1–0.3%, and one custodian's price never moves).
- **Gain net of contributions** (investment accounts) = change −
  contributions. No non-cash positions at start and end → `gain_reason:
  cash` (all of its change is in Other). Measurable only if every non-cash
  position's quantity change equals the activity quantity for it, within
  0.001 share (`QTY_TOLERANCE`; quantities are compared as 1e-8 integer
  units, never floats); otherwise `contributions_unknown` and the account
  is listed in `excluded`. Activity counts when dated after the start
  snapshot's local day, through the end snapshot's day.
- **Contributions**: cash contribution / deposit / withdrawal, a transfer
  with cash, `buy/contribution` at its full cost, and share transfers at
  quantity × the first recorded snapshot price on or after the transfer
  date (no price → unknown). Dividends, reinvestment, interest and fees are
  performance. `cancel` rows and the rows they cancel are skipped.
- **Holdings vs balance are never compared.** Plaid pulls balances and
  holdings in separate calls, so one often lags the other by a day; a share
  transfer is valued from holdings even when the balance hasn't caught up
  (Markets takes the gap until it does).
- **Markets** = sum of measurable gains. **Moved in** = the share-transfer
  contributions of those same accounts: shares that arrived from outside
  the tracked accounts (a transfer between two tracked accounts nets to
  zero). Cash contributions stay out of it: from a tracked account the
  checking side drops by the same amount, so they already net to zero in
  Other. `split_flow` then adds **Earned − spent** (Flow's In − Out over
  the same period, via `query::stock_change`) and **Other** = change −
  markets − moved in − earned − spent, exactly. Each `excluded` account's
  whole change is inside Other, and the UI names it.
- **Contributed series**: per day, `invested` (investment balances) and
  `contributed` = invested on the first day + net contributions through
  that day. `contributed_complete` is false when an account is excluded or
  a contribution couldn't be valued.
- **Positions over a period** (`position_change`, `GET /api/holdings/change`,
  `outflow holdings --period P [--by position]`). Per account, start and end
  are holdings snapshot sets chosen by the same rule. Per position: gain =
  end value − start value − contributions, where contributions = buys −
  sells at their cash cost + share transfers at snapshot price (rule D).
  Cash dividends are not credited to the position, and a reinvestment buy is
  a contribution. Measurability uses the same quantity check. A position
  bought mid-period starts at $0; a sold one stays (`sold`). Gain % = gain ÷
  (start value + net contributions when positive). Unrealized gain = end
  value − end basis (None without a basis). `by=position` combines a ticker,
  else a security id (warrants stay apart), across accounts; a sum is None
  when any part lacks it. Nothing is dropped for being worth $0.
  Each investment account also gets a synthetic `cash:uninvested` row
  (`is_cash`, gain reason `cash`): its balance snapshot less its holdings
  at the start and end snapshot times, so an account's positions sum to its
  value. Omitted when there was no uninvested cash at either end; combined
  across accounts under `by=position`.
  **Position gains do not sum to the account's gain**, by design: the
  reinvested dividend counts as a position contribution but nets to zero at
  account level, and positions and balance are priced at different moments.
  The UI must never total position rows under an account.
- **Activity lag**: Plaid can post investment activity days late, so the
  current month can read `contributions_unknown` and later flip to
  measurable. That's expected; nothing is estimated in between.

### Card payments due (`core/src/card_payments.rs`)

`card_payments(store, as_of)` behind `GET /api/card-payments` and
`outflow card-payments`; `upkeep::summary` lists the ones to warn about.
Plaid gives no statement balance or due date, so both are learned from
stored rows and `balance_snapshots`. The constants are at the top of the
module.

- **Past payments**: a bank debit and a card credit of the same amount up
  to 5 days apart, minus rejected matches. The day is the first leg's. A
  card needs 2, the last within 75 days, else it's in `not_checked`.
- **Due day**: the median day of the last 6 payments.
- **Statement close**: the number of days (10–35) before a payment at which
  the card's balance equalled it (within 1%) most often; the closest
  match wins a tie.
- **Amount**: what the card owed at the close, less payments since, at most
  what it owes now. A card credit already posted gives the exact amount.
  With no close learned, what it owes now: an upper bound that can say
  `covered` but never warns.
- **Cover**: the paying account's balance less pending debits, taken by its
  payments in due order. `short` below what's due, `tight` below 125% of
  it. Pay landing before the due day isn't counted. `warn` = short or tight
  within 7 days; an unposted payment stays open 7 days past its day.

### Check-in (`core/src/checkin.rs`)

`checkin(store, period, today, now, offers, opts)` behind `GET /api/checkin` and
`outflow checkin` (`offers` is the `OUTFLOW_PERKS` path, if set). One week, month or quarter; the constants are at the top
of the module.

- **Figures**: net worth change, Markets, Moved in, Earned − spent and Other (as `/net-worth/change`);
  in, out, earned − spent, saved and the gap over the whole period (Flow's
  lane rules via `query::flow_over`; a card payment takes the larger side
  over the period).
- **Usual**: median of up to 12 periods of the same kind just before this
  one, counting Flow periods only from the first transaction on, and net
  worth periods only when they have a change. Fewer than 3: none.
- **Unusual**, in this order:
  - Attention, for any period (it's about now): a Plaid item whose status
    isn't `ok`; proposed card-payment matches.
  - Recurring (months and quarters, from `recurring::build`): a new
    merchant whose first charge falls in the period; Up/Down (> 25%) on
    each completed month of the period, latest month kept per merchant.
    `usual_cents` is the base the % was taken against (the mean of up to
    3 completed months before), not the merchant's whole-window monthly cost.
    Merchants slower than monthly are skipped there and judged by charge
    instead: a latest charge inside the period, Up/Down against the usual
    charge (`per_charge`, month in progress or not, not on weeks).
  - Late, for any calendar period: a recurring merchant (not ignored) whose
    `late_since` falls in the period, so each shows once; `day` = last
    charge, `cents` = median charge, `gap_days` set.
    A month in progress gets new merchants only; a week gets neither.
  - Large charges: an Out charge (negative, Out lane, pending included)
    from a merchant not on the recurring list, at or above the nearest-rank
    95th percentile of single Out charges in the 12 months before the
    period. Needs 30 such charges; at most 5, largest first.
  - Findings (any period), after the money items and before minor ones,
    largest yearly estimate first: an open Finding (`find::report_with`
    over the archive check-in already loaded, through the period's last
    day or today; Dismissed and Reviewed ones left out, $25/yr floor
    applied) that is new this period. Nothing is stored; "new" comes from
    the evidence: `wrong_card` has an off-card charge (a `txn_ids` date) in
    the period; `price_rise` has `price_rise.since` in it; `add_offer` and
    `expiring` expire before the period ends or within `expiring_days`
    (default 14, a `/checkin` parameter) of today, or of the period's end for a past period, or start in
    the period (the offer's optional `starts`; `day` = the expiry when
    both hold, else the start);
    `card_choice` has its earliest `txn_ids` date in the period, so a
    standing habit shows once rather than every month; `subscription`
    never (a new recurring merchant already has its row). A price rise
    whose merchant already has a row (up, new, late) adds none. `cents` =
    `impact_cents` = the estimate per year; `finding_kind`, `finding_key`,
    `action` set.
- A check that didn't run is in `not_checked` with its reason (`week`,
  `in_progress`, `short_history`, `range`, `offers_file`), so the screen can
  say why. An unreadable offers file skips offer and card choice Findings
  (`card_offers`, `offers_file`) instead of failing the check-in; with no
  offers file set they are skipped silently and subscription Findings still
  apply.
- **Category changes** (`categories_vs_usual`, `/checkin/categories`, the
  Flow Out lane): each category's Out for the period against its usual,
  taken over the same earlier periods (a period with none in that
  category counts as $0; usual to date while in progress). `change` is
  `up` at ≥ 2x the usual, `down` at ≤ half, and only when the difference
  is ≥ $50 (`CATEGORY_FAR_RATIO`, `CATEGORY_FAR_CENTS`). Not judged while
  the period is in progress, nor for uncategorized spend.

## Card-payment matching (`core/src/transfers.rs`)

`detect_card_payments(accounts, txns, already_decided, opts)` pairs an outflow
on a Checking/Savings account with an equal-magnitude inflow on a Credit
account within ≤5 days (behavioral dates), skipping pending rows and decided
pairs. Confidence **High** = a payment signal (lexicon hit on the normalized
merchant — payment/pymt/autopay/… — or a Plaid card-payment/transfer
classification on either leg) AND an unambiguous 1:1 pairing; everything else
is **Medium**. The sync engine auto-accepts High (flags both legs
`CardPayment`, retires competing proposals) and queues Medium for the Review
screen. Accepting/rejecting is idempotent and survives re-sync (UNIQUE pair +
flag-preserving upsert). Every accept goes through `Store::accept_match`
(server, CLI and auto-accept), which records each leg's flag before and marks
the proposals it retires (`retired_by`). Undoing an accept (`unaccept_match`)
returns the pair to `proposed`, each leg to its recorded flag (unless another
accepted pair uses it), and its retired proposals to review (unless another
accepted pair holds one of their legs; that pair then owns them). Pairs
accepted before v14 have no record: their legs fall back to the flag Plaid's
category gives and retired proposals stay rejected. Rejecting an accepted pair
(`reject_match`) undoes the accept the same way, then rejects it for good.

## Categorization precedence

Rule matching (`categorize::RuleSet`): **exact beats contains; among contains,
longest pattern wins**, on the normalized merchant; among duplicate exact
rules the oldest (lowest id) wins. `set_manual_category(id, cat,
learn=true)` re-points that exact rule (else adds one) so siblings follow on
the next pass, and returns an undo token: `undo_manual_category` restores
the row's previous category/source and deletes or re-points the rule back,
only while the edit is still in place.
Sources stamped: `Plaid | Rule | Llm | Manual`. Plaid-seeded
categories fill only otherwise-empty rows (the categorizer passes touch NULL
categories only; manual fixes overwrite anything).

## Serialization boundary (Rust → TS)

- serde serializes struct fields as **snake_case** and enums as their
  **variant names** (`"Rule"`, `"CardPayment"`). `app/src/types.ts` is
  generated from these structs (`server/src/ts_types.rs`), so it matches; the HTTP API carries these shapes verbatim (there is no
  camelCase translation layer — that died with Tauri).
- `Money` and all `*_cents: i64` fields cross as JS **numbers** (cents).
- CLI `--json` emits the same serde shapes inside its `{"ok":true,...}`
  envelope (lists under `items`), so local and `--server` output are
  interchangeable for consumers.
