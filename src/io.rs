use crate::types::{MarketDay, PredictionRow, PriceBar, SignalAction, SignalRow};
use arrow_array::cast::AsArray;
use arrow_array::types::{
    Date32Type, Float32Type, Float64Type, Int32Type, Int64Type, Int8Type,
};
use arrow_array::{Array, ArrayRef, BooleanArray, RecordBatch};
use arrow_schema::DataType;
use chrono::NaiveDate;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use std::fs::File;
use std::path::Path;

fn is_parquet(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("parquet") || e.eq_ignore_ascii_case("pq"))
        .unwrap_or(false)
}

fn parse_action(raw: &str) -> Result<SignalAction, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "hold_long" => Ok(SignalAction::HoldLong),
        "long" | "buy" | "enter_long" | "1" | "+1" | "1.0" => Ok(SignalAction::Long),
        "short" | "sell_short" | "enter_short" | "-1" | "-1.0" => Ok(SignalAction::Short),
        "exit" | "flat" | "close" | "0" | "0.0" => Ok(SignalAction::Exit),
        other => Err(format!(
            "unrecognized signal action/side '{other}' (expected long/short/exit or +1/-1/0)"
        )),
    }
}

fn date32_to_iso(days: i32) -> String {
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
    let d = epoch + chrono::Duration::days(days as i64);
    d.format("%Y-%m-%d").to_string()
}

fn get_string_col(col: &ArrayRef, row: usize) -> Result<Option<String>, String> {
    if col.is_null(row) {
        return Ok(None);
    }
    match col.data_type() {
        DataType::Utf8 => Ok(Some(col.as_string::<i32>().value(row).to_string())),
        DataType::LargeUtf8 => Ok(Some(col.as_string::<i64>().value(row).to_string())),
        DataType::Date32 => Ok(Some(date32_to_iso(
            col.as_primitive::<Date32Type>().value(row),
        ))),
        dt => Err(format!("unsupported string/date column type: {dt:?}")),
    }
}

fn get_f64_col(col: &ArrayRef, row: usize) -> Result<Option<f64>, String> {
    if col.is_null(row) {
        return Ok(None);
    }
    match col.data_type() {
        DataType::Float64 => Ok(Some(col.as_primitive::<Float64Type>().value(row))),
        DataType::Float32 => Ok(Some(col.as_primitive::<Float32Type>().value(row) as f64)),
        DataType::Int64 => Ok(Some(col.as_primitive::<Int64Type>().value(row) as f64)),
        DataType::Int32 => Ok(Some(col.as_primitive::<Int32Type>().value(row) as f64)),
        DataType::Int8 => Ok(Some(col.as_primitive::<Int8Type>().value(row) as f64)),
        dt => Err(format!("unsupported float column type: {dt:?}")),
    }
}

fn get_bool_col(col: &ArrayRef, row: usize) -> Result<Option<bool>, String> {
    if col.is_null(row) {
        return Ok(None);
    }
    match col.data_type() {
        DataType::Boolean => Ok(Some(
            col.as_any()
                .downcast_ref::<BooleanArray>()
                .ok_or_else(|| "failed to cast BooleanArray".to_string())?
                .value(row),
        )),
        DataType::Int8 => Ok(Some(col.as_primitive::<Int8Type>().value(row) != 0)),
        DataType::Int32 => Ok(Some(col.as_primitive::<Int32Type>().value(row) != 0)),
        DataType::Int64 => Ok(Some(col.as_primitive::<Int64Type>().value(row) != 0)),
        dt => Err(format!("unsupported bool column type: {dt:?}")),
    }
}

