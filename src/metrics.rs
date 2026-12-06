use crate::types::{
    AnnualBreakdown, EquityPoint, IcPoint, MonthlyReturn, PredictionRow, SummaryMetrics,
    TradeAction, TradeReason, TradeRecord,
};
use std::collections::BTreeMap;

const TRADING_DAYS_PER_YEAR: f64 = 252.0;

pub fn compute_metrics(
    initial_cash: f64,
    equity_curve: &[EquityPoint],
    daily_rf_rates: &[f64],
    trades: &[TradeRecord],
    predictions: &[PredictionRow],
) -> (
    SummaryMetrics,
    Vec<MonthlyReturn>,
    Vec<AnnualBreakdown>,
    Vec<IcPoint>,
) {
    let n = equity_curve.len();
    let start_date = equity_curve
        .first()
        .map(|p| p.date.clone())
        .unwrap_or_default();
    let end_date = equity_curve
        .last()
        .map(|p| p.date.clone())
        .unwrap_or_default();
    let final_equity = equity_curve
        .last()
        .map(|p| p.equity)
        .unwrap_or(initial_cash);
    let total_return = if initial_cash > 0.0 {
        final_equity / initial_cash - 1.0
    } else {
        0.0
    };

    let years = if n > 1 {
        (n - 1) as f64 / TRADING_DAYS_PER_YEAR
    } else {
        0.0
    };
    let cagr = if years > 0.0 && final_equity > 0.0 && initial_cash > 0.0 {
        (final_equity / initial_cash).powf(1.0 / years) - 1.0
    } else {
        0.0
    };

    // Daily returns starting from index 1 (day 0 return reflects initial commission if any,
    // include index 0 only if it is non-zero; standard practice uses days 1..n for volatility/Sharpe
    // if n > 1, or all returns if day 0 already had P&L).
    let ret_slice: Vec<(f64, f64)> = if n > 1 {
        (1..n)
            .map(|i| {
                let r = equity_curve[i].daily_return;
                let rf = daily_rf_rates.get(i).copied().unwrap_or(0.0);
                (r, rf)
            })
            .collect()
    } else {
        Vec::new()
    };

    let daily_rets: Vec<f64> = ret_slice.iter().map(|(r, _)| *r).collect();
    let excess_rets: Vec<f64> = ret_slice.iter().map(|(r, rf)| r - rf).collect();

    let daily_vol = sample_std(&daily_rets);
    let annualized_vol = daily_vol * TRADING_DAYS_PER_YEAR.sqrt();

    let mean_excess = mean(&excess_rets);
    let excess_vol = sample_std(&excess_rets);
    let sharpe = if excess_vol > 1e-12 {
        (mean_excess / excess_vol) * TRADING_DAYS_PER_YEAR.sqrt()
    } else {
        0.0
    };

    let downside_dev = {
        let neg_sq: f64 = excess_rets
            .iter()
            .map(|&r| if r < 0.0 { r * r } else { 0.0 })
            .sum();
        if !excess_rets.is_empty() {
            (neg_sq / excess_rets.len() as f64).sqrt()
        } else {
            0.0
        }
    };
    let sortino = if downside_dev > 1e-12 {
        (mean_excess / downside_dev) * TRADING_DAYS_PER_YEAR.sqrt()
    } else {
        0.0
    };

    let mut max_dd = 0.0_f64;
    // Longest underwater streak (consecutive days below a prior high), in trading days.
    let mut max_dd_dur = 0_usize;
    let mut cur_dd_dur = 0_usize;
    for pt in equity_curve {
        if pt.drawdown < max_dd {
            max_dd = pt.drawdown;
        }
        if pt.drawdown < -1e-12 {
            cur_dd_dur += 1;
            if cur_dd_dur > max_dd_dur {
                max_dd_dur = cur_dd_dur;
            }
        } else {
            cur_dd_dur = 0;
        }
    }
    let calmar = if max_dd.abs() > 1e-12 {
        cagr / max_dd.abs()
    } else {
        0.0
    };

    let avg_equity = if n > 0 {
        equity_curve.iter().map(|p| p.equity).sum::<f64>() / n as f64
    } else {
        initial_cash
    };
    let total_traded_notional: f64 = equity_curve.iter().map(|p| p.daily_traded_notional).sum();
    let annualized_turnover = if avg_equity > 1e-9 && n > 0 {
        (total_traded_notional / (2.0 * avg_equity)) * (TRADING_DAYS_PER_YEAR / n as f64)
    } else {
        0.0
    };

    let total_commission: f64 = equity_curve.iter().map(|p| p.daily_commission).sum();
    let total_borrow_cost: f64 = equity_curve.iter().map(|p| p.daily_borrow_cost).sum();
    let total_cash_interest: f64 = equity_curve.iter().map(|p| p.daily_cash_interest).sum();

    let exit_trades: Vec<&TradeRecord> = trades
        .iter()
        .filter(|t| t.action == TradeAction::Exit)
        .collect();
    let closed_trades = exit_trades.len();
    let wins = exit_trades
        .iter()
        .filter(|t| t.realized_pnl.unwrap_or(0.0) > 0.0)
        .count();
    let win_rate = if closed_trades > 0 {
        wins as f64 / closed_trades as f64
    } else {
        0.0
    };
    let gross_profit: f64 = exit_trades
        .iter()
        .filter_map(|t| t.realized_pnl)
        .filter(|&p| p > 0.0)
        .sum();
    let gross_loss: f64 = exit_trades
        .iter()
        .filter_map(|t| t.realized_pnl)
        .filter(|&p| p < 0.0)
        .map(|p| -p)
        .sum();
    let profit_factor = if gross_loss > 1e-12 {
        Some(gross_profit / gross_loss)
    } else if gross_profit > 0.0 {
        None
    } else {
        Some(0.0)
    };
    let avg_trade_return = if closed_trades > 0 {
        exit_trades
            .iter()
            .filter_map(|t| t.realized_return)
            .sum::<f64>()
            / closed_trades as f64
    } else {
        0.0
    };
    let avg_holding_days = if closed_trades > 0 {
        exit_trades
            .iter()
            .filter_map(|t| t.holding_days)
            .map(|d| d as f64)
            .sum::<f64>()
            / closed_trades as f64
    } else {
        0.0
    };

    let delisting_events = exit_trades
        .iter()
        .filter(|t| t.reason == TradeReason::Delist)
        .count();
    let margin_calls = exit_trades
        .iter()
        .filter(|t| t.reason == TradeReason::MarginCall)
        .count();

    let inv_n = if n > 0 { 1.0 / n as f64 } else { 0.0 };
    let avg_active_positions = equity_curve
        .iter()
        .map(|p| p.active_positions as f64)
        .sum::<f64>()
        * inv_n;
    let avg_long_positions = equity_curve
        .iter()
        .map(|p| p.long_positions as f64)
        .sum::<f64>()
        * inv_n;
    let avg_short_positions = equity_curve
        .iter()
        .map(|p| p.short_positions as f64)
        .sum::<f64>()
        * inv_n;
    let avg_gross_exposure = equity_curve.iter().map(|p| p.gross_exposure).sum::<f64>() * inv_n;
    let avg_net_exposure = equity_curve.iter().map(|p| p.net_exposure).sum::<f64>() * inv_n;

    // Benchmark analytics (if present on at least 2 days)
    let bench_pairs: Vec<(f64, f64, f64)> = equity_curve
        .iter()
        .enumerate()
        .skip(1)
        .filter_map(|(i, p)| {
            p.benchmark_return.map(|br| {
                let rf = daily_rf_rates.get(i).copied().unwrap_or(0.0);
                (p.daily_return, br, rf)
            })
        })
        .collect();

    let (
        benchmark_total_return,
        benchmark_cagr,
        benchmark_sharpe,
        benchmark_max_drawdown,
        excess_return,
        information_ratio,
        beta,
        alpha_annual,
    ) = if bench_pairs.len() >= 2 {
        let first_b = equity_curve.iter().find_map(|p| p.benchmark_equity);
        let last_b = equity_curve.iter().rev().find_map(|p| p.benchmark_equity);
        let b_tot = match (first_b, last_b) {
            (Some(fb), Some(lb)) if fb > 0.0 => Some(lb / fb - 1.0),
            _ => None,
        };
        let b_cagr = match (first_b, last_b) {
            (Some(fb), Some(lb)) if fb > 0.0 && lb > 0.0 && years > 0.0 => {
                Some((lb / fb).powf(1.0 / years) - 1.0)
            }
            _ => None,
        };
        let b_excess: Vec<f64> = bench_pairs.iter().map(|(_, br, rf)| br - rf).collect();
        let b_vol = sample_std(&b_excess);
        let b_sharpe = if b_vol > 1e-12 {
            Some((mean(&b_excess) / b_vol) * TRADING_DAYS_PER_YEAR.sqrt())
        } else {
            Some(0.0)
        };

        let mut b_peak = 0.0_f64;
        let mut b_mdd = 0.0_f64;
        for pt in equity_curve {
            if let Some(be) = pt.benchmark_equity {
                if be > b_peak {
                    b_peak = be;
                }
                if b_peak > 0.0 {
                    let dd = be / b_peak - 1.0;
                    if dd < b_mdd {
                        b_mdd = dd;
                    }
                }
            }
        }

        let active_rets: Vec<f64> = bench_pairs.iter().map(|(pr, br, _)| pr - br).collect();
        let te = sample_std(&active_rets);
        let ir = if te > 1e-12 {
            Some((mean(&active_rets) / te) * TRADING_DAYS_PER_YEAR.sqrt())
        } else {
            Some(0.0)
        };

        let p_ex: Vec<f64> = bench_pairs.iter().map(|(pr, _, rf)| pr - rf).collect();
        let b_mean = mean(&b_excess);
        let p_mean = mean(&p_ex);
        let mut cov = 0.0;
        let mut var_b = 0.0;
        for (pe, be) in p_ex.iter().zip(b_excess.iter()) {
            cov += (pe - p_mean) * (be - b_mean);
            var_b += (be - b_mean) * (be - b_mean);
        }
        let (beta_v, alpha_v) = if var_b > 1e-18 {
            let b = cov / var_b;
            let a = (p_mean - b * b_mean) * TRADING_DAYS_PER_YEAR;
            (Some(b), Some(a))
        } else {
            (None, None)
        };

        let ex_tot = b_tot.map(|bt| total_return - bt);
        (
            b_tot,
            b_cagr,
            b_sharpe,
            Some(b_mdd),
            ex_tot,
            ir,
            beta_v,
            alpha_v,
        )
    } else {
        (None, None, None, None, None, None, None, None)
    };

    let monthly_returns = compute_monthly_returns(equity_curve);
    let annual_breakdown = compute_annual_breakdown(equity_curve, daily_rf_rates, trades);
    let ic_series = compute_ic_series(predictions);

    let (mean_rank_ic, ic_ir, mean_quintile_spread) = if !ic_series.is_empty() {
        let ics: Vec<f64> = ic_series.iter().map(|p| p.rank_ic).collect();
        let spreads: Vec<f64> = ic_series.iter().map(|p| p.top_minus_bottom).collect();
        let m_ic = mean(&ics);
        let s_ic = sample_std(&ics);
        let ir = if s_ic > 1e-12 {
            Some(m_ic / s_ic)
        } else {
            Some(0.0)
        };
        (Some(m_ic), ir, Some(mean(&spreads)))
    } else {
        (None, None, None)
    };

    let summary = SummaryMetrics {
        start_date,
        end_date,
        trading_days: n,
        initial_cash,
        final_equity,
        total_return,
        cagr,
        annualized_vol,
        sharpe,
        sortino,
        calmar,
        max_drawdown: max_dd,
        max_drawdown_duration_days: max_dd_dur,
        annualized_turnover,
        total_commission,
        total_borrow_cost,
        total_cash_interest,
        total_fills: trades.len(),
        closed_trades,
        win_rate,
        profit_factor,
        avg_trade_return,
        avg_holding_days,
        avg_active_positions,
        avg_long_positions,
        avg_short_positions,
        avg_gross_exposure,
        avg_net_exposure,
        delisting_events,
        margin_calls,
        benchmark_total_return,
        benchmark_cagr,
        benchmark_sharpe,
        benchmark_max_drawdown,
        excess_return,
        information_ratio,
        beta,
        alpha_annual,
        mean_rank_ic,
        ic_ir,
        mean_quintile_spread,
        // Filled in by the engine from its order state (not derivable from the trade blotter).
        deferred_entry_fills: 0,
        expired_entries: 0,
    };

    (summary, monthly_returns, annual_breakdown, ic_series)
}

