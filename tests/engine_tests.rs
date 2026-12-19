use backtest_engine::config::{BacktestConfig, Settlement, SignalMode};
use backtest_engine::db::{generate_run_id, now_utc_iso, ResultsDb};
use backtest_engine::engine::run_backtest;
use backtest_engine::export::{export_run_csv, export_run_parquet};
use backtest_engine::io::{load_bars, load_market_days, load_signals};
use backtest_engine::types::{
    MarketDay, PredictionRow, PriceBar, RunMetadata, Side, SignalAction, SignalRow, TradeAction,
    TradeReason,
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "backtest_engine_test_{prefix}_{}_{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn meta(name: &str) -> RunMetadata {
    RunMetadata {
        run_id: generate_run_id(),
        name: name.to_string(),
        strategy: "test".to_string(),
        created_at: now_utc_iso(),
        tags: vec!["unit".to_string()],
        notes: "test note".to_string(),
        extra: BTreeMap::new(),
    }
}

fn bar(date: &str, symbol: &str, close: f64) -> PriceBar {
    PriceBar {
        date: date.to_string(),
        symbol: symbol.to_string(),
        close,
        is_delist_day: false,
        delist_return: None,
        volume: None,
        borrow_rate_annual: None,
    }
}

/// Bar with an explicit traded volume; `0.0` marks a halt / stale print.
fn bar_vol(date: &str, symbol: &str, close: f64, volume: f64) -> PriceBar {
    PriceBar {
        volume: Some(volume),
        ..bar(date, symbol, close)
    }
}

/// Bar carrying an annualized short-borrow fee effective from this date.
fn bar_borrow(date: &str, symbol: &str, close: f64, borrow_rate_annual: f64) -> PriceBar {
    PriceBar {
        borrow_rate_annual: Some(borrow_rate_annual),
        ..bar(date, symbol, close)
    }
}

fn sig(date: &str, symbol: &str, action: SignalAction, score: f64) -> SignalRow {
    SignalRow {
        date: date.to_string(),
        symbol: symbol.to_string(),
        action,
        score,
    }
}

#[test]
fn test_config_defaults_and_validation() {
    let cfg = BacktestConfig::new(20);
    assert_eq!(cfg.target_positions, 20);
    assert!(cfg.execution_lag);
    assert_eq!(cfg.settlement, Settlement::T0);
    assert!((cfg.commission_bps - 10.0).abs() < 1e-12);
    assert!((cfg.slippage_bps - 5.0).abs() < 1e-12);
    assert!((cfg.maintenance_margin - 0.30).abs() < 1e-12);
    assert!((cfg.delist_haircut - 1.00).abs() < 1e-12);
    assert!(cfg.validate().is_ok());

    let bad = BacktestConfig::new(0);
    assert!(bad.validate().is_err());
}

#[test]
fn test_execution_lag_entries_and_exits_and_all_or_nothing() {
    // 5 trading days: signal on d0 -> enters at d1 close; repeated same-side signal on d2
    // does NOT rebalance; empty signal on d3 -> exits at d4 close.
    let dates = [
        "2024-01-02",
        "2024-01-03",
        "2024-01-04",
        "2024-01-05",
        "2024-01-08",
    ];
    let prices = [100.0, 110.0, 121.0, 132.0, 143.0];
    let bars: Vec<PriceBar> = dates
        .iter()
        .zip(prices.iter())
        .map(|(d, p)| bar(d, "AAA", *p))
        .collect();

    let signals = vec![
        sig("2024-01-02", "AAA", SignalAction::Long, 2.0),
        // Same-side signal again on d2 -> all-or-nothing rule must produce ZERO trades
        sig("2024-01-04", "AAA", SignalAction::Long, 5.0),
        // Explicit exit signal on d3 -> executes at d4 close
        sig("2024-01-05", "AAA", SignalAction::Exit, 0.0),
    ];

    let mut cfg = BacktestConfig::new(1);
    cfg.initial_cash = 100_000.0;
    cfg.commission_bps = 10.0; // 0.1%
    cfg.slippage_bps = 0.0; // Mechanics test: exact fill-price arithmetic, no slippage.

    let res = run_backtest(&cfg, meta("lag_test"), &bars, &signals, &[], &[]).unwrap();
    assert_eq!(res.trades.len(), 2, "must have exactly 1 entry + 1 exit");
    let enter = &res.trades[0];
    let exit = &res.trades[1];

    assert_eq!(enter.action, TradeAction::Enter);
    assert_eq!(enter.signal_date, "2024-01-02");
    assert_eq!(enter.exec_date, "2024-01-03");
    assert!((enter.price - 110.0).abs() < 1e-12);
    assert!((enter.notional + enter.commission - 100_000.0).abs() < 1e-6);

    assert_eq!(exit.action, TradeAction::Exit);
    assert_eq!(exit.signal_date, "2024-01-05");
    assert_eq!(exit.exec_date, "2024-01-08");
    assert!((exit.price - 143.0).abs() < 1e-12);
    assert_eq!(exit.holding_days, Some(3));
    assert!((exit.shares - enter.shares).abs() < 1e-12);

    // Final equity must match exact math: notional * (143/110) * (1 - 0.001)
    let expected_notional = 100_000.0 / 1.001;
    let expected_final = expected_notional * (143.0 / 110.0) * (1.0 - 0.001);
    assert!(
        (res.metrics.final_equity - expected_final).abs() < 1e-4,
        "final {} vs expected {}",
        res.metrics.final_equity,
        expected_final
    );
}

