# Architecture

## Shape: ports-and-adapters over a pure core

One Cargo workspace, four crates (`Cargo.toml` `members`):

```
core/    pure domain — money, model, store, plaid, categorize, query,
         subscriptions, recurring, transfers, find, perks, earn, balances, activity, stock,
         checkin, llm, backup (verified DB snapshot), secrets (0600-file
         helpers). Zero
         GUI/network deps by default. Source of truth.
net/     networked adapters (sync ureq) — plaid (Link/exchange/sync
         transport), plaid_tokens (0600 token file), secrets (re-export
         of core's), anthropic (Prompter impl). Depends on core.
cli/     headless binary `outflow` — pull --from-file, categorize, report,
         recurring, fix, txns, accounts, balances, change, checkin, holdings,
         activity,
         matches,
         status, find, backup; direct-DB or HTTP client mode (--server) against a running server.
server/  axum + tokio HTTP server — JSON API + serves the built React SPA.
         The always-on deployment target (mac-mini behind tailscale serve).
app/     npm project (NOT a cargo member): React + Vite + TS frontend in src/,
         built to app/dist and served by `server`.
```

Both front-ends depend on `core` directly and share `net`, so **the CLI and the
web app run identical domain logic** — a feature exists once, in core, and both
call it.

### The ports

The volatile externals are seams so they can be swapped without touching the
domain:

- **The transaction source** — one shape: raw JSON is fetched in `net`
  (`plaid::transactions_sync_page`/`accounts_get`) and parsed pure in `core`
  (`plaid::parse_sync_page`/`parse_accounts_get`/`parse_fixture`), producing
  domain `Account`/`Transaction` values. Plaid Investments follows the same
  pattern (`investments_holdings_get` / `investments_transactions_get` →
  `parse_holdings_get` / `parse_investment_txns_get`).
- `categorize::Categorizer` — assigns a category to a transaction. `RuleSet`
  (deterministic) implements it. The LLM tail uses a second port,
  `llm::Prompter` (pure prompt build + response validation in core; the HTTP
  call is `net::anthropic::AnthropicPrompter`), so `core` stays network-free.

## Layering inside `core`

```
money            i64-cents type, decimal parse, display
  └ model        Account, Transaction, PlaidItem, TxnMatch, enums (+ merchant())
      └ store    SQLite persistence (rusqlite); upsert rules; plaid batches;
                 rule/category/match CRUD; sync_log
          ├ query          spend_by_category, top_merchants, flow_lanes,
          │                search_transactions (text/sort/filter/pagination)
          ├ subscriptions  normalize_payee (THE normalizer), detect_rhythms() (THE
          │                recurring detector), display_merchant (display
          │                names only, never a key)
          ├ recurring      recurring() → RecurringView: the recurring list over
          │                12 months, change marker, Ignored mark
          ├ transfers      detect_card_payments() — checking↔card pair matcher
          ├ find           find() → FindReport: every Finding (kind, $/yr over
          │                12 months, evidence txns, action, stable key), $25 floor
          ├ perks          card offers TOML → domain (parse_offers/load_offers);
          │                a Finding source: add-offer / wrong-card / expiring
          ├ earn           a card's [earn] table (rates by Plaid category);
          │                a Finding source: card choice
          ├ balances       current state + daily trend: account_cash (the one
          │                cash rule), summarize, history (per-sync snapshots),
          │                positions / position_history (flat per-holding rows,
          │                plus a synthetic uninvested-cash row)
          ├ activity       investment transactions → filtered, flat rows
          ├ stock          net worth change over a period: per-account change,
          │                gain net of contributions, Markets / Moved in /
          │                Earned − spent / Other split (query::stock_change
          │                applies the flow);
          │                position_change (per position, By position lens)
          ├ checkin        checkin() → CheckIn: one week/month/quarter — net
          │                worth change, earned − spent, saved, each with its
          │                usual, plus the unusual list (reuses stock, query
          │                flow_over, recurring::build)
          ├ card_payments  card_payments() → CardPayments: each card's next
          │                payment, estimated from past payments and balance
          │                snapshots, against the account that pays it
          ├ upkeep         summary() → Upkeep: connections not ok, matches to
          │                review, payments not covered, last sync (Settings, status, check-in)
          ├ reset          preview() → ResetPreview: what reset_data loses
          │                for good (Plaid's 90-day re-fetch window)
          ├ categorize     RuleSet, precedence
          ├ plaid          pure Plaid JSON → domain (sign flips, kind mapping,
          │                flag/category seeding from personal_finance_category)
          └ llm            Prompter trait, prompt build, response validation
```