fn get_action_col(col: &ArrayRef, row: usize) -> Result<Option<SignalAction>, String> {
    if col.is_null(row) {
        return Ok(None);
    }
    match col.data_type() {
        DataType::Utf8 => Ok(Some(parse_action(col.as_string::<i32>().value(row))?)),
        DataType::LargeUtf8 => Ok(Some(parse_action(col.as_string::<i64>().value(row))?)),
        DataType::Int8 => {
            let v = col.as_primitive::<Int8Type>().value(row);
            Ok(Some(if v > 0 {
                SignalAction::Long
            } else if v < 0 {
                SignalAction::Short
            } else {
                SignalAction::Exit
            }))
        }
        DataType::Int32 => {
            let v = col.as_primitive::<Int32Type>().value(row);
            Ok(Some(if v > 0 {
                SignalAction::Long
            } else if v < 0 {
                SignalAction::Short
            } else {
                SignalAction::Exit
            }))
        }
        DataType::Int64 => {
            let v = col.as_primitive::<Int64Type>().value(row);
            Ok(Some(if v > 0 {
                SignalAction::Long
            } else if v < 0 {
                SignalAction::Short
            } else {
                SignalAction::Exit
            }))
        }
        DataType::Float64 => {
            let v = col.as_primitive::<Float64Type>().value(row);
            Ok(Some(if v > 0.0 {
                SignalAction::Long
            } else if v < 0.0 {
                SignalAction::Short
            } else {
                SignalAction::Exit
            }))
        }
        dt => Err(format!("unsupported signal action column type: {dt:?}")),
    }
}

fn find_col<'a>(batch: &'a RecordBatch, names: &[&str]) -> Option<&'a ArrayRef> {
    let schema = batch.schema();
    for name in names {
        if let Ok(idx) = schema.index_of(name) {
            return Some(batch.column(idx));
        }
    }
    None
}

pub fn load_bars(path: &Path) -> Result<Vec<PriceBar>, String> {
    if is_parquet(path) {
        load_bars_parquet(path)
    } else {
        load_bars_csv(path)
    }
}

fn load_bars_parquet(path: &Path) -> Result<Vec<PriceBar>, String> {
    let file = File::open(path).map_err(|e| format!("open bars {:?}: {e}", path))?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|e| format!("read parquet bars {:?}: {e}", path))?;
    let reader = builder
        .with_batch_size(65_536)
        .build()
        .map_err(|e| format!("build bars reader: {e}"))?;

    let mut out = Vec::new();
    for batch_res in reader {
        let batch = batch_res.map_err(|e| format!("read bars batch: {e}"))?;
        let date_col =
            find_col(&batch, &["date"]).ok_or_else(|| "bars parquet missing 'date'".to_string())?;
        let sym_col = find_col(&batch, &["symbol", "ticker"])
            .ok_or_else(|| "bars parquet missing 'symbol'".to_string())?;
        let close_col = find_col(&batch, &["close", "closeadj"])
            .ok_or_else(|| "bars parquet missing 'close'".to_string())?;
        let delist_col = find_col(&batch, &["is_delist_day", "delisted"]);
        let dret_col = find_col(&batch, &["delist_return"]);
        let vol_col = find_col(&batch, &["volume"]);
        let borrow_col = find_col(&batch, &["borrow_rate_annual", "borrow_rate"]);

        for r in 0..batch.num_rows() {
            let Some(date) = get_string_col(date_col, r)? else {
                continue;
            };
            let Some(symbol) = get_string_col(sym_col, r)? else {
                continue;
            };
            let Some(close) = get_f64_col(close_col, r)? else {
                continue;
            };
            let is_delist_day = match delist_col {
                Some(c) => get_bool_col(c, r)?.unwrap_or(false),
                None => false,
            };
            let delist_return = match dret_col {
                Some(c) => get_f64_col(c, r)?,
                None => None,
            };
            let volume = match vol_col {
                Some(c) => get_f64_col(c, r)?,
                None => None,
            };
            let borrow_rate_annual = match borrow_col {
                Some(c) => get_f64_col(c, r)?,
                None => None,
            };
            out.push(PriceBar {
                date,
                symbol,
                close,
                is_delist_day,
                delist_return,
                volume,
                borrow_rate_annual,
            });
        }
    }
    Ok(out)
}

