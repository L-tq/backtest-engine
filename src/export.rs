use crate::types::{
    AnnualBreakdown, BacktestResult, EquityPoint, IcPoint, MonthlyReturn, PositionSnapshot, Side,
    TradeAction, TradeReason, TradeRecord,
};
use arrow_array::{ArrayRef, Float64Array, Int32Array, RecordBatch, StringArray, UInt32Array, UInt64Array};
use arrow_schema::{DataType, Field, Schema};
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::properties::WriterProperties;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn write_batch_parquet(path: &Path, batch: &RecordBatch) -> Result<(), String> {
    let file = File::create(path).map_err(|e| format!("create {:?}: {e}", path))?;
    let props = WriterProperties::builder()
        .set_compression(Compression::SNAPPY)
        .build();
    let mut writer = ArrowWriter::try_new(file, batch.schema(), Some(props))
        .map_err(|e| format!("init parquet writer {:?}: {e}", path))?;
    writer
        .write(batch)
        .map_err(|e| format!("write parquet batch {:?}: {e}", path))?;
    writer
        .close()
        .map_err(|e| format!("close parquet writer {:?}: {e}", path))?;
    Ok(())
}

fn side_str(s: Side) -> &'static str {
    match s {
        Side::Long => "long",
        Side::Short => "short",
    }
}

fn action_str(a: TradeAction) -> &'static str {
    match a {
        TradeAction::Enter => "enter",
        TradeAction::Exit => "exit",
    }
}

fn reason_str(r: TradeReason) -> &'static str {
    match r {
        TradeReason::Signal => "signal",
        TradeReason::SideFlip => "side_flip",
        TradeReason::Delist => "delist",
        TradeReason::MarginCall => "margin_call",
    }
}

/// Export a backtest run to typed Apache Parquet tables + `summary.json`.
pub fn export_run_parquet(result: &BacktestResult, out_dir: &Path) -> Result<Vec<PathBuf>, String> {
    std::fs::create_dir_all(out_dir)
        .map_err(|e| format!("create export dir {:?}: {e}", out_dir))?;
    let mut files = Vec::new();

    // 1. summary.json
    let summary_path = out_dir.join("summary.json");
    let summary_payload = serde_json::json!({
        "metadata": result.metadata,
        "config": result.config,
        "metrics": result.metrics,
    });
    std::fs::write(
        &summary_path,
        serde_json::to_string_pretty(&summary_payload)
            .map_err(|e| format!("encode summary.json: {e}"))?,
    )
    .map_err(|e| format!("write summary.json: {e}"))?;
    files.push(summary_path);

    // 2. equity_curve.parquet
    let eq_path = out_dir.join("equity_curve.parquet");
    let eq_batch = equity_to_batch(&result.equity_curve)?;
    write_batch_parquet(&eq_path, &eq_batch)?;
    files.push(eq_path);

    // 3. trades.parquet
    let tr_path = out_dir.join("trades.parquet");
    let tr_batch = trades_to_batch(&result.trades)?;
    write_batch_parquet(&tr_path, &tr_batch)?;
    files.push(tr_path);

    // 4. final_positions.parquet
    let pos_path = out_dir.join("final_positions.parquet");
    let pos_batch = positions_to_batch(&result.final_positions)?;
    write_batch_parquet(&pos_path, &pos_batch)?;
    files.push(pos_path);

    // 5. monthly_returns.parquet
    let mo_path = out_dir.join("monthly_returns.parquet");
    let mo_batch = monthly_to_batch(&result.monthly_returns)?;
    write_batch_parquet(&mo_path, &mo_batch)?;
    files.push(mo_path);

    // 6. annual_breakdown.parquet
    let yr_path = out_dir.join("annual_breakdown.parquet");
    let yr_batch = annual_to_batch(&result.annual_breakdown)?;
    write_batch_parquet(&yr_path, &yr_batch)?;
    files.push(yr_path);

    // 7. ic_series.parquet (optional)
    if !result.ic_series.is_empty() {
        let ic_path = out_dir.join("ic_series.parquet");
        let ic_batch = ic_to_batch(&result.ic_series)?;
        write_batch_parquet(&ic_path, &ic_batch)?;
        files.push(ic_path);
    }

    Ok(files)
}