fn parse_ym(date: &str) -> Option<(i32, u32)> {
    let mut parts = date.split('-');
    let y: i32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    Some((y, m))
}

fn compute_monthly_returns(equity_curve: &[EquityPoint]) -> Vec<MonthlyReturn> {
    let mut by_month: BTreeMap<(i32, u32), (f64, Option<f64>)> = BTreeMap::new();
    for pt in equity_curve {
        if let Some(ym) = parse_ym(&pt.date) {
            let entry = by_month.entry(ym).or_insert((1.0, None));
            entry.0 *= 1.0 + pt.daily_return;
            if let Some(br) = pt.benchmark_return {
                entry.1 = Some(entry.1.unwrap_or(1.0) * (1.0 + br));
            }
        }
    }
    by_month
        .into_iter()
        .map(|((year, month), (g, bg))| MonthlyReturn {
            year,
            month,
            return_pct: g - 1.0,
            benchmark_return_pct: bg.map(|v| v - 1.0),
        })
        .collect()
}

fn compute_annual_breakdown(
    equity_curve: &[EquityPoint],
    daily_rf_rates: &[f64],
    trades: &[TradeRecord],
) -> Vec<AnnualBreakdown> {
    let mut by_year: BTreeMap<i32, Vec<(usize, &EquityPoint)>> = BTreeMap::new();
    for (idx, pt) in equity_curve.iter().enumerate() {
        if let Some((y, _)) = parse_ym(&pt.date) {
            by_year.entry(y).or_default().push((idx, pt));
        }
    }
    let mut trades_by_year: BTreeMap<i32, usize> = BTreeMap::new();
    for t in trades {
        if let Some((y, _)) = parse_ym(&t.exec_date) {
            *trades_by_year.entry(y).or_insert(0) += 1;
        }
    }

    let mut out = Vec::with_capacity(by_year.len());
    for (year, pts) in by_year {
        let n = pts.len();
        let mut growth = 1.0_f64;
        let mut peak = 1.0_f64;
        let mut max_dd = 0.0_f64;
        let mut bench_growth: Option<f64> = None;
        let mut rets = Vec::with_capacity(n);
        let mut ex_rets = Vec::with_capacity(n);
        let mut sum_gross = 0.0;
        let mut sum_net = 0.0;
        for (idx, pt) in &pts {
            growth *= 1.0 + pt.daily_return;
            if growth > peak {
                peak = growth;
            }
            let dd = growth / peak - 1.0;
            if dd < max_dd {
                max_dd = dd;
            }
            if let Some(br) = pt.benchmark_return {
                bench_growth = Some(bench_growth.unwrap_or(1.0) * (1.0 + br));
            }
            rets.push(pt.daily_return);
            let rf = daily_rf_rates.get(*idx).copied().unwrap_or(0.0);
            ex_rets.push(pt.daily_return - rf);
            sum_gross += pt.gross_exposure;
            sum_net += pt.net_exposure;
        }
        let vol = sample_std(&rets) * TRADING_DAYS_PER_YEAR.sqrt();
        let ex_vol = sample_std(&ex_rets);
        let sharpe = if ex_vol > 1e-12 {
            (mean(&ex_rets) / ex_vol) * TRADING_DAYS_PER_YEAR.sqrt()
        } else {
            0.0
        };
        out.push(AnnualBreakdown {
            year,
            trading_days: n,
            total_return: growth - 1.0,
            annualized_vol: vol,
            sharpe,
            max_drawdown: max_dd,
            avg_gross_exposure: if n > 0 { sum_gross / n as f64 } else { 0.0 },
            avg_net_exposure: if n > 0 { sum_net / n as f64 } else { 0.0 },
            trades: trades_by_year.get(&year).copied().unwrap_or(0),
            benchmark_return: bench_growth.map(|g| g - 1.0),
        });
    }
    out
}