fn load_bars_csv(path: &Path) -> Result<Vec<PriceBar>, String> {
    let mut rdr = csv::Reader::from_path(path).map_err(|e| format!("open bars CSV {:?}: {e}", path))?;
    let headers = rdr
        .headers()
        .map_err(|e| format!("read bars CSV headers: {e}"))?
        .clone();
    let idx_of = |names: &[&str]| -> Option<usize> {
        headers
            .iter()
            .position(|h| names.iter().any(|n| h.eq_ignore_ascii_case(n)))
    };
    let i_date = idx_of(&["date"]).ok_or_else(|| "bars CSV missing 'date'".to_string())?;
    let i_sym = idx_of(&["symbol", "ticker"]).ok_or_else(|| "bars CSV missing 'symbol'".to_string())?;
    let i_close =
        idx_of(&["close", "closeadj"]).ok_or_else(|| "bars CSV missing 'close'".to_string())?;
    let i_delist = idx_of(&["is_delist_day", "delisted"]);
    let i_dret = idx_of(&["delist_return"]);
    let i_vol = idx_of(&["volume"]);
    let i_borrow = idx_of(&["borrow_rate_annual", "borrow_rate"]);

    let mut out = Vec::new();
    for rec_res in rdr.records() {
        let rec = rec_res.map_err(|e| format!("parse bars CSV row: {e}"))?;
        let date = rec.get(i_date).unwrap_or("").trim().to_string();
        let symbol = rec.get(i_sym).unwrap_or("").trim().to_string();
        let close_str = rec.get(i_close).unwrap_or("").trim();
        if date.is_empty() || symbol.is_empty() || close_str.is_empty() {
            continue;
        }
        let close: f64 = close_str
            .parse()
            .map_err(|e| format!("invalid close '{close_str}': {e}"))?;
        let opt_f64 = |i: Option<usize>| -> Option<f64> {
            i.and_then(|i| rec.get(i))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|s| s.parse::<f64>().ok())
        };
        let is_delist_day = i_delist
            .and_then(|i| rec.get(i))
            .map(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "t" | "yes"))
            .unwrap_or(false);
        let delist_return = opt_f64(i_dret);
        let volume = opt_f64(i_vol);
        let borrow_rate_annual = opt_f64(i_borrow);
        out.push(PriceBar {
            date,
            symbol,
            close,
            is_delist_day,
            delist_return,
            volume,
            borrow_rate_annual,
        });
    }
    Ok(out)
}

pub fn load_signals(path: &Path) -> Result<Vec<SignalRow>, String> {
    if is_parquet(path) {
        load_signals_parquet(path)
    } else {
        load_signals_csv(path)
    }
}

fn load_signals_parquet(path: &Path) -> Result<Vec<SignalRow>, String> {
    let file = File::open(path).map_err(|e| format!("open signals {:?}: {e}", path))?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|e| format!("read parquet signals {:?}: {e}", path))?;
    let reader = builder
        .with_batch_size(65_536)
        .build()
        .map_err(|e| format!("build signals reader: {e}"))?;

    let mut out = Vec::new();
    for batch_res in reader {
        let batch = batch_res.map_err(|e| format!("read signals batch: {e}"))?;
        let date_col = find_col(&batch, &["date"])
            .ok_or_else(|| "signals parquet missing 'date'".to_string())?;
        let sym_col = find_col(&batch, &["symbol", "ticker"])
            .ok_or_else(|| "signals parquet missing 'symbol'".to_string())?;
        let act_col = find_col(&batch, &["action", "side"])
            .ok_or_else(|| "signals parquet missing 'action' or 'side'".to_string())?;
        let score_col = find_col(&batch, &["score", "priority"]);

        for r in 0..batch.num_rows() {
            let Some(date) = get_string_col(date_col, r)? else {
                continue;
            };
            let Some(symbol) = get_string_col(sym_col, r)? else {
                continue;
            };
            let Some(action) = get_action_col(act_col, r)? else {
                continue;
            };
            let score = match score_col {
                Some(c) => get_f64_col(c, r)?.unwrap_or(1.0),
                None => 1.0,
            };
            out.push(SignalRow {
                date,
                symbol,
                action,
                score,
            });
        }
    }
    Ok(out)
}