#[test]
fn test_equal_weight_entry_sizing_and_unfilled_slots_guards() {
    // target_positions = 4, initial_cash = 100_000, commission = 0
    // Day 0 signal: 2 entries (AAA, BBB) -> unfilled_slots = 4 -> size_i = 100_000 / 4 = 25_000 each!
    // Spendable cash left = 50_000.
    // Day 1 signal: add CCC, DDD, EEE (3 new entries, only 2 unfilled slots remain!)
    // -> unfilled_slots = 2 -> size_i = 50_000 / 2 = 25_000 each for top 2 by |score| (EEE=9, CCC=5), DDD=1 skipped!
    // Day 2 signal: add FFF when unfilled_slots == 0 -> guarded, 0 trades!
    let dates = ["2024-01-02", "2024-01-03", "2024-01-04", "2024-01-05"];
    let syms = ["AAA", "BBB", "CCC", "DDD", "EEE", "FFF"];
    let mut bars = Vec::new();
    for d in dates {
        for s in syms {
            bars.push(bar(d, s, 50.0));
        }
    }
    let signals = vec![
        sig("2024-01-02", "AAA", SignalAction::Long, 3.0),
        sig("2024-01-02", "BBB", SignalAction::Short, -2.0),
        // Keep AAA, BBB + add CCC, DDD, EEE
        sig("2024-01-03", "AAA", SignalAction::Long, 3.0),
        sig("2024-01-03", "BBB", SignalAction::Short, -2.0),
        sig("2024-01-03", "CCC", SignalAction::Long, 5.0),
        sig("2024-01-03", "DDD", SignalAction::Long, 1.0),
        sig("2024-01-03", "EEE", SignalAction::Short, -9.0),
        // All 4 slots filled; attempt to add FFF
        sig("2024-01-04", "AAA", SignalAction::Long, 3.0),
        sig("2024-01-04", "BBB", SignalAction::Short, -2.0),
        sig("2024-01-04", "CCC", SignalAction::Long, 5.0),
        sig("2024-01-04", "EEE", SignalAction::Short, -9.0),
        sig("2024-01-04", "FFF", SignalAction::Long, 100.0),
    ];

    let mut cfg = BacktestConfig::new(4);
    cfg.initial_cash = 100_000.0;
    cfg.commission_bps = 0.0;
    cfg.slippage_bps = 0.0; // Mechanics test: exact sizing arithmetic.

    let res = run_backtest(&cfg, meta("sizing_test"), &bars, &signals, &[], &[]).unwrap();
    assert_eq!(res.trades.len(), 4);
    for t in &res.trades {
        assert!((t.notional - 25_000.0).abs() < 1e-6);
    }
    let held: Vec<&str> = res.final_positions.iter().map(|p| p.symbol.as_str()).collect();
    assert_eq!(held, vec!["AAA", "BBB", "CCC", "EEE"]);
    assert!((res.equity_curve.last().unwrap().spendable_cash).abs() < 1e-6);
}

#[test]
fn test_t0_settlement_recycles_exit_cash_same_day() {
    // Hold AAA (1 slot, N=1). On d1 signal switch to BBB (target_book).
    // On d2 close, AAA exits and T+0 proceeds immediately fund BBB entry on d2!
    let bars = vec![
        bar("2024-01-02", "AAA", 100.0),
        bar("2024-01-02", "BBB", 50.0),
        bar("2024-01-03", "AAA", 100.0),
        bar("2024-01-03", "BBB", 50.0),
        bar("2024-01-04", "AAA", 120.0),
        bar("2024-01-04", "BBB", 50.0),
        bar("2024-01-05", "AAA", 120.0),
        bar("2024-01-05", "BBB", 60.0),
    ];
    let signals = vec![
        sig("2024-01-02", "AAA", SignalAction::Long, 1.0),
        sig("2024-01-03", "BBB", SignalAction::Long, 1.0),
    ];

    let mut cfg = BacktestConfig::new(1);
    cfg.initial_cash = 100_000.0;
    cfg.commission_bps = 0.0;
    cfg.slippage_bps = 0.0; // Mechanics test: exact settlement arithmetic.
    cfg.settlement = Settlement::T0;

    let res = run_backtest(&cfg, meta("t0_settle"), &bars, &signals, &[], &[]).unwrap();
    assert_eq!(res.trades.len(), 3); // enter AAA (d1), exit AAA (d2), enter BBB (d2)
    assert_eq!(res.trades[1].exec_date, "2024-01-04");
    assert_eq!(res.trades[2].exec_date, "2024-01-04");
    assert!((res.trades[2].notional - 120_000.0).abs() < 1e-6);
    // BBB rallies +20% on d3 -> 144_000 final equity
    assert!((res.metrics.final_equity - 144_000.0).abs() < 1e-4);

    // Compare with T+1 settlement: cash from d2 exit isn't spendable on d2, so BBB entry is skipped!
    cfg.settlement = Settlement::T1;
    let res_t1 = run_backtest(&cfg, meta("t1_settle"), &bars, &signals, &[], &[]).unwrap();
    assert_eq!(res_t1.trades.len(), 2);
    assert!((res_t1.metrics.final_equity - 120_000.0).abs() < 1e-4);
}

