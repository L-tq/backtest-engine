(() => {
  "use strict";

  const SERIES_COLORS = [
    "#1557b0",
    "#0d6e52",
    "#b36a00",
    "#7c3a8c",
    "#b4232c",
    "#475569",
    "#0e7490",
    "#a16207",
  ];
  const SERIES_COLORS_DARK = [
    "#63a6ff",
    "#3ad1a2",
    "#ebb247",
    "#d08ce6",
    "#f2747c",
    "#97a6b8",
    "#4fd1e8",
    "#f5ca64",
  ];

  const state = {
    runs: [],
    activeRunId: null,
    activeDetail: null,
    selectedCompareIds: new Set(),
    compareData: null,
    activeTabId: "tab-overview",
    theme: localStorage.getItem("bt_theme") || "system",
  };

  const collator = new Intl.Collator(undefined, { numeric: true, sensitivity: "base" });
  const darkMedia = window.matchMedia("(prefers-color-scheme: dark)");

  // Formatting helpers
  const fmtPct = (v, digits = 2) => {
    if (v == null || !Number.isFinite(v)) return "—";
    const sign = v > 0 ? "+" : "";
    return `${sign}${(v * 100).toFixed(digits)}%`;
  };
  const fmtUnsignedPct = (v, digits = 2) =>
    v == null || !Number.isFinite(v) ? "—" : `${(v * 100).toFixed(digits)}%`;
  const fmtNum = (v, digits = 2) =>
    v == null || !Number.isFinite(v) ? "—" : Number(v).toFixed(digits);
  const fmtInt = (v) =>
    v == null || !Number.isFinite(v) ? "—" : Math.round(v).toLocaleString();
  const fmtUsd = (v) => {
    if (v == null || !Number.isFinite(v)) return "—";
    const abs = Math.abs(v);
    const sign = v < 0 ? "-" : "";
    if (abs >= 1e6) return `${sign}$${(abs / 1e6).toFixed(2)}M`;
    if (abs >= 1e3) return `${sign}$${(abs / 1e3).toFixed(1)}k`;
    return `${sign}$${abs.toFixed(2)}`;
  };
  const fmtSignedUsd = (v) => {
    if (v == null || !Number.isFinite(v)) return "—";
    return `${v > 0 ? "+" : ""}${fmtUsd(v)}`;
  };

  function isDarkActive() {
    if (state.theme === "dark") return true;
    if (state.theme === "light") return false;
    return darkMedia.matches;
  }

  function seriesPalette() {
    return isDarkActive() ? SERIES_COLORS_DARK : SERIES_COLORS;
  }

  function applyTheme(mode) {
    state.theme = mode;
    localStorage.setItem("bt_theme", mode);
    const root = document.documentElement;
    if (mode === "system") {
      root.removeAttribute("data-theme");
    } else {
      root.setAttribute("data-theme", mode);
    }
    const sel = document.getElementById("theme-select");
    if (sel) sel.value = mode;
    if (state.activeDetail) renderAllCharts();
    if (state.compareData) renderCompareView();
  }

  darkMedia.addEventListener("change", () => {
    if (state.theme === "system") {
      if (state.activeDetail) renderAllCharts();
      if (state.compareData) renderCompareView();
    }
  });

  function showToast(msg) {
    const region = document.getElementById("toast-region");
    const el = document.createElement("div");
    el.className = "toast";
    el.textContent = msg;
    region.appendChild(el);
    setTimeout(() => el.remove(), 3500);
  }

  function announce(msg) {
    const status = document.getElementById("live-status");
    if (status) status.textContent = msg;
  }

  async function apiJson(url, opts = {}) {
    const res = await fetch(url, opts);
    const data = await res.json().catch(() => ({}));
    if (!res.ok) {
      throw new Error(data.error || `HTTP ${res.status}`);
    }
    return data;
  }

  // Tabs (modern-web-guidance `tabs` pattern + keyboard fallback)
  function initTabs() {
    const tablist = document.querySelector(".tablist");
    const tabs = [...tablist.querySelectorAll("button")];
    const panels = [...document.querySelectorAll('.tab-panels > [role="tabpanel"]')];

    function activateTab(tab, focusTab = false) {
      state.activeTabId = tab.id;
      for (const t of tabs) {
        const selected = t === tab;
        t.setAttribute("aria-selected", selected ? "true" : "false");
        t.toggleAttribute("focusgroupstart", selected);
        if (!Object.hasOwn(HTMLElement.prototype, "focusGroup")) {
          t.tabIndex = selected ? 0 : -1;
        }
      }
      for (const p of panels) {
        const active = p.getAttribute("aria-labelledby") === tab.id;
        if (active) {
          p.removeAttribute("hidden");
          p.tabIndex = 0;
        } else {
          p.setAttribute("hidden", "until-found");
          p.removeAttribute("tabindex");
        }
      }
      if (focusTab) tab.focus();
      tab.scrollIntoView({ block: "nearest", inline: "nearest" });
      if (tab.id === "tab-compare") {
        loadCompare();
      } else if (tab.id === "tab-overview" && state.activeDetail) {
        renderOverviewSubcharts();
      }
    }

    for (const tab of tabs) {
      tab.addEventListener("click", () => activateTab(tab));
    }

    // Fallback keyboard navigation if native focusgroup is unsupported
    if (!Object.hasOwn(HTMLElement.prototype, "focusGroup")) {
      tabs.forEach((t, idx) => {
        t.tabIndex = idx === 0 ? 0 : -1;
      });
      tablist.addEventListener("keydown", (e) => {
        const cur = tabs.indexOf(document.activeElement);
        if (cur === -1) return;
        let next = cur;
        if (e.key === "ArrowRight") next = (cur + 1) % tabs.length;
        else if (e.key === "ArrowLeft") next = (cur - 1 + tabs.length) % tabs.length;
        else if (e.key === "Home") next = 0;
        else if (e.key === "End") next = tabs.length - 1;
        else return;
        e.preventDefault();
        activateTab(tabs[next], true);
      });
    }

    // Sync tab selection if browser find-in-page reveals a hidden="until-found" panel
    for (const p of panels) {
      p.addEventListener("beforematch", () => {
        const tab = document.getElementById(p.getAttribute("aria-labelledby"));
        if (tab) activateTab(tab, false);
      });
    }

    window._activateTabById = (id) => {
      const tab = document.getElementById(id);
      if (tab) activateTab(tab, false);
    };
  }

  // Sortable tables (modern-web-guidance `sortable-table`)
  function initSortableTables() {
    for (const table of document.querySelectorAll("table.sortable")) {
      const sortBy = (button) => {
        const th = button.closest("th");
        if (!th || !table.tBodies[0]) return;
        const tbody = table.tBodies[0];
        const dir = th.getAttribute("aria-sort") === "ascending" ? "descending" : "ascending";
        for (const h of table.tHead.rows[0].cells) h.removeAttribute("aria-sort");
        th.setAttribute("aria-sort", dir);

        const idx = th.cellIndex;
        const type = th.dataset.type || "text";
        const factor = dir === "ascending" ? 1 : -1;
        const rows = [...tbody.rows];
        const keyed = rows.map((row) => {
          const cell = row.cells[idx];
          const raw = cell?.dataset.value ?? cell?.textContent.trim() ?? "";
          return {
            row,
            val: type === "number" ? Number(raw) : raw,
          };
        });
        keyed.sort((a, b) => {
          if (type === "number") {
            const an = Number.isFinite(a.val) ? a.val : -Infinity;
            const bn = Number.isFinite(b.val) ? b.val : -Infinity;
            return factor * (an - bn);
          }
          return factor * collator.compare(a.val, b.val);
        });
        const move = (container, node) => {
          if (typeof container.moveBefore === "function") {
            container.moveBefore(node, null);
          } else {
            container.appendChild(node);
          }
        };
        for (const item of keyed) move(tbody, item.row);
        announce(`Sorted by ${button.textContent.trim()}, ${dir}, ${rows.length} rows`);
      };

      table.addEventListener("command", (e) => {
        if (e.command === "--sort" && e.source) sortBy(e.source);
      });
      if (!("commandForElement" in HTMLButtonElement.prototype)) {
        for (const btn of table.tHead.querySelectorAll('button[command="--sort"]')) {
          btn.addEventListener("click", () => sortBy(btn));
        }
      }
    }
  }

  // Native <dialog> fallback for invoker commands & closedby="any"
  function initDialogs() {
    if (!("commandForElement" in HTMLButtonElement.prototype)) {
      for (const btn of document.querySelectorAll('button[command="show-modal"]')) {
        btn.addEventListener("click", () => {
          const dlg = document.getElementById(btn.getAttribute("commandfor"));
          if (dlg && !dlg.open) dlg.showModal();
        });
      }
    }

    if (!("closedBy" in HTMLDialogElement.prototype)) {
      const outside = (e, dlg) => {
        const r = dlg.getBoundingClientRect();
        return e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom;
      };
      for (const dlg of document.querySelectorAll('dialog[closedby="any"]')) {
        let pressedOutside = false;
        dlg.addEventListener("pointerdown", (e) => {
          pressedOutside = outside(e, dlg);
        });
        dlg.addEventListener("pointerup", (e) => {
          if (pressedOutside && outside(e, dlg)) dlg.close();
        });
      }
    }

    // Edit metadata dialog
    const editBtn = document.getElementById("edit-meta-btn");
    const editDlg = document.getElementById("edit-dialog");
    editBtn.addEventListener("click", () => {
      if (!state.activeDetail) return;
      const meta = state.activeDetail.summary.metadata;
      document.getElementById("edit-name-input").value = meta.name || "";
      document.getElementById("edit-tags-input").value = (meta.tags || []).join(", ");
      document.getElementById("edit-notes-input").value = meta.notes || "";
    });
    editDlg.addEventListener("close", async () => {
      const val = editDlg.returnValue;
      editDlg.returnValue = "";
      if (val !== "save" || !state.activeRunId) return;
      const name = document.getElementById("edit-name-input").value.trim();
      const tags = document
        .getElementById("edit-tags-input")
        .value.split(",")
        .map((s) => s.trim())
        .filter(Boolean);
      const notes = document.getElementById("edit-notes-input").value;
      try {
        const updated = await apiJson(`/api/runs/${encodeURIComponent(state.activeRunId)}`, {
          method: "PATCH",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ name, tags, notes }),
        });
        state.activeDetail.summary = updated;
        await loadRuns(false);
        renderRunHeader();
        renderConfigTab();
        showToast("Saved metadata changes.");
      } catch (err) {
        showToast(`Failed to save metadata: ${err.message}`);
      }
    });

    // Export dialog
    const exportBtn = document.getElementById("export-btn");
    const parquetBtn = document.getElementById("run-parquet-export-btn");
    exportBtn.addEventListener("click", () => {
      if (!state.activeRunId) return;
      const id = encodeURIComponent(state.activeRunId);
      document.getElementById("dl-equity-csv").href = `/api/runs/${id}/export.csv?table=equity`;
      document.getElementById("dl-trades-csv").href = `/api/runs/${id}/export.csv?table=trades`;
      document.getElementById("dl-positions-csv").href = `/api/runs/${id}/export.csv?table=positions`;
      document.getElementById("dl-monthly-csv").href = `/api/runs/${id}/export.csv?table=monthly`;
      document.getElementById("export-status").textContent = "";
    });
    parquetBtn.addEventListener("click", async () => {
      if (!state.activeRunId) return;
      const status = document.getElementById("export-status");
      status.textContent = "Writing Apache Parquet files…";
      try {
        const res = await apiJson(`/api/runs/${encodeURIComponent(state.activeRunId)}/export-parquet`, {
          method: "POST",
        });
        status.textContent = `Exported ${res.files.length} files to ${res.out_dir}`;
        showToast("Exported Parquet bundle.");
      } catch (err) {
        status.textContent = `Export failed: ${err.message}`;
      }
    });

    // Delete confirmation dialog
    const delDlg = document.getElementById("delete-dialog");
    document.getElementById("delete-run-btn").addEventListener("click", () => {
      if (!state.activeDetail) return;
      document.getElementById("delete-dialog-desc").textContent =
        `Permanently remove "${state.activeDetail.summary.metadata.name}" (${state.activeRunId}) from the results database?`;
    });
    delDlg.addEventListener("close", async () => {
      const val = delDlg.returnValue;
      delDlg.returnValue = "";
      if (val !== "delete" || !state.activeRunId) return;
      const deletingId = state.activeRunId;
      try {
        await apiJson(`/api/runs/${encodeURIComponent(deletingId)}`, { method: "DELETE" });
        state.selectedCompareIds.delete(deletingId);
        state.activeRunId = null;
        state.activeDetail = null;
        showToast("Deleted run.");
        await loadRuns(true);
      } catch (err) {
        showToast(`Delete failed: ${err.message}`);
      }
    });
  }

  // Data loading
  async function loadHealth() {
    try {
      const h = await apiJson("/api/health");
      document.getElementById("db-meta").textContent = `${h.db_path} (${h.run_count} runs)`;
    } catch {
      document.getElementById("db-meta").textContent = "Database unreachable";
    }
  }

  async function loadRuns(autoSelect = true) {
    const q = document.getElementById("run-search").value.trim();
    const strategy = document.getElementById("strategy-filter").value;
    const qs = new URLSearchParams();
    if (q) qs.set("q", q);
    if (strategy) qs.set("strategy", strategy);

    const runs = await apiJson(`/api/runs?${qs.toString()}`);
    state.runs = runs;

    // Populate strategy filter options when unfiltered
    if (!q && !strategy) {
      const sel = document.getElementById("strategy-filter");
      const current = sel.value;
      const strategies = [...new Set(runs.map((r) => r.metadata.strategy))].sort();
      sel.innerHTML = '<option value="">All strategies</option>';
      for (const s of strategies) {
        const opt = document.createElement("option");
        opt.value = s;
        opt.textContent = s;
        sel.appendChild(opt);
      }
      sel.value = current;
    }

    document.getElementById("run-count").textContent = String(runs.length);
    renderRunList();
    updateCompareBar();
    loadHealth();

    if (runs.length === 0) {
      document.getElementById("empty-state").hidden = false;
      document.getElementById("run-workspace").hidden = true;
      return;
    }

    document.getElementById("empty-state").hidden = true;
    document.getElementById("run-workspace").hidden = false;

    if (autoSelect && (!state.activeRunId || !runs.some((r) => r.metadata.run_id === state.activeRunId))) {
      await selectRun(runs[0].metadata.run_id);
    }
  }

  function renderRunList() {
    const ul = document.getElementById("run-list");
    ul.innerHTML = "";
    for (const run of state.runs) {
      const li = document.createElement("li");
      li.className = "run-item" + (run.metadata.run_id === state.activeRunId ? " active" : "");

      const cb = document.createElement("input");
      cb.type = "checkbox";
      cb.checked = state.selectedCompareIds.has(run.metadata.run_id);
      cb.setAttribute("aria-label", `Select ${run.metadata.name} for comparison`);
      cb.addEventListener("change", () => {
        if (cb.checked) state.selectedCompareIds.add(run.metadata.run_id);
        else state.selectedCompareIds.delete(run.metadata.run_id);
        updateCompareBar();
        if (state.activeTabId === "tab-compare") loadCompare();
      });

      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "run-select-btn";
      btn.addEventListener("click", () => selectRun(run.metadata.run_id));

      const top = document.createElement("div");
      top.className = "run-item-top";
      const nameSpan = document.createElement("span");
      nameSpan.className = "run-item-name";
      nameSpan.textContent = run.metadata.name;
      const retSpan = document.createElement("span");
      retSpan.className = "run-item-ret " + (run.metrics.total_return >= 0 ? "val-pos" : "val-neg");
      retSpan.textContent = fmtPct(run.metrics.total_return, 1);
      top.append(nameSpan, retSpan);

      const sub = document.createElement("div");
      sub.className = "run-item-sub";
      const leftSub = document.createElement("span");
      leftSub.className = "run-item-strat";
      leftSub.textContent = `${run.metadata.strategy} (N=${run.config.target_positions})`;
      const rightSub = document.createElement("span");
      rightSub.className = "mono run-item-kpis";
      rightSub.textContent = `SR ${fmtNum(run.metrics.sharpe, 2)} / DD ${fmtPct(run.metrics.max_drawdown, 1)}`;
      sub.append(leftSub, rightSub);

      btn.append(top, sub);

      if (run.metadata.tags && run.metadata.tags.length > 0) {
        const tagBox = document.createElement("div");
        tagBox.className = "run-item-tags";
        for (const t of run.metadata.tags.slice(0, 4)) {
          const chip = document.createElement("span");
          chip.className = "tag-chip";
          chip.textContent = t;
          tagBox.appendChild(chip);
        }
        btn.appendChild(tagBox);
      }

      li.append(cb, btn);
      ul.appendChild(li);
    }
  }

  function updateCompareBar() {
    const n = state.selectedCompareIds.size;
    const bar = document.getElementById("compare-bar");
    bar.hidden = n < 2;
    document.getElementById("compare-count").textContent = `${n} runs selected`;
  }

  async function selectRun(runId) {
    state.activeRunId = runId;
    renderRunList();
    try {
      const detail = await apiJson(`/api/runs/${encodeURIComponent(runId)}`);
      state.activeDetail = detail;
      renderRunHeader();
      renderKpiStrip();
      renderAllCharts();
      renderDetailedMetrics();
      renderMonthlyAndAnnual();
      renderPositionsTable();
      renderConfigTab();
      await loadTrades();
    } catch (err) {
      showToast(`Failed to load run: ${err.message}`);
    }
  }

  function renderRunHeader() {
    const { metadata, metrics } = state.activeDetail.summary;
    document.getElementById("active-run-name").textContent = metadata.name;
    document.getElementById("active-run-strategy").textContent = metadata.strategy;
    document.getElementById("active-run-period").textContent =
      `${metrics.start_date} to ${metrics.end_date} (${metrics.trading_days}d)`;
    document.getElementById("active-run-id").textContent = metadata.run_id;
    const tagStrip = document.getElementById("active-run-tags");
    tagStrip.innerHTML = "";
    for (const t of metadata.tags || []) {
      const chip = document.createElement("span");
      chip.className = "tag-chip";
      chip.textContent = t;
      tagStrip.appendChild(chip);
    }
  }

  function renderKpiStrip() {
    const m = state.activeDetail.summary.metrics;
    const cells = [
      {
        label: "Total Return",
        val: fmtPct(m.total_return),
        cls: m.total_return >= 0 ? "val-pos" : "val-neg",
        sub: m.benchmark_total_return != null ? `Bench ${fmtPct(m.benchmark_total_return)}` : fmtUsd(m.final_equity),
      },
      {
        label: "CAGR",
        val: fmtPct(m.cagr),
        cls: m.cagr >= 0 ? "val-pos" : "val-neg",
        sub: m.excess_return != null ? `Excess ${fmtPct(m.excess_return)}` : `Vol ${fmtPct(m.annualized_vol)}`,
      },
      {
        label: "Sharpe",
        val: fmtNum(m.sharpe, 2),
        cls: m.sharpe >= 0 ? "val-pos" : "val-neg",
        sub: `Sortino ${fmtNum(m.sortino, 2)}`,
      },
      {
        label: "Max Drawdown",
        val: fmtPct(m.max_drawdown),
        cls: "val-neg",
        sub: `${m.max_drawdown_duration_days}d max underwater`,
      },
      {
        label: "Ann. Volatility",
        val: fmtUnsignedPct(m.annualized_vol),
        cls: "",
        sub: `Calmar ${fmtNum(m.calmar, 2)}`,
      },
      {
        label: "Ann. Turnover",
        val: `${fmtNum(m.annualized_turnover, 2)}x`,
        cls: "",
        sub: `${fmtInt(m.closed_trades)} closed trades`,
      },
      {
        label: "Win Rate",
        val: fmtUnsignedPct(m.win_rate, 1),
        cls: "",
        sub: `PF ${m.profit_factor != null ? fmtNum(m.profit_factor, 2) : "∞"} | ${fmtNum(m.avg_holding_days, 1)}d avg`,
      },
      {
        label: m.mean_rank_ic != null ? "Mean Rank-IC" : "Delists / Margin",
        val: m.mean_rank_ic != null ? `${m.mean_rank_ic >= 0 ? "+" : ""}${m.mean_rank_ic.toFixed(4)}` : `${m.delisting_events} / ${m.margin_calls}`,
        cls: m.mean_rank_ic != null ? (m.mean_rank_ic >= 0 ? "val-pos" : "val-neg") : "",
        sub: m.mean_rank_ic != null
          ? `IC-IR ${fmtNum(m.ic_ir, 2)} | Q5-Q1 ${fmtPct(m.mean_quintile_spread)}`
          : `Comm ${fmtUsd(m.total_commission)}`,
      },
    ];

    const strip = document.getElementById("kpi-strip");
    strip.innerHTML = "";
    for (const c of cells) {
      const div = document.createElement("div");
      div.className = "kpi-cell";
      div.innerHTML = `
        <span class="kpi-label">${escapeHtml(c.label)}</span>
        <span class="kpi-value ${c.cls}">${escapeHtml(c.val)}</span>
        <span class="kpi-sub">${escapeHtml(c.sub)}</span>
      `;
      strip.appendChild(div);
    }
  }

  function renderDetailedMetrics() {
    const m = state.activeDetail.summary.metrics;
    const groups = [
      {
        title: "Return & Benchmark Attribution",
        rows: [
          ["Initial Cash", fmtUsd(m.initial_cash)],
          ["Final Equity", fmtUsd(m.final_equity)],
          ["Total Return", fmtPct(m.total_return)],
          ["CAGR", fmtPct(m.cagr)],
          ["Benchmark Return", fmtPct(m.benchmark_total_return)],
          ["Benchmark Sharpe", fmtNum(m.benchmark_sharpe, 2)],
          ["Information Ratio", fmtNum(m.information_ratio, 2)],
          ["Beta / Alpha (ann.)", m.beta != null ? `${fmtNum(m.beta, 2)} / ${fmtPct(m.alpha_annual)}` : "—"],
        ],
      },
      {
        title: "Execution, Costs & Carry",
        rows: [
          ["Total Fills", fmtInt(m.total_fills)],
          ["Closed Round-Trips", fmtInt(m.closed_trades)],
          ["Avg Trade Return", fmtPct(m.avg_trade_return)],
          ["Avg Holding Days", `${fmtNum(m.avg_holding_days, 1)}d`],
          ["Total Commission", fmtUsd(m.total_commission)],
          ["Total Short Borrow", fmtUsd(m.total_borrow_cost)],
          ["Cash Interest Earned", fmtUsd(m.total_cash_interest)],
          ["Delistings / Margin Calls", `${m.delisting_events} / ${m.margin_calls}`],
        ],
      },
      {
        title: "Portfolio Occupancy & Exposure",
        rows: [
          ["Avg Active Slots", `${fmtNum(m.avg_active_positions, 1)} / ${state.activeDetail.summary.config.target_positions}`],
          ["Avg Long Positions", fmtNum(m.avg_long_positions, 1)],
          ["Avg Short Positions", fmtNum(m.avg_short_positions, 1)],
          ["Avg Gross Exposure", fmtPct(m.avg_gross_exposure, 1)],
          ["Avg Net Exposure", fmtPct(m.avg_net_exposure, 1)],
          ["Mean Rank-IC", m.mean_rank_ic != null ? fmtNum(m.mean_rank_ic, 4) : "—"],
          ["IC-IR", fmtNum(m.ic_ir, 3)],
          ["Quintile Spread (Q5-Q1)", fmtPct(m.mean_quintile_spread)],
        ],
      },
    ];

    const grid = document.getElementById("detailed-metrics-grid");
    grid.innerHTML = "";
    for (const g of groups) {
      const box = document.createElement("div");
      box.className = "metrics-group";
      const dlRows = g.rows
        .map(([k, v]) => `<div class="metric-row"><dt>${escapeHtml(k)}</dt><dd>${escapeHtml(v)}</dd></div>`)
        .join("");
      box.innerHTML = `<h3>${escapeHtml(g.title)}</h3><dl style="margin:0">${dlRows}</dl>`;
      grid.appendChild(box);
    }
  }

  // Interactive SVG Charts
  function renderAllCharts() {
    renderEquityAndDrawdown();
    renderOverviewSubcharts();
  }

  function renderEquityAndDrawdown() {
    const curve = state.activeDetail?.equity_curve || [];
    const eqFrame = document.getElementById("equity-chart-frame");
    const ddFrame = document.getElementById("drawdown-chart-frame");
    const legendEl = document.getElementById("equity-legend");
    const readoutEl = document.getElementById("chart-readout");
    if (curve.length < 2) {
      eqFrame.innerHTML = '<p class="muted-note">Insufficient data points for chart.</p>';
      ddFrame.innerHTML = "";
      return;
    }

    const showBench = document.getElementById("toggle-benchmark").checked;
    const logScale = document.getElementById("toggle-log-scale").checked;
    const indexed = document.getElementById("toggle-indexed").checked;
    const initCash = state.activeDetail.summary.config.initial_cash || curve[0].equity;
    const hasBench = showBench && curve.some((p) => p.benchmark_equity != null);

    const colors = seriesPalette();
    const cs = getComputedStyle(document.documentElement);
    const gridColor = cs.getPropertyValue("--border").trim() || "#cfd8e3";
    const mutedColor = cs.getPropertyValue("--ink-muted").trim() || "#475569";
    const negColor = cs.getPropertyValue("--neg").trim() || "#b4232c";
    const mainColor = colors[0];

    legendEl.innerHTML =
      `<span class="legend-item"><span class="legend-swatch" style="background:${mainColor}"></span><span>${escapeHtml(state.activeDetail.summary.metadata.name)}</span></span>` +
      (hasBench
        ? `<span class="legend-item"><span class="legend-swatch legend-swatch-dashed"></span><span>Benchmark</span></span>`
        : "");

    const transformVal = (eq) => {
      if (logScale) return Math.log(Math.max(eq / initCash, 1e-4));
      return indexed ? (eq / initCash - 1) * 100 : eq;
    };

    const yVals = curve.map((p) => transformVal(p.equity));
    const bVals = hasBench
      ? curve.map((p) => (p.benchmark_equity != null ? transformVal(p.benchmark_equity) : null))
      : [];
    const allY = yVals.concat(bVals.filter((v) => v != null));
    let yMin = Math.min(...allY);
    let yMax = Math.max(...allY);
    if (Math.abs(yMax - yMin) < 1e-6) {
      yMin -= 1;
      yMax += 1;
    }
    const padY = (yMax - yMin) * 0.08;
    yMin -= padY;
    yMax += padY;

    const W = Math.max(eqFrame.clientWidth || 860, 320);
    const H = 270;
    const pad = { l: 64, r: 18, t: 12, b: 24 };
    const plotW = W - pad.l - pad.r;
    const plotH = H - pad.t - pad.b;
    const xAt = (i) => pad.l + (i / (curve.length - 1)) * plotW;
    const yAt = (v) => pad.t + (1 - (v - yMin) / (yMax - yMin)) * plotH;

    const fmtAxisY = (v) => {
      if (logScale) return `${((Math.exp(v) - 1) * 100).toFixed(0)}%`;
      if (indexed) return `${v >= 0 ? "+" : ""}${v.toFixed(0)}%`;
      return fmtUsd(v);
    };

    // Gridlines
    let gridSvg = "";
    const yTicks = 5;
    for (let k = 0; k <= yTicks; k++) {
      const v = yMin + (k / yTicks) * (yMax - yMin);
      const y = yAt(v);
      gridSvg += `<line x1="${pad.l}" y1="${y.toFixed(1)}" x2="${W - pad.r}" y2="${y.toFixed(1)}" stroke="${gridColor}" stroke-width="1"/>`;
      gridSvg += `<text x="${pad.l - 8}" y="${(y + 4).toFixed(1)}" fill="${mutedColor}" font-size="11" font-family="var(--font-mono)" text-anchor="end">${escapeHtml(fmtAxisY(v))}</text>`;
    }

    // Zero baseline if inside range
    const zeroVal = logScale ? 0 : indexed ? 0 : initCash;
    if (zeroVal > yMin && zeroVal < yMax) {
      const zy = yAt(zeroVal);
      gridSvg += `<line x1="${pad.l}" y1="${zy.toFixed(1)}" x2="${W - pad.r}" y2="${zy.toFixed(1)}" stroke="${mutedColor}" stroke-width="1" stroke-dasharray="3 3" opacity="0.7"/>`;
    }

    // X-axis labels (edge-anchored so first & last dates never clip)
    const xTicks = Math.min(6, curve.length - 1);
    for (let k = 0; k <= xTicks; k++) {
      const idx = Math.round((k / xTicks) * (curve.length - 1));
      const x = xAt(idx);
      const anchor = k === 0 ? "start" : k === xTicks ? "end" : "middle";
      gridSvg += `<text x="${x.toFixed(1)}" y="${H - 6}" fill="${mutedColor}" font-size="11" font-family="var(--font-mono)" text-anchor="${anchor}">${curve[idx].date.slice(0, 7)}</text>`;
    }

    const eqPath = buildLinePath(curve.length, xAt, (i) => yAt(yVals[i]));
    let benchPathSvg = "";
    if (hasBench) {
      const bp = buildNullablePath(bVals, xAt, yAt);
      benchPathSvg = `<path d="${bp}" fill="none" stroke="${mutedColor}" stroke-width="1.5" stroke-dasharray="5 3" opacity="0.85"/>`;
    }

    eqFrame.innerHTML = `
      <svg class="chart-svg" viewBox="0 0 ${W} ${H}" preserveAspectRatio="none">
        ${gridSvg}
        ${benchPathSvg}
        <path d="${eqPath}" fill="none" stroke="${mainColor}" stroke-width="2.2" stroke-linejoin="round"/>
        <line id="eq-hover-line" x1="0" y1="${pad.t}" x2="0" y2="${H - pad.b}" stroke="${mutedColor}" stroke-width="1" stroke-dasharray="2 2" visibility="hidden"/>
        <circle id="eq-hover-dot" cx="0" cy="0" r="4" fill="${mainColor}" visibility="hidden"/>
        <rect id="eq-hit" x="${pad.l}" y="${pad.t}" width="${plotW}" height="${plotH}" fill="transparent" style="cursor:crosshair"/>
      </svg>
    `;

    // Synchronized Drawdown Chart
    const H2 = 105;
    const pad2 = { l: 64, r: 18, t: 8, b: 18 };
    const plotH2 = H2 - pad2.t - pad2.b;
    const ddMin = Math.min(-0.02, ...curve.map((p) => p.drawdown)) * 1.1;
    const yDD = (v) => pad2.t + ((0 - v) / (0 - ddMin)) * plotH2;

    let ddGrid = "";
    for (const frac of [0, 0.5, 1]) {
      const v = ddMin * frac;
      const y = yDD(v);
      ddGrid += `<line x1="${pad2.l}" y1="${y.toFixed(1)}" x2="${W - pad2.r}" y2="${y.toFixed(1)}" stroke="${gridColor}" stroke-width="1"/>`;
      ddGrid += `<text x="${pad2.l - 8}" y="${(y + 4).toFixed(1)}" fill="${mutedColor}" font-size="10.5" font-family="var(--font-mono)" text-anchor="end">${(v * 100).toFixed(0)}%</text>`;
    }
    const ddLine = buildLinePath(curve.length, xAt, (i) => yDD(curve[i].drawdown));
    const ddArea = `${ddLine} L ${xAt(curve.length - 1).toFixed(1)} ${yDD(0).toFixed(1)} L ${xAt(0).toFixed(1)} ${yDD(0).toFixed(1)} Z`;

    ddFrame.innerHTML = `
      <svg class="chart-svg" viewBox="0 0 ${W} ${H2}" preserveAspectRatio="none">
        ${ddGrid}
        <path d="${ddArea}" fill="${negColor}" opacity="0.16"/>
        <path d="${ddLine}" fill="none" stroke="${negColor}" stroke-width="1.4"/>
        <line id="dd-hover-line" x1="0" y1="${pad2.t}" x2="0" y2="${H2 - pad2.b}" stroke="${mutedColor}" stroke-width="1" stroke-dasharray="2 2" visibility="hidden"/>
        <rect id="dd-hit" x="${pad2.l}" y="${pad2.t}" width="${plotW}" height="${plotH2}" fill="transparent" style="cursor:crosshair"/>
      </svg>
    `;

    // Interactive synchronized hover readout
    const eqLineEl = document.getElementById("eq-hover-line");
    const eqDotEl = document.getElementById("eq-hover-dot");
    const ddLineEl = document.getElementById("dd-hover-line");

    const onMove = (ev) => {
      const rect = ev.currentTarget.getBoundingClientRect();
      const frac = Math.min(1, Math.max(0, (ev.clientX - rect.left) / rect.width));
      const idx = Math.round(frac * (curve.length - 1));
      const pt = curve[idx];
      const x = xAt(idx);
      const y = yAt(yVals[idx]);
      eqLineEl.setAttribute("x1", x);
      eqLineEl.setAttribute("x2", x);
      eqLineEl.setAttribute("visibility", "visible");
      eqDotEl.setAttribute("cx", x);
      eqDotEl.setAttribute("cy", y);
      eqDotEl.setAttribute("visibility", "visible");
      ddLineEl.setAttribute("x1", x);
      ddLineEl.setAttribute("x2", x);
      ddLineEl.setAttribute("visibility", "visible");

      const benchTxt =
        pt.benchmark_equity != null
          ? `<span>Bench: ${fmtPct(pt.benchmark_equity / initCash - 1)}</span>`
          : "";
      readoutEl.innerHTML = `
        <strong>${pt.date}</strong>
        <span>Equity: ${fmtUsd(pt.equity)} (${fmtPct(pt.cum_return)})</span>
        <span>Day: ${fmtPct(pt.daily_return)}</span>
        <span>DD: ${fmtPct(pt.drawdown)}</span>
        <span>Gross/Net: ${fmtPct(pt.gross_exposure, 0)} / ${fmtPct(pt.net_exposure, 0)}</span>
        <span>Slots: ${pt.long_positions}L / ${pt.short_positions}S</span>
        ${benchTxt}
      `;
    };
    const onLeave = () => {
      eqLineEl.setAttribute("visibility", "hidden");
      eqDotEl.setAttribute("visibility", "hidden");
      ddLineEl.setAttribute("visibility", "hidden");
    };

    for (const id of ["eq-hit", "dd-hit"]) {
      const hit = document.getElementById(id);
      if (hit) {
        hit.addEventListener("pointermove", onMove);
        hit.addEventListener("pointerleave", onLeave);
      }
    }
  }

  function renderOverviewSubcharts() {
    const curve = state.activeDetail?.equity_curve || [];
    if (curve.length < 2) return;
    const m = state.activeDetail.summary.metrics;
    const cfg = state.activeDetail.summary.config;
    const cs = getComputedStyle(document.documentElement);
    const gridColor = cs.getPropertyValue("--border").trim() || "#cfd8e3";
    const mutedColor = cs.getPropertyValue("--ink-muted").trim() || "#475569";
    const posColor = cs.getPropertyValue("--pos").trim() || "#0d6e52";
    const negColor = cs.getPropertyValue("--neg").trim() || "#b4232c";
    const accentColor = cs.getPropertyValue("--accent").trim() || "#1557b0";

    // Exposure chart (Gross & Net)
    document.getElementById("exposure-summary").textContent =
      `Avg gross ${fmtPct(m.avg_gross_exposure, 1)} | Avg net ${fmtPct(m.avg_net_exposure, 1)}`;
    renderDualSeriesMiniChart(
      document.getElementById("exposure-chart-frame"),
      curve.map((p) => p.date),
      [
        { label: "Gross", color: accentColor, values: curve.map((p) => p.gross_exposure * 100) },
        { label: "Net", color: posColor, values: curve.map((p) => p.net_exposure * 100) },
      ],
      (v) => `${v.toFixed(0)}%`,
      gridColor,
      mutedColor,
    );

    // Concurrent positions chart (Long vs Short)
    document.getElementById("slots-summary").textContent =
      `Avg ${fmtNum(m.avg_long_positions, 1)}L / ${fmtNum(m.avg_short_positions, 1)}S (max ${cfg.target_positions})`;
    renderDualSeriesMiniChart(
      document.getElementById("positions-chart-frame"),
      curve.map((p) => p.date),
      [
        { label: "Long", color: posColor, values: curve.map((p) => p.long_positions) },
        { label: "Short", color: negColor, values: curve.map((p) => p.short_positions) },
      ],
      (v) => `${Math.round(v)}`,
      gridColor,
      mutedColor,
      true,
    );

    // Rank-IC bar chart if present
    const icSeries = state.activeDetail.ic_series || [];
    const icSec = document.getElementById("ic-section");
    if (icSeries.length >= 2) {
      icSec.hidden = false;
      document.getElementById("ic-summary").textContent =
        `Mean ${m.mean_rank_ic >= 0 ? "+" : ""}${m.mean_rank_ic.toFixed(4)} | IC-IR ${fmtNum(m.ic_ir, 3)} | ${icSeries.length} dates`;
      renderIcBars(document.getElementById("ic-chart-frame"), icSeries, posColor, negColor, gridColor, mutedColor);
    } else {
      icSec.hidden = true;
    }
  }

  function renderDualSeriesMiniChart(frame, dates, series, fmtY, gridColor, mutedColor, nonNegative = false) {
    const W = Math.max(frame.clientWidth || 420, 280);
    const H = 205;
    const pad = { l: 48, r: 16, t: 16, b: 22 };
    const plotW = W - pad.l - pad.r;
    const plotH = H - pad.t - pad.b;

    const all = series.flatMap((s) => s.values);
    let yMin = nonNegative ? 0 : Math.min(0, ...all);
    let yMax = Math.max(1, ...all);
    if (Math.abs(yMax - yMin) < 1e-6) {
      if (!nonNegative) yMin -= 1;
      yMax += 1;
    }
    const padY = (yMax - yMin) * 0.08;
    if (!nonNegative) yMin -= padY;
    yMax += padY;

    const xAt = (i) => pad.l + (i / (dates.length - 1)) * plotW;
    const yAt = (v) => pad.t + (1 - (v - yMin) / (yMax - yMin)) * plotH;

    let svg = "";
    for (let k = 0; k <= 4; k++) {
      const v = yMin + (k / 4) * (yMax - yMin);
      const y = yAt(v);
      svg += `<line x1="${pad.l}" y1="${y.toFixed(1)}" x2="${W - pad.r}" y2="${y.toFixed(1)}" stroke="${gridColor}" stroke-width="1"/>`;
      svg += `<text x="${pad.l - 6}" y="${(y + 4).toFixed(1)}" fill="${mutedColor}" font-size="10.5" font-family="var(--font-mono)" text-anchor="end">${escapeHtml(fmtY(v))}</text>`;
    }
    if (0 > yMin && 0 < yMax) {
      const zy = yAt(0);
      svg += `<line x1="${pad.l}" y1="${zy.toFixed(1)}" x2="${W - pad.r}" y2="${zy.toFixed(1)}" stroke="${mutedColor}" stroke-width="1" stroke-dasharray="3 3"/>`;
    }
    for (const k of [0, 0.5, 1]) {
      const idx = Math.round(k * (dates.length - 1));
      const anchor = k === 0 ? "start" : k === 1 ? "end" : "middle";
      svg += `<text x="${xAt(idx).toFixed(1)}" y="${H - 5}" fill="${mutedColor}" font-size="10.5" font-family="var(--font-mono)" text-anchor="${anchor}">${dates[idx].slice(0, 7)}</text>`;
    }
    for (const s of series) {
      const d = buildLinePath(s.values.length, xAt, (i) => yAt(s.values[i]));
      svg += `<path d="${d}" fill="none" stroke="${s.color}" stroke-width="1.8"/>`;
    }
    // Inline legend top-right
    let lx = W - pad.r;
    for (let i = series.length - 1; i >= 0; i--) {
      const s = series[i];
      svg += `<text x="${lx}" y="11" fill="${s.color}" font-size="10.5" font-weight="600" text-anchor="end">${escapeHtml(s.label)}</text>`;
      lx -= 54;
    }

    frame.innerHTML = `<svg class="chart-svg" viewBox="0 0 ${W} ${H}" preserveAspectRatio="none">${svg}</svg>`;
  }

  function renderIcBars(frame, icSeries, posColor, negColor, gridColor, mutedColor) {
    const W = Math.max(frame.clientWidth || 720, 320);
    const H = 205;
    const pad = { l: 50, r: 16, t: 12, b: 22 };
    const plotW = W - pad.l - pad.r;
    const plotH = H - pad.t - pad.b;

    const maxAbs = Math.max(0.05, ...icSeries.map((p) => Math.abs(p.rank_ic))) * 1.15;
    const yAt = (v) => pad.t + (1 - (v + maxAbs) / (2 * maxAbs)) * plotH;
    const zeroY = yAt(0);
    const barW = Math.max(1.5, plotW / icSeries.length - 0.8);

    let svg = "";
    for (const v of [-maxAbs, 0, maxAbs]) {
      const y = yAt(v);
      svg += `<line x1="${pad.l}" y1="${y.toFixed(1)}" x2="${W - pad.r}" y2="${y.toFixed(1)}" stroke="${gridColor}" stroke-width="1"/>`;
      svg += `<text x="${pad.l - 6}" y="${(y + 4).toFixed(1)}" fill="${mutedColor}" font-size="10.5" font-family="var(--font-mono)" text-anchor="end">${v.toFixed(2)}</text>`;
    }
    icSeries.forEach((pt, i) => {
      const x = pad.l + (i / icSeries.length) * plotW;
      const y = yAt(pt.rank_ic);
      const top = Math.min(y, zeroY);
      const h = Math.max(1, Math.abs(y - zeroY));
      const fill = pt.rank_ic >= 0 ? posColor : negColor;
      svg += `<rect x="${x.toFixed(1)}" y="${top.toFixed(1)}" width="${barW.toFixed(1)}" height="${h.toFixed(1)}" fill="${fill}" opacity="0.75"><title>${pt.date}: IC ${pt.rank_ic.toFixed(4)} (n=${pt.n_assets})</title></rect>`;
    });
    for (const k of [0, 0.5, 1]) {
      const idx = Math.round(k * (icSeries.length - 1));
      const x = pad.l + (idx / Math.max(1, icSeries.length - 1)) * plotW;
      const anchor = k === 0 ? "start" : k === 1 ? "end" : "middle";
      svg += `<text x="${x.toFixed(1)}" y="${H - 5}" fill="${mutedColor}" font-size="10.5" font-family="var(--font-mono)" text-anchor="${anchor}">${icSeries[idx].date.slice(0, 7)}</text>`;
    }
    frame.innerHTML = `<svg class="chart-svg" viewBox="0 0 ${W} ${H}" preserveAspectRatio="none">${svg}</svg>`;
  }

  function buildLinePath(len, xAt, yAt) {
    // Downsample gently if > 1600 points for crisp SVG rendering
    const step = len > 1600 ? Math.ceil(len / 1200) : 1;
    let d = "";
    for (let i = 0; i < len; i += step) {
      d += `${i === 0 ? "M" : "L"}${xAt(i).toFixed(1)} ${yAt(i).toFixed(1)} `;
    }
    if ((len - 1) % step !== 0) {
      d += `L${xAt(len - 1).toFixed(1)} ${yAt(len - 1).toFixed(1)}`;
    }
    return d;
  }

  function buildNullablePath(vals, xAt, yAt) {
    let d = "";
    let started = false;
    for (let i = 0; i < vals.length; i++) {
      if (vals[i] == null) {
        started = false;
        continue;
      }
      d += `${started ? "L" : "M"}${xAt(i).toFixed(1)} ${yAt(vals[i]).toFixed(1)} `;
      started = true;
    }
    return d;
  }

  // Monthly heatmap + Annual table
  function renderMonthlyAndAnnual() {
    const monthly = state.activeDetail.monthly_returns || [];
    const annual = state.activeDetail.annual_breakdown || [];
    const byYear = new Map();
    for (const m of monthly) {
      if (!byYear.has(m.year)) byYear.set(m.year, new Map());
      byYear.get(m.year).set(m.month, m.return_pct);
    }
    const years = [...byYear.keys()].sort((a, b) => b - a);
    const annByYear = new Map(annual.map((a) => [a.year, a]));

    const mtbody = document.getElementById("monthly-tbody");
    mtbody.innerHTML = "";
    const dark = isDarkActive();
    for (const y of years) {
      const tr = document.createElement("tr");
      const th = document.createElement("th");
      th.scope = "row";
      th.className = "mono";
      th.textContent = String(y);
      tr.appendChild(th);

      const monthsMap = byYear.get(y);
      for (let mo = 1; mo <= 12; mo++) {
        const td = document.createElement("td");
        td.className = "heat-cell";
        if (monthsMap.has(mo)) {
          const v = monthsMap.get(mo);
          td.textContent = fmtPct(v, 1);
          const mag = Math.min(1, Math.abs(v) / 0.12);
          const alpha = (0.08 + mag * 0.28).toFixed(2);
          td.style.backgroundColor =
            v >= 0
              ? dark
                ? `rgb(58 209 162 / ${alpha})`
                : `rgb(13 110 82 / ${alpha})`
              : dark
                ? `rgb(242 116 124 / ${alpha})`
                : `rgb(180 35 44 / ${alpha})`;
          td.classList.add(v >= 0 ? "val-pos" : "val-neg");
        } else {
          td.textContent = "—";
        }
        tr.appendChild(td);
      }

      const totTd = document.createElement("td");
      totTd.className = "heat-cell";
      totTd.style.fontWeight = "650";
      const ann = annByYear.get(y);
      if (ann) {
        totTd.textContent = fmtPct(ann.total_return, 1);
        totTd.classList.add(ann.total_return >= 0 ? "val-pos" : "val-neg");
      } else {
        totTd.textContent = "—";
      }
      tr.appendChild(totTd);
      mtbody.appendChild(tr);
    }

    // Annual breakdown table
    const atbody = document.getElementById("annual-tbody");
    atbody.innerHTML = "";
    for (const a of [...annual].sort((x, y) => y.year - x.year)) {
      const tr = document.createElement("tr");
      tr.innerHTML = `
        <th scope="row" class="num" data-value="${a.year}">${a.year}</th>
        <td class="num ${a.total_return >= 0 ? "val-pos" : "val-neg"}" data-value="${a.total_return}">${fmtPct(a.total_return)}</td>
        <td class="num" data-value="${a.benchmark_return ?? ""}">${fmtPct(a.benchmark_return)}</td>
        <td class="num" data-value="${a.annualized_vol}">${fmtPct(a.annualized_vol)}</td>
        <td class="num" data-value="${a.sharpe}">${fmtNum(a.sharpe, 2)}</td>
        <td class="num val-neg" data-value="${a.max_drawdown}">${fmtPct(a.max_drawdown)}</td>
        <td class="num" data-value="${a.avg_gross_exposure}">${fmtPct(a.avg_gross_exposure, 1)}</td>
        <td class="num" data-value="${a.avg_net_exposure}">${fmtPct(a.avg_net_exposure, 1)}</td>
        <td class="num" data-value="${a.trades}">${fmtInt(a.trades)}</td>
      `;
      atbody.appendChild(tr);
    }
  }

  // Trade Blotter
  async function loadTrades() {
    if (!state.activeRunId) return;
    const qs = new URLSearchParams();
    const sym = document.getElementById("trade-symbol-filter").value.trim();
    const side = document.getElementById("trade-side-filter").value;
    const action = document.getElementById("trade-action-filter").value;
    const reason = document.getElementById("trade-reason-filter").value;
    if (sym) qs.set("symbol", sym);
    if (side) qs.set("side", side);
    if (action) qs.set("action", action);
    if (reason) qs.set("reason", reason);
    qs.set("limit", "1000");

    const data = await apiJson(
      `/api/runs/${encodeURIComponent(state.activeRunId)}/trades?${qs.toString()}`,
    );
    document.getElementById("trades-count-label").textContent =
      `Showing ${data.trades.length.toLocaleString()} of ${data.total.toLocaleString()} fills`;

    const tbody = document.getElementById("trades-tbody");
    tbody.innerHTML = "";
    for (const t of data.trades) {
      const tr = document.createElement("tr");
      const sideBadge =
        t.side === "long"
          ? '<span class="badge badge-long">▲ Long</span>'
          : '<span class="badge badge-short">▼ Short</span>';
      const reasonBadge =
        t.reason === "delist" || t.reason === "margin_call"
          ? `<span class="badge badge-warn">⚠ ${escapeHtml(t.reason)}</span>`
          : escapeHtml(t.reason);
      const pnlCls = t.realized_pnl == null ? "" : t.realized_pnl >= 0 ? "val-pos" : "val-neg";
      tr.innerHTML = `
        <td class="num" data-value="${t.trade_id}">${t.trade_id}</td>
        <td class="mono" data-value="${t.exec_date}">${t.exec_date}</td>
        <td class="mono" data-value="${t.signal_date}">${t.signal_date}</td>
        <th scope="row" class="mono" data-value="${escapeHtml(t.symbol)}">${escapeHtml(t.symbol)}</th>
        <td data-value="${t.side}">${sideBadge}</td>
        <td data-value="${t.action}">${escapeHtml(t.action)}</td>
        <td data-value="${t.reason}">${reasonBadge}</td>
        <td class="num" data-value="${t.price}">$${fmtNum(t.price, 2)}</td>
        <td class="num" data-value="${t.notional}">${fmtUsd(t.notional)}</td>
        <td class="num" data-value="${t.commission}">${fmtUsd(t.commission)}</td>
        <td class="num ${pnlCls}" data-value="${t.realized_pnl ?? ""}">${fmtSignedUsd(t.realized_pnl)}</td>
        <td class="num ${pnlCls}" data-value="${t.realized_return ?? ""}">${fmtPct(t.realized_return)}</td>
        <td class="num" data-value="${t.holding_days ?? ""}">${t.holding_days != null ? t.holding_days : "—"}</td>
      `;
      tbody.appendChild(tr);
    }
  }

  // Open Positions
  function renderPositionsTable() {
    const rows = state.activeDetail.final_positions || [];
    const tbody = document.getElementById("positions-tbody");
    tbody.innerHTML = "";
    if (rows.length === 0) {
      tbody.innerHTML = '<tr><td colspan="12" style="text-align:center;color:var(--ink-muted)">No open positions at end of backtest.</td></tr>';
      return;
    }
    for (const p of rows) {
      const tr = document.createElement("tr");
      const sideBadge =
        p.side === "long"
          ? '<span class="badge badge-long">▲ Long</span>'
          : '<span class="badge badge-short">▼ Short</span>';
      const pnlCls = p.unrealized_pnl >= 0 ? "val-pos" : "val-neg";
      tr.innerHTML = `
        <th scope="row" class="mono" data-value="${escapeHtml(p.symbol)}">${escapeHtml(p.symbol)}</th>
        <td data-value="${p.side}">${sideBadge}</td>
        <td class="mono" data-value="${p.entry_date}">${p.entry_date}</td>
        <td class="num" data-value="${p.shares}">${fmtNum(p.shares, 2)}</td>
        <td class="num" data-value="${p.entry_price}">$${fmtNum(p.entry_price, 2)}</td>
        <td class="num" data-value="${p.mark_price}">$${fmtNum(p.mark_price, 2)}</td>
        <td class="num" data-value="${p.market_value}">${fmtUsd(p.market_value)}</td>
        <td class="num ${pnlCls}" data-value="${p.unrealized_pnl}">${fmtSignedUsd(p.unrealized_pnl)}</td>
        <td class="num ${pnlCls}" data-value="${p.unrealized_return}">${fmtPct(p.unrealized_return)}</td>
        <td class="num" data-value="${p.weight}">${fmtPct(p.weight, 1)}</td>
        <td class="num" data-value="${p.margin_ratio ?? ""}">${p.margin_ratio != null ? fmtPct(p.margin_ratio, 1) : "—"}</td>
        <td class="num" data-value="${p.holding_days}">${p.holding_days}</td>
      `;
      tbody.appendChild(tr);
    }
  }

  // Multi-Run Comparison
  async function loadCompare() {
    let ids = [...state.selectedCompareIds];
    if (ids.length < 2) {
      ids = state.runs.slice(0, Math.min(4, state.runs.length)).map((r) => r.metadata.run_id);
    }
    if (ids.length === 0) return;
    try {
      const data = await apiJson(`/api/compare?ids=${encodeURIComponent(ids.join(","))}`);
      state.compareData = data;
      renderCompareView();
    } catch (err) {
      showToast(`Compare load failed: ${err.message}`);
    }
  }

  function renderCompareView() {
    const runs = state.compareData?.runs || [];
    const frame = document.getElementById("compare-chart-frame");
    const legend = document.getElementById("compare-legend");
    const tbody = document.getElementById("compare-tbody");

    if (runs.length === 0) {
      frame.innerHTML = '<p class="muted-note">Select runs in the left ledger to compare.</p>';
      tbody.innerHTML = "";
      return;
    }

    const palette = seriesPalette();
    const cs = getComputedStyle(document.documentElement);
    const gridColor = cs.getPropertyValue("--border").trim() || "#cfd8e3";
    const mutedColor = cs.getPropertyValue("--ink-muted").trim() || "#475569";

    // Union sorted calendar across selected runs
    const dateSet = new Set();
    for (const r of runs) {
      for (const pt of r.equity_curve) dateSet.add(pt.date);
    }
    const dates = [...dateSet].sort();
    const dateIndex = new Map(dates.map((d, i) => [d, i]));

    const seriesList = runs.map((r, idx) => {
      const arr = new Array(dates.length).fill(null);
      for (const pt of r.equity_curve) {
        const i = dateIndex.get(pt.date);
        if (i != null) arr[i] = pt.cum_return * 100;
      }
      return {
        name: r.summary.metadata.name,
        color: palette[idx % palette.length],
        values: arr,
      };
    });

    legend.innerHTML = seriesList
      .map(
        (s) =>
          `<span class="legend-item"><span class="legend-swatch" style="background:${s.color}"></span><span>${escapeHtml(s.name)}</span></span>`,
      )
      .join("");

    const validY = seriesList.flatMap((s) => s.values.filter((v) => v != null));
    let yMin = Math.min(0, ...validY);
    let yMax = Math.max(1, ...validY);
    const padY = (yMax - yMin) * 0.08;
    yMin -= padY;
    yMax += padY;

    const W = Math.max(frame.clientWidth || 840, 320);
    const H = 260;
    const pad = { l: 58, r: 18, t: 12, b: 24 };
    const plotW = W - pad.l - pad.r;
    const plotH = H - pad.t - pad.b;
    const xAt = (i) => pad.l + (i / Math.max(1, dates.length - 1)) * plotW;
    const yAt = (v) => pad.t + (1 - (v - yMin) / (yMax - yMin)) * plotH;

    let svg = "";
    for (let k = 0; k <= 5; k++) {
      const v = yMin + (k / 5) * (yMax - yMin);
      const y = yAt(v);
      svg += `<line x1="${pad.l}" y1="${y.toFixed(1)}" x2="${W - pad.r}" y2="${y.toFixed(1)}" stroke="${gridColor}" stroke-width="1"/>`;
      svg += `<text x="${pad.l - 8}" y="${(y + 4).toFixed(1)}" fill="${mutedColor}" font-size="11" font-family="var(--font-mono)" text-anchor="end">${v >= 0 ? "+" : ""}${v.toFixed(0)}%</text>`;
    }
    const xTicks = Math.min(6, dates.length - 1);
    for (let k = 0; k <= xTicks; k++) {
      const idx = Math.round((k / Math.max(1, xTicks)) * (dates.length - 1));
      const anchor = k === 0 ? "start" : k === xTicks ? "end" : "middle";
      svg += `<text x="${xAt(idx).toFixed(1)}" y="${H - 6}" fill="${mutedColor}" font-size="11" font-family="var(--font-mono)" text-anchor="${anchor}">${dates[idx].slice(0, 7)}</text>`;
    }
    for (const s of seriesList) {
      const d = buildNullablePath(s.values, xAt, yAt);
      svg += `<path d="${d}" fill="none" stroke="${s.color}" stroke-width="2"/>`;
    }
    frame.innerHTML = `<svg class="chart-svg" viewBox="0 0 ${W} ${H}" preserveAspectRatio="none">${svg}</svg>`;

    tbody.innerHTML = "";
    runs.forEach((r, idx) => {
      const { metadata, config, metrics } = r.summary;
      const color = palette[idx % palette.length];
      const tr = document.createElement("tr");
      tr.innerHTML = `
        <th scope="row" data-value="${escapeHtml(metadata.name)}">
          <span style="display:inline-block;width:10px;height:10px;background:${color};margin-right:6px;vertical-align:middle"></span>
          ${escapeHtml(metadata.name)}
        </th>
        <td data-value="${escapeHtml(metadata.strategy)}">${escapeHtml(metadata.strategy)}</td>
        <td class="num" data-value="${config.target_positions}">${config.target_positions}</td>
        <td class="num ${metrics.total_return >= 0 ? "val-pos" : "val-neg"}" data-value="${metrics.total_return}">${fmtPct(metrics.total_return)}</td>
        <td class="num ${metrics.cagr >= 0 ? "val-pos" : "val-neg"}" data-value="${metrics.cagr}">${fmtPct(metrics.cagr)}</td>
        <td class="num" data-value="${metrics.sharpe}">${fmtNum(metrics.sharpe, 2)}</td>
        <td class="num" data-value="${metrics.sortino}">${fmtNum(metrics.sortino, 2)}</td>
        <td class="num val-neg" data-value="${metrics.max_drawdown}">${fmtPct(metrics.max_drawdown)}</td>
        <td class="num" data-value="${metrics.annualized_vol}">${fmtUnsignedPct(metrics.annualized_vol)}</td>
        <td class="num" data-value="${metrics.annualized_turnover}">${fmtNum(metrics.annualized_turnover, 2)}x</td>
        <td class="num" data-value="${metrics.win_rate}">${fmtUnsignedPct(metrics.win_rate, 1)}</td>
        <td class="num" data-value="${metrics.mean_rank_ic ?? ""}">${metrics.mean_rank_ic != null ? fmtNum(metrics.mean_rank_ic, 4) : "—"}</td>
      `;
      tbody.appendChild(tr);
    });
  }

  // Config & Notes
  function renderConfigTab() {
    const { metadata, config } = state.activeDetail.summary;
    const rows = [
      ["target_positions (N)", String(config.target_positions)],
      ["execution_lag", String(config.execution_lag)],
      ["settlement", String(config.settlement)],
      ["commission_bps", `${config.commission_bps} bps / side`],
      ["maintenance_margin", `${(config.maintenance_margin * 100).toFixed(1)}% (isolated short)`],
      ["delist_haircut", `${(config.delist_haircut * 100).toFixed(1)}%`],
      ["short_initial_margin", `${(config.short_initial_margin * 100).toFixed(1)}%`],
      ["short_borrow_rate_annual", fmtPct(config.short_borrow_rate_annual)],
      ["cash_rate_annual (fallback)", fmtPct(config.cash_rate_annual)],
      ["initial_cash", fmtUsd(config.initial_cash)],
      ["signal_mode", config.signal_mode],
      ["use_bar_delist_return", String(config.use_bar_delist_return)],
      ["created_at", metadata.created_at],
    ];
    const dl = document.getElementById("config-dl");
    dl.innerHTML = rows
      .map(([k, v]) => `<div class="metric-row"><dt class="mono">${escapeHtml(k)}</dt><dd>${escapeHtml(v)}</dd></div>`)
      .join("");
    document.getElementById("notes-display").textContent =
      metadata.notes && metadata.notes.trim() ? metadata.notes : "No notes recorded for this run.";
  }

  function escapeHtml(str) {
    return String(str ?? "")
      .replaceAll("&", "&amp;")
      .replaceAll("<", "&lt;")
      .replaceAll(">", "&gt;")
      .replaceAll('"', "&quot;");
  }

  // Event bindings
  function initControls() {
    document.getElementById("theme-select").addEventListener("change", (e) => applyTheme(e.target.value));
    document.getElementById("refresh-btn").addEventListener("click", () => loadRuns(false));

    let searchTimer = null;
    document.getElementById("run-search").addEventListener("input", () => {
      clearTimeout(searchTimer);
      searchTimer = setTimeout(() => loadRuns(false), 180);
    });
    document.getElementById("strategy-filter").addEventListener("change", () => loadRuns(false));

    document.getElementById("open-compare-btn").addEventListener("click", () => {
      window._activateTabById("tab-compare");
    });
    document.getElementById("clear-compare-btn").addEventListener("click", () => {
      state.selectedCompareIds.clear();
      renderRunList();
      updateCompareBar();
    });

    for (const id of ["toggle-benchmark", "toggle-log-scale", "toggle-indexed"]) {
      document.getElementById(id).addEventListener("change", () => renderEquityAndDrawdown());
    }

    let tradeTimer = null;
    document.getElementById("trade-symbol-filter").addEventListener("input", () => {
      clearTimeout(tradeTimer);
      tradeTimer = setTimeout(() => loadTrades(), 180);
    });
    for (const id of ["trade-side-filter", "trade-action-filter", "trade-reason-filter"]) {
      document.getElementById(id).addEventListener("change", () => loadTrades());
    }

    let resizeTimer = null;
    window.addEventListener("resize", () => {
      clearTimeout(resizeTimer);
      resizeTimer = setTimeout(() => {
        if (state.activeDetail) renderAllCharts();
        if (state.compareData && state.activeTabId === "tab-compare") renderCompareView();
      }, 150);
    });
  }

  // Boot
  applyTheme(state.theme);
  initTabs();
  initSortableTables();
  initDialogs();
  initControls();
  loadRuns(true);
})();
