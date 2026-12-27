use crate::categorize::{Categorizer, CategoryRule, MatchType, RuleSet};
use crate::model::*;
use crate::money::Money;
use crate::subscriptions::normalize_payee;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};

/// A Finding's Dismissed mark: the estimate it had when dismissed, so it can
/// come back if that more than doubles (`find::apply_dismissed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DismissedMark {
    pub est_cents_per_year: i64,
    pub est_points_per_year: i64,
    /// Unix seconds.
    pub marked_at: i64,
}

/// A merchant's Reviewed mark (GLOSSARY: Reviewed): the charge it had and
/// when, so `find::apply_reviewed` can let it lapse after a year or a rise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewedMark {
    pub charge_cents: i64,
    /// Unix seconds.
    pub marked_at: i64,
}

fn row_to_txn(r: &rusqlite::Row) -> rusqlite::Result<Transaction> {
    Ok(Transaction {
        id: r.get(0)?,
        account_id: r.get(1)?,
        posted: r.get(2)?,
        amount: Money::from_cents(r.get(3)?),
        description: r.get(4)?,
        payee: r.get(5)?,
        category: r.get(6)?,
        category_source: {
            let s: Option<String> = r.get(7)?;
            s.and_then(|v| CategorySource::from_str(&v))
        },
        pending: {
            let p: i64 = r.get(8)?;
            p != 0
        },
        raw: r.get(9)?,
        transacted_at: r.get(10)?,
        flag: {
            // Only a user override is read from the column; otherwise the flag
            // is Plaid's classification, worked out now so a mapping change
            // needs no data migration. Unknown stored values degrade to
            // Spending rather than dropping the row.
            let overridden: i64 = r.get(15)?;
            if overridden != 0 {
                let f: String = r.get(11)?;
                TxnFlag::from_str(&f).unwrap_or(TxnFlag::Spending)
            } else {
                let p: Option<String> = r.get(13)?;
                let d: Option<String> = r.get(14)?;
                crate::plaid::flag_from_pfc(p.as_deref(), d.as_deref())
            }
        },
        source: r.get(12)?,
        pfc_primary: r.get(13)?,
        pfc_detailed: r.get(14)?,
    })
}

// Column order is load-bearing: it must stay in lockstep with the positional
// `row_to_txn` indices and the `upsert_transactions` INSERT. New columns are
// APPENDED, never inserted mid-list.
const TXN_COLUMNS: &str = "id, account_id, posted, amount_cents, description, payee, \
     category, category_source, pending, raw, transacted_at, flag, source, \
     pfc_primary, pfc_detailed, flag_overridden";

pub struct Store {
    conn: Connection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpsertResult {
    pub added: usize,
    pub updated: usize,
}

/// One Plaid `/transactions/sync` run for a single item, applied atomically:
/// account upserts, transaction upserts (no pending sweep — Plaid signals
/// pending removal explicitly), deletions (`removed` + superseded pending
/// predecessors), and the cursor advance all commit in one SQLite transaction
/// so a crash can never persist the cursor without its data.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaidBatch {
    pub item_id: String,
    pub accounts: Vec<Account>,
    pub upserts: Vec<Transaction>,
    pub removed_ids: Vec<String>,
    /// Empty = Plaid gave no cursor yet; the stored cursor is left as-is.
    pub next_cursor: String,
}

/// What `Store::unaccept_match` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unaccept {
    /// The pair is `proposed` again and its legs count as before accepting.
    Done,
    NotFound,
    /// Nothing changed: the pair isn't accepted (its current status).
    NotAccepted(MatchStatus),
}

/// What `Store::set_account_kind` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetKind {
    Done,
    NotFound,
    /// Nothing changed: an asset can't become a debt or back.
    CrossesSign {
        bank: AccountKind,
    },
}

/// What `Store::undo_manual_category` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CategoryUndone {
    Done,
    NotFound,
    /// Nothing changed: the row or its rule moved on since the edit.
    Changed,
}

/// A learned/manual rule that assigns a `TxnFlag` to transactions whose
/// normalized merchant matches `pattern`. Parallel to `CategoryRule` — the same
/// mechanism on an independent axis (a merchant can be categorized AND flagged).
#[derive(Debug, Clone, PartialEq)]
pub struct FlagRule {
    pub id: i64,
    pub match_type: MatchType,
    pub pattern: String,
    pub flag: TxnFlag,
}

/// Match a normalized merchant against flag rules with the same precedence as
/// `RuleSet`: an exact match wins; otherwise the longest `contains` pattern wins.
fn match_flag<'a>(rules: &'a [FlagRule], merchant: &str) -> Option<&'a FlagRule> {
    let m = normalize_payee(merchant);
    if m.is_empty() {
        return None;
    }
    for r in rules {
        if r.match_type == MatchType::Exact && r.pattern == m {
            return Some(r);
        }
    }
    let mut best: Option<&FlagRule> = None;
    for r in rules {
        if r.match_type == MatchType::Contains && !r.pattern.is_empty() && m.contains(&r.pattern) {
            match best {
                Some(b) if b.pattern.len() >= r.pattern.len() => {}
                _ => best = Some(r),
            }
        }
    }
    best
}

/// SQL predicate: the transaction's account is not hidden.
const VISIBLE: &str = "account_id NOT IN (SELECT id FROM accounts WHERE hidden = 1)";

/// Account upsert loop shared by `upsert_accounts` and `apply_plaid_batch`;
/// runs inside the caller's transaction.
/// Insert or refresh one security (shared by holdings and investment
/// transactions; both responses carry the securities they reference).
fn upsert_security(conn: &Connection, s: &Security, at: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO securities (security_id, ticker, name, type, is_cash, updated,
            cusip, isin, close_price, close_price_as_of)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(security_id) DO UPDATE SET ticker=excluded.ticker,
            name=excluded.name, type=excluded.type, is_cash=excluded.is_cash,
            updated=excluded.updated, cusip=excluded.cusip, isin=excluded.isin,
            close_price=excluded.close_price,
            close_price_as_of=excluded.close_price_as_of",
        params![
            s.security_id,
            s.ticker,
            s.name,
            s.sec_type,
            s.is_cash,
            at,
            s.cusip,
            s.isin,
            s.close_price,
            s.close_price_as_of
        ],
    )?;
    Ok(())
}

fn query_securities(conn: &Connection) -> rusqlite::Result<Vec<Security>> {
    let mut stmt = conn.prepare(
        "SELECT security_id, ticker, name, type, is_cash, cusip, isin, close_price,
                close_price_as_of
         FROM securities",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(Security {
            security_id: r.get(0)?,
            ticker: r.get(1)?,
            name: r.get(2)?,
            sec_type: r.get(3)?,
            is_cash: r.get(4)?,
            cusip: r.get(5)?,
            isin: r.get(6)?,
            close_price: r.get(7)?,
            close_price_as_of: r.get(8)?,
        })
    })?;
    rows.collect()
}

/// Current positions, each with the `synced_at` of the sync that last wrote
/// it (None for rows written before v8).
fn query_holdings(
    conn: &Connection,
    filter: &str,
) -> rusqlite::Result<Vec<(Holding, Option<i64>)>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT account_id, security_id, quantity, price, value_cents, cost_basis_cents,
                price_as_of, currency, synced_at
         FROM holdings {filter}"
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok((
            Holding {
                account_id: r.get(0)?,
                security_id: r.get(1)?,
                quantity: r.get(2)?,
                price: r.get(3)?,
                value: Money::from_cents(r.get(4)?),
                cost_basis: r.get::<_, Option<i64>>(5)?.map(Money::from_cents),
                price_as_of: r.get(6)?,
                currency: r.get(7)?,
            },
            r.get(8)?,
        ))
    })?;
    rows.collect()
}

fn insert_account_batch(conn: &Connection, accounts: &[Account]) -> rusqlite::Result<()> {
    for a in accounts {
        // `nickname` is intentionally absent from the conflict-update: a re-pull
        // (which carries no nickname) must not wipe a user-set one. Same rule as
        // `flag` on transactions — see `insert_txn_batch`. `hidden` isn't
        // written at all: new accounts take the column default (visible) and a
        // re-pull never un-hides one. A pull that doesn't know the connection
        // (fixtures) keeps the one a live sync recorded.
        conn.execute(
            "INSERT INTO accounts (id, org, name, kind, balance_cents, currency, last_synced, source, nickname, item_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
                org=excluded.org, name=excluded.name, kind=excluded.kind,
                balance_cents=excluded.balance_cents, currency=excluded.currency,
                last_synced=excluded.last_synced, source=excluded.source,
                item_id=COALESCE(excluded.item_id, item_id)",
            params![
                a.id,
                a.org,
                a.name,
                a.kind.as_str(),
                a.balance.cents(),
                a.currency,
                a.last_synced,
                a.source,
                a.nickname,
                a.item_id
            ],
        )?;
    }
    Ok(())
}

/// Transaction upsert loop shared by `upsert_transactions` and
/// `apply_plaid_batch`; runs inside the caller's transaction. Counts pending
/// rows as neither added nor updated.
fn insert_txn_batch(conn: &Connection, txns: &[Transaction]) -> rusqlite::Result<UpsertResult> {
    let mut existing: HashSet<String> = HashSet::new();
    {
        let mut stmt = conn.prepare("SELECT id FROM transactions WHERE id = ?1")?;
        for t in txns.iter().filter(|t| !t.pending) {
            let found = stmt.exists(params![t.id])?;
            if found {
                existing.insert(t.id.clone());
            }
        }
    }

    let mut added = 0usize;
    let mut updated = 0usize;

    for t in txns {
        let cat_src = t.category_source.map(|c| c.as_str());
        // A new row counts as overridden when its flag isn't the one its
        // Plaid category gives (fixture or test rows carrying their own flag),
        // so what goes in is what reads back. On conflict the override marker
        // is never touched and an overridden `flag` is kept: a re-pull must
        // not reset a user's Transfer/CardPayment. The PFC columns are
        // provider data and refresh; a row without an override follows them.
        // `transacted_at` IS updated so a later pull can fill it in.
        let overridden = t.flag
            != crate::plaid::flag_from_pfc(t.pfc_primary.as_deref(), t.pfc_detailed.as_deref());
        conn.execute(
            "INSERT INTO transactions
                (id, account_id, posted, amount_cents, description, payee, category, category_source, pending, raw, transacted_at, flag, source,
                 pfc_primary, pfc_detailed, flag_overridden)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
             ON CONFLICT(id) DO UPDATE SET
                account_id=excluded.account_id, posted=excluded.posted,
                amount_cents=excluded.amount_cents, description=excluded.description,
                payee=excluded.payee, category=excluded.category,
                category_source=excluded.category_source, pending=excluded.pending,
                raw=excluded.raw, transacted_at=excluded.transacted_at,
                source=excluded.source,
                pfc_primary=excluded.pfc_primary, pfc_detailed=excluded.pfc_detailed,
                flag=CASE WHEN flag_overridden = 0 THEN excluded.flag ELSE flag END",
            params![
                t.id,
                t.account_id,
                t.posted,
                t.amount.cents(),
                t.description,
                t.payee,
                t.category,
                cat_src,
                t.pending as i64,
                t.raw,
                t.transacted_at,
                t.flag.as_str(),
                t.source,
                t.pfc_primary,
                t.pfc_detailed,
                overridden as i64
            ],
        )?;
        if t.pending {
            continue;
        }
        if existing.contains(&t.id) {
            updated += 1;
        } else {
            added += 1;
        }
    }

    Ok(UpsertResult { added, updated })
}

