# backtest-engine

A fast, standalone, strictly decoupled **Rust** portfolio backtest engine with an embedded ACID **`redb`** results database, Apache Parquet/CSV export, and a zero-dependency embedded **Results Visualization WebUI**.

## Key Properties

- **100% Pure Rust, Self-Contained:** Single compiled binary + library crate with zero C-toolchain requirements and zero external WebUI runtime dependencies.
- **All-or-Nothing Execution:** Full entries and full exits only. Open positions are never partially bought, partially sold, or incrementally rebalanced. Side flips (`long <-> short`) execute a full exit followed by a fresh full entry.
- **Equal-Weight Entry Sizing:** Every newly entering asset receives equal cash notional:
  ```text
  size_i = spendable_cash / unfilled_slots
  ```
  Guarded cleanly against `unfilled_slots == 0` and `spendable_cash <= 0`.
- **Isolated Short Margin Accounting:** Each short position maintains its own isolated equity collateral (`pos_equity / short_mv >= maintenance_margin`). A margin breach forces liquidation of only the breached short without affecting other holdings.
- **Embedded ACID Results Database (`redb`):** Persists run metadata, engine config, summary KPIs, daily equity/exposure curves, trade ledgers, end-of-run positions, monthly/annual breakdowns, and optional Rank-IC diagnostics in a single `.redb` file.
- **Embedded Results Visualization WebUI:** Interactive multi-run comparison, synchronized equity/drawdown charts with crosshair readout, exposure & slot timelines, monthly return heatmap, sortable/filterable trade blotter, metadata editing, and one-click CSV/Parquet export.

## Default Configuration

| Parameter | Default | Notes |
| :--- | :--- | :--- |
| `target_positions` (`N`) | **required** | Max concurrent positions, long **+** short combined |
| `execution_lag` | `true` | Signal at bar `t` → executed at close of `t+1`; exits identical |
| `settlement` | `t+0` | Cash availability (`t+0`, `t+1`, `t+2`) |
| `commission_bps` | `10` | Per side, on traded notional |
| `maintenance_margin` | `0.30` | Per short position, isolated |
| `delist_haircut` | `1.00` | Fraction written off vs. last close (`1.00` = full write-off). Fallback only: used when a delist bar carries no `delist_return` |
| `entry_ttl_days` | `5` | Trading days an entry order for a symbol without a tradable bar stays queued before it expires unfilled (`0` = drop at once) |

## Generic Input Schemas (Parquet or CSV)

- **`--bars`** (`date`, `symbol`, `close`, optional `is_delist_day`, optional `delist_return`, optional `volume`, optional `borrow_rate_annual`)
  - `delist_return`: terminal payout vs. the last close on the delist-day bar, used instead of `delist_haircut`. Settlement is symmetric: a short gains what a long loses.
  - `volume`: a bar with `volume <= 0` is a halt / stale print. Nothing fills on it: entries wait for the next tradable bar (within `entry_ttl_days`), exits wait for the next tradable bar, the delisting settlement, or a newer instruction that cancels them, and the position is reported as a stale mark in the meantime.
  - `borrow_rate_annual`: annualized short-borrow fee for that symbol from that bar on (e.g. `0.0125`). Bars without it are charged `short_borrow_rate`.
- **`--signals`** (`date`, `symbol`, `side` or `action` in `long|short|exit|+1|-1|0`, optional `score`)
- **`--market`** *(optional)* (`date`, optional `benchmark_close`, optional `rf_annual`)
- **`--predictions`** *(optional)* (`date`, `symbol`, `score`, `forward_return`) — enables cross-sectional Spearman Rank-IC & quintile spread diagnostics

## CLI Usage

```bash
# Build release binary
cargo build --release

# Run a backtest and persist to embedded redb results database
backtest-engine run \
  --bars bars.parquet \
  --signals signals.parquet \
  --market market.parquet \
  --target-positions 20 \
  --name "Weekly L/S Baseline" \
  --strategy "ridge" \
  --tags "val,baseline" \
  --db results.redb

# List stored runs
backtest-engine runs --db results.redb

# Export a stored run to Apache Parquet or CSV
backtest-engine export --db results.redb --run-id <RUN_ID> --out-dir ./export --format parquet

# Launch the embedded Results Visualization WebUI
backtest-engine serve --db results.redb --host 127.0.0.1 --port 8787
```

## Testing

```bash
cargo test
```
