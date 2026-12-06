use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Cash settlement timing rule for trade proceeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Settlement {
    #[serde(rename = "t+0")]
    T0,
    #[serde(rename = "t+1")]
    T1,
    #[serde(rename = "t+2")]
    T2,
}

impl Settlement {
    pub fn lag_days(self) -> usize {
        match self {
            Settlement::T0 => 0,
            Settlement::T1 => 1,
            Settlement::T2 => 2,
        }
    }
}

impl fmt::Display for Settlement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Settlement::T0 => write!(f, "t+0"),
            Settlement::T1 => write!(f, "t+1"),
            Settlement::T2 => write!(f, "t+2"),
        }
    }
}

impl FromStr for Settlement {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "t+0" | "t0" | "0" => Ok(Settlement::T0),
            "t+1" | "t1" | "1" => Ok(Settlement::T1),
            "t+2" | "t2" | "2" => Ok(Settlement::T2),
            other => Err(format!(
                "invalid settlement '{other}': expected 't+0', 't+1', or 't+2'"
            )),
        }
    }
}

/// How signal rows on date `t` are interpreted by the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalMode {
    /// On dates with signals, rows represent the desired target book.
    /// Held positions absent from the desired book (or with flipped side) exit in full;
    /// new desired symbols enter in full up to unfilled slots (ranked by |score| desc).
    TargetBook,
    /// Explicit per-symbol event signals (`long`, `short`, `exit`/`flat`).
    /// Unmentioned positions remain open untouched.
    Events,
}

impl Default for SignalMode {
    fn default() -> Self {
        SignalMode::TargetBook
    }
}

impl fmt::Display for SignalMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SignalMode::TargetBook => write!(f, "target_book"),
            SignalMode::Events => write!(f, "events"),
        }
    }
}

impl FromStr for SignalMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "target_book" | "target" | "book" => Ok(SignalMode::TargetBook),
            "events" | "event" | "orders" => Ok(SignalMode::Events),
            other => Err(format!(
                "invalid signal_mode '{other}': expected 'target_book' or 'events'"
            )),
        }
    }
}

/// Core configuration for the all-or-nothing long/short backtest engine.
///
/// `target_positions` has no default and must always be supplied explicitly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BacktestConfig {
    /// Max concurrent positions, long + short combined (required).
    pub target_positions: usize,
    /// Signal at bar `t` executes at close of `t+1`; exits follow the identical rule.
    pub execution_lag: bool,
    /// Cash settlement availability (`t+0` default).
    pub settlement: Settlement,
    /// Per-side commission in basis points on traded notional (10 bps default).
    pub commission_bps: f64,
    /// Constant per-side slippage in basis points applied adversely to every market fill:
    /// long entries / short covers fill at `close * (1 + s)`, long exits / short entries fill
    /// at `close * (1 - s)`. Delisting terminal payouts are modeled settlements, not market
    /// executions, and are therefore not slipped (5 bp default).
    #[serde(default = "default_slippage_bps")]
    pub slippage_bps: f64,
    /// Isolated maintenance margin ratio per short position (0.30 default).
    pub maintenance_margin: f64,
    /// Fraction written off vs. last close on delisting when terminal payout is absent (1.00 = full write-off).
    pub delist_haircut: f64,
    /// Starting cash equity.
    pub initial_cash: f64,
    /// Initial isolated collateral fraction locked per short position (1.0 = full cash-backed, <=1x gross).
    pub short_initial_margin: f64,
    /// Annualized short-borrow fee charged daily on open short market value (e.g. 0.01 = 1%/yr).
    /// A bars column `borrow_rate_annual` overrides it per symbol and date when present; this
    /// value then only applies to shorts without a rate.
    pub short_borrow_rate_annual: f64,
    /// Fallback annualized cash rate on unallocated spendable cash when no daily `rf_annual` is supplied.
    pub cash_rate_annual: f64,
    /// How input signals are interpreted (`target_book` or `events`).
    pub signal_mode: SignalMode,
    /// When input bars include an explicit `delist_return` payout, use it instead of `delist_haircut`.
    pub use_bar_delist_return: bool,
    /// How many bars an entry order may stay open while its symbol is halted (no tradable bar).
    /// The order is re-tried on each later bar while the latest book still wants the symbol and
    /// is dropped afterwards. 0 disables retry (entries that cannot fill on the execution bar are
    /// discarded). 5 = one weekly rebalance cycle (default).
    #[serde(default = "default_entry_ttl_days")]
    pub entry_ttl_days: usize,
    /// Whether to persist full daily position snapshots (can be large for long multi-decade runs).
    pub record_daily_positions: bool,
    /// Optional start date filter (inclusive, `YYYY-MM-DD`).
    pub start_date: Option<String>,
    /// Optional end date filter (inclusive, `YYYY-MM-DD`).
    pub end_date: Option<String>,
}