/// Default category vocabulary, seeded on first open and used to constrain the
/// LLM categorizer's output. Users can add to it via `add_category`.
const DEFAULT_CATEGORIES: &[&str] = &[
    "Groceries",
    "Dining",
    "Coffee",
    "Transport",
    "Fuel",
    "Shopping",
    "Entertainment",
    "Streaming",
    "Subscriptions",
    "Utilities",
    "Rent",
    "Insurance",
    "Health",
    "Fitness",
    "Travel",
    "Income",
    "Transfers",
    "Fees",
    "Education",
    "Personal Care",
    "Home",
    "Gifts",
    "Taxes",
    "Other",
];

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS accounts (
    id TEXT PRIMARY KEY,
    org TEXT NOT NULL,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    balance_cents INTEGER NOT NULL,
    currency TEXT NOT NULL,
    last_synced INTEGER NOT NULL,
    source TEXT NOT NULL DEFAULT 'plaid',
    nickname TEXT,
    hidden INTEGER NOT NULL DEFAULT 0,
    item_id TEXT,
    kind_override TEXT
);
CREATE TABLE IF NOT EXISTS transactions (
    id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL,
    posted INTEGER NOT NULL,
    amount_cents INTEGER NOT NULL,
    description TEXT NOT NULL,
    payee TEXT,
    category TEXT,
    category_source TEXT,
    pending INTEGER NOT NULL,
    raw TEXT NOT NULL,
    transacted_at INTEGER,
    flag TEXT NOT NULL DEFAULT 'spending',
    source TEXT NOT NULL DEFAULT 'plaid',
    pfc_primary TEXT,
    pfc_detailed TEXT,
    flag_overridden INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_txn_account ON transactions(account_id);
CREATE INDEX IF NOT EXISTS idx_txn_posted ON transactions(posted);
CREATE INDEX IF NOT EXISTS idx_txn_pending ON transactions(pending);
CREATE TABLE IF NOT EXISTS category_rules (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    match_type TEXT NOT NULL,
    pattern TEXT NOT NULL,
    category TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS flag_rules (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    match_type TEXT NOT NULL,
    pattern TEXT NOT NULL,
    flag TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS categories (
    name TEXT PRIMARY KEY
);
CREATE TABLE IF NOT EXISTS merchant_overrides (
    pattern TEXT PRIMARY KEY,
    mark TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS finding_marks (
    key TEXT PRIMARY KEY,
    mark TEXT NOT NULL,
    est_cents_per_year INTEGER NOT NULL,
    est_points_per_year INTEGER NOT NULL,
    marked_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS reviewed_merchants (
    merchant TEXT PRIMARY KEY,
    charge_cents INTEGER NOT NULL,
    marked_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS sync_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    started INTEGER NOT NULL,
    finished INTEGER,
    source TEXT NOT NULL,
    added INTEGER,
    updated INTEGER,
    note TEXT
);
CREATE TABLE IF NOT EXISTS plaid_items (
    item_id TEXT PRIMARY KEY,
    institution TEXT NOT NULL,
    cursor TEXT,
    status TEXT NOT NULL DEFAULT 'ok',
    created INTEGER NOT NULL,
    last_synced INTEGER,
    investments_consent INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS txn_matches (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    bank_txn_id TEXT NOT NULL,
    card_txn_id TEXT NOT NULL,
    status TEXT NOT NULL,
    confidence TEXT NOT NULL,
    reason TEXT,
    created INTEGER NOT NULL,
    retired_by INTEGER,
    bank_prev_flag TEXT,
    bank_prev_overridden INTEGER,
    card_prev_flag TEXT,
    card_prev_overridden INTEGER,
    UNIQUE(bank_txn_id, card_txn_id)
);
CREATE TABLE IF NOT EXISTS securities (
    security_id TEXT PRIMARY KEY,
    ticker TEXT,
    name TEXT NOT NULL,
    type TEXT NOT NULL,
    is_cash INTEGER NOT NULL,
    updated INTEGER NOT NULL,
    cusip TEXT,
    isin TEXT,
    close_price TEXT,
    close_price_as_of TEXT
);
CREATE TABLE IF NOT EXISTS holdings (
    account_id TEXT NOT NULL,
    security_id TEXT NOT NULL,
    quantity TEXT NOT NULL,
    price TEXT NOT NULL,
    value_cents INTEGER NOT NULL,
    cost_basis_cents INTEGER,
    price_as_of TEXT,
    currency TEXT,
    synced_at INTEGER,
    PRIMARY KEY (account_id, security_id)
);
CREATE TABLE IF NOT EXISTS balance_snapshots (
    taken_at INTEGER NOT NULL,
    account_id TEXT NOT NULL,
    balance_cents INTEGER NOT NULL,
    cash_cents INTEGER NOT NULL,
    PRIMARY KEY (taken_at, account_id)
);
CREATE TABLE IF NOT EXISTS holding_snapshots (
    taken_at INTEGER NOT NULL,
    account_id TEXT NOT NULL,
    security_id TEXT NOT NULL,
    quantity TEXT NOT NULL,
    value_cents INTEGER NOT NULL,
    cost_basis_cents INTEGER,
    price TEXT,
    PRIMARY KEY (taken_at, account_id, security_id)
);
CREATE TABLE IF NOT EXISTS investment_transactions (
    id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL,
    security_id TEXT,
    date TEXT NOT NULL,
    name TEXT NOT NULL,
    type TEXT NOT NULL,
    subtype TEXT NOT NULL,
    quantity TEXT NOT NULL,
    price TEXT NOT NULL,
    amount_cents INTEGER NOT NULL,
    fees_cents INTEGER,
    currency TEXT,
    cancel_txn_id TEXT,
    synced_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS investment_transactions_account_date
    ON investment_transactions (account_id, date);
";

/// Current schema version, tracked via `PRAGMA user_version`. Bump this and add a
/// guarded block in `run_migrations` when altering an existing table. New tables
/// (created via `CREATE TABLE IF NOT EXISTS` in `SCHEMA`) don't need an ALTER, but
/// bumping documents the change.
/// v1: transactions.transacted_at + transactions.flag. v2: merchant_overrides.
/// v3: accounts.source + transactions.source (+ plaid_items, txn_matches tables).
/// v4: accounts.nickname. v5: accounts.hidden. v6: plaid_items.investments_consent.
/// v7: securities, holdings, balance_snapshots, holding_snapshots (new tables).
/// v8: securities.cusip/isin/close_price/close_price_as_of,
/// holdings.price_as_of/currency/synced_at, holding_snapshots.price.
/// v9: investment_transactions (new table).
/// v10: data-only — loan payments still flagged `spending` from before they
/// seeded as `transfer` are re-flagged once (see `reflag_loan_payments`).
/// v11: data-only — `transfer` rows split into the finer Moved groups (invest,
/// save, loan_paydown) from their stored Plaid category (see `split_moved_groups`).
/// v12: transactions.pfc_primary/pfc_detailed/flag_overridden, backfilled from
/// `raw` once (see `backfill_pfc_columns`); the flag is an override from here.
/// v13: data-only — merchant_overrides keeps one mark, `ignored` (was the
/// ledger's `dismissed`); `committed` and `kept` rows are deleted.
/// v14: accounts.item_id (the connection, filled at the next sync);
/// txn_matches.retired_by + each leg's flag before the accept, so unaccept
/// restores exactly (pairs accepted earlier have none: best effort).
/// v15: accounts.kind_override (the owner's account type; `kind` stays the
/// bank's).
/// v16: finding_marks (new table): the Dismissed mark on a Finding, by
/// `Finding::key`, with the estimate it had when dismissed.
/// v17: reviewed_merchants (new table): the Reviewed mark on a normalized
/// merchant, with the charge it had and when. Not merchant_overrides (one
/// mark per pattern, no time, and a merchant may also be Ignored) and not
/// finding_marks (keyed by Finding, one mark per key, so it would collide
/// with Dismissed and miss the price-rise Finding of the same merchant).
const SCHEMA_VERSION: i64 = 17;

impl Store {
    pub fn open(path: &str) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        let s = Store { conn };
        s.migrate()?;
        Ok(s)
    }

    pub fn open_in_memory() -> rusqlite::Result<Self> {
        let conn = Connection::open_in_memory()?;
        let s = Store { conn };
        s.migrate()?;
        Ok(s)
    }

    #[cfg(feature = "encryption")]
    pub fn open_encrypted(path: &str, key: &str) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "key", key)?;
        let s = Store { conn };
        s.migrate()?;
        Ok(s)
    }

    fn migrate(&self) -> rusqlite::Result<()> {
        // Fresh DBs get every table/column from SCHEMA (all `IF NOT EXISTS`).
        self.conn.execute_batch(SCHEMA)?;
        // Existing DBs predate columns added later: `CREATE TABLE IF NOT EXISTS`
        // is a no-op once the table exists, so new columns must be ALTERed in.
        self.run_migrations()?;
        self.seed_default_categories()
    }

    /// Versioned schema upgrades for DBs created by an earlier build. Guarded by
    /// `PRAGMA user_version`; each column add is idempotent (skipped if the
    /// column already exists, e.g. on a fresh DB where SCHEMA created it).
    fn run_migrations(&self) -> rusqlite::Result<()> {
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version < 1 {
            // v1: behavioral date + suppression flag on transactions.
            self.add_column_if_missing("transactions", "transacted_at", "INTEGER")?;
            self.add_column_if_missing("transactions", "flag", "TEXT NOT NULL DEFAULT 'spending'")?;
            // flag_rules is a new table → already created by SCHEMA, no ALTER.
        }
        if version < 3 {
            // v3: source provenance on pulled rows. Everything before v3 came
            // from the retired SimpleFIN integration — backfill stays
            // 'simplefin' so old archives keep truthful provenance.
            self.add_column_if_missing("accounts", "source", "TEXT NOT NULL DEFAULT 'simplefin'")?;
            self.add_column_if_missing(
                "transactions",
                "source",
                "TEXT NOT NULL DEFAULT 'simplefin'",
            )?;
            // plaid_items / txn_matches are new tables → created by SCHEMA.
        }
        if version < 4 {
            // v4: user-editable per-account nickname. NULL = no nickname.
            self.add_column_if_missing("accounts", "nickname", "TEXT")?;
        }
        if version < 5 {
            // v5: user-hidden accounts. 0 = visible.
            self.add_column_if_missing("accounts", "hidden", "INTEGER NOT NULL DEFAULT 0")?;
        }
        if version < 6 {
            // v6: Investments consent per item, refreshed each sync. 0 = not granted.
            self.add_column_if_missing(
                "plaid_items",
                "investments_consent",
                "INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        if version < 8 {
            // v8: more Plaid holdings detail. All nullable; existing rows fill
            // in on the next holdings sync (old snapshots keep a NULL price).
            for (table, column, decl) in [
                ("securities", "cusip", "TEXT"),
                ("securities", "isin", "TEXT"),
                ("securities", "close_price", "TEXT"),
                ("securities", "close_price_as_of", "TEXT"),
                ("holdings", "price_as_of", "TEXT"),
                ("holdings", "currency", "TEXT"),
                ("holdings", "synced_at", "INTEGER"),
                ("holding_snapshots", "price", "TEXT"),
            ] {
                self.add_column_if_missing(table, column, decl)?;
            }
        }
        if version < 10 {
            self.reflag_loan_payments()?;
        }
        if version < 11 {
            self.split_moved_groups()?;
        }
        if version < 12 {
            self.add_column_if_missing("transactions", "pfc_primary", "TEXT")?;
            self.add_column_if_missing("transactions", "pfc_detailed", "TEXT")?;
            self.add_column_if_missing(
                "transactions",
                "flag_overridden",
                "INTEGER NOT NULL DEFAULT 0",
            )?;
            self.backfill_pfc_columns()?;
        }
        if version < 13 {
            // v13: one per-merchant mark (Ignored). The ledger's Dismissed
            // meant the same; Committed and Kept have no meaning any more.
            self.conn.execute_batch(
                "UPDATE merchant_overrides SET mark = 'ignored' WHERE mark = 'dismissed';
                 DELETE FROM merchant_overrides WHERE mark <> 'ignored';",
            )?;
        }
        if version < 14 {
            for (table, column, decl) in [
                ("accounts", "item_id", "TEXT"),
                ("txn_matches", "retired_by", "INTEGER"),
                ("txn_matches", "bank_prev_flag", "TEXT"),
                ("txn_matches", "bank_prev_overridden", "INTEGER"),
                ("txn_matches", "card_prev_flag", "TEXT"),
                ("txn_matches", "card_prev_overridden", "INTEGER"),
            ] {
                self.add_column_if_missing(table, column, decl)?;
            }
        }
        if version < 15 {
            self.add_column_if_missing("accounts", "kind_override", "TEXT")?;
        }
        self.conn
            .pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Ok(())
    }

    /// One-time v10 backfill: Plaid rows whose stored raw JSON says
    /// `LOAN_PAYMENTS` (not a card payment) and that are still `spending` get
    /// the `transfer` flag new rows now seed with. Rows a user already moved
    /// off `spending` are untouched. Done in Rust, not `json_extract`, so it
    /// doesn't depend on the SQLite build having JSON1.
    fn reflag_loan_payments(&self) -> rusqlite::Result<usize> {
        let rows: Vec<(String, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, raw FROM transactions WHERE flag = 'spending' AND source = 'plaid'",
            )?;
            let it = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            it.collect::<rusqlite::Result<_>>()?
        };
        let tx = self.conn.unchecked_transaction()?;
        let mut n = 0;
        for (id, raw) in rows {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            let pfc = v.get("personal_finance_category");
            let field = |k: &str| pfc.and_then(|p| p.get(k)).and_then(|x| x.as_str());
            // Checks the raw category, not `flag_from_pfc`: loans now seed as
            // LoanPaydown, and v11 refines the 'transfer' this writes.
            if field("primary") == Some("LOAN_PAYMENTS")
                && field("detailed") != Some("LOAN_PAYMENTS_CREDIT_CARD_PAYMENT")
            {
                tx.execute(
                    "UPDATE transactions SET flag = 'transfer' WHERE id = ?1",
                    params![id],
                )?;
                n += 1;
            }
        }
        tx.commit()?;
        Ok(n)
    }

    /// One-time v11 backfill: Plaid rows flagged `transfer` whose stored raw
    /// category names a finer Moved group (invest, save, loan paydown) take
    /// that group. Only `transfer` rows are touched, so spending and card
    /// payments stay as they are; a manual `transfer` refines too, which keeps
    /// it in the Moved lane. Pure Rust over `raw`, like v10.
    fn split_moved_groups(&self) -> rusqlite::Result<usize> {
        let rows: Vec<(String, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, raw FROM transactions WHERE flag = 'transfer' AND source = 'plaid'",
            )?;
            let it = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            it.collect::<rusqlite::Result<_>>()?
        };
        let tx = self.conn.unchecked_transaction()?;
        let mut n = 0;
        for (id, raw) in rows {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            let pfc = v.get("personal_finance_category");
            let field = |k: &str| pfc.and_then(|p| p.get(k)).and_then(|x| x.as_str());
            let flag = crate::plaid::flag_from_pfc(field("primary"), field("detailed"));
            if flag.is_saving() {
                tx.execute(
                    "UPDATE transactions SET flag = ?1 WHERE id = ?2",
                    params![flag.as_str(), id],
                )?;
                n += 1;
            }
        }
        tx.commit()?;
        Ok(n)
    }

    /// One-time v12 backfill: copy Plaid's category out of `raw` into the
    /// PFC columns, and mark a row overridden when its stored flag isn't the
    /// one that category gives (a user, rule or match decision). Every row's
    /// effective flag is unchanged. Rows whose `raw` doesn't parse, or has no
    /// category, get NULL columns. Pure Rust over `raw`, like v10.
    fn backfill_pfc_columns(&self) -> rusqlite::Result<usize> {
        let rows: Vec<(String, String, String)> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id, raw, flag FROM transactions")?;
            let it = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            it.collect::<rusqlite::Result<_>>()?
        };
        let tx = self.conn.unchecked_transaction()?;
        let mut n = 0;
        for (id, raw, stored) in rows {
            let v = serde_json::from_str::<serde_json::Value>(&raw).ok();
            let pfc = v.as_ref().and_then(|v| v.get("personal_finance_category"));
            let field = |k: &str| {
                pfc.and_then(|p| p.get(k))
                    .and_then(|x| x.as_str())
                    .filter(|s| !s.is_empty())
            };
            let (primary, detailed) = (field("primary"), field("detailed"));
            let seeded = crate::plaid::flag_from_pfc(primary, detailed);
            let stored = TxnFlag::from_str(&stored).unwrap_or(TxnFlag::Spending);
            let overridden = stored != seeded;
            tx.execute(
                "UPDATE transactions SET pfc_primary = ?1, pfc_detailed = ?2,
                    flag_overridden = ?3 WHERE id = ?4",
                params![primary, detailed, overridden as i64, id],
            )?;
            n += overridden as usize;
        }
        tx.commit()?;
        Ok(n)
    }

    fn add_column_if_missing(&self, table: &str, column: &str, decl: &str) -> rusqlite::Result<()> {
        let mut stmt = self
            .conn
            .prepare(&format!("PRAGMA table_info({})", table))?;
        let present = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(|c| c.ok())
            .any(|c| c == column);
        if !present {
            self.conn.execute(
                &format!("ALTER TABLE {} ADD COLUMN {} {}", table, column, decl),
                [],
            )?;
        }
        Ok(())
    }

    /// Populate the category vocabulary with a sensible default set on first
    /// open. Only seeds when the table is empty, so user edits (adds/removes)
    /// are never clobbered on subsequent opens.
    fn seed_default_categories(&self) -> rusqlite::Result<()> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM categories", [], |r| r.get(0))?;
        if count > 0 {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        for name in DEFAULT_CATEGORIES {
            tx.execute(
                "INSERT OR IGNORE INTO categories (name) VALUES (?1)",
                params![name],
            )?;
        }
        tx.commit()
    }

    pub fn add_category(&self, name: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO categories (name) VALUES (?1)",
            params![name],
        )?;
        Ok(())
    }

    pub fn categories(&self) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT name FROM categories ORDER BY name")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect()
    }

    pub fn upsert_accounts(&self, accounts: &[Account]) -> rusqlite::Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        insert_account_batch(&tx, accounts)?;
        tx.commit()
    }

    /// Wipe pulled data — transactions, accounts, the sync log, and detected
    /// payment matches — for a clean re-pull, while keeping learned category
    /// rules and the vocabulary. Plaid items survive (relinking is expensive)
    /// but their cursors reset so the next sync replays full history.
    pub fn reset_data(&self) -> rusqlite::Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM transactions", [])?;
        tx.execute("DELETE FROM accounts", [])?;
        tx.execute("DELETE FROM sync_log", [])?;
        tx.execute("DELETE FROM txn_matches", [])?;
        // Current positions are re-fetched on the next sync. Balance/holding
        // snapshots are kept on purpose: that history can't be re-pulled, and
        // it reattaches when the same account ids sync again. Investment
        // transactions are kept for the same reason (Plaid only re-serves 24
        // months).
        tx.execute("DELETE FROM holdings", [])?;
        tx.execute("DELETE FROM securities", [])?;
        tx.execute(
            "UPDATE plaid_items SET cursor = NULL, last_synced = NULL",
            [],
        )?;
        tx.commit()
    }

    /// Visible accounts — what every user-facing view reads. Hidden ones are
    /// only reachable through `all_accounts`.
    pub fn accounts(&self) -> rusqlite::Result<Vec<Account>> {
        self.query_accounts("WHERE hidden = 0")
    }

    /// Every account including hidden ones: the Connections screen (so they
    /// can be un-hidden) and internal maintenance like the card-payment matcher.
    pub fn all_accounts(&self) -> rusqlite::Result<Vec<Account>> {
        self.query_accounts("")
    }

    fn query_accounts(&self, filter: &str) -> rusqlite::Result<Vec<Account>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT id, org, name, COALESCE(kind_override, kind), balance_cents, currency,
                    last_synced, source, nickname, hidden, item_id,
                    CASE WHEN kind_override IS NULL THEN NULL ELSE kind END
             FROM accounts {filter} ORDER BY name"
        ))?;
        let rows = stmt.query_map([], |r| {
            let kind: String = r.get(3)?;
            Ok(Account {
                id: r.get(0)?,
                org: r.get(1)?,
                name: r.get(2)?,
                kind: AccountKind::from_str(&kind),
                balance: Money::from_cents(r.get(4)?),
                currency: r.get(5)?,
                last_synced: r.get(6)?,
                source: r.get(7)?,
                nickname: r.get(8)?,
                hidden: r.get(9)?,
                item_id: r.get(10)?,
                kind_from_bank: r
                    .get::<_, Option<String>>(11)?
                    .map(|k| AccountKind::from_str(&k)),
            })
        })?;
        rows.collect()
    }

    /// Plain id-keyed upsert (no pending lifecycle handling) — the offline
    /// fixture path and tests. Live Plaid syncs go through `apply_plaid_batch`,
    /// which also carries explicit deletions and the cursor advance.
    pub fn upsert_transactions(&self, txns: &[Transaction]) -> rusqlite::Result<UpsertResult> {
        let tx = self.conn.unchecked_transaction()?;
        let result = insert_txn_batch(&tx, txns)?;
        tx.commit()?;
        Ok(result)
    }

    /// Apply one Plaid sync run atomically. There is no blanket pending
    /// sweep: Plaid reports pending-row lifecycle explicitly,
    /// so `removed_ids` (Plaid `removed` + pending predecessors superseded by
    /// posted rows) carries every deletion. The item's cursor advances in the
    /// same transaction — a crash can't persist one without the other.
    pub fn apply_plaid_batch(
        &self,
        batch: &PlaidBatch,
        synced_at: i64,
    ) -> rusqlite::Result<UpsertResult> {
        let tx = self.conn.unchecked_transaction()?;
        insert_account_batch(&tx, &batch.accounts)?;
        let result = insert_txn_batch(&tx, &batch.upserts)?;
        {
            let mut stmt = tx.prepare("DELETE FROM transactions WHERE id = ?1")?;
            for id in &batch.removed_ids {
                stmt.execute(params![id])?;
            }
        }
        tx.execute(
            "UPDATE plaid_items
             SET cursor = COALESCE(NULLIF(?1, ''), cursor), last_synced = ?2, status = 'ok'
             WHERE item_id = ?3",
            params![batch.next_cursor, synced_at, batch.item_id],
        )?;
        tx.commit()?;
        Ok(result)
    }

    pub fn delete_transactions(&self, ids: &[String]) -> rusqlite::Result<usize> {
        let tx = self.conn.unchecked_transaction()?;
        let mut n = 0;
        {
            let mut stmt = tx.prepare("DELETE FROM transactions WHERE id = ?1")?;
            for id in ids {
                n += stmt.execute(params![id])?;
            }
        }
        tx.commit()?;
        Ok(n)
    }

    /// Transactions on visible accounts — the single read behind search,
    /// spend, recurring and find, so hiding an account drops its
    /// rows from all of them. Rows whose account isn't in `accounts` at all
    /// (e.g. fixture-only ingests) are kept.
    pub fn all_transactions(&self) -> rusqlite::Result<Vec<Transaction>> {
        let sql = format!(
            "SELECT {} FROM transactions WHERE {VISIBLE} ORDER BY posted ASC",
            TXN_COLUMNS
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_txn)?;
        rows.collect()
    }

    /// `all_transactions` posted at or after `since` (epoch seconds).
    pub fn transactions_since(&self, since: i64) -> rusqlite::Result<Vec<Transaction>> {
        let sql = format!(
            "SELECT {} FROM transactions WHERE {VISIBLE} AND posted >= ?1 ORDER BY posted ASC",
            TXN_COLUMNS
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![since], row_to_txn)?;
        rows.collect()
    }

    /// Every transaction including hidden accounts' — for maintenance passes
    /// (flag rules, card-payment matching) that must keep hidden data correct
    /// so un-hiding restores a consistent account.
    pub fn all_transactions_including_hidden(&self) -> rusqlite::Result<Vec<Transaction>> {
        let sql = format!(
            "SELECT {} FROM transactions ORDER BY posted ASC",
            TXN_COLUMNS
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_txn)?;
        rows.collect()
    }

    pub fn uncategorized(&self) -> rusqlite::Result<Vec<Transaction>> {
        let sql = format!(
            "SELECT {} FROM transactions WHERE category IS NULL AND {VISIBLE} ORDER BY posted ASC",
            TXN_COLUMNS
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_txn)?;
        rows.collect()
    }

    pub fn transaction(&self, id: &str) -> rusqlite::Result<Option<Transaction>> {
        let sql = format!("SELECT {} FROM transactions WHERE id = ?1", TXN_COLUMNS);
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query_map(params![id], row_to_txn)?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    pub fn count_transactions(&self) -> rusqlite::Result<i64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM transactions", [], |r| r.get(0))
    }

    pub fn add_rule(
        &self,
        match_type: MatchType,
        pattern: &str,
        category: &str,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO category_rules (match_type, pattern, category) VALUES (?1, ?2, ?3)",
            params![match_type.as_str(), pattern.to_lowercase(), category],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn rules(&self) -> rusqlite::Result<Vec<CategoryRule>> {
        let mut stmt = self
            .conn
            // Oldest first: RuleSet takes the first exact match, and
            // set_manual_category re-points that same rule.
            .prepare("SELECT id, match_type, pattern, category FROM category_rules ORDER BY id")?;
        let rows = stmt.query_map([], |r| {
            let mt: String = r.get(1)?;
            Ok(CategoryRule {
                id: r.get(0)?,
                match_type: MatchType::from_str(&mt).unwrap_or(MatchType::Contains),
                pattern: r.get(2)?,
                category: r.get(3)?,
            })
        })?;
        rows.collect()
    }

    pub fn ruleset(&self) -> rusqlite::Result<RuleSet> {
        Ok(RuleSet::new(self.rules()?))
    }

    pub fn set_category(
        &self,
        txn_id: &str,
        category: &str,
        source: CategorySource,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE transactions SET category = ?1, category_source = ?2 WHERE id = ?3",
            params![category, source.as_str(), txn_id],
        )?;
        Ok(())
    }

    pub fn categorize_uncategorized(
        &self,
        categorizer: &dyn Categorizer,
        source: CategorySource,
    ) -> rusqlite::Result<usize> {
        let pending = self.uncategorized()?;
        let tx = self.conn.unchecked_transaction()?;
        let mut n = 0;
        for t in &pending {
            if let Some(cat) = categorizer.categorize(t) {
                tx.execute(
                    "UPDATE transactions SET category = ?1, category_source = ?2 WHERE id = ?3",
                    params![cat, source.as_str(), t.id],
                )?;
                n += 1;
            }
        }
        tx.commit()?;
        Ok(n)
    }

    /// Set a transaction's category by hand. With `learn`, also point the
    /// merchant's exact rule at it: the existing exact rule on the
    /// normalized merchant (the one `RuleSet` matches first) is re-pointed,
    /// else a new one is added. Siblings follow on the next categorize pass
    /// (uncategorized rows only); nothing else is recategorized now. Returns
    /// the rule and the undo token (`undo_manual_category`). One transaction.
    pub fn set_manual_category(
        &self,
        txn_id: &str,
        category: &str,
        learn: bool,
    ) -> rusqlite::Result<CategoryEdit> {
        let existing = self.transaction(txn_id)?;
        let tx = self.conn.unchecked_transaction()?;
        self.set_category(txn_id, category, CategorySource::Manual)?;
        let mut undo = CategoryUndo {
            category: category.to_string(),
            prev_category: existing.as_ref().and_then(|t| t.category.clone()),
            prev_source: existing.as_ref().and_then(|t| t.category_source),
            rule: None,
        };
        let mut rule_id = None;
        let pattern = existing
            .as_ref()
            .filter(|_| learn)
            .map(|t| normalize_payee(t.merchant()))
            .filter(|p| !p.is_empty());
        if let Some(pattern) = pattern {
            match self.exact_rule(&pattern)? {
                Some((id, old)) if old == category => rule_id = Some(id),
                Some((id, old)) => {
                    self.conn.execute(
                        "UPDATE category_rules SET category = ?1 WHERE id = ?2",
                        params![category, id],
                    )?;
                    rule_id = Some(id);
                    undo.rule = Some(RuleUndo {
                        id,
                        prev_category: Some(old),
                    });
                }
                None => {
                    let id = self.add_rule(MatchType::Exact, &pattern, category)?;
                    rule_id = Some(id);
                    undo.rule = Some(RuleUndo {
                        id,
                        prev_category: None,
                    });
                }
            }
        }
        let past = match (&existing, rule_id) {
            (Some(t), Some(_)) => self.past_rows(t, category)?.len(),
            _ => 0,
        };
        tx.commit()?;
        Ok(CategoryEdit {
            rule_id,
            past,
            undo,
        })
    }

    /// The merchant's other visible rows (same normalized merchant, so the
    /// ones its exact rule matches) a past recategorize to `category` would
    /// change: not set by hand, not already `category`.
    fn past_rows(&self, t: &Transaction, category: &str) -> rusqlite::Result<Vec<Transaction>> {
        let pattern = normalize_payee(t.merchant());
        if pattern.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self
            .all_transactions()?
            .into_iter()
            .filter(|u| {
                u.id != t.id
                    && u.category_source != Some(CategorySource::Manual)
                    && u.category.as_deref() != Some(category)
                    && normalize_payee(u.merchant()) == pattern
            })
            .collect())
    }

    /// Give the merchant's other rows `category` now, as its rule would have
    /// had they been uncategorized (source `Rule`). Rows set by hand keep
    /// theirs. Every row changed is recorded for `undo_recategorize_past`.
    /// One transaction. None = no such row.
    pub fn recategorize_past(
        &self,
        txn_id: &str,
        category: &str,
    ) -> rusqlite::Result<Option<PastEdit>> {
        let Some(t) = self.transaction(txn_id)? else {
            return Ok(None);
        };
        let tx = self.conn.unchecked_transaction()?;
        let mut rows = Vec::new();
        for u in self.past_rows(&t, category)? {
            tx.execute(
                "UPDATE transactions SET category = ?1, category_source = ?2 WHERE id = ?3",
                params![category, CategorySource::Rule.as_str(), u.id],
            )?;
            rows.push(CategoryPrior {
                txn_id: u.id,
                category: u.category,
                source: u.category_source,
            });
        }
        tx.commit()?;
        Ok(Some(PastEdit {
            changed: rows.len(),
            undo: PastUndo {
                category: category.to_string(),
                rows,
            },
        }))
    }

    /// Reverse one `recategorize_past`: each row gets its previous category
    /// and source back if it still has the edit's category from the rule.
    /// Returns the rows restored. One transaction.
    pub fn undo_recategorize_past(&self, undo: &PastUndo) -> rusqlite::Result<usize> {
        let tx = self.conn.unchecked_transaction()?;
        let mut n = 0;
        for r in &undo.rows {
            n += tx.execute(
                "UPDATE transactions SET category = ?1, category_source = ?2
                 WHERE id = ?3 AND category = ?4 AND category_source = ?5",
                params![
                    r.category,
                    r.category.as_ref().and(r.source.map(|s| s.as_str())),
                    r.txn_id,
                    undo.category,
                    CategorySource::Rule.as_str()
                ],
            )?;
        }
        tx.commit()?;
        Ok(n)
    }

    /// Put a moved row in a Moved group (Invest, Save, LoanPaydown or
    /// Transfer = between own accounts) and teach it: the merchant's exact
    /// flag rule (the one `apply_flags` matches first) is re-pointed or added,
    /// and the merchant's other rows get now what the next `apply_flags`
    /// pass would give them. Every row changed is recorded for
    /// `undo_moved_group`. One transaction. None = no such row.
    pub fn set_moved_group(
        &self,
        txn_id: &str,
        flag: TxnFlag,
    ) -> rusqlite::Result<Option<GroupEdit>> {
        let Some(t) = self.transaction(txn_id)? else {
            return Ok(None);
        };
        let tx = self.conn.unchecked_transaction()?;
        let mut rows = Vec::new();
        let mut set = |id: &str, prev: TxnFlag| -> rusqlite::Result<()> {
            let overridden: bool = tx.query_row(
                "SELECT flag_overridden FROM transactions WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )?;
            tx.execute(
                "UPDATE transactions SET flag = ?1, flag_overridden = 1 WHERE id = ?2",
                params![flag.as_str(), id],
            )?;
            rows.push(FlagPrior {
                txn_id: id.to_string(),
                flag: prev,
                overridden,
            });
            Ok(())
        };
        if t.flag != flag {
            set(&t.id, t.flag)?;
        }
        let pattern = normalize_payee(t.merchant());
        let mut rule = None;
        let mut rule_id = None;
        if !pattern.is_empty() {
            let existing: Option<(i64, String)> = tx
                .query_row(
                    "SELECT id, flag FROM flag_rules
                     WHERE match_type = 'exact' AND pattern = ?1 ORDER BY id LIMIT 1",
                    params![pattern],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            match existing {
                Some((id, old)) if old == flag.as_str() => rule_id = Some(id),
                Some((id, old)) => {
                    tx.execute(
                        "UPDATE flag_rules SET flag = ?1 WHERE id = ?2",
                        params![flag.as_str(), id],
                    )?;
                    rule_id = Some(id);
                    rule = Some(FlagRuleUndo {
                        id,
                        prev_flag: TxnFlag::from_str(&old),
                    });
                }
                None => {
                    let id = self.add_flag_rule(MatchType::Exact, &pattern, flag)?;
                    rule_id = Some(id);
                    rule = Some(FlagRuleUndo {
                        id,
                        prev_flag: None,
                    });
                }
            }
            // The merchant's other rows, as `apply_flags` would treat them.
            for u in self.all_transactions_including_hidden()? {
                if u.id == t.id || normalize_payee(u.merchant()) != pattern {
                    continue;
                }
                let downgrade = flag == TxnFlag::Transfer && u.flag.is_saving();
                if u.flag != flag && !downgrade {
                    set(&u.id, u.flag)?;
                }
            }
        }
        tx.commit()?;
        Ok(Some(GroupEdit {
            changed: rows.len(),
            rule_id,
            undo: GroupUndo { flag, rows, rule },
        }))
    }

    /// Reverse one `set_moved_group` edit: each row it changed gets its
    /// previous flag back if it still has the edit's, and the rule is deleted
    /// (if the edit created it) or re-pointed back, if it still says the
    /// edit's flag. Returns the rows restored. One transaction.
    pub fn undo_moved_group(&self, undo: &GroupUndo) -> rusqlite::Result<usize> {
        let tx = self.conn.unchecked_transaction()?;
        let mut n = 0;
        for r in &undo.rows {
            n += tx.execute(
                "UPDATE transactions SET flag = ?1, flag_overridden = ?2
                 WHERE id = ?3 AND flag = ?4",
                params![r.flag.as_str(), r.overridden, r.txn_id, undo.flag.as_str()],
            )?;
        }
        if let Some(rule) = &undo.rule {
            match rule.prev_flag {
                None => tx.execute(
                    "DELETE FROM flag_rules WHERE id = ?1 AND flag = ?2",
                    params![rule.id, undo.flag.as_str()],
                )?,
                Some(prev) => tx.execute(
                    "UPDATE flag_rules SET flag = ?1 WHERE id = ?2 AND flag = ?3",
                    params![prev.as_str(), rule.id, undo.flag.as_str()],
                )?,
            };
        }
        tx.commit()?;
        Ok(n)
    }

    /// The first exact category rule on `pattern`: `(id, category)`.
    fn exact_rule(&self, pattern: &str) -> rusqlite::Result<Option<(i64, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, category FROM category_rules
             WHERE match_type = 'exact' AND pattern = ?1 ORDER BY id LIMIT 1",
        )?;
        let mut rows = stmt.query_map(params![pattern.to_lowercase()], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        rows.next().transpose()
    }

    /// Reverse one `set_manual_category` edit: the row gets its previous
    /// category and source back, and the rule the edit wrote is deleted (if
    /// it created it) or re-pointed back. Only while the edit is still in
    /// place: the row's category is still the edit's, set by hand, and the
    /// rule still says it; otherwise nothing changes (`Changed`). Rows a
    /// categorize pass filled from the learned rule in between keep their
    /// category. One transaction.
    pub fn undo_manual_category(
        &self,
        txn_id: &str,
        undo: &CategoryUndo,
    ) -> rusqlite::Result<CategoryUndone> {
        let Some(t) = self.transaction(txn_id)? else {
            return Ok(CategoryUndone::NotFound);
        };
        if t.category.as_deref() != Some(undo.category.as_str())
            || t.category_source != Some(CategorySource::Manual)
        {
            return Ok(CategoryUndone::Changed);
        }
        if let Some(r) = &undo.rule {
            let now: Option<String> = self
                .conn
                .query_row(
                    "SELECT category FROM category_rules WHERE id = ?1 AND match_type = 'exact'",
                    params![r.id],
                    |row| row.get(0),
                )
                .map(Some)
                .or_else(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    e => Err(e),
                })?;
            if now.as_deref() != Some(undo.category.as_str()) {
                return Ok(CategoryUndone::Changed);
            }
        }
        let tx = self.conn.unchecked_transaction()?;
        self.conn.execute(
            "UPDATE transactions SET category = ?1, category_source = ?2 WHERE id = ?3",
            params![
                undo.prev_category,
                undo.prev_category
                    .as_ref()
                    .and(undo.prev_source.map(|s| s.as_str())),
                txn_id
            ],
        )?;
        match &undo.rule {
            Some(RuleUndo {
                id,
                prev_category: None,
            }) => {
                self.conn
                    .execute("DELETE FROM category_rules WHERE id = ?1", params![id])?;
            }
            Some(RuleUndo {
                id,
                prev_category: Some(old),
            }) => {
                self.conn.execute(
                    "UPDATE category_rules SET category = ?1 WHERE id = ?2",
                    params![old, id],
                )?;
            }
            None => {}
        }
        tx.commit()?;
        Ok(CategoryUndone::Done)
    }

    pub fn add_flag_rule(
        &self,
        match_type: MatchType,
        pattern: &str,
        flag: TxnFlag,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO flag_rules (match_type, pattern, flag) VALUES (?1, ?2, ?3)",
            params![match_type.as_str(), pattern.to_lowercase(), flag.as_str()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn flag_rules(&self) -> rusqlite::Result<Vec<FlagRule>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, match_type, pattern, flag FROM flag_rules")?;
        let rows = stmt.query_map([], |r| {
            let mt: String = r.get(1)?;
            let fl: String = r.get(3)?;
            Ok(FlagRule {
                id: r.get(0)?,
                match_type: MatchType::from_str(&mt).unwrap_or(MatchType::Contains),
                pattern: r.get(2)?,
                flag: TxnFlag::from_str(&fl).unwrap_or(TxnFlag::Spending),
            })
        })?;
        rows.collect()
    }

    /// Override a transaction's flag; when `learn`, also write an exact flag
    /// rule on its normalized merchant so siblings pick up the flag on the
    /// next `apply_flags` pass. Mirrors `set_manual_category`.
    pub fn set_flag(
        &self,
        txn_id: &str,
        flag: TxnFlag,
        learn: bool,
    ) -> rusqlite::Result<Option<i64>> {
        let existing = self.transaction(txn_id)?;
        self.conn.execute(
            "UPDATE transactions SET flag = ?1, flag_overridden = 1 WHERE id = ?2",
            params![flag.as_str(), txn_id],
        )?;
        if learn {
            if let Some(t) = existing {
                let pattern = normalize_payee(t.merchant());
                if !pattern.is_empty() {
                    let id = self.add_flag_rule(MatchType::Exact, &pattern, flag)?;
                    return Ok(Some(id));
                }
            }
        }
        Ok(None)
    }

    /// Drop a transaction's flag override: it goes back to the flag Plaid's
    /// category gives (Spending when there is none). Used when undoing an
    /// accepted card-payment match.
    pub fn clear_flag(&self, txn_id: &str) -> rusqlite::Result<()> {
        let Some(t) = self.transaction(txn_id)? else {
            return Ok(());
        };
        let seeded =
            crate::plaid::flag_from_pfc(t.pfc_primary.as_deref(), t.pfc_detailed.as_deref());
        self.conn.execute(
            "UPDATE transactions SET flag = ?1, flag_overridden = 0 WHERE id = ?2",
            params![seeded.as_str(), txn_id],
        )?;
        Ok(())
    }

    /// Set (or clear) an account's nickname. Empty/whitespace-only clears it to
    /// NULL (chip reverts to the raw name). Preserved across re-sync because
    /// `insert_account_batch` omits `nickname` from its conflict-update.
    pub fn set_account_nickname(&self, id: &str, nickname: Option<&str>) -> rusqlite::Result<()> {
        let val = nickname.map(str::trim).filter(|s| !s.is_empty());
        self.conn.execute(
            "UPDATE accounts SET nickname = ?1 WHERE id = ?2",
            params![val, id],
        )?;
        Ok(())
    }

    /// Hide or un-hide an account. Returns false when no such account exists.
    pub fn set_account_hidden(&self, id: &str, hidden: bool) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            "UPDATE accounts SET hidden = ?1 WHERE id = ?2",
            params![hidden, id],
        )?;
        Ok(n > 0)
    }

    /// Set the account's type, overriding what the bank reports; `None`, or
    /// the bank's own type, clears the override. Survives re-sync. Only
    /// within one sign convention: an asset type (checking, savings,
    /// investment, other) can't become a debt (credit, loan) or back, since
    /// the stored balance's sign follows the bank's type.
    pub fn set_account_kind(
        &self,
        id: &str,
        kind: Option<AccountKind>,
    ) -> rusqlite::Result<SetKind> {
        let bank: Option<String> = self
            .conn
            .query_row(
                "SELECT kind FROM accounts WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(bank) = bank.map(|k| AccountKind::from_str(&k)) else {
            return Ok(SetKind::NotFound);
        };
        let debt = |k: AccountKind| matches!(k, AccountKind::Credit | AccountKind::Loan);
        if let Some(k) = kind {
            if debt(k) != debt(bank) {
                return Ok(SetKind::CrossesSign { bank });
            }
        }
        let over = kind.filter(|k| *k != bank).map(|k| k.as_str());
        self.conn.execute(
            "UPDATE accounts SET kind_override = ?1 WHERE id = ?2",
            params![over, id],
        )?;
        Ok(SetKind::Done)
    }

    /// Ids of hidden accounts.
    pub fn hidden_account_ids(&self) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM accounts WHERE hidden = 1")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect()
    }

    /// Record one item's sync point, in a single transaction:
    /// - with `holdings`: upsert its securities and REPLACE the current
    ///   positions of this item's investment accounts (sold positions drop);
    /// - always: append a balance snapshot per account, with cash computed by
    ///   `balances::account_cash` over the (new or last-known) holdings;
    /// - with `holdings`: append a holding snapshot per position.
    ///
    /// `None` holdings (no consent, or the fetch failed) keeps the last-known
    /// positions as current. Snapshots cover hidden accounts too — reads
    /// filter, so un-hiding restores the full history.
    pub fn record_item_snapshot(
        &self,
        accounts: &[Account],
        holdings: Option<(&[Security], &[Holding])>,
        taken_at: i64,
    ) -> rusqlite::Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        let ids: HashSet<&str> = accounts.iter().map(|a| a.id.as_str()).collect();
        if let Some((secs, holds)) = holdings {
            for s in secs {
                upsert_security(&tx, s, taken_at)?;
            }
            for a in accounts
                .iter()
                .filter(|a| a.kind == AccountKind::Investment)
            {
                tx.execute("DELETE FROM holdings WHERE account_id = ?1", params![a.id])?;
            }
            for h in holds.iter().filter(|h| ids.contains(h.account_id.as_str())) {
                let basis = h.cost_basis.map(|m| m.cents());
                tx.execute(
                    "INSERT OR REPLACE INTO holdings
                        (account_id, security_id, quantity, price, value_cents, cost_basis_cents,
                         price_as_of, currency, synced_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        h.account_id,
                        h.security_id,
                        h.quantity,
                        h.price,
                        h.value.cents(),
                        basis,
                        h.price_as_of,
                        h.currency,
                        taken_at
                    ],
                )?;
                tx.execute(
                    "INSERT OR REPLACE INTO holding_snapshots
                        (taken_at, account_id, security_id, quantity, value_cents, cost_basis_cents,
                         price)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        taken_at,
                        h.account_id,
                        h.security_id,
                        h.quantity,
                        h.value.cents(),
                        basis,
                        h.price
                    ],
                )?;
            }
        }
        // Cash over whatever is now current (fresh positions or last-known).
        let secs = query_securities(&tx)?;
        let sec_map: HashMap<&str, &Security> =
            secs.iter().map(|s| (s.security_id.as_str(), s)).collect();
        let current = query_holdings(&tx, "")?;
        for a in accounts {
            let held: Vec<&Holding> = current
                .iter()
                .map(|(h, _)| h)
                .filter(|h| h.account_id == a.id)
                .collect();
            let cash = crate::balances::account_cash(a.kind, a.balance, &held, &sec_map);
            tx.execute(
                "INSERT OR REPLACE INTO balance_snapshots (taken_at, account_id, balance_cents, cash_cents)
                 VALUES (?1, ?2, ?3, ?4)",
                params![taken_at, a.id, a.balance.cents(), cash.cents()],
            )?;
        }
        tx.commit()
    }

    /// Current positions on visible accounts.
    pub fn current_holdings(&self) -> rusqlite::Result<Vec<Holding>> {
        Ok(self
            .current_holdings_synced()?
            .into_iter()
            .map(|(h, _)| h)
            .collect())
    }

    /// Current positions on visible accounts, each paired with the epoch
    /// seconds of the sync that last refreshed it (None before v8). A failed
    /// holdings fetch keeps last-known positions, so this is how stale they are.
    pub fn current_holdings_synced(&self) -> rusqlite::Result<Vec<(Holding, Option<i64>)>> {
        query_holdings(&self.conn, &format!("WHERE {VISIBLE}"))
    }

    /// Per-sync position history on visible accounts, oldest first.
    pub fn holding_snapshots(
        &self,
        since: Option<i64>,
        until: Option<i64>,
    ) -> rusqlite::Result<Vec<HoldingSnapshot>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT taken_at, account_id, security_id, quantity, price, value_cents,
                    cost_basis_cents
             FROM holding_snapshots
             WHERE {VISIBLE} AND taken_at >= ?1 AND taken_at < ?2
             ORDER BY taken_at, account_id, security_id"
        ))?;
        let rows = stmt.query_map(
            params![since.unwrap_or(i64::MIN), until.unwrap_or(i64::MAX)],
            |r| {
                Ok(HoldingSnapshot {
                    taken_at: r.get(0)?,
                    account_id: r.get(1)?,
                    security_id: r.get(2)?,
                    quantity: r.get(3)?,
                    price: r.get(4)?,
                    value: Money::from_cents(r.get(5)?),
                    cost_basis: r.get::<_, Option<i64>>(6)?.map(Money::from_cents),
                })
            },
        )?;
        rows.collect()
    }

    /// Upsert investment transactions (and the securities they reference) in
    /// one SQLite transaction. Rows are keyed by Plaid's id and refreshed on
    /// conflict; nothing is ever deleted, so the archive outlives Plaid's
    /// 24-month window. Returns how many ids were new.
    pub fn upsert_investment_txns(
        &self,
        secs: &[Security],
        txns: &[InvestmentTxn],
        synced_at: i64,
    ) -> rusqlite::Result<usize> {
        let tx = self.conn.unchecked_transaction()?;
        for s in secs {
            upsert_security(&tx, s, synced_at)?;
        }
        let mut added = 0;
        for t in txns {
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM investment_transactions WHERE id = ?1)",
                params![t.id],
                |r| r.get(0),
            )?;
            if !exists {
                added += 1;
            }
            tx.execute(
                "INSERT INTO investment_transactions (id, account_id, security_id, date, name,
                    type, subtype, quantity, price, amount_cents, fees_cents, currency,
                    cancel_txn_id, synced_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                 ON CONFLICT(id) DO UPDATE SET account_id=excluded.account_id,
                    security_id=excluded.security_id, date=excluded.date, name=excluded.name,
                    type=excluded.type, subtype=excluded.subtype, quantity=excluded.quantity,
                    price=excluded.price, amount_cents=excluded.amount_cents,
                    fees_cents=excluded.fees_cents, currency=excluded.currency,
                    cancel_txn_id=excluded.cancel_txn_id, synced_at=excluded.synced_at",
                params![
                    t.id,
                    t.account_id,
                    t.security_id,
                    t.date,
                    t.name,
                    t.txn_type,
                    t.subtype,
                    t.quantity,
                    t.price,
                    t.amount.cents(),
                    t.fees.map(|f| f.cents()),
                    t.currency,
                    t.cancel_txn_id,
                    synced_at
                ],
            )?;
        }
        tx.commit()?;
        Ok(added)
    }

    /// Latest stored investment-transaction date (`YYYY-MM-DD`) across these
    /// accounts, hidden or not — the sync uses it to pick its fetch window.
    pub fn latest_investment_txn_date(
        &self,
        account_ids: &[&str],
    ) -> rusqlite::Result<Option<String>> {
        let mut latest: Option<String> = None;
        for id in account_ids {
            let d: Option<String> = self.conn.query_row(
                "SELECT MAX(date) FROM investment_transactions WHERE account_id = ?1",
                params![id],
                |r| r.get(0),
            )?;
            if d > latest {
                latest = d;
            }
        }
        Ok(latest)
    }

    /// Investment transactions on visible accounts, newest first.
    pub fn investment_txns(&self) -> rusqlite::Result<Vec<InvestmentTxn>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT id, account_id, security_id, date, name, type, subtype, quantity, price,
                    amount_cents, fees_cents, currency, cancel_txn_id
             FROM investment_transactions WHERE {VISIBLE}
             ORDER BY date DESC, id"
        ))?;
        let rows = stmt.query_map([], |r| {
            Ok(InvestmentTxn {
                id: r.get(0)?,
                account_id: r.get(1)?,
                security_id: r.get(2)?,
                date: r.get(3)?,
                name: r.get(4)?,
                txn_type: r.get(5)?,
                subtype: r.get(6)?,
                quantity: r.get(7)?,
                price: r.get(8)?,
                amount: Money::from_cents(r.get(9)?),
                fees: r.get::<_, Option<i64>>(10)?.map(Money::from_cents),
                currency: r.get(11)?,
                cancel_txn_id: r.get(12)?,
            })
        })?;
        rows.collect()
    }

    pub fn securities(&self) -> rusqlite::Result<Vec<Security>> {
        query_securities(&self.conn)
    }

    /// Balance snapshots on visible accounts, oldest first.
    pub fn balance_snapshots(
        &self,
        since: Option<i64>,
        until: Option<i64>,
    ) -> rusqlite::Result<Vec<BalanceSnapshot>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT taken_at, account_id, balance_cents, cash_cents FROM balance_snapshots
             WHERE {VISIBLE} AND taken_at >= ?1 AND taken_at < ?2 ORDER BY taken_at"
        ))?;
        let rows = stmt.query_map(
            params![since.unwrap_or(i64::MIN), until.unwrap_or(i64::MAX)],
            |r| {
                Ok(BalanceSnapshot {
                    taken_at: r.get(0)?,
                    account_id: r.get(1)?,
                    balance: Money::from_cents(r.get(2)?),
                    cash: Money::from_cents(r.get(3)?),
                })
            },
        )?;
        rows.collect()
    }

    /// Apply every flag rule to matching transactions. Only touches rows whose
    /// current flag differs from the rule's, and never resets a row to
    /// `Spending` (rules only assign the flag they carry). A `Transfer` rule
    /// means "moved, group unknown", so it doesn't pull a row already in a
    /// finer Moved group (invest, save, loan paydown) back to `Transfer`.
    /// Returns the count changed.
    pub fn apply_flags(&self) -> rusqlite::Result<usize> {
        let rules = self.flag_rules()?;
        if rules.is_empty() {
            return Ok(0);
        }
        let txns = self.all_transactions_including_hidden()?;
        let tx = self.conn.unchecked_transaction()?;
        let mut n = 0;
        for t in &txns {
            if let Some(r) = match_flag(&rules, t.merchant()) {
                let downgrade = r.flag == TxnFlag::Transfer && t.flag.is_saving();
                if t.flag != r.flag && !downgrade {
                    tx.execute(
                        "UPDATE transactions SET flag = ?1, flag_overridden = 1 WHERE id = ?2",
                        params![r.flag.as_str(), t.id],
                    )?;
                    n += 1;
                }
            }
        }
        tx.commit()?;
        Ok(n)
    }

    /// Whether any ingested account is a credit/card account. Used to warn before
    /// suppressing a CardPayment with no offsetting charges present.
    pub fn has_credit_account(&self) -> rusqlite::Result<bool> {
        let n: i64 = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM accounts WHERE COALESCE(kind_override, kind) = ?1)",
            params![AccountKind::Credit.as_str()],
            |r| r.get(0),
        )?;
        Ok(n != 0)
    }

    /// Normalized merchants carrying the Ignored mark (GLOSSARY: Recurring).
    pub fn ignored_merchants(&self) -> rusqlite::Result<HashSet<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT pattern FROM merchant_overrides WHERE mark = 'ignored'")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect()
    }

    /// Set or clear the Ignored mark on a normalized merchant.
    pub fn set_merchant_ignored(&self, merchant: &str, ignored: bool) -> rusqlite::Result<()> {
        let key = merchant.to_lowercase();
        if ignored {
            self.conn.execute(
                "INSERT INTO merchant_overrides (pattern, mark) VALUES (?1, 'ignored')
                 ON CONFLICT(pattern) DO UPDATE SET mark = excluded.mark",
                params![key],
            )?;
        } else {
            self.conn.execute(
                "DELETE FROM merchant_overrides WHERE pattern = ?1",
                params![key],
            )?;
        }
        Ok(())
    }

    /// Every Reviewed merchant, normalized (GLOSSARY: Reviewed), lapsed
    /// marks included (`find::apply_reviewed` decides).
    pub fn reviewed_merchants(&self) -> rusqlite::Result<HashMap<String, ReviewedMark>> {
        let mut stmt = self
            .conn
            .prepare("SELECT merchant, charge_cents, marked_at FROM reviewed_merchants")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                ReviewedMark {
                    charge_cents: r.get(1)?,
                    marked_at: r.get(2)?,
                },
            ))
        })?;
        rows.collect()
    }

    /// Set (replacing any earlier one) or clear the Reviewed mark on a
    /// normalized merchant.
    pub fn set_merchant_reviewed(
        &self,
        merchant: &str,
        mark: Option<ReviewedMark>,
    ) -> rusqlite::Result<()> {
        match mark {
            Some(m) => self.conn.execute(
                "INSERT INTO reviewed_merchants (merchant, charge_cents, marked_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(merchant) DO UPDATE SET charge_cents = excluded.charge_cents,
                     marked_at = excluded.marked_at",
                params![merchant, m.charge_cents, m.marked_at],
            )?,
            None => self.conn.execute(
                "DELETE FROM reviewed_merchants WHERE merchant = ?1",
                params![merchant],
            )?,
        };
        Ok(())
    }

    /// Every Dismissed Finding, by `Finding::key` (GLOSSARY: Dismissed).
    pub fn dismissed_findings(&self) -> rusqlite::Result<HashMap<String, DismissedMark>> {
        let mut stmt = self.conn.prepare(
            "SELECT key, est_cents_per_year, est_points_per_year, marked_at
             FROM finding_marks WHERE mark = 'dismissed'",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                DismissedMark {
                    est_cents_per_year: r.get(1)?,
                    est_points_per_year: r.get(2)?,
                    marked_at: r.get(3)?,
                },
            ))
        })?;
        rows.collect()
    }

    /// Set (with the estimate it has now) or clear the Dismissed mark on a
    /// Finding's key. Setting it again replaces the stored estimate.
    pub fn set_finding_dismissed(
        &self,
        key: &str,
        mark: Option<DismissedMark>,
    ) -> rusqlite::Result<()> {
        match mark {
            Some(m) => self.conn.execute(
                "INSERT INTO finding_marks
                     (key, mark, est_cents_per_year, est_points_per_year, marked_at)
                 VALUES (?1, 'dismissed', ?2, ?3, ?4)
                 ON CONFLICT(key) DO UPDATE SET mark = excluded.mark,
                     est_cents_per_year = excluded.est_cents_per_year,
                     est_points_per_year = excluded.est_points_per_year,
                     marked_at = excluded.marked_at",
                params![
                    key,
                    m.est_cents_per_year,
                    m.est_points_per_year,
                    m.marked_at
                ],
            )?,
            None => self
                .conn
                .execute("DELETE FROM finding_marks WHERE key = ?1", params![key])?,
        };
        Ok(())
    }

    /// Register (or refresh) a linked Plaid item. Never touches the cursor —
    /// cursor advances happen only inside `apply_plaid_batch`.
    pub fn upsert_plaid_item(
        &self,
        item_id: &str,
        institution: &str,
        created: i64,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO plaid_items (item_id, institution, status, created)
             VALUES (?1, ?2, 'ok', ?3)
             ON CONFLICT(item_id) DO UPDATE SET
                institution=excluded.institution, status='ok'",
            params![item_id, institution, created],
        )?;
        Ok(())
    }

    pub fn plaid_items(&self) -> rusqlite::Result<Vec<PlaidItem>> {
        let mut stmt = self.conn.prepare(
            "SELECT item_id, institution, cursor, status, created, last_synced,
                    investments_consent
             FROM plaid_items ORDER BY created",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(PlaidItem {
                item_id: r.get(0)?,
                institution: r.get(1)?,
                cursor: r.get(2)?,
                status: r.get(3)?,
                created: r.get(4)?,
                last_synced: r.get(5)?,
                investments_consent: r.get(6)?,
            })
        })?;
        rows.collect()
    }

    /// Mark an item's health ("ok" | "login_required" | "error") so the UI can
    /// surface a re-link affordance without failing the whole sync.
    pub fn set_plaid_item_status(&self, item_id: &str, status: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE plaid_items SET status = ?1 WHERE item_id = ?2",
            params![status, item_id],
        )?;
        Ok(())
    }

    /// Record whether the item currently has Investments consent (from the
    /// latest `/accounts/get`), so the UI can stop offering the grant.
    pub fn set_plaid_item_investments_consent(
        &self,
        item_id: &str,
        granted: bool,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE plaid_items SET investments_consent = ?1 WHERE item_id = ?2",
            params![granted, item_id],
        )?;
        Ok(())
    }

    /// Hard-reset an item's cursor so the next sync replays its full history.
    /// (Pagination-mutation restarts don't use this — they resume from the
    /// stored cursor, which only advances in `apply_plaid_batch`.)
    pub fn clear_plaid_cursor(&self, item_id: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE plaid_items SET cursor = NULL WHERE item_id = ?1",
            params![item_id],
        )?;
        Ok(())
    }

    /// Unlink an item's metadata. Historical transactions and accounts are kept
    /// — the archive is the point of this app.
    pub fn delete_plaid_item(&self, item_id: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "DELETE FROM plaid_items WHERE item_id = ?1",
            params![item_id],
        )?;
        Ok(())
    }

    pub fn log_sync_start(&self, source: &str, started: i64) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO sync_log (started, source) VALUES (?1, ?2)",
            params![started, source],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn log_sync_finish(
        &self,
        id: i64,
        finished: i64,
        added: usize,
        updated: usize,
        note: Option<&str>,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE sync_log SET finished = ?1, added = ?2, updated = ?3, note = ?4
             WHERE id = ?5",
            params![finished, added as i64, updated as i64, note, id],
        )?;
        Ok(())
    }

    /// Most recent sync runs, newest first.
    pub fn sync_log(&self, limit: usize) -> rusqlite::Result<Vec<SyncEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, started, finished, source, added, updated, note
             FROM sync_log ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(SyncEntry {
                id: r.get(0)?,
                started: r.get(1)?,
                finished: r.get(2)?,
                source: r.get(3)?,
                added: r.get(4)?,
                updated: r.get(5)?,
                note: r.get(6)?,
            })
        })?;
        rows.collect()
    }

    /// Record a detected card-payment pair. The (bank, card) pair is UNIQUE —
    /// re-detection of an already-decided pair is a no-op that preserves the
    /// existing decision, so rejects are never re-proposed.
    pub fn insert_match(
        &self,
        bank_txn_id: &str,
        card_txn_id: &str,
        status: MatchStatus,
        confidence: MatchConfidence,
        reason: Option<&str>,
        created: i64,
    ) -> rusqlite::Result<Option<i64>> {
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO txn_matches
                (bank_txn_id, card_txn_id, status, confidence, reason, created)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                bank_txn_id,
                card_txn_id,
                status.as_str(),
                confidence.as_str(),
                reason,
                created
            ],
        )?;
        if n == 0 {
            Ok(None)
        } else {
            Ok(Some(self.conn.last_insert_rowid()))
        }
    }

    pub fn matches(&self, status: Option<MatchStatus>) -> rusqlite::Result<Vec<TxnMatch>> {
        let sql = match status {
            Some(_) => {
                "SELECT id, bank_txn_id, card_txn_id, status, confidence, reason, created
                 FROM txn_matches WHERE status = ?1 ORDER BY created DESC"
            }
            None => {
                "SELECT id, bank_txn_id, card_txn_id, status, confidence, reason, created
                 FROM txn_matches ORDER BY created DESC"
            }
        };
        let mut stmt = self.conn.prepare(sql)?;
        let map = |r: &rusqlite::Row| -> rusqlite::Result<TxnMatch> {
            let st: String = r.get(3)?;
            let cf: String = r.get(4)?;
            Ok(TxnMatch {
                id: r.get(0)?,
                bank_txn_id: r.get(1)?,
                card_txn_id: r.get(2)?,
                status: MatchStatus::from_str(&st).unwrap_or(MatchStatus::Proposed),
                confidence: MatchConfidence::from_str(&cf).unwrap_or(MatchConfidence::Medium),
                reason: r.get(5)?,
                created: r.get(6)?,
            })
        };
        let rows = match status {
            Some(s) => stmt.query_map(params![s.as_str()], map)?.collect(),
            None => stmt.query_map([], map)?.collect(),
        };
        rows
    }

    pub fn match_by_id(&self, id: i64) -> rusqlite::Result<Option<TxnMatch>> {
        let all = self.matches(None)?;
        Ok(all.into_iter().find(|m| m.id == id))
    }

    pub fn set_match_status(&self, id: i64, status: MatchStatus) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE txn_matches SET status = ?1 WHERE id = ?2",
            params![status.as_str(), id],
        )?;
        Ok(())
    }

    /// Accept a card-payment pair: both legs become `CardPayment` overrides
    /// and every other proposal sharing a leg is retired. What each leg was
    /// before, and which proposals this retired, are recorded so
    /// `unaccept_match` can put them back exactly. One transaction.
    /// Accepting an accepted pair changes nothing (recording again would
    /// overwrite the legs' real prior flags). `false` = no such pair.
    pub fn accept_match(&self, id: i64) -> rusqlite::Result<bool> {
        let Some(m) = self.match_by_id(id)? else {
            return Ok(false);
        };
        if m.status == MatchStatus::Accepted {
            return Ok(true);
        }
        let tx = self.conn.unchecked_transaction()?;
        let prior = |leg: &str| -> rusqlite::Result<(Option<String>, Option<bool>)> {
            Ok(tx
                .query_row(
                    "SELECT flag, flag_overridden FROM transactions WHERE id = ?1",
                    params![leg],
                    |r| Ok((Some(r.get(0)?), Some(r.get(1)?))),
                )
                .optional()?
                .unwrap_or((None, None)))
        };
        let (bank_flag, bank_over) = prior(&m.bank_txn_id)?;
        let (card_flag, card_over) = prior(&m.card_txn_id)?;
        tx.execute(
            "UPDATE transactions SET flag = ?1, flag_overridden = 1 WHERE id IN (?2, ?3)",
            params![TxnFlag::CardPayment.as_str(), m.bank_txn_id, m.card_txn_id],
        )?;
        tx.execute(
            "UPDATE txn_matches SET status = 'accepted',
                bank_prev_flag = ?2, bank_prev_overridden = ?3,
                card_prev_flag = ?4, card_prev_overridden = ?5
             WHERE id = ?1",
            params![id, bank_flag, bank_over, card_flag, card_over],
        )?;
        // Those pairings are stale once the legs are flagged.
        tx.execute(
            "UPDATE txn_matches SET status = 'rejected', retired_by = ?1
             WHERE status = 'proposed' AND id != ?1
               AND (bank_txn_id = ?2 OR card_txn_id = ?3)",
            params![id, m.bank_txn_id, m.card_txn_id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Return an accepted card-payment pair to `proposed`, undoing what
    /// accepting it did (`release_accept`). One transaction.
    pub fn unaccept_match(&self, id: i64) -> rusqlite::Result<Unaccept> {
        let Some(m) = self.match_by_id(id)? else {
            return Ok(Unaccept::NotFound);
        };
        if m.status != MatchStatus::Accepted {
            return Ok(Unaccept::NotAccepted(m.status));
        }
        let tx = self.conn.unchecked_transaction()?;
        self.release_accept(&m)?;
        self.set_match_status(id, MatchStatus::Proposed)?;
        tx.commit()?;
        Ok(Unaccept::Done)
    }

    /// Reject a pair. Rejecting an accepted pair first undoes the accept, as
    /// `unaccept_match` does: the legs count as before and the proposals it
    /// retired get another look. One transaction. `false` = no such pair.
    pub fn reject_match(&self, id: i64) -> rusqlite::Result<bool> {
        let Some(m) = self.match_by_id(id)? else {
            return Ok(false);
        };
        let tx = self.conn.unchecked_transaction()?;
        if m.status == MatchStatus::Accepted {
            self.release_accept(&m)?;
        }
        self.set_match_status(id, MatchStatus::Rejected)?;
        tx.commit()?;
        Ok(true)
    }

    /// Undo what `accept_match` did to an accepted pair, inside the caller's
    /// transaction (the pair's own status is the caller's to set):
    /// - each leg gets back the flag it had before, unless another accepted
    ///   pair still uses it. A pair accepted before v14 has no record, so its
    ///   legs drop their override (back to the flag Plaid's category gives).
    /// - each proposal it retired goes back to review, unless another
    ///   accepted pair holds one of its legs; that pair then owns giving it
    ///   back.
    fn release_accept(&self, m: &TxnMatch) -> rusqlite::Result<()> {
        type Prior = (Option<String>, Option<bool>, Option<String>, Option<bool>);
        let (bank_flag, bank_over, card_flag, card_over): Prior = self.conn.query_row(
            "SELECT bank_prev_flag, bank_prev_overridden, card_prev_flag, card_prev_overridden
             FROM txn_matches WHERE id = ?1",
            params![m.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        for (leg, flag, over) in [
            (&m.bank_txn_id, bank_flag, bank_over),
            (&m.card_txn_id, card_flag, card_over),
        ] {
            let shared: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM txn_matches
                 WHERE status = 'accepted' AND id != ?1
                   AND (bank_txn_id = ?2 OR card_txn_id = ?2))",
                params![m.id, leg],
                |r| r.get(0),
            )?;
            if shared {
                continue;
            }
            match (flag.as_deref().and_then(TxnFlag::from_str), over) {
                (Some(f), Some(o)) => {
                    self.conn.execute(
                        "UPDATE transactions SET flag = ?1, flag_overridden = ?2 WHERE id = ?3",
                        params![f.as_str(), o, leg],
                    )?;
                }
                _ => self.clear_flag(leg)?,
            }
        }
        self.conn.execute(
            "UPDATE txn_matches SET bank_prev_flag = NULL, bank_prev_overridden = NULL,
                card_prev_flag = NULL, card_prev_overridden = NULL
             WHERE id = ?1",
            params![m.id],
        )?;

        let retired: Vec<(i64, String, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, bank_txn_id, card_txn_id FROM txn_matches
                 WHERE retired_by = ?1 AND status = 'rejected'",
            )?;
            let rows = stmt.query_map(params![m.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for (rid, bank, card) in retired {
            let holder: Option<i64> = self
                .conn
                .query_row(
                    "SELECT id FROM txn_matches
                     WHERE status = 'accepted' AND id != ?1
                       AND (bank_txn_id = ?2 OR card_txn_id = ?3)
                     LIMIT 1",
                    params![m.id, bank, card],
                    |r| r.get(0),
                )
                .optional()?;
            match holder {
                Some(h) => self.conn.execute(
                    "UPDATE txn_matches SET retired_by = ?1 WHERE id = ?2",
                    params![h, rid],
                )?,
                None => self.conn.execute(
                    "UPDATE txn_matches SET status = 'proposed', retired_by = NULL WHERE id = ?1",
                    params![rid],
                )?,
            };
        }
        Ok(())
    }

    /// Every (bank, card) pair that already has a row, regardless of status —
    /// the detector must not re-propose any of these.
    pub fn decided_pairs(&self) -> rusqlite::Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT bank_txn_id, card_txn_id FROM txn_matches")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }
}

#[cfg(test)]
#[allow(clippy::inconsistent_digit_grouping)] // dollars_cents literals
mod tests {
    use super::*;

    fn txn(id: &str, acct: &str, posted: i64, cents: i64, pending: bool) -> Transaction {
        Transaction {
            id: id.into(),
            account_id: acct.into(),
            posted,
            amount: Money::from_cents(cents),
            description: "d".into(),
            payee: None,
            category: None,
            category_source: None,
            pending,
            transacted_at: None,
            flag: TxnFlag::Spending,
            raw: "{}".into(),
            pfc_primary: None,
            pfc_detailed: None,
            source: default_source(),
        }
    }

    #[test]
    fn counts_added_then_updated() {
        let s = Store::open_in_memory().unwrap();
        let r1 = s
            .upsert_transactions(&[txn("a", "acct1", 100, -500, false)])
            .unwrap();
        assert_eq!(r1.added, 1);
        assert_eq!(r1.updated, 0);
        let r2 = s
            .upsert_transactions(&[txn("a", "acct1", 100, -500, false)])
            .unwrap();
        assert_eq!(r2.added, 0);
        assert_eq!(r2.updated, 1);
        assert_eq!(s.count_transactions().unwrap(), 1);
    }

    #[test]
    fn seeds_default_categories_and_respects_edits() {
        let s = Store::open_in_memory().unwrap();
        let seeded = s.categories().unwrap();
        assert!(seeded.contains(&"Groceries".to_string()));
        assert!(seeded.contains(&"Streaming".to_string()));

        // add_category is idempotent; a new name shows up sorted.
        s.add_category("Groceries").unwrap();
        s.add_category("Charity").unwrap();
        let after = s.categories().unwrap();
        assert_eq!(after.iter().filter(|c| *c == "Groceries").count(), 1);
        assert!(after.contains(&"Charity".to_string()));
    }

    #[test]
    fn reset_data_clears_txns_and_accounts_but_keeps_rules() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_transactions(&[txn("a", "acct1", 100, -500, false)])
            .unwrap();
        s.add_rule(MatchType::Exact, "netflix", "Streaming")
            .unwrap();

        s.reset_data().unwrap();

        assert_eq!(s.count_transactions().unwrap(), 0);
        assert!(s.accounts().unwrap().is_empty());
        // Learned rules survive a data reset.
        assert_eq!(s.rules().unwrap().len(), 1);
    }

    #[test]
    fn accounts_round_trip() {
        let s = Store::open_in_memory().unwrap();
        let a = Account {
            id: "acct1".into(),
            org: "Demo Bank".into(),
            name: "Checking".into(),
            kind: AccountKind::Checking,
            balance: Money::from_cents(123456),
            currency: "USD".into(),
            last_synced: 42,
            source: default_source(),
            nickname: None,
            hidden: false,
            item_id: None,
            kind_from_bank: None,
        };
        s.upsert_accounts(std::slice::from_ref(&a)).unwrap();
        let got = s.accounts().unwrap();
        assert_eq!(got, vec![a]);
    }

    #[test]
    fn migrate_stamps_schema_version() {
        let s = Store::open_in_memory().unwrap();
        let v: i64 = s
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
    }

    #[test]
    fn migrates_legacy_db_by_adding_columns() {
        // Emulate a DB created before this change: old transactions shape,
        // user_version 0, one existing row. Opening it through Store must add
        // the new columns in place without error and default the row's flag.
        let mut p = std::env::temp_dir();
        p.push(format!("outflow-migrate-{}.db", std::process::id()));
        let path = p.to_string_lossy().into_owned();
        let _ = std::fs::remove_file(&path);

        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE transactions (
                    id TEXT PRIMARY KEY, account_id TEXT NOT NULL, posted INTEGER NOT NULL,
                    amount_cents INTEGER NOT NULL, description TEXT NOT NULL, payee TEXT,
                    category TEXT, category_source TEXT, pending INTEGER NOT NULL, raw TEXT NOT NULL
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO transactions
                    (id, account_id, posted, amount_cents, description, payee, category, category_source, pending, raw)
                 VALUES ('old', 'acct', 100, -500, 'Legacy', NULL, NULL, NULL, 0, '{}')",
                [],
            )
            .unwrap();
        }

        let s = Store::open(&path).unwrap();
        let v: i64 = s
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        let t = s.transaction("old").unwrap().unwrap();
        assert_eq!(t.transacted_at, None);
        assert_eq!(t.flag, TxnFlag::Spending);
        assert_eq!(t.effective_date(), 100);

        drop(s);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn migrates_v2_db_backfilling_source() {
        // A DB with the v2 shape (no source columns) must gain them on open,
        // with existing rows reading back as simplefin.
        let mut p = std::env::temp_dir();
        p.push(format!("outflow-migrate-v2-{}.db", std::process::id()));
        let path = p.to_string_lossy().into_owned();
        let _ = std::fs::remove_file(&path);

        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (
                    id TEXT PRIMARY KEY, org TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL,
                    balance_cents INTEGER NOT NULL, currency TEXT NOT NULL, last_synced INTEGER NOT NULL
                );
                CREATE TABLE transactions (
                    id TEXT PRIMARY KEY, account_id TEXT NOT NULL, posted INTEGER NOT NULL,
                    amount_cents INTEGER NOT NULL, description TEXT NOT NULL, payee TEXT,
                    category TEXT, category_source TEXT, pending INTEGER NOT NULL, raw TEXT NOT NULL,
                    transacted_at INTEGER, flag TEXT NOT NULL DEFAULT 'spending'
                );
                PRAGMA user_version = 2;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO accounts VALUES ('a1', 'Bank', 'Checking', 'checking', 100, 'USD', 5)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO transactions
                    (id, account_id, posted, amount_cents, description, payee, category, category_source, pending, raw, transacted_at, flag)
                 VALUES ('t1', 'a1', 100, -500, 'Old', NULL, NULL, NULL, 0, '{}', NULL, 'spending')",
                [],
            )
            .unwrap();
        }

        let s = Store::open(&path).unwrap();
        let v: i64 = s
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        assert_eq!(s.transaction("t1").unwrap().unwrap().source, "simplefin");
        assert_eq!(s.accounts().unwrap()[0].source, "simplefin");

        drop(s);
        let _ = std::fs::remove_file(&path);
    }

    /// The new-link path end to end: a NOT_READY first sync (empty cursor)
    /// must commit the item's accounts, mark it synced, and leave the cursor
    /// unset so the next sync starts from the beginning.
    #[test]
    fn not_ready_first_sync_commits_accounts_and_leaves_cursor_unset() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_plaid_item("item1", "Vanguard", 1000).unwrap();
        let accounts = crate::plaid::parse_accounts_get(
            include_str!("../../examples/plaid-accounts-get.json"),
            "Vanguard",
            2000,
        )
        .unwrap();
        let page = crate::plaid::parse_sync_page(
            r#"{"added":[],"modified":[],"removed":[],"next_cursor":"","has_more":false,
                "transactions_update_status":"NOT_READY"}"#,
        )
        .unwrap();
        s.apply_plaid_batch(
            &PlaidBatch {
                item_id: "item1".into(),
                accounts: accounts.clone(),
                upserts: page.added,
                removed_ids: page.removed_ids,
                next_cursor: page.next_cursor,
            },
            2000,
        )
        .unwrap();
        let item = &s.plaid_items().unwrap()[0];
        assert_eq!(item.cursor, None, "an empty cursor must not be stored");
        assert_eq!(item.last_synced, Some(2000));
        assert_eq!(item.status, "ok");
        assert_eq!(s.accounts().unwrap().len(), accounts.len());
    }

    /// An empty cursor never clobbers a real one (e.g. Plaid briefly reporting
    /// NOT_READY again); a non-empty one always advances.
    #[test]
    fn empty_cursor_keeps_the_stored_cursor() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_plaid_item("item1", "Chase", 1000).unwrap();
        let batch = |cursor: &str| PlaidBatch {
            item_id: "item1".into(),
            accounts: vec![],
            upserts: vec![],
            removed_ids: vec![],
            next_cursor: cursor.into(),
        };
        let cursor = |s: &Store| s.plaid_items().unwrap()[0].cursor.clone();
        s.apply_plaid_batch(&batch("cur1"), 2000).unwrap();
        assert_eq!(cursor(&s).as_deref(), Some("cur1"));
        s.apply_plaid_batch(&batch(""), 3000).unwrap();
        assert_eq!(cursor(&s).as_deref(), Some("cur1"));
        assert_eq!(s.plaid_items().unwrap()[0].last_synced, Some(3000));
        s.apply_plaid_batch(&batch("cur2"), 4000).unwrap();
        assert_eq!(cursor(&s).as_deref(), Some("cur2"));
    }

    fn plaid_txn(id: &str, acct: &str, posted: i64, cents: i64, pending: bool) -> Transaction {
        let mut t = txn(id, acct, posted, cents, pending);
        t.source = "plaid".into();
        t
    }

    #[test]
    fn apply_plaid_batch_never_sweeps_pending_and_advances_cursor() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_plaid_item("item1", "Chase", 1000).unwrap();

        // First sync: one pending, one posted.
        let r1 = s
            .apply_plaid_batch(
                &PlaidBatch {
                    item_id: "item1".into(),
                    accounts: vec![],
                    upserts: vec![
                        plaid_txn("pend1", "acct1", 100, -500, true),
                        plaid_txn("post1", "acct1", 90, -900, false),
                    ],
                    removed_ids: vec![],
                    next_cursor: "cur1".into(),
                },
                2000,
            )
            .unwrap();
        assert_eq!(r1.added, 1); // pending counts as neither

        // Second sync touching the same account must NOT sweep the pending row:
        // Plaid deletes pending rows only through `removed_ids`.
        s.apply_plaid_batch(
            &PlaidBatch {
                item_id: "item1".into(),
                accounts: vec![],
                upserts: vec![plaid_txn("post2", "acct1", 95, -700, false)],
                removed_ids: vec![],
                next_cursor: "cur2".into(),
            },
            3000,
        )
        .unwrap();
        assert_eq!(s.count_transactions().unwrap(), 3);

        // Third sync: pending posts under a new id; the predecessor id arrives
        // in removed_ids and is deleted in the same transaction.
        s.apply_plaid_batch(
            &PlaidBatch {
                item_id: "item1".into(),
                accounts: vec![],
                upserts: vec![plaid_txn("post3", "acct1", 100, -500, false)],
                removed_ids: vec!["pend1".into()],
                next_cursor: "cur3".into(),
            },
            4000,
        )
        .unwrap();
        assert_eq!(s.count_transactions().unwrap(), 3);
        assert!(s.transaction("pend1").unwrap().is_none());

        let items = s.plaid_items().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].cursor.as_deref(), Some("cur3"));
        assert_eq!(items[0].last_synced, Some(4000));
        assert_eq!(items[0].status, "ok");
    }

    #[test]
    fn plaid_item_status_and_delete_keep_history() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_plaid_item("item1", "Amex", 10).unwrap();
        s.set_plaid_item_status("item1", "login_required").unwrap();
        assert_eq!(s.plaid_items().unwrap()[0].status, "login_required");
        // Relinking the same item resets status to ok.
        s.upsert_plaid_item("item1", "Amex", 10).unwrap();
        assert_eq!(s.plaid_items().unwrap()[0].status, "ok");

        s.apply_plaid_batch(
            &PlaidBatch {
                item_id: "item1".into(),
                accounts: vec![],
                upserts: vec![plaid_txn("t1", "acct1", 100, -500, false)],
                removed_ids: vec![],
                next_cursor: "c".into(),
            },
            20,
        )
        .unwrap();
        s.delete_plaid_item("item1").unwrap();
        assert!(s.plaid_items().unwrap().is_empty());
        // Transactions survive the unlink — the archive is permanent.
        assert_eq!(s.count_transactions().unwrap(), 1);
    }

    #[test]
    fn sync_log_round_trip() {
        let s = Store::open_in_memory().unwrap();
        let id = s.log_sync_start("plaid:item1", 100).unwrap();
        s.log_sync_finish(id, 110, 5, 2, Some("ok")).unwrap();
        let log = s.sync_log(10).unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].source, "plaid:item1");
        assert_eq!(log[0].started, 100);
        assert_eq!(log[0].finished, Some(110));
        assert_eq!(log[0].added, Some(5));
        assert_eq!(log[0].updated, Some(2));
    }

    #[test]
    fn matches_dedupe_and_status_flow() {
        let s = Store::open_in_memory().unwrap();
        let id = s
            .insert_match(
                "bank1",
                "card1",
                MatchStatus::Proposed,
                MatchConfidence::Medium,
                Some("same amount"),
                100,
            )
            .unwrap()
            .unwrap();
        // Re-detection of the same pair is a no-op that preserves the decision.
        assert!(s
            .insert_match(
                "bank1",
                "card1",
                MatchStatus::Proposed,
                MatchConfidence::High,
                None,
                200
            )
            .unwrap()
            .is_none());

        s.set_match_status(id, MatchStatus::Rejected).unwrap();
        assert!(s.matches(Some(MatchStatus::Proposed)).unwrap().is_empty());
        assert_eq!(s.matches(Some(MatchStatus::Rejected)).unwrap().len(), 1);
        assert_eq!(
            s.decided_pairs().unwrap(),
            vec![("bank1".to_string(), "card1".to_string())]
        );
        assert_eq!(
            s.match_by_id(id).unwrap().unwrap().status,
            MatchStatus::Rejected
        );
    }

    #[test]
    fn reset_data_clears_matches_and_plaid_cursors_but_keeps_items() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_plaid_item("item1", "Chase", 10).unwrap();
        s.apply_plaid_batch(
            &PlaidBatch {
                item_id: "item1".into(),
                accounts: vec![],
                upserts: vec![plaid_txn("t1", "acct1", 100, -500, false)],
                removed_ids: vec![],
                next_cursor: "cur".into(),
            },
            20,
        )
        .unwrap();
        s.insert_match(
            "b",
            "c",
            MatchStatus::Proposed,
            MatchConfidence::High,
            None,
            30,
        )
        .unwrap();

        s.reset_data().unwrap();

        assert_eq!(s.count_transactions().unwrap(), 0);
        assert!(s.matches(None).unwrap().is_empty());
        let items = s.plaid_items().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].cursor, None);
    }

    #[test]
    fn unaccept_returns_the_pair_to_review_and_restores_the_legs() {
        let s = Store::open_in_memory().unwrap();
        let mut card = txn("card", "acct2", 100, 50_000, false);
        card.pfc_primary = Some("LOAN_PAYMENTS".into());
        card.pfc_detailed = Some("LOAN_PAYMENTS_CREDIT_CARD_PAYMENT".into());
        // As a sync stores it: the flag its Plaid category gives, no override.
        card.flag =
            crate::plaid::flag_from_pfc(card.pfc_primary.as_deref(), card.pfc_detailed.as_deref());
        s.upsert_transactions(&[txn("bank", "acct1", 100, -50_000, false), card])
            .unwrap();
        let seeded = |id: &str| s.transaction(id).unwrap().unwrap().flag;
        let (bank_before, card_before) = (seeded("bank"), seeded("card"));
        let id = s
            .insert_match(
                "bank",
                "card",
                MatchStatus::Proposed,
                MatchConfidence::Medium,
                None,
                0,
            )
            .unwrap()
            .unwrap();
        // Not accepted yet: nothing to undo.
        assert_eq!(
            s.unaccept_match(id).unwrap(),
            Unaccept::NotAccepted(MatchStatus::Proposed)
        );
        assert_eq!(s.unaccept_match(999).unwrap(), Unaccept::NotFound);

        // Accepted before v14: flags set by hand, nothing recorded, so the
        // legs fall back to the flag Plaid's category gives.
        s.set_flag("bank", TxnFlag::CardPayment, false).unwrap();
        s.set_flag("card", TxnFlag::CardPayment, false).unwrap();
        s.set_match_status(id, MatchStatus::Accepted).unwrap();

        assert_eq!(s.unaccept_match(id).unwrap(), Unaccept::Done);
        assert_eq!(
            s.match_by_id(id).unwrap().unwrap().status,
            MatchStatus::Proposed
        );
        assert_eq!(seeded("bank"), bank_before);
        assert_eq!(seeded("card"), card_before);
    }

    fn proposal(s: &Store, bank: &str, card: &str) -> i64 {
        s.insert_match(
            bank,
            card,
            MatchStatus::Proposed,
            MatchConfidence::Medium,
            None,
            0,
        )
        .unwrap()
        .unwrap()
    }

    fn status(s: &Store, id: i64) -> MatchStatus {
        s.match_by_id(id).unwrap().unwrap().status
    }

    #[test]
    fn unaccept_restores_a_prior_override_and_the_proposals_it_retired() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_transactions(&[
            txn("bank", "acct1", 100, -50_000, false),
            txn("card", "acct2", 100, 50_000, false),
            txn("card2", "acct3", 100, 50_000, false),
        ])
        .unwrap();
        // The owner had marked the bank leg Moved before the pair was found.
        s.set_flag("bank", TxnFlag::Transfer, false).unwrap();
        let id = proposal(&s, "bank", "card");
        let rival = proposal(&s, "bank", "card2");
        let owners_own = proposal(&s, "other", "card");
        s.reject_match(owners_own).unwrap();

        assert!(s.accept_match(id).unwrap());
        assert_eq!(status(&s, rival), MatchStatus::Rejected);
        // Accepting again records nothing new (the legs are CardPayment now).
        assert!(s.accept_match(id).unwrap());
        assert!(!s.accept_match(999).unwrap());

        assert_eq!(s.unaccept_match(id).unwrap(), Unaccept::Done);
        let t = |id: &str| s.transaction(id).unwrap().unwrap();
        assert_eq!(t("bank").flag, TxnFlag::Transfer);
        assert_eq!(t("card").flag, TxnFlag::Spending);
        let overridden = |id: &str| -> bool {
            s.conn
                .query_row(
                    "SELECT flag_overridden FROM transactions WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert!(overridden("bank"));
        assert!(!overridden("card"));
        assert_eq!(status(&s, id), MatchStatus::Proposed);
        assert_eq!(status(&s, rival), MatchStatus::Proposed);
        // The owner's own rejection stays.
        assert_eq!(status(&s, owners_own), MatchStatus::Rejected);
    }

    #[test]
    fn rejecting_an_accepted_pair_undoes_the_accept_first() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_transactions(&[
            txn("bank", "acct1", 100, -50_000, false),
            txn("card", "acct2", 100, 50_000, false),
            txn("card2", "acct3", 100, 50_000, false),
        ])
        .unwrap();
        let id = proposal(&s, "bank", "card");
        let rival = proposal(&s, "bank", "card2");
        s.accept_match(id).unwrap();
        assert!(s.reject_match(id).unwrap());
        assert_eq!(status(&s, id), MatchStatus::Rejected);
        assert_eq!(status(&s, rival), MatchStatus::Proposed);
        assert_eq!(
            s.transaction("bank").unwrap().unwrap().flag,
            TxnFlag::Spending
        );
        assert!(!s.reject_match(999).unwrap());
    }

    #[test]
    fn a_retired_proposal_another_accepted_pair_holds_waits_for_that_pair() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_transactions(&[
            txn("b1", "acct1", 100, -50_000, false),
            txn("b2", "acct1", 100, -50_000, false),
            txn("c1", "acct2", 100, 50_000, false),
            txn("c2", "acct2", 100, 50_000, false),
        ])
        .unwrap();
        let a = proposal(&s, "b1", "c1");
        let b = proposal(&s, "b2", "c2");
        // Shares b1 with A and c2 with B.
        let p = proposal(&s, "b1", "c2");
        s.accept_match(a).unwrap(); // retires P
        s.accept_match(b).unwrap();
        s.unaccept_match(a).unwrap();
        // B still holds c2: P stays retired, now B's to give back.
        assert_eq!(status(&s, p), MatchStatus::Rejected);
        s.unaccept_match(b).unwrap();
        assert_eq!(status(&s, p), MatchStatus::Proposed);
    }

    fn account_of(id: &str, kind: AccountKind) -> Account {
        Account {
            id: id.into(),
            org: "Bank".into(),
            name: "Account".into(),
            kind,
            balance: Money::from_cents(100),
            currency: "USD".into(),
            last_synced: 0,
            source: default_source(),
            nickname: None,
            hidden: false,
            item_id: None,
            kind_from_bank: None,
        }
    }

    #[test]
    fn the_owners_account_type_wins_and_survives_a_sync() {
        let s = Store::open_in_memory().unwrap();
        let a = account_of("hysa", AccountKind::Checking);
        s.upsert_accounts(std::slice::from_ref(&a)).unwrap();
        assert_eq!(
            s.set_account_kind("hysa", Some(AccountKind::Savings))
                .unwrap(),
            SetKind::Done
        );
        s.upsert_accounts(std::slice::from_ref(&a)).unwrap();
        let got = &s.accounts().unwrap()[0];
        assert_eq!(got.kind, AccountKind::Savings);
        assert_eq!(got.kind_from_bank, Some(AccountKind::Checking));
        assert!(!s.has_credit_account().unwrap());

        // An asset can't become a debt (the balance sign follows the bank).
        assert_eq!(
            s.set_account_kind("hysa", Some(AccountKind::Credit))
                .unwrap(),
            SetKind::CrossesSign {
                bank: AccountKind::Checking
            }
        );
        assert_eq!(s.set_account_kind("nope", None).unwrap(), SetKind::NotFound);
        // Back to the bank's type clears the override.
        s.set_account_kind("hysa", Some(AccountKind::Checking))
            .unwrap();
        let got = &s.accounts().unwrap()[0];
        assert_eq!(got.kind, AccountKind::Checking);
        assert_eq!(got.kind_from_bank, None);
    }

    #[test]
    fn a_moved_group_teaches_the_merchant_and_undoes_whole() {
        let s = Store::open_in_memory().unwrap();
        let mut rows = vec![
            txn("a", "chk", 100, -10_000, false),
            txn("b", "chk", 200, -20_000, false),
            txn("c", "chk", 300, -5_000, false),
            txn("other", "chk", 300, -5_000, false),
        ];
        for r in rows.iter_mut().take(3) {
            r.payee = Some("ACME INVEST XFER".into());
            r.flag = TxnFlag::Invest;
        }
        rows[2].flag = TxnFlag::Transfer;
        rows[3].payee = Some("Coffee".into());
        s.upsert_transactions(&rows).unwrap();
        let flag = |id: &str| s.transaction(id).unwrap().unwrap().flag;

        let edit = s.set_moved_group("a", TxnFlag::Save).unwrap().unwrap();
        assert_eq!(edit.changed, 3);
        assert!(edit.rule_id.is_some());
        assert_eq!([flag("a"), flag("b"), flag("c")], [TxnFlag::Save; 3]);
        assert_eq!(flag("other"), TxnFlag::Spending);
        // A future row from the merchant follows the rule.
        let mut d = txn("d", "chk", 400, -1_000, false);
        d.payee = Some("ACME INVEST XFER".into());
        s.upsert_transactions(&[d]).unwrap();
        s.apply_flags().unwrap();
        assert_eq!(flag("d"), TxnFlag::Save);

        // Undo restores the three rows and drops the rule it created; the
        // row the rule caught later keeps its flag.
        assert_eq!(s.undo_moved_group(&edit.undo).unwrap(), 3);
        assert_eq!(flag("a"), TxnFlag::Invest);
        assert_eq!(flag("b"), TxnFlag::Invest);
        assert_eq!(flag("c"), TxnFlag::Transfer);
        assert!(s.flag_rules().unwrap().is_empty());
        assert_eq!(flag("d"), TxnFlag::Save);

        // Between doesn't pull a row out of a finer group.
        let edit = s.set_moved_group("c", TxnFlag::Transfer).unwrap().unwrap();
        assert_eq!(edit.changed, 0);
        assert_eq!(flag("a"), TxnFlag::Invest);
        assert!(s.set_moved_group("nope", TxnFlag::Save).unwrap().is_none());
    }

    #[test]
    fn a_fixture_pull_keeps_the_connection_a_sync_recorded() {
        let s = Store::open_in_memory().unwrap();
        let mut a = Account {
            id: "acct1".into(),
            org: "Bank".into(),
            name: "Checking".into(),
            kind: AccountKind::Checking,
            balance: Money::from_cents(0),
            currency: "USD".into(),
            last_synced: 0,
            source: default_source(),
            nickname: None,
            hidden: false,
            item_id: Some("item1".into()),
            kind_from_bank: None,
        };
        s.upsert_accounts(std::slice::from_ref(&a)).unwrap();
        a.item_id = None;
        s.upsert_accounts(std::slice::from_ref(&a)).unwrap();
        assert_eq!(s.accounts().unwrap()[0].item_id.as_deref(), Some("item1"));
    }

    #[test]
    fn unaccept_keeps_a_leg_another_accepted_pair_uses() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_transactions(&[
            txn("bank", "acct1", 100, -50_000, false),
            txn("c1", "acct2", 100, 25_000, false),
            txn("c2", "acct3", 100, 25_000, false),
        ])
        .unwrap();
        let mut ids = vec![];
        for card in ["c1", "c2"] {
            let id = s
                .insert_match(
                    "bank",
                    card,
                    MatchStatus::Accepted,
                    MatchConfidence::High,
                    None,
                    0,
                )
                .unwrap()
                .unwrap();
            s.set_flag("bank", TxnFlag::CardPayment, false).unwrap();
            s.set_flag(card, TxnFlag::CardPayment, false).unwrap();
            ids.push(id);
        }
        assert_eq!(s.unaccept_match(ids[0]).unwrap(), Unaccept::Done);
        let flag = |id: &str| s.transaction(id).unwrap().unwrap().flag;
        assert_eq!(
            flag("bank"),
            TxnFlag::CardPayment,
            "still paid by c2's pair"
        );
        assert_eq!(flag("c1"), TxnFlag::Spending);
        assert_eq!(flag("c2"), TxnFlag::CardPayment);
    }

    #[test]
    fn set_flag_learns_rule_and_apply_flags_catches_siblings() {
        let s = Store::open_in_memory().unwrap();
        // Both share merchant() == "d" (payee None → description), so a learned
        // rule on one flags the other.
        s.upsert_transactions(&[
            txn("a", "acct1", 100, -500, false),
            txn("b", "acct1", 200, -600, false),
        ])
        .unwrap();

        let rule = s.set_flag("a", TxnFlag::Transfer, true).unwrap();
        assert!(rule.is_some());
        // Sibling stays Spending until an apply pass runs.
        assert_eq!(s.transaction("b").unwrap().unwrap().flag, TxnFlag::Spending);

        assert_eq!(s.apply_flags().unwrap(), 1);
        assert_eq!(s.transaction("b").unwrap().unwrap().flag, TxnFlag::Transfer);
        // Idempotent: nothing left to change.
        assert_eq!(s.apply_flags().unwrap(), 0);
    }

    #[test]
    fn flag_survives_repull() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_transactions(&[txn("a", "acct1", 100, -500, false)])
            .unwrap();
        s.set_flag("a", TxnFlag::CardPayment, false).unwrap();
        // A re-pull of the same id must not reset the manual flag to Spending.
        s.upsert_transactions(&[txn("a", "acct1", 100, -500, false)])
            .unwrap();
        assert_eq!(
            s.transaction("a").unwrap().unwrap().flag,
            TxnFlag::CardPayment
        );
    }

    #[test]
    fn nickname_survives_repull_and_clears() {
        let s = Store::open_in_memory().unwrap();
        let a = Account {
            id: "acct1".into(),
            org: "Chase".into(),
            name: "CREDIT CARD (5555)".into(),
            kind: AccountKind::Credit,
            balance: Money::from_cents(0),
            currency: "USD".into(),
            last_synced: 0,
            source: default_source(),
            nickname: None,
            hidden: false,
            item_id: None,
            kind_from_bank: None,
        };
        s.upsert_accounts(std::slice::from_ref(&a)).unwrap();
        s.set_account_nickname("acct1", Some("Travel Card"))
            .unwrap();
        // A re-pull carries no nickname (binds NULL) but must not wipe it.
        s.upsert_accounts(&[a]).unwrap();
        assert_eq!(
            s.accounts().unwrap()[0].nickname.as_deref(),
            Some("Travel Card")
        );
        // Empty/whitespace clears back to NULL.
        s.set_account_nickname("acct1", Some("  ")).unwrap();
        assert_eq!(s.accounts().unwrap()[0].nickname, None);
    }

    fn account(id: &str) -> Account {
        Account {
            id: id.into(),
            org: "Bank".into(),
            name: format!("{id} (0000)"),
            kind: AccountKind::Checking,
            balance: Money::from_cents(0),
            currency: "USD".into(),
            last_synced: 0,
            source: default_source(),
            nickname: None,
            hidden: false,
            item_id: None,
            kind_from_bank: None,
        }
    }

    fn invest(id: &str, cents: i64) -> Account {
        Account {
            kind: AccountKind::Investment,
            balance: Money::from_cents(cents),
            ..account(id)
        }
    }

    fn security(id: &str, is_cash: bool) -> Security {
        Security {
            security_id: id.into(),
            ticker: Some(id.to_uppercase()),
            name: id.into(),
            sec_type: "etf".into(),
            is_cash,
            cusip: None,
            isin: None,
            close_price: None,
            close_price_as_of: None,
        }
    }

    fn position(acct: &str, sec: &str, cents: i64) -> Holding {
        Holding {
            account_id: acct.into(),
            security_id: sec.into(),
            quantity: "1.5".into(),
            price: "2.0001".into(),
            value: Money::from_cents(cents),
            cost_basis: None,
            price_as_of: None,
            currency: None,
        }
    }

    fn itxn(id: &str, acct: &str, date: &str, cents: i64) -> InvestmentTxn {
        InvestmentTxn {
            id: id.into(),
            account_id: acct.into(),
            security_id: Some("vti".into()),
            date: date.into(),
            name: "BUY".into(),
            txn_type: "buy".into(),
            subtype: "buy".into(),
            quantity: "1".into(),
            price: "10".into(),
            amount: Money::from_cents(cents),
            fees: None,
            currency: Some("USD".into()),
            cancel_txn_id: None,
        }
    }

    #[test]
    fn investment_txns_upsert_by_id_and_hide_with_account() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_accounts(&[invest("a", 0), invest("b", 0)])
            .unwrap();
        let secs = [security("vti", false)];
        let first = [
            itxn("t1", "a", "2026-09-01", -10_00),
            itxn("t2", "b", "2026-10-01", -20_00),
        ];
        assert_eq!(s.upsert_investment_txns(&secs, &first, 1).unwrap(), 2);
        // Re-sync of an overlapping window: t2 refreshed, t3 new.
        let mut t2 = itxn("t2", "b", "2026-10-01", -21_00);
        t2.name = "BUY (corrected)".into();
        let again = [t2, itxn("t3", "a", "2026-10-05", -5_00)];
        assert_eq!(s.upsert_investment_txns(&secs, &again, 2).unwrap(), 1);

        let all = s.investment_txns().unwrap();
        assert_eq!(
            all.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["t3", "t2", "t1"] // newest first
        );
        assert_eq!(all[1].amount.cents(), -21_00);
        assert_eq!(all[1].name, "BUY (corrected)");
        assert_eq!(
            s.latest_investment_txn_date(&["a"]).unwrap().as_deref(),
            Some("2026-10-05")
        );
        assert_eq!(s.latest_investment_txn_date(&["zzz"]).unwrap(), None);

        s.set_account_hidden("b", true).unwrap();
        assert_eq!(s.investment_txns().unwrap().len(), 2);
        // Hidden accounts still count for the sync window.
        assert_eq!(
            s.latest_investment_txn_date(&["b"]).unwrap().as_deref(),
            Some("2026-10-01")
        );
    }

    #[test]
    fn snapshot_replaces_holdings_and_appends_history() {
        let s = Store::open_in_memory().unwrap();
        let brk = [invest("brk", 1_000_00)];
        s.upsert_accounts(&brk).unwrap();
        let secs = [
            security("vmfxx", true),
            security("vti", false),
            security("gme", false),
        ];

        let first = [
            position("brk", "vmfxx", 100_00),
            position("brk", "vti", 800_00),
            position("brk", "gme", 50_00),
        ];
        s.record_item_snapshot(&brk, Some((&secs, &first)), 100)
            .unwrap();
        // GME sold: the next sync's positions replace the set entirely.
        let second = [
            position("brk", "vmfxx", 100_00),
            position("brk", "vti", 850_00),
        ];
        s.record_item_snapshot(&brk, Some((&secs, &second)), 200)
            .unwrap();

        let held = s.current_holdings().unwrap();
        assert_eq!(held.len(), 2);
        assert!(held.iter().all(|h| h.security_id != "gme"));
        assert_eq!(held[0].quantity, "1.5"); // exact text round-trips
        assert_eq!(held[0].price, "2.0001");

        let snaps = s.balance_snapshots(None, None).unwrap();
        assert_eq!(snaps.len(), 2);
        // 100 cash fund + (1000 - 950) uninvested on the second sync.
        assert_eq!(snaps[1].cash.cents(), 150_00);
        assert_eq!(s.balance_snapshots(Some(150), None).unwrap().len(), 1);

        // A sync with no holdings (fetch failed / no consent) keeps the
        // last-known positions and computes cash from them.
        s.record_item_snapshot(&brk, None, 300).unwrap();
        assert_eq!(s.current_holdings().unwrap().len(), 2);
        assert_eq!(
            s.balance_snapshots(None, None).unwrap()[2].cash.cents(),
            150_00
        );
        // until is exclusive: the sync at 300 is left out.
        assert_eq!(s.balance_snapshots(None, Some(300)).unwrap().len(), 2);
        assert_eq!(s.balance_snapshots(Some(150), Some(300)).unwrap().len(), 1);
        let n: i64 = s
            .conn
            .query_row("SELECT COUNT(*) FROM holding_snapshots", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 5);

        // Each position remembers the sync that last refreshed it; the
        // holdings-less sync at 300 didn't touch them.
        let synced = s.current_holdings_synced().unwrap();
        assert!(synced.iter().all(|(_, at)| *at == Some(200)));
        let hist = s.holding_snapshots(None, None).unwrap();
        assert_eq!(hist.len(), 5);
        assert_eq!(hist[0].taken_at, 100);
        assert_eq!(hist[0].price.as_deref(), Some("2.0001"));
        assert_eq!(s.holding_snapshots(Some(150), None).unwrap().len(), 2);
        assert_eq!(s.holding_snapshots(None, Some(150)).unwrap().len(), 3);
    }

    #[test]
    fn holding_detail_fields_round_trip() {
        let s = Store::open_in_memory().unwrap();
        let brk = [invest("brk", 1_000_00)];
        s.upsert_accounts(&brk).unwrap();
        let secs = [Security {
            cusip: Some("922908769".into()),
            isin: Some("US9229087690".into()),
            close_price: Some("301.25".into()),
            close_price_as_of: Some("2026-10-21".into()),
            ..security("vti", false)
        }];
        let holds = [Holding {
            price_as_of: Some("2026-10-21".into()),
            currency: Some("USD".into()),
            cost_basis: Some(Money::from_cents(700_00)),
            ..position("brk", "vti", 900_00)
        }];
        s.record_item_snapshot(&brk, Some((&secs, &holds)), 100)
            .unwrap();
        assert_eq!(s.securities().unwrap(), secs);
        assert_eq!(s.current_holdings().unwrap(), holds);
    }

    #[test]
    fn v11_splits_transfer_rows_into_moved_groups() {
        let s = Store::open_in_memory().unwrap();
        let raw = |primary: &str, detailed: &str| {
            format!(
                r#"{{"personal_finance_category":{{"primary":"{primary}","detailed":"{detailed}"}}}}"#
            )
        };
        let ins = |id: &str, flag: &str, raw: &str| {
            s.conn
                .execute(
                    "INSERT INTO transactions (id, account_id, posted, amount_cents, description,
                        pending, raw, flag, source)
                     VALUES (?1, 'chk', 0, -100, 'x', 0, ?2, ?3, 'plaid')",
                    params![id, raw, flag],
                )
                .unwrap();
        };
        let brokerage = raw(
            "TRANSFER_OUT",
            "TRANSFER_OUT_INVESTMENT_AND_RETIREMENT_FUNDS",
        );
        ins("ira", "transfer", &brokerage);
        ins(
            "sav",
            "transfer",
            &raw("TRANSFER_OUT", "TRANSFER_OUT_SAVINGS"),
        );
        ins(
            "car",
            "transfer",
            &raw("LOAN_PAYMENTS", "LOAN_PAYMENTS_CAR_PAYMENT"),
        );
        ins(
            "acct",
            "transfer",
            &raw("TRANSFER_OUT", "TRANSFER_OUT_ACCOUNT_TRANSFER"),
        );
        // The user said this savings transfer is real spending: left alone.
        ins(
            "mine",
            "spending",
            &raw("TRANSFER_OUT", "TRANSFER_OUT_SAVINGS"),
        );
        ins("junk", "transfer", "not json");
        s.conn.pragma_update(None, "user_version", 10).unwrap();
        s.run_migrations().unwrap();
        let flag = |id: &str| s.transaction(id).unwrap().unwrap().flag;
        assert_eq!(flag("ira"), TxnFlag::Invest);
        assert_eq!(flag("sav"), TxnFlag::Save);
        assert_eq!(flag("car"), TxnFlag::LoanPaydown);
        assert_eq!(flag("acct"), TxnFlag::Transfer); // between own accounts
        assert_eq!(flag("mine"), TxnFlag::Spending);
        assert_eq!(flag("junk"), TxnFlag::Transfer);
    }

    #[test]
    fn transfer_rule_does_not_downgrade_a_finer_moved_group() {
        let s = Store::open_in_memory().unwrap();
        let mut a = txn("a", "chk", 100, -500, false);
        a.payee = Some("Example Brokerage".into());
        a.flag = TxnFlag::Invest;
        let mut b = txn("b", "chk", 200, -700, false);
        b.payee = Some("Example Brokerage".into());
        s.upsert_transactions(&[a, b]).unwrap();
        let key = normalize_payee("Example Brokerage");
        s.add_flag_rule(MatchType::Exact, &key, TxnFlag::Transfer)
            .unwrap();
        assert_eq!(s.apply_flags().unwrap(), 1);
        // The spending row moves; the row already known to be Invest stays.
        assert_eq!(s.transaction("a").unwrap().unwrap().flag, TxnFlag::Invest);
        assert_eq!(s.transaction("b").unwrap().unwrap().flag, TxnFlag::Transfer);
    }

    #[test]
    fn v10_backfill_reflags_only_untouched_loan_payments() {
        let s = Store::open_in_memory().unwrap();
        let raw = |primary: &str, detailed: &str| {
            format!(
                r#"{{"personal_finance_category":{{"primary":"{primary}","detailed":"{detailed}"}}}}"#
            )
        };
        let ins = |id: &str, flag: &str, raw: &str| {
            s.conn
                .execute(
                    "INSERT INTO transactions (id, account_id, posted, amount_cents, description,
                        pending, raw, flag, source)
                     VALUES (?1, 'chk', 0, -100, 'x', 0, ?2, ?3, 'plaid')",
                    params![id, raw, flag],
                )
                .unwrap();
        };
        ins(
            "mortgage",
            "spending",
            &raw("LOAN_PAYMENTS", "LOAN_PAYMENTS_MORTGAGE_PAYMENT"),
        );
        ins(
            "card",
            "spending",
            &raw("LOAN_PAYMENTS", "LOAN_PAYMENTS_CREDIT_CARD_PAYMENT"),
        );
        ins(
            "coffee",
            "spending",
            &raw("FOOD_AND_DRINK", "FOOD_AND_DRINK_COFFEE"),
        );
        ins(
            "chosen",
            "card_payment",
            &raw("LOAN_PAYMENTS", "LOAN_PAYMENTS_CAR_PAYMENT"),
        );
        ins("junk", "spending", "not json");
        s.conn.pragma_update(None, "user_version", 9).unwrap();
        s.run_migrations().unwrap();
        let flag = |id: &str| s.transaction(id).unwrap().unwrap().flag;
        // v10 moves it off spending, v11 refines it to its Moved group.
        assert_eq!(flag("mortgage"), TxnFlag::LoanPaydown);
        assert_eq!(flag("card"), TxnFlag::Spending); // not a loan; left alone
        assert_eq!(flag("coffee"), TxnFlag::Spending);
        assert_eq!(flag("chosen"), TxnFlag::CardPayment); // user's flag survives
        assert_eq!(flag("junk"), TxnFlag::Spending);
        // Runs once: a later user move back to spending sticks.
        s.set_flag("mortgage", TxnFlag::Spending, false).unwrap();
        s.run_migrations().unwrap();
        assert_eq!(flag("mortgage"), TxnFlag::Spending);
    }

    fn pfc_raw(primary: &str, detailed: &str) -> String {
        format!(
            r#"{{"personal_finance_category":{{"primary":"{primary}","detailed":"{detailed}"}}}}"#
        )
    }

    #[test]
    fn v12_backfills_pfc_columns_and_keeps_every_flag() {
        // A real v11 file: the three columns don't exist yet.
        let mut p = std::env::temp_dir();
        p.push(format!("outflow-migrate-v11-{}.db", std::process::id()));
        let path = p.to_string_lossy().into_owned();
        let _ = std::fs::remove_file(&path);
        {
            let s = Store::open(&path).unwrap();
            s.conn
                .execute_batch(
                    "ALTER TABLE transactions DROP COLUMN pfc_primary;
                     ALTER TABLE transactions DROP COLUMN pfc_detailed;
                     ALTER TABLE transactions DROP COLUMN flag_overridden;
                     PRAGMA user_version = 11;",
                )
                .unwrap();
            let ins = |id: &str, flag: &str, raw: &str, source: &str| {
                s.conn
                    .execute(
                        "INSERT INTO transactions (id, account_id, posted, amount_cents,
                            description, pending, raw, flag, source)
                         VALUES (?1, 'chk', 0, -100, 'x', 0, ?2, ?3, ?4)",
                        params![id, raw, flag, source],
                    )
                    .unwrap();
            };
            // Seeded by Plaid and untouched.
            ins(
                "coffee",
                "spending",
                &pfc_raw("FOOD_AND_DRINK", "FOOD_AND_DRINK_COFFEE"),
                "plaid",
            );
            ins(
                "ira",
                "invest",
                &pfc_raw(
                    "TRANSFER_OUT",
                    "TRANSFER_OUT_INVESTMENT_AND_RETIREMENT_FUNDS",
                ),
                "plaid",
            );
            // The user said this savings transfer is spending.
            ins(
                "mine",
                "spending",
                &pfc_raw("TRANSFER_OUT", "TRANSFER_OUT_SAVINGS"),
                "plaid",
            );
            // An accepted match on a row Plaid had as plain spending.
            ins(
                "pay",
                "card_payment",
                &pfc_raw("GENERAL_MERCHANDISE", "GENERAL_MERCHANDISE_OTHER"),
                "plaid",
            );
            // Old SimpleFIN row with a rule's flag and no Plaid category.
            ins("old", "transfer", r#"{"memo":"x"}"#, "simplefin");
            ins("junk", "spending", "not json", "plaid");
        }

        let s = Store::open(&path).unwrap();
        let v: i64 = s
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        let t = |id: &str| s.transaction(id).unwrap().unwrap();
        let overridden = |id: &str| -> i64 {
            s.conn
                .query_row(
                    "SELECT flag_overridden FROM transactions WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(t("coffee").pfc_primary.as_deref(), Some("FOOD_AND_DRINK"));
        assert_eq!(
            t("coffee").pfc_detailed.as_deref(),
            Some("FOOD_AND_DRINK_COFFEE")
        );
        assert_eq!(t("old").pfc_primary, None);
        assert_eq!(t("junk").pfc_detailed, None);
        // Every effective flag is what it was at v11.
        assert_eq!(t("coffee").flag, TxnFlag::Spending);
        assert_eq!(t("ira").flag, TxnFlag::Invest);
        assert_eq!(t("mine").flag, TxnFlag::Spending);
        assert_eq!(t("pay").flag, TxnFlag::CardPayment);
        assert_eq!(t("old").flag, TxnFlag::Transfer);
        assert_eq!(t("junk").flag, TxnFlag::Spending);
        // Only the rows whose flag differs from Plaid's are overrides.
        for (id, want) in [
            ("coffee", 0),
            ("ira", 0),
            ("mine", 1),
            ("pay", 1),
            ("old", 1),
            ("junk", 0),
        ] {
            assert_eq!(overridden(id), want, "{id}");
        }
        drop(s);
        let _ = std::fs::remove_file(&path);
    }

    fn pfc_txn(id: &str, primary: &str, detailed: &str) -> Transaction {
        let mut t = txn(id, "chk", 100, -500, false);
        t.raw = pfc_raw(primary, detailed);
        t.pfc_primary = Some(primary.into());
        t.pfc_detailed = Some(detailed.into());
        t.flag = crate::plaid::flag_from_pfc(Some(primary), Some(detailed));
        t
    }

    #[test]
    fn resync_reclassifies_only_rows_without_an_override() {
        let s = Store::open_in_memory().unwrap();
        let a = pfc_txn("a", "GENERAL_MERCHANDISE", "GENERAL_MERCHANDISE_OTHER");
        let b = pfc_txn("b", "GENERAL_MERCHANDISE", "GENERAL_MERCHANDISE_OTHER");
        s.upsert_transactions(&[a, b]).unwrap();
        s.set_flag("b", TxnFlag::Spending, false).unwrap(); // user's call
                                                            // Plaid later says both were transfers to savings.
        let a2 = pfc_txn("a", "TRANSFER_OUT", "TRANSFER_OUT_SAVINGS");
        let b2 = pfc_txn("b", "TRANSFER_OUT", "TRANSFER_OUT_SAVINGS");
        s.upsert_transactions(&[a2, b2]).unwrap();
        let a = s.transaction("a").unwrap().unwrap();
        let b = s.transaction("b").unwrap().unwrap();
        assert_eq!(a.pfc_detailed.as_deref(), Some("TRANSFER_OUT_SAVINGS"));
        assert_eq!(b.pfc_detailed.as_deref(), Some("TRANSFER_OUT_SAVINGS"));
        assert_eq!(a.flag, TxnFlag::Save);
        assert_eq!(b.flag, TxnFlag::Spending);
    }

    #[test]
    fn inserted_flag_reads_back_even_without_a_category() {
        let s = Store::open_in_memory().unwrap();
        let mut t = txn("t", "chk", 100, -500, false);
        t.flag = TxnFlag::Transfer;
        s.upsert_transactions(&[t]).unwrap();
        assert_eq!(s.transaction("t").unwrap().unwrap().flag, TxnFlag::Transfer);
    }

    #[test]
    fn clear_flag_returns_to_plaids_classification() {
        let s = Store::open_in_memory().unwrap();
        let seeded = pfc_txn("pay", "LOAN_PAYMENTS", "LOAN_PAYMENTS_CREDIT_CARD_PAYMENT");
        let plain = txn("plain", "chk", 100, -500, false);
        s.upsert_transactions(&[seeded, plain]).unwrap();
        s.set_flag("pay", TxnFlag::Spending, false).unwrap();
        s.set_flag("plain", TxnFlag::CardPayment, false).unwrap();
        s.clear_flag("pay").unwrap();
        s.clear_flag("plain").unwrap();
        let flag = |id: &str| s.transaction(id).unwrap().unwrap().flag;
        assert_eq!(flag("pay"), TxnFlag::CardPayment);
        assert_eq!(flag("plain"), TxnFlag::Spending);
    }

    #[test]
    fn apply_flags_marks_its_changes_as_overrides() {
        let s = Store::open_in_memory().unwrap();
        let mut t = pfc_txn("t", "GENERAL_MERCHANDISE", "GENERAL_MERCHANDISE_OTHER");
        t.payee = Some("Example Brokerage".into());
        s.upsert_transactions(&[t.clone()]).unwrap();
        let key = normalize_payee("Example Brokerage");
        s.add_flag_rule(MatchType::Exact, &key, TxnFlag::Invest)
            .unwrap();
        assert_eq!(s.apply_flags().unwrap(), 1);
        // A re-sync with the same category keeps the rule's flag.
        s.upsert_transactions(&[t]).unwrap();
        assert_eq!(s.transaction("t").unwrap().unwrap().flag, TxnFlag::Invest);
    }

    /// The Plaid category is read from its columns, never by searching the
    /// stored JSON (ho-2mj.8.3). Test modules are skipped.
    #[test]
    fn no_production_code_searches_raw() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let src = std::fs::read_to_string(&path).unwrap();
            let prod = src.split("#[cfg(test)]").next().unwrap();
            assert!(
                !prod.contains(".raw.contains("),
                "{} searches raw",
                path.display()
            );
        }
    }

    #[test]
    fn v7_db_gains_holding_detail_columns() {
        let mut p = std::env::temp_dir();
        p.push(format!("outflow-migrate-v7-{}.db", std::process::id()));
        let path = p.to_string_lossy().into_owned();
        let _ = std::fs::remove_file(&path);
        {
            // The v7 holdings tables, with one pre-v8 position and snapshot.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE securities (security_id TEXT PRIMARY KEY, ticker TEXT,
                    name TEXT NOT NULL, type TEXT NOT NULL, is_cash INTEGER NOT NULL,
                    updated INTEGER NOT NULL);
                 CREATE TABLE holdings (account_id TEXT NOT NULL, security_id TEXT NOT NULL,
                    quantity TEXT NOT NULL, price TEXT NOT NULL, value_cents INTEGER NOT NULL,
                    cost_basis_cents INTEGER, PRIMARY KEY (account_id, security_id));
                 CREATE TABLE holding_snapshots (taken_at INTEGER NOT NULL,
                    account_id TEXT NOT NULL, security_id TEXT NOT NULL,
                    quantity TEXT NOT NULL, value_cents INTEGER NOT NULL,
                    cost_basis_cents INTEGER, PRIMARY KEY (taken_at, account_id, security_id));
                 INSERT INTO securities VALUES ('vti', 'VTI', 'Total Market', 'etf', 0, 1);
                 INSERT INTO holdings VALUES ('brk', 'vti', '2', '450', 90000, NULL);
                 INSERT INTO holding_snapshots VALUES (1, 'brk', 'vti', '2', 90000, NULL);
                 PRAGMA user_version = 7;",
            )
            .unwrap();
        }
        let s = Store::open(&path).unwrap();
        let v: i64 = s
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        assert_eq!(s.securities().unwrap()[0].close_price, None);
        let held = s.current_holdings_synced().unwrap();
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].0.price_as_of, None);
        assert_eq!(held[0].1, None);
        assert_eq!(s.holding_snapshots(None, None).unwrap()[0].price, None);
        drop(s);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn hidden_accounts_snapshot_but_drop_from_reads() {
        let s = Store::open_in_memory().unwrap();
        let (a, b) = (invest("a", 500_00), invest("b", 700_00));
        s.upsert_accounts(&[a.clone(), b.clone()]).unwrap();
        s.set_account_hidden("a", true).unwrap();
        let secs = [security("vti", false)];
        let holds = [position("a", "vti", 500_00), position("b", "vti", 700_00)];
        s.record_item_snapshot(&[a, b], Some((&secs, &holds)), 100)
            .unwrap();

        let held: Vec<String> = s
            .current_holdings()
            .unwrap()
            .into_iter()
            .map(|h| h.account_id)
            .collect();
        assert_eq!(held, vec!["b".to_string()]);
        assert_eq!(s.balance_snapshots(None, None).unwrap().len(), 1);
        s.set_account_hidden("a", false).unwrap();
        assert_eq!(s.balance_snapshots(None, None).unwrap().len(), 2);
        assert_eq!(s.current_holdings().unwrap().len(), 2);
    }

    #[test]
    fn v6_db_gains_holdings_tables() {
        let mut p = std::env::temp_dir();
        p.push(format!("outflow-migrate-v6-{}.db", std::process::id()));
        let path = p.to_string_lossy().into_owned();
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("PRAGMA user_version = 6;").unwrap();
        }
        let s = Store::open(&path).unwrap();
        let v: i64 = s
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        assert!(s.current_holdings().unwrap().is_empty());
        assert!(s.balance_snapshots(None, None).unwrap().is_empty());
        drop(s);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn hidden_survives_repull_and_unhides() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_accounts(&[account("a"), account("b")]).unwrap();
        assert!(s.set_account_hidden("a", true).unwrap());
        // A re-pull carries `hidden: false` but must not un-hide.
        s.upsert_accounts(&[account("a")]).unwrap();
        let visible: Vec<String> = s.accounts().unwrap().into_iter().map(|a| a.id).collect();
        assert_eq!(visible, vec!["b".to_string()]);
        let all = s.all_accounts().unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.iter().find(|a| a.id == "a").unwrap().hidden);
        assert_eq!(s.hidden_account_ids().unwrap(), vec!["a".to_string()]);

        assert!(s.set_account_hidden("a", false).unwrap());
        assert_eq!(s.accounts().unwrap().len(), 2);
        // Unknown id reports not-found instead of silently succeeding.
        assert!(!s.set_account_hidden("nope", true).unwrap());
    }

    #[test]
    fn hidden_account_rows_drop_out_of_user_facing_reads() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_accounts(&[account("shown"), account("gone")])
            .unwrap();
        s.upsert_transactions(&[
            txn("t-shown", "shown", 100, -500, false),
            txn("t-gone", "gone", 100, -700, false),
            // Account not in the accounts table (fixture-style ingest): kept.
            txn("t-orphan", "unknown", 100, -300, false),
        ])
        .unwrap();
        s.set_account_hidden("gone", true).unwrap();

        let ids = |v: Vec<Transaction>| -> Vec<String> {
            let mut ids: Vec<String> = v.into_iter().map(|t| t.id).collect();
            ids.sort();
            ids
        };
        assert_eq!(
            ids(s.all_transactions().unwrap()),
            vec!["t-orphan", "t-shown"]
        );
        assert_eq!(ids(s.uncategorized().unwrap()), vec!["t-orphan", "t-shown"]);
        assert_eq!(
            ids(s.all_transactions_including_hidden().unwrap()),
            vec!["t-gone", "t-orphan", "t-shown"]
        );
        // Direct lookup by id still works (match review enrichment etc.).
        assert!(s.transaction("t-gone").unwrap().is_some());

        // Aggregates read through all_transactions, so the hidden spend is gone.
        let spend: i64 = crate::query::spend_by_category(&s, &crate::query::TxnFilter::all())
            .unwrap()
            .iter()
            .map(|c| c.total_cents)
            .sum();
        assert_eq!(spend.abs(), 800);

        s.set_account_hidden("gone", false).unwrap();
        assert_eq!(s.all_transactions().unwrap().len(), 3);
    }

    #[test]
    fn flag_rules_still_apply_to_hidden_accounts() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_accounts(&[account("gone")]).unwrap();
        s.upsert_transactions(&[txn("t", "gone", 100, -500, false)])
            .unwrap();
        s.set_account_hidden("gone", true).unwrap();
        s.add_flag_rule(MatchType::Exact, "d", TxnFlag::Transfer)
            .unwrap();
        assert_eq!(s.apply_flags().unwrap(), 1);
        assert_eq!(s.transaction("t").unwrap().unwrap().flag, TxnFlag::Transfer);
    }

    #[test]
    fn v4_db_migrates_to_visible_accounts() {
        let mut p = std::env::temp_dir();
        p.push(format!("outflow-migrate-v4-{}.db", std::process::id()));
        let path = p.to_string_lossy().into_owned();
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (
                    id TEXT PRIMARY KEY, org TEXT NOT NULL, name TEXT NOT NULL,
                    kind TEXT NOT NULL, balance_cents INTEGER NOT NULL,
                    currency TEXT NOT NULL, last_synced INTEGER NOT NULL,
                    source TEXT NOT NULL DEFAULT 'plaid', nickname TEXT
                );
                INSERT INTO accounts VALUES ('a', 'Bank', 'Old (1)', 'checking', 0, 'USD', 0, 'plaid', NULL);
                PRAGMA user_version = 4;",
            )
            .unwrap();
        }
        let s = Store::open(&path).unwrap();
        let accts = s.accounts().unwrap();
        assert_eq!(accts.len(), 1);
        assert!(!accts[0].hidden);
        drop(s);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn investments_consent_migrates_off_and_round_trips() {
        // A v5 plaid_items table (no consent column) gains it, defaulting off.
        let mut p = std::env::temp_dir();
        p.push(format!("outflow-migrate-v5-{}.db", std::process::id()));
        let path = p.to_string_lossy().into_owned();
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE plaid_items (
                    item_id TEXT PRIMARY KEY, institution TEXT NOT NULL, cursor TEXT,
                    status TEXT NOT NULL DEFAULT 'ok', created INTEGER NOT NULL,
                    last_synced INTEGER
                );
                INSERT INTO plaid_items VALUES ('i1', 'Vanguard', 'c', 'ok', 1, NULL);
                PRAGMA user_version = 5;",
            )
            .unwrap();
        }
        let s = Store::open(&path).unwrap();
        assert!(!s.plaid_items().unwrap()[0].investments_consent);

        s.set_plaid_item_investments_consent("i1", true).unwrap();
        // Re-registering the item (re-link) must not clobber the flag.
        s.upsert_plaid_item("i1", "Vanguard", 2).unwrap();
        assert!(s.plaid_items().unwrap()[0].investments_consent);
        s.set_plaid_item_investments_consent("i1", false).unwrap();
        assert!(!s.plaid_items().unwrap()[0].investments_consent);
        drop(s);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn ignored_mark_round_trip() {
        let s = Store::open_in_memory().unwrap();
        s.set_merchant_ignored("Sample Gym", true).unwrap();
        s.set_merchant_ignored("sample gym", true).unwrap(); // idempotent, lowercased
        assert_eq!(
            s.ignored_merchants().unwrap(),
            ["sample gym".to_string()].into()
        );
        s.set_merchant_ignored("sample gym", false).unwrap();
        assert!(s.ignored_merchants().unwrap().is_empty());
    }

    #[test]
    fn v13_keeps_dismissed_as_ignored_and_drops_ledger_marks() {
        let path = std::env::temp_dir().join(format!("outflow-v13-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let p = path.to_str().unwrap();
        drop(Store::open(p).unwrap());
        {
            let c = Connection::open(p).unwrap();
            c.execute_batch(
                "INSERT INTO merchant_overrides (pattern, mark) VALUES
                    ('sample parking', 'dismissed'),
                    ('sample utility', 'committed'),
                    ('corner store', 'kept');
                 PRAGMA user_version = 12;",
            )
            .unwrap();
        }
        let s = Store::open(p).unwrap();
        assert_eq!(
            s.ignored_merchants().unwrap(),
            ["sample parking".to_string()].into()
        );
        let n: i64 = s
            .conn
            .query_row("SELECT COUNT(*) FROM merchant_overrides", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        drop(s);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn has_credit_account_reflects_ingested_kinds() {
        let s = Store::open_in_memory().unwrap();
        assert!(!s.has_credit_account().unwrap());
        s.upsert_accounts(&[Account {
            id: "c".into(),
            org: "o".into(),
            name: "Visa".into(),
            kind: AccountKind::Credit,
            balance: Money::from_cents(0),
            currency: "USD".into(),
            last_synced: 0,
            source: default_source(),
            nickname: None,
            hidden: false,
            item_id: None,
            kind_from_bank: None,
        }])
        .unwrap();
        assert!(s.has_credit_account().unwrap());
    }
}

#[cfg(test)]
mod categorize_tests {
    use super::*;
    use crate::categorize::MatchType;

    fn t(id: &str, merchant: &str) -> Transaction {
        Transaction {
            id: id.into(),
            account_id: "acct".into(),
            posted: 0,
            amount: Money::from_cents(-500),
            description: merchant.into(),
            payee: Some(merchant.into()),
            category: None,
            category_source: None,
            pending: false,
            transacted_at: None,
            flag: TxnFlag::Spending,
            raw: "{}".into(),
            pfc_primary: None,
            pfc_detailed: None,
            source: default_source(),
        }
    }

    #[test]
    fn categorize_pass_applies_rules_and_counts() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_transactions(&[t("1", "Netflix"), t("2", "Whole Foods")])
            .unwrap();
        s.add_rule(MatchType::Exact, "netflix", "Streaming")
            .unwrap();

        let n = s
            .categorize_uncategorized(&s.ruleset().unwrap(), CategorySource::Rule)
            .unwrap();
        assert_eq!(n, 1);

        let all = s.all_transactions().unwrap();
        let netflix = all.iter().find(|x| x.id == "1").unwrap();
        let groceries = all.iter().find(|x| x.id == "2").unwrap();
        assert_eq!(netflix.category.as_deref(), Some("Streaming"));
        assert_eq!(netflix.category_source, Some(CategorySource::Rule));
        assert!(groceries.category.is_none());
    }

    #[test]
    fn manual_correction_learns_rule_that_catches_siblings() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_transactions(&[
            t("1", "SQ *BLUE BOTTLE 4471"),
            t("2", "SQ *BLUE BOTTLE 9982"),
        ])
        .unwrap();

        let rule_id = s.set_manual_category("1", "Coffee", true).unwrap().rule_id;
        assert!(rule_id.is_some());

        let n = s
            .categorize_uncategorized(&s.ruleset().unwrap(), CategorySource::Rule)
            .unwrap();
        assert_eq!(n, 1);

        let sibling = s.transaction("2").unwrap().unwrap();
        assert_eq!(sibling.category.as_deref(), Some("Coffee"));
    }

    fn cat(s: &Store, id: &str) -> (Option<String>, Option<CategorySource>) {
        let t = s.transaction(id).unwrap().unwrap();
        (t.category, t.category_source)
    }

    #[test]
    fn undo_reverses_a_learned_edit_exactly() {
        let s = Store::open_in_memory().unwrap();
        let mut a = t("1", "SQ *BLUE BOTTLE 4471");
        a.category = Some("Dining".into());
        a.category_source = Some(CategorySource::Plaid);
        s.upsert_transactions(&[a, t("2", "SAMPLE PARKING 0042")])
            .unwrap();

        // Learned edit that creates the rule.
        let e = s.set_manual_category("1", "Coffee", true).unwrap();
        let rule = e.undo.rule.clone().unwrap();
        assert_eq!(e.rule_id, Some(rule.id));
        assert_eq!(rule.prev_category, None);
        assert_eq!(
            s.undo_manual_category("1", &e.undo).unwrap(),
            CategoryUndone::Done
        );
        assert_eq!(
            cat(&s, "1"),
            (Some("Dining".into()), Some(CategorySource::Plaid))
        );
        assert!(s.rules().unwrap().is_empty(), "the created rule is gone");
        // Undo twice: the edit is no longer in place.
        assert_eq!(
            s.undo_manual_category("1", &e.undo).unwrap(),
            CategoryUndone::Changed
        );

        // An unlearned edit on an uncategorized row.
        let e = s.set_manual_category("2", "Parking", false).unwrap();
        assert_eq!(e.rule_id, None);
        s.undo_manual_category("2", &e.undo).unwrap();
        assert_eq!(cat(&s, "2"), (None, None));
        assert_eq!(
            s.undo_manual_category("nope", &e.undo).unwrap(),
            CategoryUndone::NotFound
        );
    }

    #[test]
    fn learning_repoints_the_merchant_rule_and_undo_puts_it_back() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_transactions(&[
            t("1", "SQ *BLUE BOTTLE 4471"),
            t("2", "SQ *BLUE BOTTLE 9982"),
        ])
        .unwrap();
        let first = s.set_manual_category("1", "Dining", true).unwrap();
        let second = s.set_manual_category("2", "Coffee", true).unwrap();
        // One rule, re-pointed, so the new category actually wins.
        let rules = s.rules().unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].category, "Coffee");
        assert_eq!(second.rule_id, first.rule_id);
        assert_eq!(
            second.undo.rule.as_ref().unwrap().prev_category.as_deref(),
            Some("Dining")
        );
        // Undoing the older edit first would clobber the newer: refused.
        assert_eq!(
            s.undo_manual_category("1", &first.undo).unwrap(),
            CategoryUndone::Changed
        );
        assert_eq!(cat(&s, "1").0.as_deref(), Some("Dining"));

        s.undo_manual_category("2", &second.undo).unwrap();
        assert_eq!(s.rules().unwrap()[0].category, "Dining");
        assert_eq!(cat(&s, "2"), (None, None));

        // Same category again writes no rule, so undo leaves the rule alone.
        let same = s.set_manual_category("2", "Dining", true).unwrap();
        assert_eq!(same.undo.rule, None);
        assert_eq!(same.rule_id, first.rule_id);
        s.undo_manual_category("2", &same.undo).unwrap();
        assert_eq!(s.rules().unwrap().len(), 1);
    }

    fn with_cat(id: &str, merchant: &str, c: &str, src: CategorySource) -> Transaction {
        let mut x = t(id, merchant);
        x.category = Some(c.into());
        x.category_source = Some(src);
        x
    }

    #[test]
    fn past_rows_follow_on_request_and_undo_whole() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_transactions(&[
            with_cat("1", "SQ *BLUE BOTTLE 4471", "Dining", CategorySource::Plaid),
            with_cat("2", "SQ *BLUE BOTTLE 9982", "Dining", CategorySource::Plaid),
            with_cat(
                "3",
                "SQ *BLUE BOTTLE 1111",
                "Treats",
                CategorySource::Manual,
            ),
            t("4", "SQ *BLUE BOTTLE 5555"),
            with_cat("5", "SAMPLE PARKING 0042", "Dining", CategorySource::Plaid),
            with_cat("6", "SQ *BLUE BOTTLE 2222", "Coffee", CategorySource::Rule),
        ])
        .unwrap();

        // The offer counts the merchant's other rows that would change: not
        // the one set by hand (3), not one already Coffee (6), no other
        // merchant (5).
        let e = s.set_manual_category("1", "Coffee", true).unwrap();
        assert_eq!(e.past, 2);
        assert_eq!(
            s.set_manual_category("5", "Parking", false).unwrap().past,
            0,
            "no rule learned, nothing offered"
        );

        let p = s.recategorize_past("1", "Coffee").unwrap().unwrap();
        assert_eq!(p.changed, 2);
        assert_eq!(
            cat(&s, "2"),
            (Some("Coffee".into()), Some(CategorySource::Rule))
        );
        assert_eq!(
            cat(&s, "4"),
            (Some("Coffee".into()), Some(CategorySource::Rule))
        );
        assert_eq!(
            cat(&s, "3"),
            (Some("Treats".into()), Some(CategorySource::Manual))
        );
        assert_eq!(s.recategorize_past("nope", "Coffee").unwrap(), None);

        // A row changed by hand since keeps its new category on undo.
        s.set_manual_category("4", "Snacks", false).unwrap();
        assert_eq!(s.undo_recategorize_past(&p.undo).unwrap(), 1);
        assert_eq!(
            cat(&s, "2"),
            (Some("Dining".into()), Some(CategorySource::Plaid))
        );
        assert_eq!(
            cat(&s, "4"),
            (Some("Snacks".into()), Some(CategorySource::Manual))
        );
        // The picked row itself is the category edit's to undo, not this.
        assert_eq!(
            cat(&s, "1"),
            (Some("Coffee".into()), Some(CategorySource::Manual))
        );
    }
}