#[test]
fn test_isolated_short_maintenance_margin_call() {
    // 2 shorts (SQUEEZE, CALM) with target_positions = 2, short_initial_margin = 1.0, maintenance_margin = 0.30.
    // On d1 both enter short at $100 (collateral = $50k, shares = 500).
    // On d2 SQUEEZE rallies to $160:
    //   short_mv = 500 * 160 = $80k
    //   pos_equity = $50k + 500 * (100 - 160) = $20k
    //   margin_ratio = 20k / 80k = 0.25 < 0.30 -> isolated margin call on SQUEEZE ONLY!
    // Meanwhile CALM stays at $100 (margin_ratio = 1.00 >= 0.30) -> untouched!
    // Because execution_lag == true, SQUEEZE covers on d3 close ($165).
    let bars = vec![
        bar("2024-01-02", "SQUEEZE", 100.0),
        bar("2024-01-02", "CALM", 100.0),
        bar("2024-01-03", "SQUEEZE", 100.0),
        bar("2024-01-03", "CALM", 100.0),
        bar("2024-01-04", "SQUEEZE", 160.0),
        bar("2024-01-04", "CALM", 100.0),
        bar("2024-01-05", "SQUEEZE", 165.0),
        bar("2024-01-05", "CALM", 90.0),
    ];
    let signals = vec![
        sig("2024-01-02", "SQUEEZE", SignalAction::Short, -1.0),
        sig("2024-01-02", "CALM", SignalAction::Short, -1.0),
    ];

    let mut cfg = BacktestConfig::new(2);
    cfg.initial_cash = 100_000.0;
    cfg.commission_bps = 0.0;
    cfg.slippage_bps = 0.0; // Mechanics test: exact margin-ratio arithmetic.
    cfg.maintenance_margin = 0.30;
    cfg.signal_mode = SignalMode::Events;

    let res = run_backtest(&cfg, meta("margin_test"), &bars, &signals, &[], &[]).unwrap();
    assert_eq!(res.metrics.margin_calls, 1);
    let mc = res
        .trades
        .iter()
        .find(|t| t.reason == TradeReason::MarginCall)
        .expect("margin call exit");
    assert_eq!(mc.symbol, "SQUEEZE");
    assert_eq!(mc.side, Side::Short);
    assert_eq!(mc.signal_date, "2024-01-04");
    assert_eq!(mc.exec_date, "2024-01-05");
    assert!((mc.realized_pnl.unwrap() - (-32_500.0)).abs() < 1e-4);

    // CALM remained open untouched and profited +$5,000 (100 -> 90 on 500 shares)
    assert_eq!(res.final_positions.len(), 1);
    assert_eq!(res.final_positions[0].symbol, "CALM");
    assert!((res.final_positions[0].unrealized_pnl - 5_000.0).abs() < 1e-4);
    assert!((res.metrics.final_equity - 72_500.0).abs() < 1e-4);
}

#[test]
fn test_delist_haircut_default_full_writeoff_and_explicit_payout() {
    // An absent print must not trigger any payout.
    let mut bars = vec![
        bar("2024-01-02", "DEAD", 20.0),
        bar("2024-01-02", "ALIVE", 100.0),
        bar("2024-01-03", "DEAD", 20.0),
        bar("2024-01-03", "ALIVE", 100.0),
        bar("2024-01-04", "ALIVE", 100.0),
    ];
    let signals = vec![
        sig("2024-01-02", "DEAD", SignalAction::Long, 1.0),
        sig("2024-01-02", "ALIVE", SignalAction::Long, 1.0),
    ];

    let mut cfg = BacktestConfig::new(2);
    cfg.initial_cash = 100_000.0;
    cfg.commission_bps = 0.0;
    cfg.slippage_bps = 0.0; // Delist payouts are never slipped, but entries in this test are exact-arithmetic.
    cfg.delist_haircut = 1.00;
    cfg.signal_mode = SignalMode::Events;

    let missing = run_backtest(&cfg, meta("missing"), &bars, &signals, &[], &[]).unwrap();
    assert_eq!(missing.metrics.delisting_events, 0);
    assert!((missing.metrics.final_equity - 100_000.0).abs() < 1e-4);
    let mut terminal = bar("2024-01-04", "DEAD", 20.0);
    terminal.is_delist_day = true;
    bars.push(terminal);

    let res = run_backtest(&cfg, meta("delist_full"), &bars, &signals, &[], &[]).unwrap();
    assert_eq!(res.metrics.delisting_events, 1);
    let dl = res
        .trades
        .iter()
        .find(|t| t.reason == TradeReason::Delist)
        .unwrap();
    assert_eq!(dl.symbol, "DEAD");
    assert_eq!(dl.exec_date, "2024-01-04");
    assert!((dl.price - 0.0).abs() < 1e-12);
    assert!((res.metrics.final_equity - 50_000.0).abs() < 1e-4);

    // Now test explicit M&A buyout payout (+25%) on bar delist_return
    let mut bars_ma = bars.clone();
    bars_ma.last_mut().unwrap().delist_return = Some(0.25);
    let res_ma = run_backtest(&cfg, meta("delist_ma"), &bars_ma, &signals, &[], &[]).unwrap();
    assert_eq!(res_ma.metrics.delisting_events, 1);
    assert!((res_ma.metrics.final_equity - 112_500.0).abs() < 1e-4);
}

