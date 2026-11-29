use crate::types::{
    AnnualBreakdown, BacktestResult, EquityPoint, IcPoint, MonthlyReturn, PositionSnapshot,
    RunSummaryRow, TradeRecord,
};
use chrono::DateTime;
use redb::{Database, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const RUNS_SUMMARY: TableDefinition<&str, &[u8]> = TableDefinition::new("runs_summary");
const RUNS_EQUITY: TableDefinition<&str, &[u8]> = TableDefinition::new("runs_equity");
const RUNS_TRADES: TableDefinition<&str, &[u8]> = TableDefinition::new("runs_trades");
const RUNS_POSITIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("runs_positions");
const RUNS_ANALYTICS: TableDefinition<&str, &[u8]> = TableDefinition::new("runs_analytics");

static RUN_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredPositions {
    final_positions: Vec<PositionSnapshot>,
    daily_positions: Vec<PositionSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredAnalytics {
    monthly_returns: Vec<MonthlyReturn>,
    annual_breakdown: Vec<AnnualBreakdown>,
    ic_series: Vec<IcPoint>,
}

/// Generate a monotonic UTC-sortable unique run ID.
pub fn generate_run_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() as i64;
    let millis = now.subsec_millis();
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = DateTime::from_timestamp(secs, 0)
        .map(|dt| dt.format("%Y%m%dT%H%M%SZ").to_string())
        .unwrap_or_else(|| format!("{secs}"));
    format!("run-{ts}-{millis:03}-{seq:04}")
}

/// Current UTC timestamp in RFC3339-like ISO format (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn now_utc_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    DateTime::from_timestamp(secs, 0)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}

/// Embedded ACID results database backed by `redb`.
pub struct ResultsDb {
    path: PathBuf,
    db: Database,
}

impl ResultsDb {
    /// Open or create a single-file `redb` results database.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("create DB directory {:?}: {e}", parent))?;
            }
        }
        let db = Database::create(&path).map_err(|e| format!("open redb {:?}: {e}", path))?;
        // Ensure all tables exist immediately on open.
        let write_txn = db
            .begin_write()
            .map_err(|e| format!("begin init write txn: {e}"))?;
        {
            let _ = write_txn
                .open_table(RUNS_SUMMARY)
                .map_err(|e| format!("init runs_summary: {e}"))?;
            let _ = write_txn
                .open_table(RUNS_EQUITY)
                .map_err(|e| format!("init runs_equity: {e}"))?;
            let _ = write_txn
                .open_table(RUNS_TRADES)
                .map_err(|e| format!("init runs_trades: {e}"))?;
            let _ = write_txn
                .open_table(RUNS_POSITIONS)
                .map_err(|e| format!("init runs_positions: {e}"))?;
            let _ = write_txn
                .open_table(RUNS_ANALYTICS)
                .map_err(|e| format!("init runs_analytics: {e}"))?;
        }
        write_txn
            .commit()
            .map_err(|e| format!("commit init txn: {e}"))?;
        Ok(Self { path, db })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Atomically persist a full backtest result.
    pub fn save_result(&self, result: &BacktestResult) -> Result<(), String> {
        let run_id = result.metadata.run_id.as_str();
        let summary = RunSummaryRow {
            metadata: result.metadata.clone(),
            config: result.config.clone(),
            metrics: result.metrics.clone(),
        };
        let summary_bytes =
            serde_json::to_vec(&summary).map_err(|e| format!("serialize summary: {e}"))?;
        let equity_bytes = serde_json::to_vec(&result.equity_curve)
            .map_err(|e| format!("serialize equity: {e}"))?;
        let trades_bytes =
            serde_json::to_vec(&result.trades).map_err(|e| format!("serialize trades: {e}"))?;
        let positions_bytes = serde_json::to_vec(&StoredPositions {
            final_positions: result.final_positions.clone(),
            daily_positions: result.daily_positions.clone(),
        })
        .map_err(|e| format!("serialize positions: {e}"))?;
        let analytics_bytes = serde_json::to_vec(&StoredAnalytics {
            monthly_returns: result.monthly_returns.clone(),
            annual_breakdown: result.annual_breakdown.clone(),
            ic_series: result.ic_series.clone(),
        })
        .map_err(|e| format!("serialize analytics: {e}"))?;

        let write_txn = self
            .db
            .begin_write()
            .map_err(|e| format!("begin save txn: {e}"))?;
        {
            write_txn
                .open_table(RUNS_SUMMARY)
                .map_err(|e| format!("open runs_summary: {e}"))?
                .insert(run_id, summary_bytes.as_slice())
                .map_err(|e| format!("insert summary: {e}"))?;
            write_txn
                .open_table(RUNS_EQUITY)
                .map_err(|e| format!("open runs_equity: {e}"))?
                .insert(run_id, equity_bytes.as_slice())
                .map_err(|e| format!("insert equity: {e}"))?;
            write_txn
                .open_table(RUNS_TRADES)
                .map_err(|e| format!("open runs_trades: {e}"))?
                .insert(run_id, trades_bytes.as_slice())
                .map_err(|e| format!("insert trades: {e}"))?;
            write_txn
                .open_table(RUNS_POSITIONS)
                .map_err(|e| format!("open runs_positions: {e}"))?
                .insert(run_id, positions_bytes.as_slice())
                .map_err(|e| format!("insert positions: {e}"))?;
            write_txn
                .open_table(RUNS_ANALYTICS)
                .map_err(|e| format!("open runs_analytics: {e}"))?
                .insert(run_id, analytics_bytes.as_slice())
                .map_err(|e| format!("insert analytics: {e}"))?;
        }
        write_txn
            .commit()
            .map_err(|e| format!("commit save txn: {e}"))?;
        Ok(())
    }

    /// List all run summaries sorted newest-first.
    pub fn list_runs(&self) -> Result<Vec<RunSummaryRow>, String> {
        let read_txn = self
            .db
            .begin_read()
            .map_err(|e| format!("begin read txn: {e}"))?;
        let table = read_txn
            .open_table(RUNS_SUMMARY)
            .map_err(|e| format!("open runs_summary: {e}"))?;
        let mut rows = Vec::new();
        for item in table.iter().map_err(|e| format!("iter runs_summary: {e}"))? {
            let (_k, v) = item.map_err(|e| format!("read summary row: {e}"))?;
            let row: RunSummaryRow = serde_json::from_slice(v.value())
                .map_err(|e| format!("decode summary row: {e}"))?;
            rows.push(row);
        }
        rows.sort_by(|a, b| {
            b.metadata
                .created_at
                .cmp(&a.metadata.created_at)
                .then_with(|| b.metadata.run_id.cmp(&a.metadata.run_id))
        });
        Ok(rows)
    }

    /// Fetch a single run's summary metadata, config, and KPI metrics.
    pub fn get_summary(&self, run_id: &str) -> Result<Option<RunSummaryRow>, String> {
        let read_txn = self
            .db
            .begin_read()
            .map_err(|e| format!("begin read txn: {e}"))?;
        let table = read_txn
            .open_table(RUNS_SUMMARY)
            .map_err(|e| format!("open runs_summary: {e}"))?;
        match table.get(run_id).map_err(|e| format!("get summary: {e}"))? {
            Some(v) => {
                let row: RunSummaryRow = serde_json::from_slice(v.value())
                    .map_err(|e| format!("decode summary: {e}"))?;
                Ok(Some(row))
            }
            None => Ok(None),
        }
    }

    /// Load a complete `BacktestResult` by `run_id`.
    pub fn get_result(&self, run_id: &str) -> Result<Option<BacktestResult>, String> {
        let read_txn = self
            .db
            .begin_read()
            .map_err(|e| format!("begin read txn: {e}"))?;
        let summary_tbl = read_txn
            .open_table(RUNS_SUMMARY)
            .map_err(|e| format!("open runs_summary: {e}"))?;
        let Some(summary_val) = summary_tbl
            .get(run_id)
            .map_err(|e| format!("get summary: {e}"))?
        else {
            return Ok(None);
        };
        let summary: RunSummaryRow = serde_json::from_slice(summary_val.value())
            .map_err(|e| format!("decode summary: {e}"))?;

        let equity_curve: Vec<EquityPoint> = read_txn
            .open_table(RUNS_EQUITY)
            .map_err(|e| format!("open runs_equity: {e}"))?
            .get(run_id)
            .map_err(|e| format!("get equity: {e}"))?
            .map(|v| serde_json::from_slice(v.value()))
            .transpose()
            .map_err(|e| format!("decode equity: {e}"))?
            .unwrap_or_default();

        let trades: Vec<TradeRecord> = read_txn
            .open_table(RUNS_TRADES)
            .map_err(|e| format!("open runs_trades: {e}"))?
            .get(run_id)
            .map_err(|e| format!("get trades: {e}"))?
            .map(|v| serde_json::from_slice(v.value()))
            .transpose()
            .map_err(|e| format!("decode trades: {e}"))?
            .unwrap_or_default();

        let stored_pos: StoredPositions = read_txn
            .open_table(RUNS_POSITIONS)
            .map_err(|e| format!("open runs_positions: {e}"))?
            .get(run_id)
            .map_err(|e| format!("get positions: {e}"))?
            .map(|v| serde_json::from_slice(v.value()))
            .transpose()
            .map_err(|e| format!("decode positions: {e}"))?
            .unwrap_or(StoredPositions {
                final_positions: Vec::new(),
                daily_positions: Vec::new(),
            });

        let analytics: StoredAnalytics = read_txn
            .open_table(RUNS_ANALYTICS)
            .map_err(|e| format!("open runs_analytics: {e}"))?
            .get(run_id)
            .map_err(|e| format!("get analytics: {e}"))?
            .map(|v| serde_json::from_slice(v.value()))
            .transpose()
            .map_err(|e| format!("decode analytics: {e}"))?
            .unwrap_or(StoredAnalytics {
                monthly_returns: Vec::new(),
                annual_breakdown: Vec::new(),
                ic_series: Vec::new(),
            });

        Ok(Some(BacktestResult {
            metadata: summary.metadata,
            config: summary.config,
            metrics: summary.metrics,
            equity_curve,
            trades,
            final_positions: stored_pos.final_positions,
            daily_positions: stored_pos.daily_positions,
            monthly_returns: analytics.monthly_returns,
            annual_breakdown: analytics.annual_breakdown,
            ic_series: analytics.ic_series,
        }))
    }

    /// Load only trades for a run (fast path for trade blotter API).
    pub fn get_trades(&self, run_id: &str) -> Result<Option<Vec<TradeRecord>>, String> {
        let read_txn = self
            .db
            .begin_read()
            .map_err(|e| format!("begin read txn: {e}"))?;
        let table = read_txn
            .open_table(RUNS_TRADES)
            .map_err(|e| format!("open runs_trades: {e}"))?;
        match table.get(run_id).map_err(|e| format!("get trades: {e}"))? {
            Some(v) => {
                let rows: Vec<TradeRecord> = serde_json::from_slice(v.value())
                    .map_err(|e| format!("decode trades: {e}"))?;
                Ok(Some(rows))
            }
            None => Ok(None),
        }
    }

    /// Atomically update mutable metadata (`name`, `tags`, `notes`) for an existing run.
    pub fn update_metadata(
        &self,
        run_id: &str,
        name: Option<String>,
        tags: Option<Vec<String>>,
        notes: Option<String>,
    ) -> Result<Option<RunSummaryRow>, String> {
        let write_txn = self
            .db
            .begin_write()
            .map_err(|e| format!("begin update txn: {e}"))?;
        let updated = {
            let mut table = write_txn
                .open_table(RUNS_SUMMARY)
                .map_err(|e| format!("open runs_summary: {e}"))?;
            let existing = table
                .get(run_id)
                .map_err(|e| format!("get summary: {e}"))?
                .map(|v| v.value().to_vec());
            let Some(raw) = existing else {
                return Ok(None);
            };
            let mut row: RunSummaryRow =
                serde_json::from_slice(&raw).map_err(|e| format!("decode summary: {e}"))?;
            if let Some(n) = name {
                let trimmed = n.trim();
                if !trimmed.is_empty() {
                    row.metadata.name = trimmed.to_string();
                }
            }
            if let Some(t) = tags {
                row.metadata.tags = t
                    .into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            if let Some(note) = notes {
                row.metadata.notes = note;
            }
            let bytes = serde_json::to_vec(&row).map_err(|e| format!("encode summary: {e}"))?;
            table
                .insert(run_id, bytes.as_slice())
                .map_err(|e| format!("update summary: {e}"))?;
            row
        };
        write_txn
            .commit()
            .map_err(|e| format!("commit update txn: {e}"))?;
        Ok(Some(updated))
    }

    /// Atomically delete a run from all database tables.
    pub fn delete_run(&self, run_id: &str) -> Result<bool, String> {
        let write_txn = self
            .db
            .begin_write()
            .map_err(|e| format!("begin delete txn: {e}"))?;
        let existed = {
            let r1 = write_txn
                .open_table(RUNS_SUMMARY)
                .map_err(|e| format!("open runs_summary: {e}"))?
                .remove(run_id)
                .map_err(|e| format!("delete summary: {e}"))?
                .is_some();
            let _ = write_txn
                .open_table(RUNS_EQUITY)
                .map_err(|e| format!("open runs_equity: {e}"))?
                .remove(run_id)
                .map_err(|e| format!("delete equity: {e}"))?;
            let _ = write_txn
                .open_table(RUNS_TRADES)
                .map_err(|e| format!("open runs_trades: {e}"))?
                .remove(run_id)
                .map_err(|e| format!("delete trades: {e}"))?;
            let _ = write_txn
                .open_table(RUNS_POSITIONS)
                .map_err(|e| format!("open runs_positions: {e}"))?
                .remove(run_id)
                .map_err(|e| format!("delete positions: {e}"))?;
            let _ = write_txn
                .open_table(RUNS_ANALYTICS)
                .map_err(|e| format!("open runs_analytics: {e}"))?
                .remove(run_id)
                .map_err(|e| format!("delete analytics: {e}"))?;
            r1
        };
        write_txn
            .commit()
            .map_err(|e| format!("commit delete txn: {e}"))?;
        Ok(existed)
    }
}