/// Export a backtest run to CSV files + `summary.json`.
pub fn export_run_csv(result: &BacktestResult, out_dir: &Path) -> Result<Vec<PathBuf>, String> {
    std::fs::create_dir_all(out_dir)
        .map_err(|e| format!("create export dir {:?}: {e}", out_dir))?;
    let mut files = Vec::new();

    let summary_path = out_dir.join("summary.json");
    let summary_payload = serde_json::json!({
        "metadata": result.metadata,
        "config": result.config,
        "metrics": result.metrics,
    });
    std::fs::write(
        &summary_path,
        serde_json::to_string_pretty(&summary_payload)
            .map_err(|e| format!("encode summary.json: {e}"))?,
    )
    .map_err(|e| format!("write summary.json: {e}"))?;
    files.push(summary_path);

    let eq_path = out_dir.join("equity_curve.csv");
    std::fs::write(&eq_path, equity_curve_to_csv(&result.equity_curve)?)
        .map_err(|e| format!("write equity_curve.csv: {e}"))?;
    files.push(eq_path);

    let tr_path = out_dir.join("trades.csv");
    std::fs::write(&tr_path, trades_to_csv(&result.trades)?)
        .map_err(|e| format!("write trades.csv: {e}"))?;
    files.push(tr_path);

    let pos_path = out_dir.join("final_positions.csv");
    std::fs::write(&pos_path, positions_to_csv(&result.final_positions)?)
        .map_err(|e| format!("write final_positions.csv: {e}"))?;
    files.push(pos_path);

    let mo_path = out_dir.join("monthly_returns.csv");
    std::fs::write(&mo_path, monthly_to_csv(&result.monthly_returns)?)
        .map_err(|e| format!("write monthly_returns.csv: {e}"))?;
    files.push(mo_path);

    Ok(files)
}

pub fn equity_curve_to_csv(rows: &[EquityPoint]) -> Result<String, String> {
    let mut wtr = csv::Writer::from_writer(Vec::new());
    wtr.write_record([
        "date",
        "equity",
        "spendable_cash",
        "pending_settlement_cash",
        "short_collateral_locked",
        "long_mv",
        "short_mv",
        "gross_exposure",
        "net_exposure",
        "daily_return",
        "cum_return",
        "drawdown",
        "benchmark_equity",
        "benchmark_return",
        "active_positions",
        "long_positions",
        "short_positions",
        "daily_commission",
        "daily_borrow_cost",
        "daily_cash_interest",
        "daily_traded_notional",
        "stale_mark_positions",
    ])
    .map_err(|e| format!("csv header: {e}"))?;
    for r in rows {
        wtr.write_record([
            r.date.clone(),
            r.equity.to_string(),
            r.spendable_cash.to_string(),
            r.pending_settlement_cash.to_string(),
            r.short_collateral_locked.to_string(),
            r.long_mv.to_string(),
            r.short_mv.to_string(),
            r.gross_exposure.to_string(),
            r.net_exposure.to_string(),
            r.daily_return.to_string(),
            r.cum_return.to_string(),
            r.drawdown.to_string(),
            r.benchmark_equity.map(|v| v.to_string()).unwrap_or_default(),
            r.benchmark_return.map(|v| v.to_string()).unwrap_or_default(),
            r.active_positions.to_string(),
            r.long_positions.to_string(),
            r.short_positions.to_string(),
            r.daily_commission.to_string(),
            r.daily_borrow_cost.to_string(),
            r.daily_cash_interest.to_string(),
            r.daily_traded_notional.to_string(),
            r.stale_mark_positions.to_string(),
        ])
        .map_err(|e| format!("csv row: {e}"))?;
    }
    let bytes = wtr.into_inner().map_err(|e| format!("csv flush: {e}"))?;
    String::from_utf8(bytes).map_err(|e| format!("csv utf8: {e}"))
}