#[test]
fn test_constant_slippage_adverse_fills() {
    // Default slippage_bps = 5 (0.05%): longs buy above the close and sell below it;
    // shorts sell below the close and buy back above it. A pure round trip at constant
    // prices must therefore lose ~2 * slippage. Delist payouts are NOT slipped.
    let dates = ["2024-01-02", "2024-01-03", "2024-01-04", "2024-01-05", "2024-01-08"];
    let bars: Vec<PriceBar> = dates.iter().map(|d| bar(d, "AAA", 110.0)).collect();
    let signals = vec![
        sig("2024-01-02", "AAA", SignalAction::Long, 1.0),
        sig("2024-01-04", "AAA", SignalAction::Exit, 0.0),
    ];

    let mut cfg = BacktestConfig::new(1);
    cfg.initial_cash = 100_000.0;
    cfg.commission_bps = 0.0;
    // slippage_bps intentionally left at the 5.0 default.

    let res = run_backtest(&cfg, meta("slip_long"), &bars, &signals, &[], &[]).unwrap();
    assert_eq!(res.trades.len(), 2);
    let enter = &res.trades[0];
    let exit = &res.trades[1];
    assert_eq!(enter.exec_date, "2024-01-03");
    assert_eq!(exit.exec_date, "2024-01-05");
    assert!((enter.price - 110.0 * (1.0 + 0.0005)).abs() < 1e-9, "long entry must fill above close");
    assert!((exit.price - 110.0 * (1.0 - 0.0005)).abs() < 1e-9, "long exit must fill below close");
    let expected_shares = 100_000.0 / (110.0 * (1.0 + 0.0005));
    let expected_final = expected_shares * (110.0 * (1.0 - 0.0005));
    assert!((res.metrics.final_equity - expected_final).abs() < 1e-6);
    assert!(res.metrics.final_equity < 100_000.0, "constant-price round trip must lose the slippage spread");

    // Short round trip at constant prices: entry sells below close, cover buys above close.
    let bars_short: Vec<PriceBar> = dates.iter().map(|d| bar(d, "BBB", 50.0)).collect();
    let signals_short = vec![
        sig("2024-01-02", "BBB", SignalAction::Short, -1.0),
        sig("2024-01-04", "BBB", SignalAction::Exit, 0.0),
    ];
    let res_short = run_backtest(&cfg, meta("slip_short"), &bars_short, &signals_short, &[], &[]).unwrap();
    assert_eq!(res_short.trades.len(), 2);
    let se = &res_short.trades[0];
    let sx = &res_short.trades[1];
    assert!((se.price - 50.0 * (1.0 - 0.0005)).abs() < 1e-9, "short entry must fill below close");
    assert!((sx.price - 50.0 * (1.0 + 0.0005)).abs() < 1e-9, "short cover must fill above close");
    assert!(res_short.metrics.final_equity < 100_000.0);
    assert!((res_short.metrics.final_equity - res.metrics.final_equity).abs() < 1.0,
        "long and short round trips pay the same ~2x-slippage drag at constant prices");
}

#[test]
fn test_redb_persistence_export_and_io_roundtrip() {
    let tmp = TempDirGuard::new("redb_export");
    let db_path = tmp.path().join("results.redb");

    // Write CSV bars, signals, market and load via `io`
    let bars_csv = tmp.path().join("bars.csv");
    std::fs::write(
        &bars_csv,
        "date,symbol,close\n\
         2024-01-02,AAA,100\n\
         2024-01-02,BBB,50\n\
         2024-01-03,AAA,105\n\
         2024-01-03,BBB,48\n\
         2024-01-04,AAA,110\n\
         2024-01-04,BBB,45\n",
    )
    .unwrap();
    let signals_csv = tmp.path().join("signals.csv");
    std::fs::write(
        &signals_csv,
        "date,symbol,side,score\n\
         2024-01-02,AAA,long,2.5\n\
         2024-01-02,BBB,short,-1.8\n",
    )
    .unwrap();
    let market_csv = tmp.path().join("market.csv");
    std::fs::write(
        &market_csv,
        "date,benchmark_close,rf_annual\n\
         2024-01-02,500,0.04\n\
         2024-01-03,505,0.04\n\
         2024-01-04,510,0.04\n",
    )
    .unwrap();

    let bars = load_bars(&bars_csv).unwrap();
    let signals = load_signals(&signals_csv).unwrap();
    let market: Vec<MarketDay> = load_market_days(&market_csv).unwrap();
    let preds = vec![
        PredictionRow { date: "2024-01-02".into(), symbol: "A".into(), score: 1.0, forward_return: -0.02 },
        PredictionRow { date: "2024-01-02".into(), symbol: "B".into(), score: 2.0, forward_return: -0.01 },
        PredictionRow { date: "2024-01-02".into(), symbol: "C".into(), score: 3.0, forward_return: 0.00 },
        PredictionRow { date: "2024-01-02".into(), symbol: "D".into(), score: 4.0, forward_return: 0.02 },
        PredictionRow { date: "2024-01-02".into(), symbol: "E".into(), score: 5.0, forward_return: 0.05 },
    ];

    let mut cfg = BacktestConfig::new(2);
    cfg.short_borrow_rate_annual = 0.01;
    let result = run_backtest(&cfg, meta("Roundtrip Run"), &bars, &signals, &market, &preds).unwrap();
    assert!((result.metrics.mean_rank_ic.unwrap() - 1.0).abs() < 1e-9);

    // Persist to redb
    let db = ResultsDb::open(&db_path).unwrap();
    db.save_result(&result).unwrap();
    let runs = db.list_runs().unwrap();
    assert_eq!(runs.len(), 1);
    let run_id = &result.metadata.run_id;

    // Update metadata
    let updated = db
        .update_metadata(
            run_id,
            Some("Renamed Run".to_string()),
            Some(vec!["alpha".into(), "val".into()]),
            Some("Updated research note".into()),
        )
        .unwrap()
        .unwrap();
    assert_eq!(updated.metadata.name, "Renamed Run");
    assert_eq!(updated.metadata.tags, vec!["alpha", "val"]);

    // Reload full result
    let loaded = db.get_result(run_id).unwrap().unwrap();
    assert_eq!(loaded.equity_curve.len(), 3);
    assert_eq!(loaded.trades.len(), 2);
    assert_eq!(loaded.ic_series.len(), 1);

    // Export to Parquet + CSV
    let pq_dir = tmp.path().join("pq_out");
    let pq_files = export_run_parquet(&loaded, &pq_dir).unwrap();
    assert!(pq_files.len() >= 6);
    assert!(pq_dir.join("equity_curve.parquet").exists());
    assert!(pq_dir.join("trades.parquet").exists());
    assert!(pq_dir.join("ic_series.parquet").exists());

    let csv_dir = tmp.path().join("csv_out");
    let csv_files = export_run_csv(&loaded, &csv_dir).unwrap();
    assert!(csv_files.len() >= 5);

    // Delete run
    assert!(db.delete_run(run_id).unwrap());
    assert!(db.list_runs().unwrap().is_empty());
}