fn load_signals_csv(path: &Path) -> Result<Vec<SignalRow>, String> {
    let mut rdr =
        csv::Reader::from_path(path).map_err(|e| format!("open signals CSV {:?}: {e}", path))?;
    let headers = rdr
        .headers()
        .map_err(|e| format!("read signals CSV headers: {e}"))?
        .clone();
    let idx_of = |names: &[&str]| -> Option<usize> {
        headers
            .iter()
            .position(|h| names.iter().any(|n| h.eq_ignore_ascii_case(n)))
    };
    let i_date = idx_of(&["date"]).ok_or_else(|| "signals CSV missing 'date'".to_string())?;
    let i_sym =
        idx_of(&["symbol", "ticker"]).ok_or_else(|| "signals CSV missing 'symbol'".to_string())?;
    let i_act = idx_of(&["action", "side"])
        .ok_or_else(|| "signals CSV missing 'action' or 'side'".to_string())?;
    let i_score = idx_of(&["score", "priority"]);

    let mut out = Vec::new();
    for rec_res in rdr.records() {
        let rec = rec_res.map_err(|e| format!("parse signals CSV row: {e}"))?;
        let date = rec.get(i_date).unwrap_or("").trim().to_string();
        let symbol = rec.get(i_sym).unwrap_or("").trim().to_string();
        let act_raw = rec.get(i_act).unwrap_or("").trim();
        if date.is_empty() || symbol.is_empty() || act_raw.is_empty() {
            continue;
        }
        let action = parse_action(act_raw)?;
        let score = i_score
            .and_then(|i| rec.get(i))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(1.0);
        out.push(SignalRow {
            date,
            symbol,
            action,
            score,
        });
    }
    Ok(out)
}

pub fn load_market_days(path: &Path) -> Result<Vec<MarketDay>, String> {
    if is_parquet(path) {
        load_market_parquet(path)
    } else {
        load_market_csv(path)
    }
}

fn load_market_parquet(path: &Path) -> Result<Vec<MarketDay>, String> {
    let file = File::open(path).map_err(|e| format!("open market {:?}: {e}", path))?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|e| format!("read parquet market {:?}: {e}", path))?;
    let reader = builder
        .with_batch_size(65_536)
        .build()
        .map_err(|e| format!("build market reader: {e}"))?;

    let mut out = Vec::new();
    for batch_res in reader {
        let batch = batch_res.map_err(|e| format!("read market batch: {e}"))?;
        let date_col = find_col(&batch, &["date"])
            .ok_or_else(|| "market parquet missing 'date'".to_string())?;
        let bench_col = find_col(&batch, &["benchmark_close", "close"]);
        let rf_col = find_col(&batch, &["rf_annual", "cash_rate_annual"]);
        for r in 0..batch.num_rows() {
            let Some(date) = get_string_col(date_col, r)? else {
                continue;
            };
            let benchmark_close = match bench_col {
                Some(c) => get_f64_col(c, r)?,
                None => None,
            };
            let rf_annual = match rf_col {
                Some(c) => get_f64_col(c, r)?,
                None => None,
            };
            out.push(MarketDay {
                date,
                benchmark_close,
                rf_annual,
            });
        }
    }
    Ok(out)
}

fn load_market_csv(path: &Path) -> Result<Vec<MarketDay>, String> {
    let mut rdr =
        csv::Reader::from_path(path).map_err(|e| format!("open market CSV {:?}: {e}", path))?;
    let headers = rdr
        .headers()
        .map_err(|e| format!("read market CSV headers: {e}"))?
        .clone();
    let idx_of = |names: &[&str]| -> Option<usize> {
        headers
            .iter()
            .position(|h| names.iter().any(|n| h.eq_ignore_ascii_case(n)))
    };
    let i_date = idx_of(&["date"]).ok_or_else(|| "market CSV missing 'date'".to_string())?;
    let i_bench = idx_of(&["benchmark_close", "close"]);
    let i_rf = idx_of(&["rf_annual", "cash_rate_annual"]);

    let mut out = Vec::new();
    for rec_res in rdr.records() {
        let rec = rec_res.map_err(|e| format!("parse market CSV row: {e}"))?;
        let date = rec.get(i_date).unwrap_or("").trim().to_string();
        if date.is_empty() {
            continue;
        }
        let benchmark_close = i_bench
            .and_then(|i| rec.get(i))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<f64>().ok());
        let rf_annual = i_rf
            .and_then(|i| rec.get(i))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<f64>().ok());
        out.push(MarketDay {
            date,
            benchmark_close,
            rf_annual,
        });
    }
    Ok(out)
}