#[cfg(all(test, feature = "encryption"))]
mod encryption_tests {
    use super::*;

    fn tmp_path(tag: &str) -> String {
        let mut p = std::env::temp_dir();
        // process id keeps the path unique across concurrent test binaries.
        p.push(format!("outflow-enc-{}-{}.db", tag, std::process::id()));
        p.to_string_lossy().into_owned()
    }

    fn txn(id: &str) -> Transaction {
        Transaction {
            id: id.into(),
            account_id: "acct".into(),
            posted: 100,
            amount: Money::from_cents(-500),
            description: "d".into(),
            payee: None,
            category: None,
            category_source: None,
            pending: false,
            transacted_at: None,
            flag: TxnFlag::Spending,
            raw: "{}".into(),
            pfc_primary: None,
            pfc_detailed: None,
            source: default_source(),
        }
    }

    #[test]
    fn encrypts_and_requires_correct_key() {
        let path = tmp_path("roundtrip");
        let _ = std::fs::remove_file(&path);

        // Write with a key.
        {
            let s = Store::open_encrypted(&path, "correct horse").unwrap();
            s.upsert_transactions(&[txn("a")]).unwrap();
        }

        // Reopen with the same key -> data is readable.
        {
            let s = Store::open_encrypted(&path, "correct horse").unwrap();
            assert_eq!(s.count_transactions().unwrap(), 1);
        }

        // Wrong key must fail. This also proves SQLCipher is actually compiled
        // in: if the build silently fell back to plain SQLite, the key pragma
        // would be ignored and this would succeed.
        assert!(
            Store::open_encrypted(&path, "wrong key").is_err(),
            "wrong key must not open the encrypted db"
        );

        // A plaintext open must also fail on an encrypted file.
        assert!(
            Store::open(&path).is_err(),
            "plaintext open of an encrypted db must fail"
        );

        let _ = std::fs::remove_file(&path);
    }
}