#[test]
fn test_side_flip_all_or_nothing_and_carry_accounting() {
    let bars = vec![
        bar("2024-01-02", "XYZ", 100.0),
        bar("2024-01-03", "XYZ", 100.0),
        bar("2024-01-04", "XYZ", 110.0),
        bar("2024-01-05", "XYZ", 100.0),
    ];
    let signals = vec![
        sig("2024-01-02", "XYZ", SignalAction::Long, 2.0),
        // Flip Long -> Short on d1 close -> executes full exit + full short entry on d2 close ($110)
        sig("2024-01-03", "XYZ", SignalAction::Short, -2.0),
    ];
    let market = vec![
        MarketDay { date: "2024-01-02".into(), benchmark_close: Some(100.0), rf_annual: Some(0.05) },
        MarketDay { date: "2024-01-03".into(), benchmark_close: Some(100.0), rf_annual: Some(0.05) },
        MarketDay { date: "2024-01-04".into(), benchmark_close: Some(101.0), rf_annual: Some(0.05) },
        MarketDay { date: "2024-01-05".into(), benchmark_close: Some(102.0), rf_annual: Some(0.05) },
    ];

    let mut cfg = BacktestConfig::new(2);
    cfg.initial_cash = 100_000.0;
    cfg.commission_bps = 0.0;
    cfg.short_borrow_rate_annual = 0.0252; // 0.01% per day

    let res = run_backtest(&cfg, meta("flip_carry"), &bars, &signals, &market, &[]).unwrap();
    // Day 0->1: 100k sits in cash -> earns 1 day of 5%/252 interest
    // Day 1 close: enters Long XYZ with 50% (1 of 2 slots), other 50% earns cash interest
    // Day 2 close: exits Long XYZ (SideFlip) at 110 (+10%), immediately enters Short XYZ with 1/2 of spendable_cash
    // Day 3: Short XYZ accrues 1 day borrow fee & drops 110 -> 100 (profit!)
    assert_eq!(res.trades.len(), 3);
    assert_eq!(res.trades[1].reason, TradeReason::SideFlip);
    assert_eq!(res.trades[2].side, Side::Short);
    assert!(res.metrics.total_cash_interest > 0.0);
    assert!(res.metrics.total_borrow_cost > 0.0);
    assert!(res.metrics.final_equity > 105_000.0);
}

#[test]
fn test_zero_spendable_cash_guard_does_not_open_negative_cash_entries() {
    // Short blows up >200% overnight before margin call can execute -> deficit leaves spendable_cash <= 0.
    // Subsequent entry signals must be cleanly guarded (zero new entries, no NaN/panic).
    let bars = vec![
        bar("2024-01-02", "MEME", 10.0),
        bar("2024-01-02", "SAFE", 100.0),
        bar("2024-01-03", "MEME", 10.0),
        bar("2024-01-03", "SAFE", 100.0),
        bar("2024-01-04", "MEME", 35.0), // +250% squeeze -> wipes collateral + cash
        bar("2024-01-04", "SAFE", 100.0),
        bar("2024-01-05", "MEME", 35.0),
        bar("2024-01-05", "SAFE", 100.0),
    ];
    let signals = vec![
        sig("2024-01-02", "MEME", SignalAction::Short, -5.0),
        sig("2024-01-04", "SAFE", SignalAction::Long, 5.0),
    ];

    let mut cfg = BacktestConfig::new(1);
    cfg.initial_cash = 10_000.0;
    cfg.commission_bps = 0.0;
    cfg.execution_lag = true;
    cfg.signal_mode = SignalMode::TargetBook;

    let res = run_backtest(&cfg, meta("zero_cash_guard"), &bars, &signals, &[], &[]).unwrap();
    // MEME entered on d1, exited on d3 at $35 -> cash is negative (-15_000), so SAFE must NOT enter!
    assert!(!res.trades.iter().any(|t| t.symbol == "SAFE"));
    assert!(res.metrics.final_equity.is_finite());
}

fn mechanics_cfg(target_positions: usize) -> BacktestConfig {
    let mut cfg = BacktestConfig::new(target_positions);
    cfg.initial_cash = 100_000.0;
    cfg.commission_bps = 0.0;
    cfg.slippage_bps = 0.0;
    cfg
}

#[test]
fn test_zero_volume_bar_blocks_fills_and_defers_orders() {
    // AAA is halted (volume 0) on d1 and d4. The long signalled on d0 cannot fill on d1 and
    // fills on the next tradable bar instead; the exit signalled on d3 cannot fill on d4 either.
    // While the position has no tradable bar it is reported as a stale mark.
    let mut bars = Vec::new();
    for (d, close, vol) in [
        ("2024-01-02", 100.0, 1_000.0),
        ("2024-01-03", 100.0, 0.0),
        ("2024-01-04", 110.0, 1_000.0),
        ("2024-01-05", 110.0, 1_000.0),
        ("2024-01-08", 110.0, 0.0),
        ("2024-01-09", 120.0, 1_000.0),
    ] {
        bars.push(bar_vol(d, "AAA", close, vol));
    }
    let signals = vec![
        sig("2024-01-02", "AAA", SignalAction::Long, 1.0),
        sig("2024-01-05", "AAA", SignalAction::Exit, 0.0),
    ];

    let res = run_backtest(&mechanics_cfg(1), meta("halt_defers"), &bars, &signals, &[], &[]).unwrap();
    assert_eq!(res.trades.len(), 2);
    assert_eq!(res.trades[0].action, TradeAction::Enter);
    assert_eq!(res.trades[0].exec_date, "2024-01-04", "no fill on the halted d1 bar");
    assert!((res.trades[0].price - 110.0).abs() < 1e-12);
    assert_eq!(res.trades[1].action, TradeAction::Exit);
    assert_eq!(res.trades[1].exec_date, "2024-01-09", "no fill on the halted d4 bar");
    assert!((res.trades[1].price - 120.0).abs() < 1e-12);
    assert_eq!(res.metrics.deferred_entry_fills, 1);
    assert_eq!(res.metrics.expired_entries, 0);
    let stale: Vec<usize> = res.equity_curve.iter().map(|p| p.stale_mark_positions).collect();
    assert_eq!(stale, vec![0, 0, 0, 0, 1, 0]);
    assert!((res.metrics.final_equity - 100_000.0 * 120.0 / 110.0).abs() < 1e-6);

    // The new diagnostics are part of the exported tables.
    let tmp = TempDirGuard::new("stale_export");
    let csv_dir = tmp.path().join("csv_out");
    export_run_csv(&res, &csv_dir).unwrap();
    let equity_csv = std::fs::read_to_string(csv_dir.join("equity_curve.csv")).unwrap();
    assert!(equity_csv.lines().next().unwrap().ends_with("stale_mark_positions"));
    let positions_csv = std::fs::read_to_string(csv_dir.join("final_positions.csv")).unwrap();
    assert!(positions_csv.lines().next().unwrap().ends_with("stale_mark_days,borrow_rate_annual"));
}

