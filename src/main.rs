use backtest_engine::config::{BacktestConfig, Settlement, SignalMode};
use backtest_engine::db::{generate_run_id, now_utc_iso, ResultsDb};
use backtest_engine::engine::run_backtest;
use backtest_engine::export::{export_run_csv, export_run_parquet};
use backtest_engine::io::{load_bars, load_market_days, load_predictions, load_signals};
use backtest_engine::server;
use backtest_engine::types::RunMetadata;
use clap::{Parser, Subcommand};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "backtest-engine",
    version,
    about = "Standalone all-or-nothing long/short backtest engine with embedded results DB and WebUI"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run a backtest from generic Parquet/CSV bars and signals, persisting results to redb.
    Run {
        /// Path to bars table (Parquet or CSV: date, symbol, close, [is_delist_day, delist_return,
        /// volume, borrow_rate_annual]). A bar with volume <= 0 is a halt: nothing fills on it.
        #[arg(long)]
        bars: PathBuf,
        /// Path to signals table (Parquet or CSV: date, symbol, side/action, [score]).
        #[arg(long)]
        signals: PathBuf,
        /// Optional market table (Parquet or CSV: date, [benchmark_close], [rf_annual]).
        #[arg(long)]
        market: Option<PathBuf>,
        /// Optional cross-sectional predictions table (date, symbol, score, forward_return).
        #[arg(long)]
        predictions: Option<PathBuf>,
        /// Max concurrent positions, long + short combined (REQUIRED).
        #[arg(long)]
        target_positions: usize,
        /// Signal at bar t executes at close of t+1 (exits identical). Default: true.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        execution_lag: bool,
        /// Cash settlement timing (t+0, t+1, t+2). Default: t+0.
        #[arg(long, default_value = "t+0")]
        settlement: Settlement,
        /// Per-side commission in basis points on traded notional. Default: 10.
        #[arg(long, default_value_t = 10.0)]
        commission_bps: f64,
        /// Constant per-side slippage in basis points applied adversely to market fills
        /// (delisting payouts excluded). Default: 5.
        #[arg(long, default_value_t = 5.0)]
        slippage_bps: f64,
        /// Isolated maintenance margin per short position. Default: 0.30.
        #[arg(long, default_value_t = 0.30)]
        maintenance_margin: f64,
        /// Fraction written off vs. last close on delisting. Default: 1.00.
        #[arg(long, default_value_t = 1.00)]
        delist_haircut: f64,
        /// Starting cash balance. Default: 1000000.
        #[arg(long, default_value_t = 1_000_000.0)]
        initial_cash: f64,
        /// Initial short collateral ratio (1.0 = full cash-backed). Default: 1.0.
        #[arg(long, default_value_t = 1.0)]
        short_initial_margin: f64,
        /// Annualized short borrow rate (e.g. 0.01 = 1%/yr) applied when a bar carries no
        /// `borrow_rate_annual`. Default: 0.0.
        #[arg(long, default_value_t = 0.0)]
        short_borrow_rate: f64,
        /// Trading days an entry order for a halted symbol is kept before it expires unfilled.
        /// Default: 5. 0 drops such orders immediately.
        #[arg(long, default_value_t = 5)]
        entry_ttl_days: usize,
        /// Fallback annualized cash rate when market rf_annual is absent. Default: 0.0.
        #[arg(long, default_value_t = 0.0)]
        cash_rate: f64,
        /// Signal interpretation mode: target_book or events. Default: target_book.
        #[arg(long, default_value = "target_book")]
        signal_mode: SignalMode,
        /// Use explicit delist_return column from bars when available. Default: true.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        use_bar_delist_return: bool,
        /// Persist daily position snapshots in DB. Default: false.
        #[arg(long, default_value_t = false, action = clap::ArgAction::Set)]
        record_daily_positions: bool,
        /// Optional start date filter (YYYY-MM-DD).
        #[arg(long)]
        start_date: Option<String>,
        /// Optional end date filter (YYYY-MM-DD).
        #[arg(long)]
        end_date: Option<String>,
        /// Path to redb results database file (saves run if provided).
        #[arg(long)]
        db: Option<PathBuf>,
        /// Optional explicit run ID (auto-generated if omitted).
        #[arg(long)]
        run_id: Option<String>,
        /// Human-readable run name.
        #[arg(long, default_value = "Untitled Backtest")]
        name: String,
        /// Strategy or model family label.
        #[arg(long, default_value = "custom")]
        strategy: String,
        /// Comma-separated tags for filtering/grouping in the WebUI.
        #[arg(long, default_value = "")]
        tags: String,
        /// Freeform notes stored with the run.
        #[arg(long, default_value = "")]
        notes: String,
        /// Optional directory to export Parquet results immediately.
        #[arg(long)]
        export_parquet_dir: Option<PathBuf>,
        /// Optional directory to export CSV results immediately.
        #[arg(long)]
        export_csv_dir: Option<PathBuf>,
        /// Print full JSON summary to stdout instead of human table.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// List stored backtest runs in a results database.
    Runs {
        #[arg(long)]
        db: PathBuf,
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Show detailed summary metrics and config for a stored run.
    Show {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        run_id: String,
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Export a stored run to Parquet or CSV tables.
    Export {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        run_id: String,
        #[arg(long)]
        out_dir: PathBuf,
        #[arg(long, default_value = "parquet")]
        format: String,
    },
    /// Delete a stored run from the results database.
    Delete {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        run_id: String,
    },
    /// Launch the embedded results visualization WebUI server.
    Serve {
        #[arg(long)]
        db: PathBuf,
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 8787)]
        port: u16,
    },
}

