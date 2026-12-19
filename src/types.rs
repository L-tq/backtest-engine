use crate::config::BacktestConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Position or signal direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Long,
    Short,
}

impl Side {
    pub fn sign(self) -> f64 {
        match self {
            Side::Long => 1.0,
            Side::Short => -1.0,
        }
    }
}

/// Signal instruction parsed from input signals table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SignalAction {
    #[serde(rename = "hold_long")]
    HoldLong,
    Long,
    Short,
    Exit,
}

/// Single asset daily bar.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PriceBar {
    pub date: String,
    pub symbol: String,
    pub close: f64,
    #[serde(default)]
    pub is_delist_day: bool,
    #[serde(default)]
    pub delist_return: Option<f64>,
    /// Traded volume for the bar. When supplied, a `0` (or non-finite) volume marks a halt /
    /// stale print: no entry fills on it and exits wait for the next tradable bar. Absent column
    /// = volume unknown, every bar with a positive close is treated as tradable.
    #[serde(default)]
    pub volume: Option<f64>,
    /// Optional annualized short-borrow fee (e.g. 0.0125 = 1.25%/yr) effective for this symbol
    /// from this bar onwards. Overrides `short_borrow_rate_annual` per name when present.
    #[serde(default)]
    pub borrow_rate_annual: Option<f64>,
}

/// Single signal observation on `date`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignalRow {
    pub date: String,
    pub symbol: String,
    pub action: SignalAction,
    /// Priority score (higher `|score|` gets slot priority when entries exceed unfilled slots).
    pub score: f64,
}

/// Optional daily benchmark & risk-free cash rate row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarketDay {
    pub date: String,
    pub benchmark_close: Option<f64>,
    pub rf_annual: Option<f64>,
}

/// Optional cross-sectional prediction diagnostic row for Rank-IC / quintile evaluation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PredictionRow {
    pub date: String,
    pub symbol: String,
    pub score: f64,
    pub forward_return: f64,
}

/// Executed trade action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TradeAction {
    Enter,
    Exit,
}

/// Cause of an execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TradeReason {
    Signal,
    SideFlip,
    Delist,
    MarginCall,
}

/// Executed fill in the trade blotter.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TradeRecord {
    pub trade_id: u64,
    pub symbol: String,
    pub side: Side,
    pub action: TradeAction,
    pub reason: TradeReason,
    pub signal_date: String,
    pub exec_date: String,
    pub shares: f64,
    pub price: f64,
    pub notional: f64,
    pub commission: f64,
    pub realized_pnl: Option<f64>,
    pub realized_return: Option<f64>,
    pub holding_days: Option<u32>,
    pub borrow_cost: Option<f64>,
}

/// Daily portfolio equity, cash, exposure, and carry snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EquityPoint {
    pub date: String,
    pub equity: f64,
    pub spendable_cash: f64,
    pub pending_settlement_cash: f64,
    pub short_collateral_locked: f64,
    pub long_mv: f64,
    pub short_mv: f64,
    pub gross_exposure: f64,
    pub net_exposure: f64,
    pub daily_return: f64,
    pub cum_return: f64,
    pub drawdown: f64,
    pub benchmark_equity: Option<f64>,
    pub benchmark_return: Option<f64>,
    pub active_positions: usize,
    pub long_positions: usize,
    pub short_positions: usize,
    pub daily_commission: f64,
    pub daily_borrow_cost: f64,
    pub daily_cash_interest: f64,
    pub daily_traded_notional: f64,
    /// Open positions marked at a price older than the current bar (halted / no tradable bar).
    /// Their unrealised P&L is stale, so NAV risk is understated while this is non-zero.
    #[serde(default)]
    pub stale_mark_positions: usize,
}

/// Position snapshot (end-of-backtest or daily).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PositionSnapshot {
    pub date: String,
    pub symbol: String,
    pub side: Side,
    pub entry_date: String,
    pub shares: f64,
    pub entry_price: f64,
    pub mark_price: f64,
    pub market_value: f64,
    pub unrealized_pnl: f64,
    pub unrealized_return: f64,
    pub collateral_locked: f64,
    pub margin_ratio: Option<f64>,
    pub weight: f64,
    pub holding_days: u32,
    /// Consecutive bars without a tradable quote (0 = marked at today's close).
    #[serde(default)]
    pub stale_mark_days: u32,
    /// Annualized borrow fee currently applied to this short (None for longs).
    #[serde(default)]
    pub borrow_rate_annual: Option<f64>,
}