#[test]
fn test_halted_entry_expires_after_ttl_unless_filled() {
    // AAA is halted from d1 through d6 and trades again on d7.
    let dates = [
        "2024-01-02",
        "2024-01-03",
        "2024-01-04",
        "2024-01-05",
        "2024-01-08",
        "2024-01-09",
        "2024-01-10",
        "2024-01-11",
    ];
    let bars: Vec<PriceBar> = dates
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let vol = if (1..=6).contains(&i) { 0.0 } else { 1_000.0 };
            bar_vol(d, "AAA", 100.0, vol)
        })
        .collect();
    let signals = vec![sig("2024-01-02", "AAA", SignalAction::Long, 1.0)];
    let mk = |ttl: usize| {
        let mut cfg = mechanics_cfg(1);
        cfg.entry_ttl_days = ttl;
        cfg
    };

    // Default TTL 5: the order waits on d1..d5, expires unfilled on d6 and never fills.
    let res = run_backtest(&mk(5), meta("ttl_default"), &bars, &signals, &[], &[]).unwrap();
    assert!(res.trades.is_empty());
    assert_eq!(res.metrics.deferred_entry_fills, 0);
    assert_eq!(res.metrics.expired_entries, 1);

    // TTL 6 keeps the order alive through d6; it fills on the first tradable bar, d7.
    let res = run_backtest(&mk(6), meta("ttl_6"), &bars, &signals, &[], &[]).unwrap();
    assert_eq!(res.trades.len(), 1);
    assert_eq!(res.trades[0].exec_date, "2024-01-11");
    assert_eq!(res.metrics.deferred_entry_fills, 1);
    assert_eq!(res.metrics.expired_entries, 0);

    // TTL 0 restores the legacy behaviour: an order that cannot fill on its execution bar is
    // dropped at once.
    let res = run_backtest(&mk(0), meta("ttl_0"), &bars, &signals, &[], &[]).unwrap();
    assert!(res.trades.is_empty());
    assert_eq!(res.metrics.deferred_entry_fills, 0);
    assert_eq!(res.metrics.expired_entries, 1);
}

#[test]
fn test_latest_instruction_drops_halted_entry() {
    // AAA is halted on d1. The instruction published on d1 no longer wants AAA, so its waiting
    // order is dropped and must not fill when AAA trades again on d2.
    let bars = vec![
        bar_vol("2024-01-02", "AAA", 100.0, 1_000.0),
        bar_vol("2024-01-03", "AAA", 100.0, 0.0),
        bar_vol("2024-01-04", "AAA", 100.0, 1_000.0),
        bar("2024-01-02", "BBB", 50.0),
        bar("2024-01-03", "BBB", 50.0),
        bar("2024-01-04", "BBB", 50.0),
    ];

    // Target-book mode: the newest book only holds BBB.
    let mut cfg = mechanics_cfg(2);
    cfg.signal_mode = SignalMode::TargetBook;
    let book = vec![
        sig("2024-01-02", "AAA", SignalAction::Long, 1.0),
        sig("2024-01-02", "BBB", SignalAction::Long, 1.0),
        sig("2024-01-03", "BBB", SignalAction::Long, 1.0),
    ];
    let res = run_backtest(&cfg, meta("book_drops_halted"), &bars, &book, &[], &[]).unwrap();
    assert_eq!(res.trades.len(), 1);
    assert_eq!(res.trades[0].symbol, "BBB");
    assert_eq!(res.metrics.expired_entries, 1);

    // Events mode: an explicit Exit cancels the queued entry of a name not held yet.
    cfg.signal_mode = SignalMode::Events;
    let events = vec![
        sig("2024-01-02", "AAA", SignalAction::Long, 1.0),
        sig("2024-01-03", "BBB", SignalAction::Long, 1.0),
        sig("2024-01-03", "AAA", SignalAction::Exit, 0.0),
    ];
    let res = run_backtest(&cfg, meta("exit_cancels_halted"), &bars, &events, &[], &[]).unwrap();
    assert_eq!(res.trades.len(), 1);
    assert_eq!(res.trades[0].symbol, "BBB");
    assert_eq!(res.metrics.expired_entries, 1);
}

