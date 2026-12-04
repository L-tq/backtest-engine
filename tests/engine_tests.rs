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
    // DEAD disappears after d1 (delisted on d2). With default delist_haircut=1.00, long loses 100%.
    let bars = vec![
        bar("2024-01-02", "DEAD", 20.0),
        bar("2024-01-02", "ALIVE", 100.0),
        bar("2024-01-03", "DEAD", 20.0),
        bar("2024-01-03", "ALIVE", 100.0),
        // DEAD missing on d2 and never returns -> delisted!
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
    bars_ma[2].is_delist_day = false;
    bars_ma[2].delist_return = Some(0.25);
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