fn compute_ic_series(predictions: &[PredictionRow]) -> Vec<IcPoint> {
    if predictions.is_empty() {
        return Vec::new();
    }
    let mut by_date: BTreeMap<&str, Vec<(f64, f64)>> = BTreeMap::new();
    for p in predictions {
        if p.score.is_finite() && p.forward_return.is_finite() {
            by_date
                .entry(p.date.as_str())
                .or_default()
                .push((p.score, p.forward_return));
        }
    }

    let mut out = Vec::with_capacity(by_date.len());
    for (date, mut pairs) in by_date {
        if pairs.len() < 5 {
            continue;
        }
        let xs: Vec<f64> = pairs.iter().map(|(x, _)| *x).collect();
        let ys: Vec<f64> = pairs.iter().map(|(_, y)| *y).collect();
        let ic = spearman_corr(&xs, &ys);

        pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
        let q = (pairs.len() / 5).max(1);
        let bot_mean = pairs[..q].iter().map(|(_, y)| *y).sum::<f64>() / q as f64;
        let top_mean = pairs[pairs.len() - q..].iter().map(|(_, y)| *y).sum::<f64>() / q as f64;

        if ic.is_finite() {
            out.push(IcPoint {
                date: date.to_string(),
                n_assets: pairs.len(),
                rank_ic: ic,
                top_minus_bottom: top_mean - bot_mean,
            });
        }
    }
    out
}