impl BacktestConfig {
    /// Construct a configuration with required `target_positions` and specification defaults.
    pub fn new(target_positions: usize) -> Self {
        Self {
            target_positions,
            execution_lag: true,
            settlement: Settlement::T0,
            commission_bps: 10.0,
            slippage_bps: default_slippage_bps(),
            maintenance_margin: 0.30,
            delist_haircut: 1.00,
            initial_cash: 1_000_000.0,
            short_initial_margin: 1.0,
            short_borrow_rate_annual: 0.0,
            cash_rate_annual: 0.0,
            signal_mode: SignalMode::TargetBook,
            use_bar_delist_return: true,
            entry_ttl_days: default_entry_ttl_days(),
            record_daily_positions: false,
            start_date: None,
            end_date: None,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.target_positions == 0 {
            return Err("target_positions must be >= 1".to_string());
        }
        if !self.commission_bps.is_finite() || self.commission_bps < 0.0 {
            return Err(format!(
                "commission_bps must be finite and >= 0, got {}",
                self.commission_bps
            ));
        }
        if !self.slippage_bps.is_finite() || self.slippage_bps < 0.0 {
            return Err(format!(
                "slippage_bps must be finite and >= 0, got {}",
                self.slippage_bps
            ));
        }
        if !self.maintenance_margin.is_finite() || self.maintenance_margin < 0.0 {
            return Err(format!(
                "maintenance_margin must be finite and >= 0, got {}",
                self.maintenance_margin
            ));
        }
        if !self.delist_haircut.is_finite() || !(0.0..=1.0).contains(&self.delist_haircut) {
            return Err(format!(
                "delist_haircut must be in [0.0, 1.0], got {}",
                self.delist_haircut
            ));
        }
        if !self.initial_cash.is_finite() || self.initial_cash <= 0.0 {
            return Err(format!(
                "initial_cash must be finite and > 0, got {}",
                self.initial_cash
            ));
        }
        if !self.short_initial_margin.is_finite() || self.short_initial_margin <= 0.0 {
            return Err(format!(
                "short_initial_margin must be finite and > 0, got {}",
                self.short_initial_margin
            ));
        }
        if self.short_initial_margin < self.maintenance_margin {
            return Err(format!(
                "short_initial_margin ({}) must be >= maintenance_margin ({})",
                self.short_initial_margin, self.maintenance_margin
            ));
        }
        if !self.short_borrow_rate_annual.is_finite() || self.short_borrow_rate_annual < 0.0 {
            return Err(format!(
                "short_borrow_rate_annual must be finite and >= 0, got {}",
                self.short_borrow_rate_annual
            ));
        }
        if !self.cash_rate_annual.is_finite() {
            return Err(format!(
                "cash_rate_annual must be finite, got {}",
                self.cash_rate_annual
            ));
        }
        Ok(())
    }

    pub fn commission_rate(&self) -> f64 {
        self.commission_bps / 10_000.0
    }

    pub fn slippage_rate(&self) -> f64 {
        self.slippage_bps / 10_000.0
    }
}

fn default_slippage_bps() -> f64 {
    5.0
}

fn default_entry_ttl_days() -> usize {
    5
}