/// Calendar month performance cell.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonthlyReturn {
    pub year: i32,
    pub month: u32,
    pub return_pct: f64,
    pub benchmark_return_pct: Option<f64>,
}

/// Calendar year breakdown.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnnualBreakdown {
    pub year: i32,
    pub trading_days: usize,
    pub total_return: f64,
    pub annualized_vol: f64,
    pub sharpe: f64,
    pub max_drawdown: f64,
    pub avg_gross_exposure: f64,
    pub avg_net_exposure: f64,
    pub trades: usize,
    pub benchmark_return: Option<f64>,
}

/// Per-date cross-sectional Spearman Rank-IC observation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IcPoint {
    pub date: String,
    pub n_assets: usize,
    pub rank_ic: f64,
    pub top_minus_bottom: f64,
}

/// Summary statistics for a completed backtest run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SummaryMetrics {
    pub start_date: String,
    pub end_date: String,
    pub trading_days: usize,
    pub initial_cash: f64,
    pub final_equity: f64,
    pub total_return: f64,
    pub cagr: f64,
    pub annualized_vol: f64,
    pub sharpe: f64,
    pub sortino: f64,
    pub calmar: f64,
    pub max_drawdown: f64,
    /// Longest uninterrupted run of trading days spent below a prior equity high (an underwater
    /// streak measured in trading days). It is NOT the peak-to-recovery length of the deepest
    /// drawdown.
    pub max_drawdown_duration_days: usize,
    pub annualized_turnover: f64,
    pub total_commission: f64,
    pub total_borrow_cost: f64,
    pub total_cash_interest: f64,
    pub total_fills: usize,
    pub closed_trades: usize,
    pub win_rate: f64,
    pub profit_factor: Option<f64>,
    pub avg_trade_return: f64,
    pub avg_holding_days: f64,
    pub avg_active_positions: f64,
    pub avg_long_positions: f64,
    pub avg_short_positions: f64,
    pub avg_gross_exposure: f64,
    pub avg_net_exposure: f64,
    pub delisting_events: usize,
    pub margin_calls: usize,
    pub benchmark_total_return: Option<f64>,
    pub benchmark_cagr: Option<f64>,
    pub benchmark_sharpe: Option<f64>,
    pub benchmark_max_drawdown: Option<f64>,
    pub excess_return: Option<f64>,
    pub information_ratio: Option<f64>,
    pub beta: Option<f64>,
    pub alpha_annual: Option<f64>,
    pub mean_rank_ic: Option<f64>,
    pub ic_ir: Option<f64>,
    pub mean_quintile_spread: Option<f64>,
    /// Entry fills that happened later than the bar after their signal because the symbol had
    /// no tradable bar (halt) on the execution bar.
    #[serde(default)]
    pub deferred_entry_fills: usize,
    /// Entry orders dropped unfilled: their symbol stayed untradable longer than
    /// `entry_ttl_days`, or the latest book stopped wanting them.
    #[serde(default)]
    pub expired_entries: usize,
}

/// User-facing run metadata stored alongside backtest results.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunMetadata {
    pub run_id: String,
    pub name: String,
    pub strategy: String,
    pub created_at: String,
    pub tags: Vec<String>,
    pub notes: String,
    #[serde(default)]
    pub extra: BTreeMap<String, String>,
}

/// Lightweight run row returned by list/comparison endpoints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSummaryRow {
    pub metadata: RunMetadata,
    pub config: BacktestConfig,
    pub metrics: SummaryMetrics,
}

/// Complete backtest output ready for inspection, export, or database persistence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BacktestResult {
    pub metadata: RunMetadata,
    pub config: BacktestConfig,
    pub metrics: SummaryMetrics,
    pub equity_curve: Vec<EquityPoint>,
    pub trades: Vec<TradeRecord>,
    pub final_positions: Vec<PositionSnapshot>,
    pub daily_positions: Vec<PositionSnapshot>,
    pub monthly_returns: Vec<MonthlyReturn>,
    pub annual_breakdown: Vec<AnnualBreakdown>,
    pub ic_series: Vec<IcPoint>,
}
