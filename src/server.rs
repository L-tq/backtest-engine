use crate::db::ResultsDb;
use crate::export::{
    equity_curve_to_csv, export_run_parquet, monthly_to_csv, positions_to_csv, trades_to_csv,
};
use crate::types::{RunSummaryRow, Side, TradeAction, TradeReason};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const INDEX_HTML: &str = include_str!("../assets/index.html");
const STYLES_CSS: &str = include_str!("../assets/styles.css");
const APP_JS: &str = include_str!("../assets/app.js");

#[derive(Debug, Deserialize)]
struct PatchRunPayload {
    name: Option<String>,
    tags: Option<Vec<String>>,
    notes: Option<String>,
}

/// Start the embedded results visualization WebUI + REST API server.
pub fn serve(db_path: PathBuf, host: &str, port: u16) -> Result<(), String> {
    let db = ResultsDb::open(&db_path)?;
    let addr = format!("{host}:{port}");
    let server = Server::http(&addr).map_err(|e| format!("bind HTTP server on {addr}: {e}"))?;
    let state = Arc::new(RwLock::new(db));

    println!("backtest-engine WebUI listening at http://{addr}");
    println!("Results database: {}", db_path.display());

    for mut req in server.incoming_requests() {
        let resp = handle_request(&mut req, &state);
        let _ = req.respond(resp);
    }
    Ok(())
}