pub fn trades_to_csv(rows: &[TradeRecord]) -> Result<String, String> {
    let mut wtr = csv::Writer::from_writer(Vec::new());
    wtr.write_record([
        "trade_id",
        "symbol",
        "side",
        "action",
        "reason",
        "signal_date",
        "exec_date",
        "shares",
        "price",
        "notional",
        "commission",
        "realized_pnl",
        "realized_return",
        "holding_days",
        "borrow_cost",
    ])
    .map_err(|e| format!("csv header: {e}"))?;
    for t in rows {
        wtr.write_record([
            t.trade_id.to_string(),
            t.symbol.clone(),
            side_str(t.side).to_string(),
            action_str(t.action).to_string(),
            reason_str(t.reason).to_string(),
            t.signal_date.clone(),
            t.exec_date.clone(),
            t.shares.to_string(),
            t.price.to_string(),
            t.notional.to_string(),
            t.commission.to_string(),
            t.realized_pnl.map(|v| v.to_string()).unwrap_or_default(),
            t.realized_return.map(|v| v.to_string()).unwrap_or_default(),
            t.holding_days.map(|v| v.to_string()).unwrap_or_default(),
            t.borrow_cost.map(|v| v.to_string()).unwrap_or_default(),
        ])
        .map_err(|e| format!("csv row: {e}"))?;
    }
    let bytes = wtr.into_inner().map_err(|e| format!("csv flush: {e}"))?;
    String::from_utf8(bytes).map_err(|e| format!("csv utf8: {e}"))
}

pub fn positions_to_csv(rows: &[PositionSnapshot]) -> Result<String, String> {
    let mut wtr = csv::Writer::from_writer(Vec::new());
    wtr.write_record([
        "date",
        "symbol",
        "side",
        "entry_date",
        "shares",
        "entry_price",
        "mark_price",
        "market_value",
        "unrealized_pnl",
        "unrealized_return",
        "collateral_locked",
        "margin_ratio",
        "weight",
        "holding_days",
        "stale_mark_days",
        "borrow_rate_annual",
    ])
    .map_err(|e| format!("csv header: {e}"))?;
    for p in rows {
        wtr.write_record([
            p.date.clone(),
            p.symbol.clone(),
            side_str(p.side).to_string(),
            p.entry_date.clone(),
            p.shares.to_string(),
            p.entry_price.to_string(),
            p.mark_price.to_string(),
            p.market_value.to_string(),
            p.unrealized_pnl.to_string(),
            p.unrealized_return.to_string(),
            p.collateral_locked.to_string(),
            p.margin_ratio.map(|v| v.to_string()).unwrap_or_default(),
            p.weight.to_string(),
            p.holding_days.to_string(),
            p.stale_mark_days.to_string(),
            p.borrow_rate_annual.map(|v| v.to_string()).unwrap_or_default(),
        ])
        .map_err(|e| format!("csv row: {e}"))?;
    }
    let bytes = wtr.into_inner().map_err(|e| format!("csv flush: {e}"))?;
    String::from_utf8(bytes).map_err(|e| format!("csv utf8: {e}"))
}

pub fn monthly_to_csv(rows: &[MonthlyReturn]) -> Result<String, String> {
    let mut wtr = csv::Writer::from_writer(Vec::new());
    wtr.write_record(["year", "month", "return_pct", "benchmark_return_pct"])
        .map_err(|e| format!("csv header: {e}"))?;
    for m in rows {
        wtr.write_record([
            m.year.to_string(),
            m.month.to_string(),
            m.return_pct.to_string(),
            m.benchmark_return_pct
                .map(|v| v.to_string())
                .unwrap_or_default(),
        ])
        .map_err(|e| format!("csv row: {e}"))?;
    }
    let bytes = wtr.into_inner().map_err(|e| format!("csv flush: {e}"))?;
    String::from_utf8(bytes).map_err(|e| format!("csv utf8: {e}"))
}

