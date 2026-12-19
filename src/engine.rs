use crate::config::{BacktestConfig, SignalMode};
use crate::metrics::compute_metrics;
use crate::types::{
    BacktestResult, EquityPoint, MarketDay, PositionSnapshot, PredictionRow, PriceBar, RunMetadata,
    Side, SignalAction, SignalRow, TradeAction, TradeReason, TradeRecord,
};
use ahash::AHashMap;
use std::collections::{BTreeMap, VecDeque};

const TRADING_DAYS_PER_YEAR: f64 = 252.0;

#[derive(Debug, Clone)]
struct OpenPosition {
    symbol: String,
    side: Side,
    entry_date: String,
    entry_day_idx: usize,
    shares: f64,
    entry_price: f64,
    entry_commission: f64,
    last_mark_price: f64,
    /// Isolated cash collateral locked for short positions (0.0 for longs).
    collateral: f64,
    cum_borrow_cost: f64,
    /// Annualized borrow fee currently applied (per-symbol bar rate, else the config default).
    borrow_rate_annual: f64,
    /// Consecutive bars without a tradable quote; > 0 means `last_mark_price` is stale.
    stale_bars: u32,
}

impl OpenPosition {
    fn market_value(&self) -> f64 {
        self.shares * self.last_mark_price
    }

    fn unrealized_pnl(&self) -> f64 {
        match self.side {
            Side::Long => self.shares * (self.last_mark_price - self.entry_price),
            Side::Short => self.shares * (self.entry_price - self.last_mark_price),
        }
    }

    /// Position equity contribution (for shorts, isolated collateral + unrealized PnL;
    /// borrow cost is already deducted daily from `collateral`).
    fn equity_value(&self) -> f64 {
        match self.side {
            Side::Long => self.shares * self.last_mark_price,
            Side::Short => self.collateral + self.shares * (self.entry_price - self.last_mark_price),
        }
    }