pub fn load_predictions(path: &Path) -> Result<Vec<PredictionRow>, String> {
    if is_parquet(path) {
        load_predictions_parquet(path)
    } else {
        load_predictions_csv(path)
    }
}

fn load_predictions_parquet(path: &Path) -> Result<Vec<PredictionRow>, String> {
    let file = File::open(path).map_err(|e| format!("open predictions {:?}: {e}", path))?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|e| format!("read parquet predictions {:?}: {e}", path))?;
    let reader = builder
        .with_batch_size(65_536)
        .build()
        .map_err(|e| format!("build predictions reader: {e}"))?;

    let mut out = Vec::new();
    for batch_res in reader {
        let batch = batch_res.map_err(|e| format!("read predictions batch: {e}"))?;
        let date_col = find_col(&batch, &["date"])
            .ok_or_else(|| "predictions parquet missing 'date'".to_string())?;
        let sym_col = find_col(&batch, &["symbol", "ticker"])
            .ok_or_else(|| "predictions parquet missing 'symbol'".to_string())?;
        let score_col = find_col(&batch, &["score", "pred"])
            .ok_or_else(|| "predictions parquet missing 'score'".to_string())?;
        let fwd_col = find_col(&batch, &["forward_return", "target", "label"])
            .ok_or_else(|| "predictions parquet missing 'forward_return'".to_string())?;

        for r in 0..batch.num_rows() {
            let Some(date) = get_string_col(date_col, r)? else {
                continue;
            };
            let Some(symbol) = get_string_col(sym_col, r)? else {
                continue;
            };
            let Some(score) = get_f64_col(score_col, r)? else {
                continue;
            };
            let Some(forward_return) = get_f64_col(fwd_col, r)? else {
                continue;
            };
            out.push(PredictionRow {
                date,
                symbol,
                score,
                forward_return,
            });
        }
    }
    Ok(out)
}

fn load_predictions_csv(path: &Path) -> Result<Vec<PredictionRow>, String> {
    let mut rdr =
        csv::Reader::from_path(path).map_err(|e| format!("open predictions CSV {:?}: {e}", path))?;
    let headers = rdr
        .headers()
        .map_err(|e| format!("read predictions CSV headers: {e}"))?
        .clone();
    let idx_of = |names: &[&str]| -> Option<usize> {
        headers
            .iter()
            .position(|h| names.iter().any(|n| h.eq_ignore_ascii_case(n)))
    };
    let i_date = idx_of(&["date"]).ok_or_else(|| "predictions CSV missing 'date'".to_string())?;
    let i_sym = idx_of(&["symbol", "ticker"])
        .ok_or_else(|| "predictions CSV missing 'symbol'".to_string())?;
    let i_score =
        idx_of(&["score", "pred"]).ok_or_else(|| "predictions CSV missing 'score'".to_string())?;
    let i_fwd = idx_of(&["forward_return", "target", "label"])
        .ok_or_else(|| "predictions CSV missing 'forward_return'".to_string())?;

    let mut out = Vec::new();
    for rec_res in rdr.records() {
        let rec = rec_res.map_err(|e| format!("parse predictions CSV row: {e}"))?;
        let date = rec.get(i_date).unwrap_or("").trim().to_string();
        let symbol = rec.get(i_sym).unwrap_or("").trim().to_string();
        let score: f64 = match rec.get(i_score).and_then(|s| s.trim().parse().ok()) {
            Some(v) => v,
            None => continue,
        };
        let forward_return: f64 = match rec.get(i_fwd).and_then(|s| s.trim().parse().ok()) {
            Some(v) => v,
            None => continue,
        };
        out.push(PredictionRow {
            date,
            symbol,
            score,
            forward_return,
        });
    }
    Ok(out)
}