fn rank_average_ties(values: &[f64]) -> Vec<f64> {
    let n = values.len();
    let mut idx: Vec<usize> = (0..n).collect();
    idx.sort_by(|&a, &b| values[a].total_cmp(&values[b]));
    let mut ranks = vec![0.0_f64; n];
    let mut i = 0;
    while i < n {
        let mut j = i + 1;
        while j < n && (values[idx[j]] - values[idx[i]]).abs() == 0.0 {
            j += 1;
        }
        let avg_rank = 0.5 * ((i + 1) + j) as f64;
        for &k in &idx[i..j] {
            ranks[k] = avg_rank;
        }
        i = j;
    }
    ranks
}

fn spearman_corr(xs: &[f64], ys: &[f64]) -> f64 {
    if xs.len() != ys.len() || xs.len() < 2 {
        return f64::NAN;
    }
    let rx = rank_average_ties(xs);
    let ry = rank_average_ties(ys);
    let mx = mean(&rx);
    let my = mean(&ry);
    let mut cov = 0.0;
    let mut vx = 0.0;
    let mut vy = 0.0;
    for (a, b) in rx.iter().zip(ry.iter()) {
        let da = a - mx;
        let db = b - my;
        cov += da * db;
        vx += da * da;
        vy += db * db;
    }
    let denom = (vx * vy).sqrt();
    if denom > 1e-12 {
        cov / denom
    } else {
        0.0
    }
}

fn mean(xs: &[f64]) -> f64 {
    if xs.is_empty() {
        0.0
    } else {
        xs.iter().sum::<f64>() / xs.len() as f64
    }
}

fn sample_std(xs: &[f64]) -> f64 {
    if xs.len() < 2 {
        return 0.0;
    }
    let m = mean(xs);
    let var = xs.iter().map(|x| (x - m) * (x - m)).sum::<f64>() / (xs.len() - 1) as f64;
    var.max(0.0).sqrt()
}
