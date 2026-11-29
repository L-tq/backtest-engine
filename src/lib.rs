//! Decoupled all-or-nothing long/short portfolio backtest engine with embedded `redb`
//! results database, Parquet/CSV exporters, and embedded results visualization WebUI.

pub mod config;
pub mod db;
pub mod engine;
pub mod export;
pub mod io;
pub mod metrics;
pub mod server;
pub mod types;

pub use config::{BacktestConfig, Settlement, SignalMode};
pub use db::{generate_run_id, now_utc_iso, ResultsDb};
pub use engine::run_backtest;
pub use types::{
    AnnualBreakdown, BacktestResult, EquityPoint, IcPoint, MarketDay, MonthlyReturn,
    PositionSnapshot, PredictionRow, PriceBar, RunMetadata, RunSummaryRow, Side, SignalAction,
    SignalRow, SummaryMetrics, TradeAction, TradeReason, TradeRecord,
};

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