Analysis (`query`, `recurring`) reads all transactions from the
store and **aggregates in memory in Rust**, not in SQL. Months are bucketed on
each transaction's behavioral date (`effective_date()`) in the machine's
**local timezone** — `core` depends on `chrono` (pure computation, no network)
for this DST-correct conversion. "Local" is the server process's zone:
`TZ` if set, else the system zone. A system-zone change would move month
and period boundaries for every client, so the launchd plist pins `TZ`
(DEPLOYMENT.md). Aggregations exclude non-`Spending`
transactions (transfers, card payments) by default.

Schema evolution on existing DBs runs through a **`PRAGMA user_version`
migration runner** in `store::migrate` (`run_migrations` + `SCHEMA_VERSION`,
currently v12): fresh DBs get every column from the `CREATE TABLE`s, existing
DBs get guarded `ALTER TABLE ADD COLUMN`s.

## Data flow

```
Plaid /transactions/sync ──net::plaid──▶ core::plaid::parse_sync_page ─┐
  (cursor loop per item)                  (validate→domain, sign flip)  │ apply_plaid_batch
                                                                        ▼ (atomic incl. cursor)
fixture file (pull --from-file) ──▶ core::plaid::parse_fixture ──▶ Store.upsert_*
   (offline dev/test path)              (validate→domain)             (SQLite)
                                                                      │
   post-ingest: apply_flags ── categorize(RuleSet) ── transfers::detect_card_payments
     (high-confidence pairs auto-flag CardPayment; ambiguous queue for review)
                                                                      ▼
   query::* / recurring ─────────────▶ server /api/* ──▶ React SPA
                                     └──▶ CLI stdout (tables or --json)
```

## Front-end wiring

- **Server** (`server/src/`) — `AppState { Arc<Mutex<Store>>, sync_lock, cfg }`
  (rusqlite `Connection` is not `Sync`; blocking work runs via
  `spawn_blocking`). `routes.rs` ports the former Tauri command set 1:1;
  `plaid_routes.rs` handles Link token/exchange/items; `match_routes.rs` the
  card-payment review; `sync.rs` is the engine — per-item Plaid cursor loops,
  post-ingest passes, `sync_log` writes, and a
  `tokio::time::interval` background task (default 6h). Static serving:
  `/assets` from `app/dist`, everything else falls back to `index.html` with a
  200 (screen routes must survive a reload, and `/oauth-return` must load the
  SPA for Plaid OAuth resumption).
- **CLI** (`cli/src/main.rs`) — clap subcommands map 1:1 to core calls. The
  LLM pass (`categorize --llm`) is `#[cfg(feature="net")]`;
  `--server URL` (feature `client`, `cli/src/remote.rs`) redirects every
  subcommand to the HTTP API; output matches local `--json`, so agent
  consumers don't care which mode ran. Both print one `{"ok":...}` object
  and exit with a typed code (`cli/src/outcome.rs`, docs/DEVELOPMENT.md).
- **Frontend** (`app/src/`) — four screens, one URL each (`route.ts`, a
  small hand-rolled path router): `/` Check-in, the home screen (one week,
  month or quarter from `GET /api/checkin`: the answer in words, net worth
  change / earned − spent / saved each with its usual, and the unusual items,
  each a link into Flow pre-filtered or into the right Settings section via
  `/settings#connections`; opens on the last finished month;
  `components/CheckIn.tsx`), `/flow` (month strip, earned − spent next
  to saved, the In / Out / Moved lanes, the recurring list
  (`components/Recurring.tsx`) and the month's transaction table; each
  figure and each recurring merchant is a button that drills the table into
  its rows via the core `lane` / `merchant` filters, `components/Flow.tsx`),
  `/holdings` (net worth change as Markets + Moved in + Earned − spent + Other over the shared month or
  a 3M / YTD / 1Y / All range, the signed breakdown, net worth and invested
  vs contributed charts, accounts by type or combined positions;
  `components/Holdings.tsx`), and `/settings` (Connections, card-payment
  review, categorize, reset; `components/Settings.tsx`). Unknown paths
  redirect to `/`; `/oauth-return` shows Settings and is
  rewritten to `/settings` once Plaid Link has read it. Only the screen is in
  the URL — the selected month (App state, shared across screens), Check-in's
  week / month / quarter, a drill-down handed from Check-in to Flow and open
  panels stay in app memory.
  `api.ts` is the single HTTP client; `types.ts` is generated from the serde
  DTOs (`server/src/ts_types.rs`). See
  DATA_MODEL.md for the serialization boundary.

