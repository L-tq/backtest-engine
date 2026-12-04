use crate::config::{BacktestConfig, SignalMode};
use crate::metrics::compute_metrics;
use crate::types::{
    BacktestResult, EquityPoint, MarketDay, PositionSnapshot, PredictionRow, PriceBar, RunMetadata,
    Side, SignalAction, SignalRow, TradeAction, TradeReason, TradeRecord,
};
use ahash::AHashMap;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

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
}

#[derive(Debug, Clone)]
struct BarQuote {
    close: f64,
    is_delist_day: bool,
    delist_return: Option<f64>,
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

    // Index bars by date and track each symbol's final observed date + last delist_return.
    let mut bars_by_date: BTreeMap<String, AHashMap<String, BarQuote>> = BTreeMap::new();
    let mut last_date_by_symbol: AHashMap<String, String> = AHashMap::new();
    let mut last_delist_ret_by_symbol: AHashMap<String, f64> = AHashMap::new();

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
            delist_return: bar.delist_return.filter(|v| v.is_finite()),
        };
        let entry = last_date_by_symbol
            .entry(bar.symbol.clone())
            .or_insert_with(|| bar.date.clone());
        if bar.date >= *entry {
            *entry = bar.date.clone();
            if let Some(dr) = quote.delist_return {
                last_delist_ret_by_symbol.insert(bar.symbol.clone(), dr);
            }
        }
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
    for sig in signals {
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
    let mut pending_entries: Vec<PendingEntry> = Vec::new();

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
            let daily_borrow_rate = config.short_borrow_rate_annual / TRADING_DAYS_PER_YEAR;
            if daily_borrow_rate > 0.0 {
                for pos in positions.values_mut() {
                    if pos.side == Side::Short {
                        let fee = pos.market_value() * daily_borrow_rate;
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
                enqueue_signals(
                    date,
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
        for (sym, pos) in &positions {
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
            } else if let Some(last_dt) = last_date_by_symbol.get(sym) {
                if date > last_dt {
                    let dr = last_delist_ret_by_symbol.get(sym).copied();
                    let exit_px = resolve_delist_price(
                        pos.last_mark_price,
                        dr,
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
            // If symbol is temporarily halted (no bar today, future bars exist), keep exit pending.
        }

        // 5. Execute scheduled full entries (all-or-nothing, equal-weight entry sizing).
        //    Formula: size_i = spendable_cash / unfilled_slots
        //    Guard against unfilled_slots == 0 or spendable_cash <= 0.
        let batch_entries = std::mem::take(&mut pending_entries);
        if !batch_entries.is_empty() {
            let unfilled_slots = config.target_positions.saturating_sub(positions.len());
            if unfilled_slots > 0 && spendable_cash > 0.0 {
                let mut candidates: Vec<PendingEntry> = batch_entries
                    .into_iter()
                    .filter(|e| {
                        !positions.contains_key(&e.symbol)
                            && day_quotes
                                .get(&e.symbol)
                                .map(|q| !q.is_delist_day && q.close > 0.0 && q.close.is_finite())
                                .unwrap_or(false)
                    })
                    .collect();

                // Deduplicate by symbol (keep highest |score|).
                candidates.sort_by(|a, b| {
                    b.score
                        .abs()
                        .total_cmp(&a.score.abs())
                        .then_with(|| a.symbol.cmp(&b.symbol))
                });
                let mut seen = BTreeSet::new();
                candidates.retain(|e| seen.insert(e.symbol.clone()));
                candidates.truncate(unfilled_slots);

                if !candidates.is_empty() {
                    let size_i = spendable_cash / (unfilled_slots as f64);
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

        // 6. Mark all open positions to market at today's close.
        for (sym, pos) in positions.iter_mut() {
            if let Some(q) = day_quotes.get(sym) {
                pos.last_mark_price = q.close;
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
                // Immediate liquidation at current close when execution_lag == false.
                for sym in breached_shorts {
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
                enqueue_signals(
                    date,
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

    let (metrics, monthly_returns, annual_breakdown, ic_series) = compute_metrics(
        config.initial_cash,
        &equity_curve,
        &daily_rf_rates,
        &trades,
        predictions,
    );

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

fn enqueue_signals(
    signal_date: &str,
    day_sigs: &[&SignalRow],
    mode: SignalMode,
    positions: &BTreeMap<String, OpenPosition>,
    pending_exits: &mut BTreeMap<String, PendingExit>,
    pending_entries: &mut Vec<PendingEntry>,
) {
    match mode {
        SignalMode::TargetBook => {
            // Build desired target book: symbol -> (Side, score).
            // Explicit `Exit` rows are excluded from desired book.
            let mut desired: AHashMap<&str, (Side, f64)> = AHashMap::new();
            for sig in day_sigs {
                match sig.action {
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

            // Any open position not in desired book (or flipped side) gets a full exit.
            for (sym, pos) in positions {
                match desired.get(sym.as_str()) {
                    None => {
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
                        pending_entries.push(PendingEntry {
                            symbol: sym.clone(),
                            side: target_side,
                            signal_date: signal_date.to_string(),
                            score,
                        });
                    }
                    Some(_) => {
                        // Already held on same side: all-or-nothing rule means hold untouched.
                    }
                }
            }

            // Queue new entries for symbols not currently held.
            for (sym, (side, score)) in desired {
                if !positions.contains_key(sym) {
                    pending_entries.push(PendingEntry {
                        symbol: sym.to_string(),
                        side,
                        signal_date: signal_date.to_string(),
                        score,
                    });
                }
            }
        }
        SignalMode::Events => {
            for sig in day_sigs {
                match sig.action {
                    SignalAction::Exit => {
                        if positions.contains_key(&sig.symbol) {
                            pending_exits
                                .entry(sig.symbol.clone())
                                .or_insert_with(|| PendingExit {
                                    signal_date: signal_date.to_string(),
                                    reason: TradeReason::Signal,
                                });
                        }
                    }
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
                                pending_entries.push(PendingEntry {
                                    symbol: sig.symbol.clone(),
                                    side: target_side,
                                    signal_date: signal_date.to_string(),
                                    score: sig.score,
                                });
                            }
                            // Same side already open -> no partial/incremental rebalance.
                        } else {
                            pending_entries.push(PendingEntry {
                                symbol: sig.symbol.clone(),
                                side: target_side,
                                signal_date: signal_date.to_string(),
                                score: sig.score,
                            });
                        }
                    }
                }
            }
        }
    }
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
    }
}