fn equity_to_batch(rows: &[EquityPoint]) -> Result<RecordBatch, String> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("date", DataType::Utf8, false),
        Field::new("equity", DataType::Float64, false),
        Field::new("spendable_cash", DataType::Float64, false),
        Field::new("pending_settlement_cash", DataType::Float64, false),
        Field::new("short_collateral_locked", DataType::Float64, false),
        Field::new("long_mv", DataType::Float64, false),
        Field::new("short_mv", DataType::Float64, false),
        Field::new("gross_exposure", DataType::Float64, false),
        Field::new("net_exposure", DataType::Float64, false),
        Field::new("daily_return", DataType::Float64, false),
        Field::new("cum_return", DataType::Float64, false),
        Field::new("drawdown", DataType::Float64, false),
        Field::new("benchmark_equity", DataType::Float64, true),
        Field::new("benchmark_return", DataType::Float64, true),
        Field::new("active_positions", DataType::UInt32, false),
        Field::new("long_positions", DataType::UInt32, false),
        Field::new("short_positions", DataType::UInt32, false),
        Field::new("daily_commission", DataType::Float64, false),
        Field::new("daily_borrow_cost", DataType::Float64, false),
        Field::new("daily_cash_interest", DataType::Float64, false),
        Field::new("daily_traded_notional", DataType::Float64, false),
        Field::new("stale_mark_positions", DataType::UInt32, false),
    ]));
    let cols: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.date.as_str()))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.equity))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.spendable_cash))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.pending_settlement_cash))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.short_collateral_locked))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.long_mv))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.short_mv))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.gross_exposure))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.net_exposure))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.daily_return))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.cum_return))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.drawdown))),
        Arc::new(Float64Array::from_iter(rows.iter().map(|r| r.benchmark_equity))),
        Arc::new(Float64Array::from_iter(rows.iter().map(|r| r.benchmark_return))),
        Arc::new(UInt32Array::from_iter_values(rows.iter().map(|r| r.active_positions as u32))),
        Arc::new(UInt32Array::from_iter_values(rows.iter().map(|r| r.long_positions as u32))),
        Arc::new(UInt32Array::from_iter_values(rows.iter().map(|r| r.short_positions as u32))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.daily_commission))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.daily_borrow_cost))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.daily_cash_interest))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.daily_traded_notional))),
        Arc::new(UInt32Array::from_iter_values(rows.iter().map(|r| r.stale_mark_positions as u32))),
    ];
    RecordBatch::try_new(schema, cols).map_err(|e| format!("equity RecordBatch: {e}"))
}

fn trades_to_batch(rows: &[TradeRecord]) -> Result<RecordBatch, String> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("trade_id", DataType::UInt64, false),
        Field::new("symbol", DataType::Utf8, false),
        Field::new("side", DataType::Utf8, false),
        Field::new("action", DataType::Utf8, false),
        Field::new("reason", DataType::Utf8, false),
        Field::new("signal_date", DataType::Utf8, false),
        Field::new("exec_date", DataType::Utf8, false),
        Field::new("shares", DataType::Float64, false),
        Field::new("price", DataType::Float64, false),
        Field::new("notional", DataType::Float64, false),
        Field::new("commission", DataType::Float64, false),
        Field::new("realized_pnl", DataType::Float64, true),
        Field::new("realized_return", DataType::Float64, true),
        Field::new("holding_days", DataType::UInt32, true),
        Field::new("borrow_cost", DataType::Float64, true),
    ]));
    let cols: Vec<ArrayRef> = vec![
        Arc::new(UInt64Array::from_iter_values(rows.iter().map(|t| t.trade_id))),
        Arc::new(StringArray::from_iter_values(rows.iter().map(|t| t.symbol.as_str()))),
        Arc::new(StringArray::from_iter_values(rows.iter().map(|t| side_str(t.side)))),
        Arc::new(StringArray::from_iter_values(rows.iter().map(|t| action_str(t.action)))),
        Arc::new(StringArray::from_iter_values(rows.iter().map(|t| reason_str(t.reason)))),
        Arc::new(StringArray::from_iter_values(rows.iter().map(|t| t.signal_date.as_str()))),
        Arc::new(StringArray::from_iter_values(rows.iter().map(|t| t.exec_date.as_str()))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|t| t.shares))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|t| t.price))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|t| t.notional))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|t| t.commission))),
        Arc::new(Float64Array::from_iter(rows.iter().map(|t| t.realized_pnl))),
        Arc::new(Float64Array::from_iter(rows.iter().map(|t| t.realized_return))),
        Arc::new(UInt32Array::from_iter(rows.iter().map(|t| t.holding_days))),
        Arc::new(Float64Array::from_iter(rows.iter().map(|t| t.borrow_cost))),
    ];
    RecordBatch::try_new(schema, cols).map_err(|e| format!("trades RecordBatch: {e}"))
}