## Config resolution (headless server)

The server runs headless (launchd on a mac-mini): no shell env at login, no
unlockable GUI keychain. Everything resolves from a launchd env block + 0600
files. See DEPLOYMENT.md for the full recipe.

| Value | Env | Notes |
|---|---|---|
| DB path | `OUTFLOW_DB` (default `~/Library/Application Support/outflow/outflow.db`) | override dir with `OUTFLOW_DATA_DIR` |
| Listen addr | `OUTFLOW_LISTEN` (default `127.0.0.1:8080`) | fronted by `tailscale serve` for HTTPS |
| Web dir | `OUTFLOW_WEB_DIR` (default `app/dist`) | the built SPA |
| Plaid creds | `OUTFLOW_PLAID_CLIENT_ID`, `OUTFLOW_PLAID_SECRET` or `OUTFLOW_PLAID_SECRET_FILE` (0600) | `OUTFLOW_PLAID_ENV` = `sandbox` (default) \| `production` |
| Plaid access tokens | `OUTFLOW_PLAID_TOKENS_FILE` (default `<data-dir>/plaid-tokens.json`, 0600) | per-item map; never in the DB |
| OAuth redirect | `OUTFLOW_OAUTH_REDIRECT` | `https://<mini>.<tailnet>.ts.net/oauth-return`, must match the Plaid dashboard exactly |
| Sync cadence | `OUTFLOW_SYNC_INTERVAL_SECS` (default 21600) | background interval |
| Card offers | `OUTFLOW_PERKS` | a card-offers TOML or a directory of them, one per card, each optionally with the card's `[earn]` table (see `examples/amex-offers-4242.toml`); not a secret. Unset → `/api/find` has no offer or card choice Findings and says so in `notes`; `/api/checkin` reads it too, for new Findings, and skips those Findings when it is unset or unreadable |
| API auth | `OUTFLOW_API_TOKEN` or `OUTFLOW_API_TOKEN_FILE` (0600) | full access; setting it flips `/api/*` to deny-by-default. The SPA prompts once and keeps it in localStorage. Use `_FILE` under launchd — the plist is world-readable |
| API auth (read-only) | `OUTFLOW_API_TOKEN_RO` or `OUTFLOW_API_TOKEN_RO_FILE` (0600) | `GET /api/*` only, 403 on mutations — for agents/scripts in CLI `--server` mode |
| Framing | `OUTFLOW_FRAME_ANCESTORS` (space-separated origins, e.g. `https://<host>.<tailnet>.ts.net:8443`) | every response sends `Content-Security-Policy: frame-ancestors 'self'` plus these, so only the app and the listed origins (the agent-avatar screen) can frame it. Each entry must be `http(s)://host[:port]`; anything else stops the server at boot. Not a secret, but keep the private origin out of the repo |
| DB key (encryption builds) | `OUTFLOW_DB_KEY` / `OUTFLOW_DB_KEY_FILE` (0600) | env or 0600 file only — no keychain path |
| LLM | `ANTHROPIC_API_KEY`, `OUTFLOW_LLM_URL`, `OUTFLOW_LLM_MODEL` | `net::anthropic` |

## Feature flags

Keep networked/heavy deps out of the default build; the full pipeline runs with
zero features via `pull --from-file`.

| Crate | Feature | Enables |
|---|---|---|
| core | `encryption` | rusqlite `bundled-sqlcipher-vendored-openssl` → `Store::open_encrypted` |
| cli | `net` / `client` / `encryption` | LLM categorizer / HTTP mode against a server / SQLCipher |
| server | `encryption` | SQLCipher via `OUTFLOW_DB_KEY[_FILE]` |

`server` always has network (it is the network layer); it depends on `net`
unconditionally.

## Deferred / roadmap (not bugs)

- **Investment lot dates before Plaid's window** — Plaid returns no
  `tax_lots` and at most 24 months of investment transactions (often less), so
  purchase dates for older positions would have to come from a brokerage
  cost-basis export (e.g. a CSV import). Not built.
- **Plaid webhooks** — skipped on purpose (server isn't internet-reachable);
  periodic polling covers a personal archive. Tailscale Funnel could expose a
  webhook path later.
- **Local-model LLM** — an OpenAI-shaped `Prompter` behind the same trait.
- **Annual subscriptions** — the recurring list looks back 12 months and
  needs three charges, so a yearly charge never shows up there.