#[test]
fn test_same_side_reinclusion_cancels_stale_voluntary_exit() {
    // AAA is halted on d3. The exit signalled on d2 cannot fill there; a same-side instruction
    // on d3 (the latest word: keep holding) cancels it. Without that instruction the stale exit
    // still executes on the next tradable bar.
    let mut bars = vec![
        bar_vol("2024-01-02", "AAA", 100.0, 1_000.0),
        bar_vol("2024-01-03", "AAA", 100.0, 1_000.0),
        bar_vol("2024-01-04", "AAA", 100.0, 1_000.0),
        bar_vol("2024-01-05", "AAA", 100.0, 0.0),
        bar_vol("2024-01-08", "AAA", 100.0, 1_000.0),
    ];
    for d in ["2024-01-02", "2024-01-03", "2024-01-04", "2024-01-05", "2024-01-08"] {
        bars.push(bar(d, "BBB", 50.0));
    }

    // Events mode.
    let mut cfg = mechanics_cfg(2);
    cfg.signal_mode = SignalMode::Events;
    let events = vec![
        sig("2024-01-02", "AAA", SignalAction::Long, 1.0),
        sig("2024-01-04", "AAA", SignalAction::Exit, 0.0),
        sig("2024-01-05", "AAA", SignalAction::Long, 1.0),
    ];
    let res = run_backtest(&cfg, meta("stale_exit_cancelled"), &bars, &events, &[], &[]).unwrap();
    assert_eq!(res.trades.len(), 1, "the halted exit must be cancelled, not executed on d4");
    assert_eq!(res.final_positions.len(), 1);
    assert_eq!(res.final_positions[0].symbol, "AAA");

    let events = vec![
        sig("2024-01-02", "AAA", SignalAction::Long, 1.0),
        sig("2024-01-04", "AAA", SignalAction::Exit, 0.0),
    ];
    let res = run_backtest(&cfg, meta("stale_exit_runs"), &bars, &events, &[], &[]).unwrap();
    assert_eq!(res.trades.len(), 2);
    assert_eq!(res.trades[1].exec_date, "2024-01-08");

    // Target-book mode: the d2 book drops AAA, the d3 book puts it back on the same side.
    cfg.signal_mode = SignalMode::TargetBook;
    let book = vec![
        sig("2024-01-02", "AAA", SignalAction::Long, 1.0),
        sig("2024-01-04", "BBB", SignalAction::Long, 1.0),
        sig("2024-01-05", "AAA", SignalAction::Long, 1.0),
        sig("2024-01-05", "BBB", SignalAction::Long, 1.0),
    ];
    let res = run_backtest(&cfg, meta("book_reincludes"), &bars, &book, &[], &[]).unwrap();
    assert_eq!(res.trades.len(), 2, "only the two entries; the halted exit is cancelled");
    assert_eq!(res.final_positions.len(), 2);
}

#[test]
fn test_margin_call_cover_survives_halt_and_same_side_signal() {
    // Short SQUEEZE breaches maintenance margin on d2 (100 -> 250) while halted on d2 and d3.
    // A same-side signal on d2/d3 must not cancel the involuntary cover; it fills on d4.
    let mut bars = Vec::new();
    for (d, close, vol) in [
        ("2024-01-02", 100.0, 1_000.0),
        ("2024-01-03", 100.0, 1_000.0),
        ("2024-01-04", 250.0, 0.0),
        ("2024-01-05", 250.0, 0.0),
        ("2024-01-08", 250.0, 1_000.0),
    ] {
        bars.push(bar_vol(d, "SQUEEZE", close, vol));
    }
    let signals = vec![
        sig("2024-01-02", "SQUEEZE", SignalAction::Short, -1.0),
        sig("2024-01-04", "SQUEEZE", SignalAction::Short, -1.0),
        sig("2024-01-05", "SQUEEZE", SignalAction::Short, -1.0),
    ];

    for execution_lag in [true, false] {
        let mut cfg = mechanics_cfg(1);
        cfg.execution_lag = execution_lag;
        cfg.signal_mode = SignalMode::Events;
        let res = run_backtest(&cfg, meta("margin_cover_halt"), &bars, &signals, &[], &[]).unwrap();
        assert_eq!(res.metrics.margin_calls, 1);
        let mc = res
            .trades
            .iter()
            .find(|t| t.reason == TradeReason::MarginCall)
            .expect("margin call cover");
        assert_eq!(mc.exec_date, "2024-01-08", "execution_lag={execution_lag}");
        assert!((mc.price - 250.0).abs() < 1e-12);
        assert!(res.trades.iter().filter(|t| t.action == TradeAction::Enter).count() == 1);
    }
}

#[test]
fn test_per_symbol_borrow_rate_column_without_lookahead() {
    // AAA publishes borrow_rate_annual = 0.504 (0.2%/day) only from d3 onwards. A short entered
    // on d1 is charged the config rate until a bar publishes the symbol rate, then that rate; a
    // fee never uses a rate published later than the previous bar.
    let dates = [
        "2024-01-02",
        "2024-01-03",
        "2024-01-04",
        "2024-01-05",
        "2024-01-08",
    ];
    let bars: Vec<PriceBar> = dates
        .iter()
        .enumerate()
        .map(|(i, d)| {
            if i >= 3 {
                bar_borrow(d, "AAA", 100.0, 0.504)
            } else {
                bar(d, "AAA", 100.0)
            }
        })
        .collect();
    let signals = vec![sig("2024-01-02", "AAA", SignalAction::Short, -1.0)];

    let mut cfg = mechanics_cfg(1);
    let res = run_backtest(&cfg, meta("borrow_column"), &bars, &signals, &[], &[]).unwrap();
    // $100k short entered on d1; the symbol rate is known after the d3 close, so only the d4
    // accrual is charged.
    assert!((res.metrics.total_borrow_cost - 100_000.0 * 0.504 / 252.0).abs() < 1e-6);
    assert_eq!(res.final_positions.len(), 1);
    assert_eq!(res.final_positions[0].borrow_rate_annual, Some(0.504));
    assert_eq!(res.final_positions[0].stale_mark_days, 0);

    // A blanket config rate applies until the bar rate replaces it.
    cfg.short_borrow_rate_annual = 0.252; // 0.1%/day
    let res = run_backtest(&cfg, meta("borrow_column_default"), &bars, &signals, &[], &[]).unwrap();
    // d2 and d3 at the config rate ($100 each), d4 at the symbol rate ($200).
    assert!((res.metrics.total_borrow_cost - 400.0).abs() < 1e-6);
}