fn positions_to_batch(rows: &[PositionSnapshot]) -> Result<RecordBatch, String> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("date", DataType::Utf8, false),
        Field::new("symbol", DataType::Utf8, false),
        Field::new("side", DataType::Utf8, false),
        Field::new("entry_date", DataType::Utf8, false),
        Field::new("shares", DataType::Float64, false),
        Field::new("entry_price", DataType::Float64, false),
        Field::new("mark_price", DataType::Float64, false),
        Field::new("market_value", DataType::Float64, false),
        Field::new("unrealized_pnl", DataType::Float64, false),
        Field::new("unrealized_return", DataType::Float64, false),
        Field::new("collateral_locked", DataType::Float64, false),
        Field::new("margin_ratio", DataType::Float64, true),
        Field::new("weight", DataType::Float64, false),
        Field::new("holding_days", DataType::UInt32, false),
        Field::new("stale_mark_days", DataType::UInt32, false),
        Field::new("borrow_rate_annual", DataType::Float64, true),
    ]));
    let cols: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from_iter_values(rows.iter().map(|p| p.date.as_str()))),
        Arc::new(StringArray::from_iter_values(rows.iter().map(|p| p.symbol.as_str()))),
        Arc::new(StringArray::from_iter_values(rows.iter().map(|p| side_str(p.side)))),
        Arc::new(StringArray::from_iter_values(rows.iter().map(|p| p.entry_date.as_str()))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|p| p.shares))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|p| p.entry_price))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|p| p.mark_price))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|p| p.market_value))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|p| p.unrealized_pnl))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|p| p.unrealized_return))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|p| p.collateral_locked))),
        Arc::new(Float64Array::from_iter(rows.iter().map(|p| p.margin_ratio))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|p| p.weight))),
        Arc::new(UInt32Array::from_iter_values(rows.iter().map(|p| p.holding_days))),
        Arc::new(UInt32Array::from_iter_values(rows.iter().map(|p| p.stale_mark_days))),
        Arc::new(Float64Array::from_iter(rows.iter().map(|p| p.borrow_rate_annual))),
    ];
    RecordBatch::try_new(schema, cols).map_err(|e| format!("positions RecordBatch: {e}"))
}

fn monthly_to_batch(rows: &[MonthlyReturn]) -> Result<RecordBatch, String> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("year", DataType::Int32, false),
        Field::new("month", DataType::UInt32, false),
        Field::new("return_pct", DataType::Float64, false),
        Field::new("benchmark_return_pct", DataType::Float64, true),
    ]));
    let cols: Vec<ArrayRef> = vec![
        Arc::new(Int32Array::from_iter_values(rows.iter().map(|m| m.year))),
        Arc::new(UInt32Array::from_iter_values(rows.iter().map(|m| m.month))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|m| m.return_pct))),
        Arc::new(Float64Array::from_iter(rows.iter().map(|m| m.benchmark_return_pct))),
    ];
    RecordBatch::try_new(schema, cols).map_err(|e| format!("monthly RecordBatch: {e}"))
}

fn annual_to_batch(rows: &[AnnualBreakdown]) -> Result<RecordBatch, String> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("year", DataType::Int32, false),
        Field::new("trading_days", DataType::UInt32, false),
        Field::new("total_return", DataType::Float64, false),
        Field::new("annualized_vol", DataType::Float64, false),
        Field::new("sharpe", DataType::Float64, false),
        Field::new("max_drawdown", DataType::Float64, false),
        Field::new("avg_gross_exposure", DataType::Float64, false),
        Field::new("avg_net_exposure", DataType::Float64, false),
        Field::new("trades", DataType::UInt32, false),
        Field::new("benchmark_return", DataType::Float64, true),
    ]));
    let cols: Vec<ArrayRef> = vec![
        Arc::new(Int32Array::from_iter_values(rows.iter().map(|a| a.year))),
        Arc::new(UInt32Array::from_iter_values(rows.iter().map(|a| a.trading_days as u32))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|a| a.total_return))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|a| a.annualized_vol))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|a| a.sharpe))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|a| a.max_drawdown))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|a| a.avg_gross_exposure))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|a| a.avg_net_exposure))),
        Arc::new(UInt32Array::from_iter_values(rows.iter().map(|a| a.trades as u32))),
        Arc::new(Float64Array::from_iter(rows.iter().map(|a| a.benchmark_return))),
    ];
    RecordBatch::try_new(schema, cols).map_err(|e| format!("annual RecordBatch: {e}"))
}

fn ic_to_batch(rows: &[IcPoint]) -> Result<RecordBatch, String> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("date", DataType::Utf8, false),
        Field::new("n_assets", DataType::UInt32, false),
        Field::new("rank_ic", DataType::Float64, false),
        Field::new("top_minus_bottom", DataType::Float64, false),
    ]));
    let cols: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from_iter_values(rows.iter().map(|p| p.date.as_str()))),
        Arc::new(UInt32Array::from_iter_values(rows.iter().map(|p| p.n_assets as u32))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|p| p.rank_ic))),
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|p| p.top_minus_bottom))),
    ];
    RecordBatch::try_new(schema, cols).map_err(|e| format!("ic RecordBatch: {e}"))
}