    fn isolated_margin_ratio(&self) -> Option<f64> {
        match self.side {
            Side::Long => None,
            Side::Short => {
                let mv = self.market_value();
                if mv > 1e-12 {
                    Some(self.equity_value() / mv)
                } else {
                    Some(f64::INFINITY)
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
struct PendingExit {
    signal_date: String,
    reason: TradeReason,
}

#[derive(Debug, Clone)]
struct PendingEntry {
    symbol: String,
    side: Side,
    signal_date: String,
    score: f64,
    /// Trading-day index of the signal; entries older than `entry_ttl_days` expire unfilled.
    signal_day_idx: usize,
}

#[derive(Debug, Clone)]
struct BarQuote {
    close: f64,
    is_delist_day: bool,
    delist_return: Option<f64>,
    volume: Option<f64>,
    borrow_rate_annual: Option<f64>,
}

impl BarQuote {
    /// A bar can only be executed on if the security actually traded. A non-positive close is
    /// dropped at load time; a bar carrying `volume <= 0` is a halt / stale print and must not
    /// fill an order at its carried-forward price. Bars without volume information are treated
    /// as tradable (legacy behaviour).
    fn is_tradable(&self) -> bool {
        self.volume.map_or(true, |v| v > 0.0)
    }
}

/// Drop a pending exit unless it is involuntary. A voluntary exit that could not execute because
/// its symbol was halted is superseded as soon as the latest instruction wants the position again;
/// a margin-call cover must always run.
fn cancel_voluntary_exit(pending_exits: &mut BTreeMap<String, PendingExit>, symbol: &str) {
    if pending_exits
        .get(symbol)
        .map_or(false, |pe| pe.reason != TradeReason::MarginCall)
    {
        pending_exits.remove(symbol);
    }
}

/// Run an all-or-nothing long/short portfolio backtest.
pub fn run_backtest(
    config: &BacktestConfig,
    metadata: RunMetadata,
    bars: &[PriceBar],
    signals: &[SignalRow],
    market_days: &[MarketDay],
    predictions: &[PredictionRow],
) -> Result<BacktestResult, String> {
    config.validate()?;
    if bars.is_empty() {
        return Err("bars input is empty".to_string());
    }

    // Missing bars are suspensions or missing data. Only an explicit dated
    // terminal quote can close an open position.
    let mut bars_by_date: BTreeMap<String, AHashMap<String, BarQuote>> = BTreeMap::new();
    // Latest per-symbol borrow rate seen so far, advanced bar by bar so that a fee charged on a
    // day only uses rates published on earlier bars (never the last rate of the whole file).
    let mut latest_borrow_rate: AHashMap<String, f64> = AHashMap::new();

    for bar in bars {
        if !bar.close.is_finite() || bar.close <= 0.0 {
            continue;
        }
        if let Some(ref start) = config.start_date {
            if bar.date < *start {
                continue;
            }
        }
        if let Some(ref end) = config.end_date {
            if bar.date > *end {
                continue;
            }
        }
        let quote = BarQuote {
            close: bar.close,
            is_delist_day: bar.is_delist_day,
            // A terminal payout can never be below -100%.
            delist_return: bar.delist_return.filter(|v| v.is_finite() && *v >= -1.0),
            volume: bar.volume.filter(|v| v.is_finite()),
            borrow_rate_annual: bar.borrow_rate_annual.filter(|v| v.is_finite() && *v >= 0.0),
        };
        bars_by_date
            .entry(bar.date.clone())
            .or_default()
            .insert(bar.symbol.clone(), quote);
    }

    if bars_by_date.is_empty() {
        return Err("no valid price bars remain after date filtering".to_string());
    }

    let calendar: Vec<String> = bars_by_date.keys().cloned().collect();

    // Index signals by date.
    let mut signals_by_date: AHashMap<String, Vec<&SignalRow>> = AHashMap::new();
    let mut instructions = std::collections::HashSet::new();
    for sig in signals {
        if sig.action == SignalAction::HoldLong && !matches!(config.signal_mode, SignalMode::TargetBook) {
            return Err("hold_long requires target-book mode".into());
        }
        if matches!(config.signal_mode, SignalMode::TargetBook)
            && !instructions.insert((&sig.date, &sig.symbol))
        {
            return Err("duplicate target instruction".into());
        }
        signals_by_date
            .entry(sig.date.clone())
            .or_default()
            .push(sig);
    }

    // Index market benchmark & risk-free rates by date.
    let mut market_by_date: AHashMap<String, &MarketDay> = AHashMap::new();
    for m in market_days {
        market_by_date.insert(m.date.clone(), m);
    }

    let comm_rate = config.commission_rate();
    let slip_rate = config.slippage_rate();
    let settle_lag = config.settlement.lag_days();

    let mut spendable_cash = config.initial_cash;
    // Queue of `(release_day_idx, amount)` for T+1 / T+2 settlement (empty for T+0).
    let mut unsettled_cash: VecDeque<(usize, f64)> = VecDeque::new();
    let mut positions: BTreeMap<String, OpenPosition> = BTreeMap::new();

    let mut pending_exits: BTreeMap<String, PendingExit> = BTreeMap::new();
    // At most one open entry order per symbol; the newest instruction replaces older ones.
    let mut pending_entries: BTreeMap<String, PendingEntry> = BTreeMap::new();
    let mut n_deferred_entry_fills = 0_usize;
    let mut n_expired_entries = 0_usize;

    let mut trades: Vec<TradeRecord> = Vec::new();
    let mut next_trade_id: u64 = 1;

    let mut equity_curve: Vec<EquityPoint> = Vec::with_capacity(calendar.len());
    let mut daily_rf_rates: Vec<f64> = Vec::with_capacity(calendar.len());
    let mut daily_positions: Vec<PositionSnapshot> = Vec::new();

    let mut peak_equity = config.initial_cash;
    let mut prev_equity = config.initial_cash;
    let mut first_bench_close: Option<f64> = None;
    let mut prev_bench_close: Option<f64> = None;

    for (day_idx, date) in calendar.iter().enumerate() {
        let day_quotes = &bars_by_date[date];
        let market_day = market_by_date.get(date).copied();
        let rf_annual = market_day
            .and_then(|m| m.rf_annual)
            .filter(|v| v.is_finite())
            .unwrap_or(config.cash_rate_annual);
        let daily_rf = rf_annual / TRADING_DAYS_PER_YEAR;
        daily_rf_rates.push(daily_rf);

        let mut daily_commission = 0.0_f64;
        let mut daily_borrow_cost = 0.0_f64;
        let mut daily_cash_interest = 0.0_f64;
        let mut daily_traded_notional = 0.0_f64;

        // 0. Release settled cash arriving on `day_idx`.
        while let Some(&(release_idx, amt)) = unsettled_cash.front() {
            if release_idx <= day_idx {
                unsettled_cash.pop_front();
                spendable_cash += amt;
            } else {
                break;
            }
        }

        // 1. Overnight carry (cash interest on unallocated cash & short borrow on held shorts).
        if day_idx > 0 {
            if spendable_cash > 0.0 && daily_rf != 0.0 {
                let interest = spendable_cash * daily_rf;
                spendable_cash += interest;
                daily_cash_interest += interest;
            }
            // Each short pays its own current rate: the per-symbol `borrow_rate_annual` of the
            // latest bar that carried one, else the blanket config rate.
            if config.short_borrow_rate_annual > 0.0 || !latest_borrow_rate.is_empty() {
                for pos in positions.values_mut() {
                    if pos.side == Side::Short {
                        let fee =
                            pos.market_value() * pos.borrow_rate_annual / TRADING_DAYS_PER_YEAR;
                        pos.cum_borrow_cost += fee;
                        if pos.collateral >= fee {
                            pos.collateral -= fee;
                        } else {
                            let rem = fee - pos.collateral;
                            pos.collateral = 0.0;
                            spendable_cash -= rem;
                        }
                        daily_borrow_cost += fee;
                    }
                }
            }
        }

        // 2. If execution_lag == false, absorb today's signals BEFORE today's execution phase.
        if !config.execution_lag {
            if let Some(day_sigs) = signals_by_date.get(date) {
                n_expired_entries += enqueue_signals(
                    date,
                    day_idx,
                    day_sigs,
                    config.signal_mode,
                    &positions,
                    &mut pending_exits,
                    &mut pending_entries,
                );
            }
        }

        // 3. Process delistings on open positions BEFORE normal exits and entries.
        let mut delist_symbols: Vec<(String, f64)> = Vec::new();
        for sym in positions.keys() {
            if let Some(q) = day_quotes.get(sym) {
                if q.is_delist_day {
                    let exit_px = resolve_delist_price(
                        q.close,
                        q.delist_return,
                        config.use_bar_delist_return,
                        config.delist_haircut,
                    );
                    delist_symbols.push((sym.clone(), exit_px));
                }
            }
        }
        for (sym, exit_px) in delist_symbols {
            pending_exits.remove(&sym);
            if let Some(pos) = positions.remove(&sym) {
                let (cash_delta, notional, comm, trade) = close_position(
                    pos,
                    exit_px,
                    date,
                    day_idx,
                    date,
                    TradeReason::Delist,
                    comm_rate,
                    &mut next_trade_id,
                );
                credit_cash(
                    cash_delta,
                    day_idx,
                    settle_lag,
                    &mut spendable_cash,
                    &mut unsettled_cash,
                );
                daily_commission += comm;
                daily_traded_notional += notional;
                trades.push(trade);
            }
        }

        // 4. Execute scheduled full exits (all-or-nothing) at today's close.
        let exit_keys: Vec<String> = pending_exits.keys().cloned().collect();
        for sym in exit_keys {
            if !positions.contains_key(&sym) {
                pending_exits.remove(&sym);
                continue;
            }
            if let Some(q) = day_quotes.get(&sym) {
                // No fill on a halted (zero-volume) bar: the exit waits for the next tradable
                // bar, the delisting settlement, or a newer instruction that cancels it.
                if !q.is_tradable() {
                    continue;
                }
                let pe = pending_exits.remove(&sym).unwrap();
                let pos = positions.remove(&sym).unwrap();
                // Constant adverse slippage: long exits sell below the close,
                // short covers buy back above it.
                let exit_px = slip_fill(q.close, slip_rate, pos.side == Side::Short);
                let (cash_delta, notional, comm, trade) = close_position(
                    pos,
                    exit_px,
                    date,
                    day_idx,
                    &pe.signal_date,
                    pe.reason,
                    comm_rate,
                    &mut next_trade_id,
                );
                credit_cash(
                    cash_delta,
                    day_idx,
                    settle_lag,
                    &mut spendable_cash,
                    &mut unsettled_cash,
                );
                daily_commission += comm;
                daily_traded_notional += notional;
                trades.push(trade);
            }
            // If the symbol has no bar today (temporarily halted, future bars exist), keep the
            // exit pending.
        }

        // 5. Execute scheduled full entries (all-or-nothing, equal-weight entry sizing).
        //    Formula: size_i = spendable_cash / unfilled_slots
        //    Guard against unfilled_slots == 0 or spendable_cash <= 0.
        //    An order for a symbol without a tradable bar today (halt / zero-volume print) cannot
        //    fill: it stays queued, is retried on later bars while no newer book has dropped it,
        //    and expires unfilled `entry_ttl_days` trading days after its signal (0 = drop at
        //    once, the legacy behaviour).
        let mut batch_entries: Vec<PendingEntry> = Vec::new();
        {
            let executable: Vec<String> = pending_entries
                .iter()
                .filter(|(sym, _)| {
                    day_quotes
                        .get(*sym)
                        .map_or(false, |q| q.is_tradable() && !q.is_delist_day)
                })
                .map(|(sym, _)| sym.clone())
                .collect();
            for sym in executable {
                if let Some(e) = pending_entries.remove(&sym) {
                    batch_entries.push(e);
                }
            }
        }
        let expired: Vec<String> = pending_entries
            .iter()
            .filter(|(_, e)| {
                config.entry_ttl_days == 0
                    || day_idx.saturating_sub(e.signal_day_idx) > config.entry_ttl_days
            })
            .map(|(sym, _)| sym.clone())
            .collect();
        for sym in expired {
            pending_entries.remove(&sym);
            n_expired_entries += 1;
        }
        if !batch_entries.is_empty() {
            let unfilled_slots = config.target_positions.saturating_sub(positions.len());
            if let Some(size_i) = slot_budget(spendable_cash, config.target_positions, positions.len()) {
                // Slot priority goes to the highest |score|; one order per symbol is guaranteed
                // by the pending map.
                let mut candidates: Vec<PendingEntry> = batch_entries
                    .into_iter()
                    .filter(|e| !positions.contains_key(&e.symbol))
                    .collect();
                candidates.sort_by(|a, b| {
                    b.score
                        .abs()
                        .total_cmp(&a.score.abs())
                        .then_with(|| a.symbol.cmp(&b.symbol))
                });
                candidates.truncate(unfilled_slots);

                if !candidates.is_empty() {
                    if size_i > 0.0 && size_i.is_finite() {
                        for entry in candidates {
                            let budget = size_i.min(spendable_cash);
                            if budget <= 1e-9 {
                                break;
                            }
                            // Constant adverse slippage: long entries buy above the close,
                            // short entries sell below it. Positions are marked at the true
                            // close, so the slippage cost surfaces as an immediate unrealized loss.
                            let raw_close = day_quotes[&entry.symbol].close;
                            let exec_px = slip_fill(raw_close, slip_rate, entry.side == Side::Long);
                            let (notional, commission, cash_required, collateral) = match entry.side
                            {
                                Side::Long => {
                                    let notional = budget / (1.0 + comm_rate);
                                    let comm = notional * comm_rate;
                                    (notional, comm, notional + comm, 0.0)
                                }
                                Side::Short => {
                                    let notional =
                                        budget / (config.short_initial_margin + comm_rate);
                                    let comm = notional * comm_rate;
                                    let coll = notional * config.short_initial_margin;
                                    (notional, comm, coll + comm, coll)
                                }
                            };
                            let shares = notional / exec_px;
                            if shares <= 0.0 || !shares.is_finite() {
                                continue;
                            }
                            spendable_cash = (spendable_cash - cash_required).max(0.0);
                            daily_commission += commission;
                            daily_traded_notional += notional;
                            // With execution lag the fill normally lands on the bar after the
                            // signal; anything later means the order waited out a halt.
                            if day_idx > entry.signal_day_idx + 1 {
                                n_deferred_entry_fills += 1;
                            }

                            positions.insert(
                                entry.symbol.clone(),
                                OpenPosition {
                                    symbol: entry.symbol.clone(),
                                    side: entry.side,
                                    entry_date: date.clone(),
                                    entry_day_idx: day_idx,
                                    shares,
                                    entry_price: exec_px,
                                    entry_commission: commission,
                                    last_mark_price: raw_close,
                                    collateral,
                                    cum_borrow_cost: 0.0,
                                    borrow_rate_annual: latest_borrow_rate
                                        .get(&entry.symbol)
                                        .copied()
                                        .unwrap_or(config.short_borrow_rate_annual),
                                    stale_bars: 0,
                                },
                            );

                            trades.push(TradeRecord {
                                trade_id: next_trade_id,
                                symbol: entry.symbol,
                                side: entry.side,
                                action: TradeAction::Enter,
                                reason: TradeReason::Signal,
                                signal_date: entry.signal_date,
                                exec_date: date.clone(),
                                shares,
                                price: exec_px,
                                notional,
                                commission,
                                realized_pnl: None,
                                realized_return: None,
                                holding_days: None,
                                borrow_cost: None,
                            });
                            next_trade_id += 1;
                        }
                    }
                }
            }
        }

        // 6. Advance the known per-symbol borrow rates, then mark all open positions to market
        //    at today's close. A position without a tradable bar today keeps its previous mark
        //    and its stale streak grows, so the stale NAV risk is visible in the equity curve.
        for (sym, q) in day_quotes.iter() {
            if let Some(br) = q.borrow_rate_annual {
                latest_borrow_rate.insert(sym.clone(), br);
            }
        }
        for (sym, pos) in positions.iter_mut() {
            if let Some(&br) = latest_borrow_rate.get(sym) {
                pos.borrow_rate_annual = br;
            }
            match day_quotes.get(sym) {
                Some(q) => {
                    pos.last_mark_price = q.close;
                    pos.stale_bars = if q.is_tradable() { 0 } else { pos.stale_bars + 1 };
                }
                None => pos.stale_bars += 1,
            }
        }

        // 7. Isolated maintenance margin check per short position.
        let mut breached_shorts: Vec<String> = Vec::new();
        for (sym, pos) in &positions {
            if let Some(ratio) = pos.isolated_margin_ratio() {
                if ratio < config.maintenance_margin {
                    breached_shorts.push(sym.clone());
                }
            }
        }
        if !breached_shorts.is_empty() {
            if !config.execution_lag {
                // Immediate liquidation at current close when execution_lag == false. A cover
                // cannot fill on a halted bar either: it is queued for the next tradable one
                // (involuntary, so never cancelled by a later book).
                for sym in breached_shorts {
                    let tradable_now = day_quotes
                        .get(&sym)
                        .map_or(false, |q| q.is_tradable());
                    if !tradable_now {
                        pending_exits.entry(sym).or_insert_with(|| PendingExit {
                            signal_date: date.clone(),
                            reason: TradeReason::MarginCall,
                        });
                        continue;
                    }
                    if let Some(pos) = positions.remove(&sym) {
                        // Forced same-bar liquidation also pays adverse slippage on the cover.
                        let px = slip_fill(pos.last_mark_price, slip_rate, pos.side == Side::Short);
                        let (cash_delta, notional, comm, trade) = close_position(
                            pos,
                            px,
                            date,
                            day_idx,
                            date,
                            TradeReason::MarginCall,
                            comm_rate,
                            &mut next_trade_id,
                        );
                        credit_cash(
                            cash_delta,
                            day_idx,
                            settle_lag,
                            &mut spendable_cash,
                            &mut unsettled_cash,
                        );
                        daily_commission += comm;
                        daily_traded_notional += notional;
                        trades.push(trade);
                    }
                }
            } else {
                // With execution_lag == true, queue involuntary cover for next bar's close.
                for sym in breached_shorts {
                    pending_exits.entry(sym).or_insert_with(|| PendingExit {
                        signal_date: date.clone(),
                        reason: TradeReason::MarginCall,
                    });
                }
            }
        }

        // 8. If execution_lag == true, observe today's signals at bar `t` close for `t+1` execution.
        if config.execution_lag {
            if let Some(day_sigs) = signals_by_date.get(date) {
                n_expired_entries += enqueue_signals(
                    date,
                    day_idx,
                    day_sigs,
                    config.signal_mode,
                    &positions,
                    &mut pending_exits,
                    &mut pending_entries,
                );
            }
        }

        // 9. Compute end-of-day portfolio valuation & exposure metrics.
        let pending_settlement_cash: f64 = unsettled_cash.iter().map(|(_, amt)| *amt).sum();
        let mut long_mv = 0.0_f64;
        let mut short_mv = 0.0_f64;
        let mut short_collateral_locked = 0.0_f64;
        let mut positions_equity = 0.0_f64;
        let mut long_positions = 0_usize;
        let mut short_positions = 0_usize;

        for pos in positions.values() {
            positions_equity += pos.equity_value();
            match pos.side {
                Side::Long => {
                    long_mv += pos.market_value();
                    long_positions += 1;
                }
                Side::Short => {
                    short_mv += pos.market_value();
                    short_collateral_locked += pos.collateral;
                    short_positions += 1;
                }
            }
        }

        let equity = spendable_cash + pending_settlement_cash + positions_equity;
        if equity > peak_equity {
            peak_equity = equity;
        }
        let drawdown = if peak_equity > 0.0 {
            equity / peak_equity - 1.0
        } else {
            0.0
        };
        let daily_return = if day_idx == 0 {
            if config.initial_cash > 0.0 {
                equity / config.initial_cash - 1.0
            } else {
                0.0
            }
        } else if prev_equity > 1e-12 {
            equity / prev_equity - 1.0
        } else {
            0.0
        };
        let cum_return = if config.initial_cash > 0.0 {
            equity / config.initial_cash - 1.0
        } else {
            0.0
        };
        let gross_exposure = if equity.abs() > 1e-9 {
            (long_mv + short_mv) / equity
        } else {
            0.0
        };
        let net_exposure = if equity.abs() > 1e-9 {
            (long_mv - short_mv) / equity
        } else {
            0.0
        };

        let bench_close = market_day
            .and_then(|m| m.benchmark_close)
            .filter(|v| v.is_finite() && *v > 0.0);
        let (benchmark_equity, benchmark_return) = match bench_close {
            Some(bc) => {
                let first = *first_bench_close.get_or_insert(bc);
                let bret = prev_bench_close.map(|p| bc / p - 1.0);
                prev_bench_close = Some(bc);
                (Some(config.initial_cash * (bc / first)), bret)
            }
            None => (None, None),
        };

        equity_curve.push(EquityPoint {
            date: date.clone(),
            equity,
            spendable_cash,
            pending_settlement_cash,
            short_collateral_locked,
            long_mv,
            short_mv,
            gross_exposure,
            net_exposure,
            daily_return,
            cum_return,
            drawdown,
            benchmark_equity,
            benchmark_return,
            active_positions: positions.len(),
            long_positions,
            short_positions,
            daily_commission,
            daily_borrow_cost,
            daily_cash_interest,
            daily_traded_notional,
            stale_mark_positions: positions.values().filter(|p| p.stale_bars > 0).count(),
        });

        if config.record_daily_positions {
            for pos in positions.values() {
                daily_positions.push(snapshot_position(pos, date, day_idx, equity));
            }
        }

        prev_equity = equity;
    }

    let final_date = calendar.last().cloned().unwrap_or_default();
    let final_day_idx = calendar.len().saturating_sub(1);
    let final_equity = equity_curve
        .last()
        .map(|p| p.equity)
        .unwrap_or(config.initial_cash);
    let final_positions: Vec<PositionSnapshot> = positions
        .values()
        .map(|pos| snapshot_position(pos, &final_date, final_day_idx, final_equity))
        .collect();

    let (mut metrics, monthly_returns, annual_breakdown, ic_series) = compute_metrics(
        config.initial_cash,
        &equity_curve,
        &daily_rf_rates,
        &trades,
        predictions,
    );
    metrics.deferred_entry_fills = n_deferred_entry_fills;
    metrics.expired_entries = n_expired_entries;

    Ok(BacktestResult {
        metadata,
        config: config.clone(),
        metrics,
        equity_curve,
        trades,
        final_positions,
        daily_positions,
        monthly_returns,
        annual_breakdown,
        ic_series,
    })
}

/// Turn one day's signals into pending exits / entries. The newest instruction always
/// supersedes older queued orders for the same symbol. Returns how many queued entry orders
/// were dropped because the latest instruction no longer wants them.
#[allow(clippy::too_many_arguments)]
fn slot_budget(spendable: f64, capacity: usize, occupied: usize) -> Option<f64> {
    if occupied >= capacity || !spendable.is_finite() || spendable <= 0.0 {
        return None;
    }
    Some(spendable / (capacity - occupied) as f64)
}

fn enqueue_signals(
    signal_date: &str,
    day_idx: usize,
    day_sigs: &[&SignalRow],
    mode: SignalMode,
    positions: &BTreeMap<String, OpenPosition>,
    pending_exits: &mut BTreeMap<String, PendingExit>,
    pending_entries: &mut BTreeMap<String, PendingEntry>,
) -> usize {
    let mut dropped_entries = 0_usize;
    match mode {
        SignalMode::TargetBook => {
            // Build desired target book: symbol -> (Side, score).
            // Explicit `Exit` rows are excluded from desired book.
            let mut desired: AHashMap<&str, (Side, f64)> = AHashMap::new();
            for sig in day_sigs {
                match sig.action {
                    SignalAction::HoldLong => {
                        dropped_entries += pending_entries.remove(&sig.symbol).iter().count();
                        if matches!(positions.get(&sig.symbol), Some(pos) if pos.side == Side::Long) {
                            desired.insert(sig.symbol.as_str(), (Side::Long, sig.score));
                        }
                    }
                    SignalAction::Long => {
                        desired.insert(sig.symbol.as_str(), (Side::Long, sig.score));
                    }
                    SignalAction::Short => {
                        desired.insert(sig.symbol.as_str(), (Side::Short, sig.score));
                    }
                    SignalAction::Exit => {
                        desired.remove(sig.symbol.as_str());
                    }
                }
            }

            // The latest book supersedes every earlier instruction for each open position:
            //  * not in the book (or an explicit Exit)  -> full exit, any queued order is dropped
            //  * in the book on the other side          -> flip
            //  * in the book on the same side           -> keep holding; a voluntary exit left
            //    pending by an earlier book (e.g. unexecuted because of a halt) is cancelled.
            for (sym, pos) in positions {
                match desired.get(sym.as_str()) {
                    None => {
                        dropped_entries += pending_entries.remove(sym).iter().count();
                        pending_exits
                            .entry(sym.clone())
                            .or_insert_with(|| PendingExit {
                                signal_date: signal_date.to_string(),
                                reason: TradeReason::Signal,
                            });
                    }
                    Some(&(target_side, score)) if target_side != pos.side => {
                        pending_exits.insert(
                            sym.clone(),
                            PendingExit {
                                signal_date: signal_date.to_string(),
                                reason: TradeReason::SideFlip,
                            },
                        );
                        pending_entries.insert(
                            sym.clone(),
                            PendingEntry {
                                symbol: sym.clone(),
                                side: target_side,
                                signal_date: signal_date.to_string(),
                                score,
                                signal_day_idx: day_idx,
                            },
                        );
                    }
                    Some(_) => {
                        // Already held on same side: all-or-nothing rule means hold untouched.
                        cancel_voluntary_exit(pending_exits, sym);
                    }
                }
            }

            // Queue new entries for symbols not currently held (one order per symbol, newest
            // instruction wins). Orders for names the latest book no longer wants are dropped.
            let queued_before_drop = pending_entries.len();
            pending_entries.retain(|sym, _| desired.contains_key(sym.as_str()));
            dropped_entries += queued_before_drop - pending_entries.len();
            for (sym, (side, score)) in desired {
                if !positions.contains_key(sym) {
                    pending_entries.insert(
                        sym.to_string(),
                        PendingEntry {
                            symbol: sym.to_string(),
                            side,
                            signal_date: signal_date.to_string(),
                            score,
                            signal_day_idx: day_idx,
                        },
                    );
                }
            }
        }
        SignalMode::Events => {
            for sig in day_sigs {
                match sig.action {
                    SignalAction::Exit => {
                        // An explicit exit also drops any queued entry for the name.
                        dropped_entries += pending_entries.remove(&sig.symbol).iter().count();
                        pending_entries.remove(&sig.symbol);
                        if positions.contains_key(&sig.symbol) {
                            pending_exits
                                .entry(sig.symbol.clone())
                                .or_insert_with(|| PendingExit {
                                    signal_date: signal_date.to_string(),
                                    reason: TradeReason::Signal,
                                });
                        }
                    }
                    SignalAction::HoldLong => unreachable!("validated before enqueue"),
                    SignalAction::Long | SignalAction::Short => {
                        let target_side = if sig.action == SignalAction::Long {
                            Side::Long
                        } else {
                            Side::Short
                        };
                        if let Some(pos) = positions.get(&sig.symbol) {
                            if pos.side != target_side {
                                pending_exits.insert(
                                    sig.symbol.clone(),
                                    PendingExit {
                                        signal_date: signal_date.to_string(),
                                        reason: TradeReason::SideFlip,
                                    },
                                );
                                pending_entries.insert(
                                    sig.symbol.clone(),
                                    PendingEntry {
                                        symbol: sig.symbol.clone(),
                                        side: target_side,
                                        signal_date: signal_date.to_string(),
                                        score: sig.score,
                                        signal_day_idx: day_idx,
                                    },
                                );
                            } else {
                                // Same side already open -> no partial/incremental rebalance, and
                                // the newest instruction keeps the position: cancel a pending
                                // voluntary exit.
                                cancel_voluntary_exit(pending_exits, &sig.symbol);
                            }
                        } else {
                            pending_entries.insert(
                                sig.symbol.clone(),
                                PendingEntry {
                                    symbol: sig.symbol.clone(),
                                    side: target_side,
                                    signal_date: signal_date.to_string(),
                                    score: sig.score,
                                    signal_day_idx: day_idx,
                                },
                            );
                        }
                    }
                }
            }
        }
    }
    dropped_entries
}

/// Adverse constant-slippage fill price relative to the bar close.
/// `buying == true`  -> acquiring shares (long entry / short cover): fill above close.
/// `buying == false` -> disposing shares (long exit / short entry): fill below close.
fn slip_fill(close: f64, slip: f64, buying: bool) -> f64 {
    if !slip.is_finite() || slip <= 0.0 {
        return close;
    }
    if buying {
        close * (1.0 + slip)
    } else {
        close * (1.0 - slip)
    }
}

/// Resolve the terminal exit price for a delisting. Delisting payouts are modeled
/// settlements (fixed haircut or explicit `delist_return` payout), NOT market
/// executions, so constant slippage is intentionally not applied here.
fn resolve_delist_price(
    last_close: f64,
    bar_delist_return: Option<f64>,
    use_bar_delist_return: bool,
    delist_haircut: f64,
) -> f64 {
    if use_bar_delist_return {
        if let Some(dr) = bar_delist_return {
            return (last_close * (1.0 + dr)).max(0.0);
        }
    }
    (last_close * (1.0 - delist_haircut)).max(0.0)
}

fn credit_cash(
    amount: f64,
    day_idx: usize,
    settle_lag: usize,
    spendable_cash: &mut f64,
    unsettled_cash: &mut VecDeque<(usize, f64)>,
) {
    if settle_lag == 0 || amount <= 0.0 {
        // Immediate T+0 credit (and immediate deduction if a short cover produced a deficit).
        *spendable_cash += amount;
    } else {
        unsettled_cash.push_back((day_idx + settle_lag, amount));
    }
}

#[allow(clippy::too_many_arguments)]
fn close_position(
    pos: OpenPosition,
    exit_price: f64,
    exec_date: &str,
    day_idx: usize,
    signal_date: &str,
    reason: TradeReason,
    comm_rate: f64,
    next_trade_id: &mut u64,
) -> (f64, f64, f64, TradeRecord) {
    let notional = pos.shares * exit_price;
    let exit_commission = notional * comm_rate;
    let entry_notional = pos.shares * pos.entry_price;

    let (cash_delta, realized_pnl) = match pos.side {
        Side::Long => {
            let proceeds = notional - exit_commission;
            let pnl = pos.shares * (exit_price - pos.entry_price)
                - pos.entry_commission
                - exit_commission;
            (proceeds, pnl)
        }
        Side::Short => {
            let gross_pnl = pos.shares * (pos.entry_price - exit_price);
            // `pos.collateral` already had daily borrow fees deducted from it.
            let cash_returned = pos.collateral + gross_pnl - exit_commission;
            let net_pnl = gross_pnl - pos.entry_commission - exit_commission - pos.cum_borrow_cost;
            (cash_returned, net_pnl)
        }
    };

    let realized_return = if entry_notional > 1e-12 {
        realized_pnl / entry_notional
    } else {
        0.0
    };
    let holding_days = day_idx.saturating_sub(pos.entry_day_idx) as u32;

    let trade = TradeRecord {
        trade_id: *next_trade_id,
        symbol: pos.symbol,
        side: pos.side,
        action: TradeAction::Exit,
        reason,
        signal_date: signal_date.to_string(),
        exec_date: exec_date.to_string(),
        shares: pos.shares,
        price: exit_price,
        notional,
        commission: exit_commission,
        realized_pnl: Some(realized_pnl),
        realized_return: Some(realized_return),
        holding_days: Some(holding_days),
        borrow_cost: if pos.side == Side::Short {
            Some(pos.cum_borrow_cost)
        } else {
            None
        },
    };
    *next_trade_id += 1;

    (cash_delta, notional, exit_commission, trade)
}

fn snapshot_position(
    pos: &OpenPosition,
    date: &str,
    day_idx: usize,
    portfolio_equity: f64,
) -> PositionSnapshot {
    let mv = pos.market_value();
    let entry_notional = pos.shares * pos.entry_price;
    let unreal_pnl = pos.unrealized_pnl();
    let unreal_ret = if entry_notional > 1e-12 {
        unreal_pnl / entry_notional
    } else {
        0.0
    };
    let weight = if portfolio_equity.abs() > 1e-9 {
        (pos.side.sign() * mv) / portfolio_equity
    } else {
        0.0
    };
    PositionSnapshot {
        date: date.to_string(),
        symbol: pos.symbol.clone(),
        side: pos.side,
        entry_date: pos.entry_date.clone(),
        shares: pos.shares,
        entry_price: pos.entry_price,
        mark_price: pos.last_mark_price,
        market_value: mv,
        unrealized_pnl: unreal_pnl,
        unrealized_return: unreal_ret,
        collateral_locked: pos.collateral,
        margin_ratio: pos.isolated_margin_ratio(),
        weight,
        holding_days: day_idx.saturating_sub(pos.entry_day_idx) as u32,
        stale_mark_days: pos.stale_bars,
        borrow_rate_annual: if pos.side == Side::Short {
            Some(pos.borrow_rate_annual)
        } else {
            None
        },
    }
}