fn handle_request(req: &mut Request, db_lock: &Arc<RwLock<ResultsDb>>) -> Response<std::io::Cursor<Vec<u8>>> {
    let full_url = req.url().to_string();
    let (path, query_str) = match full_url.split_once('?') {
        Some((p, q)) => (p, q),
        None => (full_url.as_str(), ""),
    };
    let params = parse_query(query_str);
    let method = req.method().clone();

    // Static embedded WebUI assets
    if method == Method::Get {
        match path {
            "/" | "/index.html" => return static_resp(INDEX_HTML, "text/html; charset=utf-8"),
            "/styles.css" => return static_resp(STYLES_CSS, "text/css; charset=utf-8"),
            "/app.js" => return static_resp(APP_JS, "application/javascript; charset=utf-8"),
            _ => {}
        }
    }

    // REST API routes
    if method == Method::Get && path == "/api/health" {
        let db = db_lock.read().unwrap();
        let count = db.list_runs().map(|r| r.len()).unwrap_or(0);
        return json_resp(
            200,
            &serde_json::json!({
                "status": "ok",
                "version": env!("CARGO_PKG_VERSION"),
                "db_path": db.path().display().to_string(),
                "run_count": count,
            }),
        );
    }

    if method == Method::Get && path == "/api/runs" {
        let db = db_lock.read().unwrap();
        match db.list_runs() {
            Ok(mut runs) => {
                if let Some(q) = params.get("q").map(|s| s.to_ascii_lowercase()) {
                    if !q.is_empty() {
                        runs.retain(|r| {
                            r.metadata.name.to_ascii_lowercase().contains(&q)
                                || r.metadata.strategy.to_ascii_lowercase().contains(&q)
                                || r.metadata.run_id.to_ascii_lowercase().contains(&q)
                                || r.metadata.notes.to_ascii_lowercase().contains(&q)
                                || r.metadata
                                    .tags
                                    .iter()
                                    .any(|t| t.to_ascii_lowercase().contains(&q))
                        });
                    }
                }
                if let Some(tag) = params.get("tag").map(|s| s.to_ascii_lowercase()) {
                    if !tag.is_empty() {
                        runs.retain(|r| {
                            r.metadata
                                .tags
                                .iter()
                                .any(|t| t.eq_ignore_ascii_case(&tag))
                        });
                    }
                }
                if let Some(strat) = params.get("strategy").map(|s| s.to_ascii_lowercase()) {
                    if !strat.is_empty() {
                        runs.retain(|r| r.metadata.strategy.eq_ignore_ascii_case(&strat));
                    }
                }
                return json_resp(200, &runs);
            }
            Err(e) => return error_resp(500, &e),
        }
    }

    if method == Method::Get && path == "/api/compare" {
        let ids_raw = params.get("ids").cloned().unwrap_or_default();
        let ids: Vec<&str> = ids_raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(8)
            .collect();
        let db = db_lock.read().unwrap();
        let mut items = Vec::new();
        for id in ids {
            if let Ok(Some(res)) = db.get_result(id) {
                items.push(serde_json::json!({
                    "summary": RunSummaryRow {
                        metadata: res.metadata,
                        config: res.config,
                        metrics: res.metrics,
                    },
                    "equity_curve": res.equity_curve,
                    "monthly_returns": res.monthly_returns,
                    "annual_breakdown": res.annual_breakdown,
                    "ic_series": res.ic_series,
                }));
            }
        }
        return json_resp(200, &serde_json::json!({ "runs": items }));
    }

    // Dynamic `/api/runs/:id...` routes
    if let Some(rest) = path.strip_prefix("/api/runs/") {
        let segments: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        if segments.is_empty() {
            return error_resp(404, "missing run_id");
        }
        let run_id = url_decode(segments[0]);

        if segments.len() == 1 {
            match method {
                Method::Get => {
                    let db = db_lock.read().unwrap();
                    return match db.get_result(&run_id) {
                        Ok(Some(res)) => json_resp(
                            200,
                            &serde_json::json!({
                                "summary": RunSummaryRow {
                                    metadata: res.metadata,
                                    config: res.config,
                                    metrics: res.metrics,
                                },
                                "equity_curve": res.equity_curve,
                                "monthly_returns": res.monthly_returns,
                                "annual_breakdown": res.annual_breakdown,
                                "final_positions": res.final_positions,
                                "ic_series": res.ic_series,
                                "trade_count": res.trades.len(),
                            }),
                        ),
                        Ok(None) => error_resp(404, &format!("run '{run_id}' not found")),
                        Err(e) => error_resp(500, &e),
                    };
                }
                Method::Patch | Method::Put => {
                    let mut body = String::new();
                    if let Err(e) = req.as_reader().read_to_string(&mut body) {
                        return error_resp(400, &format!("read body: {e}"));
                    }
                    let payload: PatchRunPayload = match serde_json::from_str(&body) {
                        Ok(p) => p,
                        Err(e) => return error_resp(400, &format!("invalid JSON: {e}")),
                    };
                    let db = db_lock.write().unwrap();
                    return match db.update_metadata(
                        &run_id,
                        payload.name,
                        payload.tags,
                        payload.notes,
                    ) {
                        Ok(Some(updated)) => json_resp(200, &updated),
                        Ok(None) => error_resp(404, &format!("run '{run_id}' not found")),
                        Err(e) => error_resp(500, &e),
                    };
                }
                Method::Delete => {
                    let db = db_lock.write().unwrap();
                    return match db.delete_run(&run_id) {
                        Ok(true) => json_resp(
                            200,
                            &serde_json::json!({ "deleted": true, "run_id": run_id }),
                        ),
                        Ok(false) => error_resp(404, &format!("run '{run_id}' not found")),
                        Err(e) => error_resp(500, &e),
                    };
                }
                _ => return error_resp(405, "method not allowed"),
            }
        }

        if segments.len() == 2 && method == Method::Get && segments[1] == "trades" {
            let db = db_lock.read().unwrap();
            let mut trades = match db.get_trades(&run_id) {
                Ok(Some(t)) => t,
                Ok(None) => return error_resp(404, &format!("run '{run_id}' not found")),
                Err(e) => return error_resp(500, &e),
            };
            if let Some(side) = params.get("side").map(|s| s.to_ascii_lowercase()) {
                match side.as_str() {
                    "long" => trades.retain(|t| t.side == Side::Long),
                    "short" => trades.retain(|t| t.side == Side::Short),
                    _ => {}
                }
            }
            if let Some(action) = params.get("action").map(|s| s.to_ascii_lowercase()) {
                match action.as_str() {
                    "enter" => trades.retain(|t| t.action == TradeAction::Enter),
                    "exit" => trades.retain(|t| t.action == TradeAction::Exit),
                    _ => {}
                }
            }
            if let Some(reason) = params.get("reason").map(|s| s.to_ascii_lowercase()) {
                match reason.as_str() {
                    "signal" => trades.retain(|t| t.reason == TradeReason::Signal),
                    "side_flip" => trades.retain(|t| t.reason == TradeReason::SideFlip),
                    "delist" => trades.retain(|t| t.reason == TradeReason::Delist),
                    "margin_call" => trades.retain(|t| t.reason == TradeReason::MarginCall),
                    _ => {}
                }
            }
            if let Some(sym) = params.get("symbol").map(|s| s.to_ascii_uppercase()) {
                if !sym.is_empty() {
                    trades.retain(|t| t.symbol.to_ascii_uppercase().contains(&sym));
                }
            }
            let total = trades.len();
            let offset: usize = params
                .get("offset")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let limit: usize = params
                .get("limit")
                .and_then(|s| s.parse().ok())
                .unwrap_or(500)
                .min(5_000);
            let page: Vec<_> = trades.into_iter().skip(offset).take(limit).collect();
            return json_resp(
                200,
                &serde_json::json!({
                    "total": total,
                    "offset": offset,
                    "limit": limit,
                    "trades": page,
                }),
            );
        }

        if segments.len() == 2 && method == Method::Get && segments[1] == "export.csv" {
            let table_name = params
                .get("table")
                .map(|s| s.as_str())
                .unwrap_or("equity");
            let db = db_lock.read().unwrap();
            let res = match db.get_result(&run_id) {
                Ok(Some(r)) => r,
                Ok(None) => return error_resp(404, &format!("run '{run_id}' not found")),
                Err(e) => return error_resp(500, &e),
            };
            let csv_body = match table_name {
                "equity" => equity_curve_to_csv(&res.equity_curve),
                "trades" => trades_to_csv(&res.trades),
                "positions" => positions_to_csv(&res.final_positions),
                "monthly" => monthly_to_csv(&res.monthly_returns),
                other => return error_resp(400, &format!("unknown export table '{other}'")),
            };
            match csv_body {
                Ok(body) => {
                    let safe_id: String = run_id
                        .chars()
                        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                        .collect();
                    let filename = format!("{safe_id}_{table_name}.csv");
                    let mut resp = Response::from_data(body.into_bytes()).with_status_code(200);
                    resp.add_header(
                        Header::from_bytes("Content-Type", "text/csv; charset=utf-8").unwrap(),
                    );
                    resp.add_header(
                        Header::from_bytes(
                            "Content-Disposition",
                            format!("attachment; filename=\"{filename}\""),
                        )
                        .unwrap(),
                    );
                    return resp;
                }
                Err(e) => return error_resp(500, &e),
            }
        }

        if segments.len() == 2 && method == Method::Post && segments[1] == "export-parquet" {
            let db = db_lock.read().unwrap();
            let res = match db.get_result(&run_id) {
                Ok(Some(r)) => r,
                Ok(None) => return error_resp(404, &format!("run '{run_id}' not found")),
                Err(e) => return error_resp(500, &e),
            };
            let safe_id: String = run_id
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            let base_dir = db
                .path()
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."))
                .join("exports")
                .join(&safe_id);
            return match export_run_parquet(&res, &base_dir) {
                Ok(paths) => json_resp(
                    200,
                    &serde_json::json!({
                        "out_dir": base_dir.display().to_string(),
                        "files": paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                    }),
                ),
                Err(e) => error_resp(500, &e),
            };
        }
    }

    error_resp(404, &format!("route not found: {path}"))
}

fn static_resp(body: &str, content_type: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let mut resp = Response::from_data(body.as_bytes().to_vec()).with_status_code(200);
    resp.add_header(Header::from_bytes("Content-Type", content_type).unwrap());
    resp.add_header(Header::from_bytes("Cache-Control", "no-cache").unwrap());
    resp
}

fn json_resp<T: serde::Serialize>(status: u16, value: &T) -> Response<std::io::Cursor<Vec<u8>>> {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::from_data(bytes).with_status_code(StatusCode(status));
    resp.add_header(Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap());
    resp.add_header(Header::from_bytes("Cache-Control", "no-store").unwrap());
    resp
}

fn error_resp(status: u16, message: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    json_resp(status, &serde_json::json!({ "error": message }))
}

fn parse_query(q: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        map.insert(url_decode(k), url_decode(v));
    }
    map
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    out.push(((h << 4) | l) as u8);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