fn main() {
    if let Err(e) = run_cli() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run_cli() -> Result<(), String> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Run {
            bars,
            signals,
            market,
            predictions,
            target_positions,
            execution_lag,
            settlement,
            commission_bps,
            slippage_bps,
            maintenance_margin,
            delist_haircut,
            initial_cash,
            short_initial_margin,
            short_borrow_rate,
            entry_ttl_days,
            cash_rate,
            signal_mode,
            use_bar_delist_return,
            record_daily_positions,
            start_date,
            end_date,
            db,
            run_id,
            name,
            strategy,
            tags,
            notes,
            export_parquet_dir,
            export_csv_dir,
            json,
        } => {
            let mut cfg = BacktestConfig::new(target_positions);
            cfg.execution_lag = execution_lag;
            cfg.settlement = settlement;
            cfg.commission_bps = commission_bps;
            cfg.slippage_bps = slippage_bps;
            cfg.maintenance_margin = maintenance_margin;
            cfg.delist_haircut = delist_haircut;
            cfg.initial_cash = initial_cash;
            cfg.short_initial_margin = short_initial_margin;
            cfg.short_borrow_rate_annual = short_borrow_rate;
            cfg.entry_ttl_days = entry_ttl_days;
            cfg.cash_rate_annual = cash_rate;
            cfg.signal_mode = signal_mode;
            cfg.use_bar_delist_return = use_bar_delist_return;
            cfg.record_daily_positions = record_daily_positions;
            cfg.start_date = start_date;
            cfg.end_date = end_date;
            cfg.validate()?;

            let parsed_bars = load_bars(&bars)?;
            let parsed_signals = load_signals(&signals)?;
            let parsed_market = match market {
                Some(p) => load_market_days(&p)?,
                None => Vec::new(),
            };
            let parsed_preds = match predictions {
                Some(p) => load_predictions(&p)?,
                None => Vec::new(),
            };

            let tag_vec: Vec<String> = tags
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();

            let metadata = RunMetadata {
                run_id: run_id.unwrap_or_else(generate_run_id),
                name,
                strategy,
                created_at: now_utc_iso(),
                tags: tag_vec,
                notes,
                extra: BTreeMap::new(),
            };

            let result = run_backtest(
                &cfg,
                metadata,
                &parsed_bars,
                &parsed_signals,
                &parsed_market,
                &parsed_preds,
            )?;

            if let Some(db_path) = db {
                let store = ResultsDb::open(&db_path)?;
                store.save_result(&result)?;
            }
            if let Some(dir) = export_parquet_dir {
                export_run_parquet(&result, &dir)?;
            }
            if let Some(dir) = export_csv_dir {
                export_run_csv(&result, &dir)?;
            }

            if json {
                let payload = serde_json::json!({
                    "metadata": result.metadata,
                    "config": result.config,
                    "metrics": result.metrics,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|e| format!("json: {e}"))?
                );
            } else {
                let m = &result.metrics;
                println!("Run ID:        {}", result.metadata.run_id);
                println!("Name:          {} ({})", result.metadata.name, result.metadata.strategy);
                println!("Period:        {} .. {} ({} trading days)", m.start_date, m.end_date, m.trading_days);
                println!("Final Equity:  ${:.2} (Total {:+.2}%, CAGR {:+.2}%)", m.final_equity, m.total_return * 100.0, m.cagr * 100.0);
                println!("Risk:          Vol {:.2}%, Sharpe {:.3}, Sortino {:.3}, MaxDD {:.2}%", m.annualized_vol * 100.0, m.sharpe, m.sortino, m.max_drawdown * 100.0);
                println!("Activity:      {} fills ({} closed), Win {:.1}%, Turnover {:.2}x/yr, Delists {}, MarginCalls {}",
                    m.total_fills, m.closed_trades, m.win_rate * 100.0, m.annualized_turnover, m.delisting_events, m.margin_calls);
                if m.deferred_entry_fills > 0 || m.expired_entries > 0 {
                    println!("Order queue:  {} entries filled after a halt, {} expired unfilled",
                        m.deferred_entry_fills, m.expired_entries);
                }
                if let Some(ic) = m.mean_rank_ic {
                    println!("Signal IC:     Mean Rank-IC {:+.4}, IC-IR {:.3}", ic, m.ic_ir.unwrap_or(0.0));
                }
            }
            Ok(())
        }
        Commands::Runs { db, json } => {
            let store = ResultsDb::open(&db)?;
            let runs = store.list_runs()?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&runs).map_err(|e| format!("json: {e}"))?
                );
            } else if runs.is_empty() {
                println!("No runs stored in {}", db.display());
            } else {
                println!(
                    "{:<28} {:<24} {:<14} {:>8} {:>8} {:>8} {:>7}",
                    "RUN_ID", "NAME", "STRATEGY", "RETURN", "CAGR", "MAX_DD", "SHARPE"
                );
                for r in runs {
                    println!(
                        "{:<28} {:<24} {:<14} {:>+7.2}% {:>+7.2}% {:>+7.2}% {:>7.3}",
                        r.metadata.run_id,
                        truncate(&r.metadata.name, 24),
                        truncate(&r.metadata.strategy, 14),
                        r.metrics.total_return * 100.0,
                        r.metrics.cagr * 100.0,
                        r.metrics.max_drawdown * 100.0,
                        r.metrics.sharpe,
                    );
                }
            }
            Ok(())
        }
        Commands::Show { db, run_id, json } => {
            let store = ResultsDb::open(&db)?;
            let Some(summary) = store.get_summary(&run_id)? else {
                return Err(format!("run '{run_id}' not found"));
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&summary).map_err(|e| format!("json: {e}"))?
                );
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&summary).map_err(|e| format!("json: {e}"))?
                );
            }
            Ok(())
        }
        Commands::Export {
            db,
            run_id,
            out_dir,
            format,
        } => {
            let store = ResultsDb::open(&db)?;
            let Some(res) = store.get_result(&run_id)? else {
                return Err(format!("run '{run_id}' not found"));
            };
            let files = match format.to_ascii_lowercase().as_str() {
                "parquet" | "pq" => export_run_parquet(&res, &out_dir)?,
                "csv" => export_run_csv(&res, &out_dir)?,
                other => return Err(format!("unsupported export format '{other}' (expected parquet or csv)")),
            };
            for f in files {
                println!("wrote {}", f.display());
            }
            Ok(())
        }
        Commands::Delete { db, run_id } => {
            let store = ResultsDb::open(&db)?;
            if store.delete_run(&run_id)? {
                println!("deleted {run_id}");
                Ok(())
            } else {
                Err(format!("run '{run_id}' not found"))
            }
        }
        Commands::Serve { db, host, port } => server::serve(db, &host, port),
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