#[test]
fn test_explicit_delist_return_settles_symmetrically_for_long_and_short() {
    // DEAD's last bar carries an explicit -100% terminal payout (bankruptcy-like settlement).
    let mut bars = vec![
        bar("2024-01-02", "DEAD", 20.0),
        bar("2024-01-02", "ALIVE", 100.0),
        bar("2024-01-03", "DEAD", 20.0),
        bar("2024-01-03", "ALIVE", 100.0),
        bar("2024-01-04", "ALIVE", 100.0),
    ];
    let mut terminal = bar("2024-01-04", "DEAD", 20.0);
    terminal.is_delist_day = true;
    terminal.delist_return = Some(-1.0);
    bars.push(terminal);
    let mut cfg = mechanics_cfg(2);
    cfg.signal_mode = SignalMode::Events;

    let long = vec![
        sig("2024-01-02", "DEAD", SignalAction::Long, 1.0),
        sig("2024-01-02", "ALIVE", SignalAction::Long, 1.0),
    ];
    let res = run_backtest(&cfg, meta("delist_short_long"), &bars, &long, &[], &[]).unwrap();
    assert_eq!(res.metrics.delisting_events, 1);
    assert!((res.metrics.final_equity - 50_000.0).abs() < 1e-4, "the $50k long is written off entirely");

    // The mirror short gains exactly what the long loses: +$50k on a $50k collateral.
    let short = vec![
        sig("2024-01-02", "DEAD", SignalAction::Short, -1.0),
        sig("2024-01-02", "ALIVE", SignalAction::Long, 1.0),
    ];
    let res = run_backtest(&cfg, meta("delist_short_short"), &bars, &short, &[], &[]).unwrap();
    assert_eq!(res.metrics.delisting_events, 1);
    let dl = res
        .trades
        .iter()
        .find(|t| t.reason == TradeReason::Delist)
        .unwrap();
    assert_eq!(dl.side, Side::Short);
    assert!((dl.price - 0.0).abs() < 1e-12);
    assert!((res.metrics.final_equity - 150_000.0).abs() < 1e-4);
}

#[test]
fn test_bars_csv_optional_volume_and_borrow_columns_load() {
    let tmp = TempDirGuard::new("bars_optional_cols");
    let bars_csv = tmp.path().join("bars.csv");
    std::fs::write(
        &bars_csv,
        "date,symbol,close,volume,borrow_rate_annual\n\
         2024-01-02,AAA,100,1000,\n\
         2024-01-03,AAA,100,0,\n\
         2024-01-04,BBB,50,,0.05\n",
    )
    .unwrap();
    let bars = load_bars(&bars_csv).unwrap();
    assert_eq!(bars[0].volume, Some(1000.0));
    assert_eq!(bars[0].borrow_rate_annual, None);
    assert_eq!(bars[1].volume, Some(0.0));
    assert_eq!(bars[2].volume, None);
    assert_eq!(bars[2].borrow_rate_annual, Some(0.05));
}

#[test]
fn p10_entry_budget_uses_all_empty_slots_and_keeps_held_quantities() {
    let dates = ["2019-12-30", "2019-12-31", "2020-01-02", "2020-01-03"];
    let held: Vec<String> = (0..17).map(|i| format!("H{i:02}")).collect();
    let mut bars = Vec::new();
    for date in dates {
        for symbol in &held {
            bars.push(bar(date, symbol, 100.0));
        }
        bars.push(bar(date, "OPEN", 100.0));
        bars.push(bar_vol(date, "HALT", 100.0, 0.0));
    }
    let mut signals = Vec::new();
    for symbol in &held {
        signals.push(sig(dates[0], symbol, SignalAction::Long, 3.0));
        signals.push(sig(dates[1], symbol, SignalAction::Long, 3.0));
    }
    signals.push(sig(dates[1], "OPEN", SignalAction::Long, 2.0));
    signals.push(sig(dates[1], "HALT", SignalAction::Long, 1.0));
    let mut cfg = BacktestConfig::new(20);
    cfg.initial_cash = 200_000.0;
    cfg.commission_bps = 0.0;
    cfg.slippage_bps = 0.0;
    cfg.signal_mode = SignalMode::TargetBook;
    let result = run_backtest(&cfg, meta("p10_empty_slots"), &bars, &signals, &[], &[]).unwrap();
    assert_eq!(result.trades.len(), 18);
    assert!(result.trades.iter().all(|fill| (fill.shares - 100.0).abs() < 1e-8));
    assert_eq!(result.trades.last().unwrap().symbol, "OPEN");
    assert_eq!(result.trades.last().unwrap().exec_date, dates[2]);
    assert_eq!(result.final_positions.len(), 18);
    assert!((result.equity_curve.last().unwrap().spendable_cash - 20_000.0).abs() < 1e-8);
}

#[test]
fn hold_long_retains_only_an_actual_long() {
    let dates = ["2024-01-02", "2024-01-03", "2024-01-04"];
    let mut bars = vec![];
    for d in dates {
        bars.push(bar(d, "A", 100.0));
        bars.push(bar_vol(d, "B", 90.0, if d == dates[1] { 0.0 } else { 1.0 }));
    }
    let orders = [
        sig(dates[0], "A", SignalAction::Long, 2.0),
        sig(dates[0], "B", SignalAction::Long, 1.0),
        sig(dates[1], "A", SignalAction::HoldLong, 1.0),
        sig(dates[1], "B", SignalAction::HoldLong, 2.0),
    ];
    let cfg = BacktestConfig::new(2);
    let res = run_backtest(&cfg, meta("hold"), &bars, &orders, &[], &[]).unwrap();
    assert_eq!(res.trades.len(), 1);
    assert_eq!(res.trades[0].symbol, "A");
}
