"use strict";

const api = window.openidea;

const el = {
  search: document.getElementById("search"),
  dropdown: document.getElementById("dropdown"),
  refresh: document.getElementById("refresh"),
  rows: document.getElementById("rows"),
  head: document.getElementById("head"),
  headAmount: document.querySelector("#head .col-amount"),
  empty: document.getElementById("empty"),
  notice: document.getElementById("notice"),
  count: document.getElementById("count"),
  updated: document.getElementById("updated"),
  cadence: document.getElementById("cadence"),
};

const state = {
  symbols: [],
  quotes: new Map(),
  settings: { autoRefresh: true, refreshSecs: 15, redUp: true, pctColor: true, showAmount: true, showRange: true },
  candidates: [],
  activeIndex: -1,
  searchTimer: 0,
  searchTerm: "",
  refreshTimer: 0,
  syncTimer: 0,
  retryTimer: 0,
  lagSince: 0,
  gotState: false,
  busy: false,
  updatedLabel: "",
};

/* ---------- 与插件通信 ---------- */

function post(message) {
  api.postMessage(JSON.stringify(message));
}

api.onMessage((text) => {
  let msg;
  try {
    msg = JSON.parse(text);
  } catch {
    return;
  }
  switch (msg.op) {
    case "state":
      applyState(msg);
      break;
    case "settings":
      applySettingsPush(msg.settings);
      break;
    case "quotes":
      applyQuotes(msg.items || []);
      break;
    case "searchResult":
      if (msg.q === state.searchTerm) showCandidates(msg.items || []);
      break;
    case "error":
      notify(msg.message || "请求失败");
      break;
    default:
      break;
  }
});

function applyState(msg) {
  const list = Array.isArray(msg.symbols) ? msg.symbols : [];
  state.gotState = true;
  const changed = mergeSettings(msg.settings);
  const sameList =
    list.length === state.symbols.length && list.every((item, i) => item.symbol === state.symbols[i]?.symbol);
  state.symbols = list;
  if (!sameList) {
    // 自选变了：清掉已不在列表里的行情缓存。
    const keep = new Set(list.map((item) => item.symbol));
    for (const key of [...state.quotes.keys()]) {
      if (!keep.has(key)) state.quotes.delete(key);
    }
  }
  if (changed) applySettings();
  render();
}

/** 设置页改了一项：插件推过来，只合并、只重画，不重装定时器。 */
function applySettingsPush(settings) {
  if (!mergeSettings(settings)) return;
  applySettings();
  render();
}

/** 合并插件给的设置；返回是否真的变了。 */
function mergeSettings(incoming) {
  if (!incoming || typeof incoming !== "object") return false;
  let changed = false;
  for (const key of ["autoRefresh", "refreshSecs", "redUp", "pctColor", "showAmount", "showRange"]) {
    if (incoming[key] === undefined || incoming[key] === state.settings[key]) continue;
    state.settings[key] = incoming[key];
    changed = true;
  }
  return changed;
}

/**
 * 插件推来的是一整份快照，不是增量：自选里的每一只都在里面，没价的行也在（空价）。
 * 所以这里直接整份替换缓存，不在本次快照里的（刚被删掉的）才清掉。
 */
function applyQuotes(items) {
  const returned = new Set();
  for (const item of items) {
    returned.add(item.symbol);
    state.quotes.set(item.symbol, item);
    const known = state.symbols.find((s) => s.symbol === item.symbol);
    if (known && item.name) known.name = item.name;
  }
  for (const key of [...state.quotes.keys()]) {
    if (!returned.has(key)) state.quotes.delete(key);
  }
  clearTimeout(state.syncTimer);
  clearTimeout(state.retryTimer);
  state.busy = false;
  el.refresh.classList.remove("busy");
  state.updatedLabel = `${clock()} 更新`;
  // 这轮还有行没拿到价（或沿用的是旧价）：3 秒后单独补一次，别把「延迟」挂到下一轮
  // （用户设的节奏可能是 15 秒甚至更久）。只在这次「掉价」的前 30 秒里补，接口整个挂掉时
  // 不会一直空转，停牌这类永远没有价的票也不会把节奏永久变成 3 秒。
  const lagging = items.some((item) => item.delayed === true || item.price === null);
  if (!lagging) {
    state.lagSince = 0;
  } else if (state.settings.autoRefresh) {
    const now = Date.now();
    if (!state.lagSince) state.lagSince = now;
    if (now - state.lagSince < 30_000) state.retryTimer = setTimeout(requestRefresh, 3000);
  }
  render();
}

function applySettings() {
  const { autoRefresh, refreshSecs, redUp, showAmount, showRange } = state.settings;
  const root = document.documentElement;
  // 红涨绿跌是 A 股习惯；关闭后交换两个颜色变量。
  root.style.setProperty("--up", redUp ? "#d9363e" : "#1f9d55");
  root.style.setProperty("--down", redUp ? "#1f9d55" : "#d9363e");
  el.cadence.textContent = autoRefresh ? `每 ${refreshSecs} 秒` : "手动刷新";
  el.cadence.dataset.range = showRange ? "1" : "0";
  el.cadence.dataset.amount = showAmount ? "1" : "0";
  scheduleRefresh();
}

function scheduleRefresh() {
  clearInterval(state.refreshTimer);
  const { autoRefresh, refreshSecs } = state.settings;
  if (!autoRefresh || !refreshSecs) return;
  state.refreshTimer = setInterval(requestRefresh, Math.max(5, refreshSecs) * 1000);
}

/* ---------- 渲染 ---------- */

function render() {
  const { showAmount, showRange, redUp, pctColor } = state.settings;
  // 名称列封顶，剩下的宽度留给末尾的弹性空白：面板拉宽时价格不会被推到屏幕另一头。
  const cols = ["minmax(92px, 172px)", "84px", "76px"];
  if (showAmount) cols.push("86px");
  cols.push("22px", "minmax(0, 1fr)");
  el.head.style.gridTemplateColumns = cols.join(" ");
  el.rows.style.setProperty("--cols", cols.join(" "));

  const hasRows = state.symbols.length > 0;
  el.empty.hidden = hasRows;
  el.rows.hidden = !hasRows;
  el.head.hidden = !hasRows;
  // 关掉成交额时表头这一格也要一起消失，否则「成交额」会被挤进后面 22px 的操作列。
  el.headAmount.hidden = !showAmount;

  el.count.textContent = `${state.symbols.length} 只`;
  let delayedRows = 0;

  const html = state.symbols
    .map((entry) => {
      const quote = state.quotes.get(entry.symbol);
      const name = escapeHtml(quote?.name || entry.name || entry.symbol);
      const code = escapeHtml(entry.symbol.slice(2));
      const price = quote ? number(quote.price) : null;
      const pct = quote ? number(quote.pct) : null;
      const change = quote ? number(quote.change) : null;
      const stale = quote?.stale === true;
      // 这一轮接口没给这只：价格沿用上一次，标「延迟」，别让数字凭空消失。
      const delayed = quote?.delayed === true;
      if (delayed) delayedRows += 1;
      // pctColor 关掉时整列不染色，与名称、现价同色同字重，只留数字本身表达涨跌。
      // 没有行情时的「—」也跟着走 mono，免得同一列里一半常规、一半加粗。
      const tone =
        pct === null
          ? pctColor
            ? "flat"
            : "mono"
          : !pctColor
            ? "mono"
            : pct > 0
              ? "up"
              : pct < 0
                ? "down"
                : "flat";
      const priceText = price === null ? "—" : money(price);
      // 昨收/停牌的标记只放在价格上，涨跌幅留空，避免同一行重复两个「昨收」。
      const pctText = pct === null ? "—" : `${pct > 0 ? "+" : ""}${pct.toFixed(2)}%`;
      const amountText = showAmount ? (quote && number(quote.amount) !== null ? bigMoney(number(quote.amount)) : "—") : "";
      const title = quote
        ? [
            `${name} ${code}`,
            price !== null ? `现价 ${money(price)}` : "",
            change !== null ? `涨跌 ${sign(change)}${change.toFixed(2)}` : "",
            maybeMoney(quote.open) ? `今开 ${maybeMoney(quote.open)}` : "",
            showRange && maybeMoney(quote.high) ? `最高 ${maybeMoney(quote.high)}` : "",
            showRange && maybeMoney(quote.low) ? `最低 ${maybeMoney(quote.low)}` : "",
            number(quote.volume) !== null ? `成交量 ${Math.round(number(quote.volume))} 手` : "",
          ]
            .filter(Boolean)
            .join(" · ")
        : `${name} ${code}`;
      return `<li class="row" data-symbol="${escapeHtml(entry.symbol)}" title="${escapeHtml(title)}">
        <span class="name"><span class="name-text">${name}</span><span class="code">${code}</span></span>
        <span class="num price${stale || delayed ? " stale" : ""}">${priceText}${delayed ? '<span class="stale-tag">延迟</span>' : stale ? '<span class="stale-tag">昨收</span>' : ""}</span>
        <span class="num pct ${tone}">${pctText}</span>
        ${showAmount ? `<span class="num amount">${amountText}</span>` : ""}
        <button class="drop" title="从自选中移除" aria-label="移除 ${name}">×</button>
      </li>`;
    })
    .join("");
  el.rows.innerHTML = html;
  el.rows.dataset.redUp = String(redUp);
  el.updated.textContent = state.updatedLabel + (delayedRows > 0 ? ` · ${delayedRows} 只延迟` : "");
}

function renderCandidates() {
  if (state.candidates.length === 0) {
    el.dropdown.hidden = true;
    return;
  }
  el.dropdown.innerHTML = state.candidates
    .map((item, i) => {
      const market = { sh: "沪", sz: "深", bj: "京" }[item.market] || item.market;
      return `<li data-index="${i}" data-symbol="${escapeHtml(item.symbol)}" data-name="${escapeHtml(item.name)}" class="${i === state.activeIndex ? "active" : ""}">
        <span class="d-name">${escapeHtml(item.name)}</span>
        <span class="d-code">${escapeHtml(item.code)}</span>
        <span class="d-market">${market}</span>
      </li>`;
    })
    .join("");
  el.dropdown.hidden = false;
}

function showCandidates(items) {
  const known = new Set(state.symbols.map((s) => s.symbol));
  state.candidates = items.filter((item) => !known.has(item.symbol));
  state.activeIndex = state.candidates.length > 0 ? 0 : -1;
  renderCandidates();
}

/* ---------- 交互 ---------- */

el.search.addEventListener("input", () => {
  const q = el.search.value.trim();
  state.searchTerm = q;
  clearTimeout(state.searchTimer);
  if (!q) {
    state.candidates = [];
    renderCandidates();
    return;
  }
  state.searchTimer = setTimeout(() => post({ op: "search", q }), 260);
});

el.search.addEventListener("keydown", (event) => {
  const n = state.candidates.length;
  if (event.key === "ArrowDown" && n > 0) {
    event.preventDefault();
    state.activeIndex = (state.activeIndex + 1) % n;
    renderCandidates();
  } else if (event.key === "ArrowUp" && n > 0) {
    event.preventDefault();
    state.activeIndex = (state.activeIndex - 1 + n) % n;
    renderCandidates();
  } else if (event.key === "Enter") {
    event.preventDefault();
    const pick = state.candidates[state.activeIndex] || state.candidates[0];
    if (pick) addSymbol(pick.symbol, pick.name);
  } else if (event.key === "Escape") {
    state.candidates = [];
    renderCandidates();
  }
});

el.search.addEventListener("blur", () => {
  // 让候选的点击先落地。
  setTimeout(() => {
    state.candidates = [];
    renderCandidates();
  }, 140);
});

el.dropdown.addEventListener("mousedown", (event) => {
  const item = event.target.closest("li[data-symbol]");
  if (!item) return;
  event.preventDefault();
  addSymbol(item.dataset.symbol, item.dataset.name);
});

el.refresh.addEventListener("click", () => {
  if (state.busy) return;
  state.busy = true;
  el.refresh.classList.add("busy");
  state.updatedLabel = "刷新中…";
  render();
  requestRefresh();
});

el.rows.addEventListener("click", (event) => {
  const drop = event.target.closest(".drop");
  if (!drop) return;
  const row = drop.closest(".row");
  if (row) post({ op: "remove", symbol: row.dataset.symbol });
});

el.empty.addEventListener("click", (event) => {
  const button = event.target.closest("button[data-symbol]");
  if (button) addSymbol(button.dataset.symbol, button.dataset.name);
});

function addSymbol(symbol, name) {
  if (!symbol) return;
  post({ op: "add", symbol, name: name || symbol });
  el.search.value = "";
  state.searchTerm = "";
  state.candidates = [];
  renderCandidates();
}

/* ---------- 格式化 ---------- */

function number(value) {
  if (value === null || value === undefined) return null;
  const n = typeof value === "number" ? value : Number(value);
  return Number.isFinite(n) ? n : null;
}

function money(value) {
  return value.toLocaleString("zh-CN", { minimumFractionDigits: 2, maximumFractionDigits: 2 });
}

function bigMoney(value) {
  if (value === null) return "—";
  if (Math.abs(value) >= 1e8) return `${(value / 1e8).toFixed(2)} 亿`;
  if (Math.abs(value) >= 1e4) return `${(value / 1e4).toFixed(1)} 万`;
  return value.toFixed(0);
}

function maybeMoney(value) {
  const n = number(value);
  return n === null ? "" : money(n);
}

function sign(value) {
  return value > 0 ? "+" : "";
}

function clock() {
  const d = new Date();
  const pad = (n) => String(n).padStart(2, "0");
  return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

function escapeHtml(text) {
  return String(text).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
}

let noticeTimer = 0;
function notify(message) {
  el.notice.textContent = message;
  el.notice.hidden = false;
  state.busy = false;
  el.refresh.classList.remove("busy");
  clearTimeout(noticeTimer);
  noticeTimer = setTimeout(() => {
    el.notice.hidden = true;
  }, 4000);
}

function requestRefresh() {
  post({ op: "refresh" });
  // 插件可能刚好被空闲回收、消息丢了：过一会儿没回应就重新握手。
  clearTimeout(state.syncTimer);
  state.syncTimer = setTimeout(() => {
    state.busy = false;
    el.refresh.classList.remove("busy");
    post({ op: "ready" });
  }, 6000);
}

/* ---------- 启动 ---------- */

applySettings();
render();
post({ op: "ready" });

// 页面先于插件就绪时，ready 会丢：收到状态前每隔 700ms 重试，最多 5 次。
let handshakes = 0;
const hello = setInterval(() => {
  if (state.gotState || handshakes >= 5) {
    clearInterval(hello);
    return;
  }
  handshakes += 1;
  post({ op: "ready" });
}, 700);

// 设置页改完要给面板知道。插件的 60 秒心跳只在实例被回收后才触发（实例活着时会被
// 跳过，最多耽误 5 分钟），所以这里主动问：5 秒一次，切回窗口时再问一次。
// 一问一答只是读一次设置文件，代价很低；20 秒太迟钝，勾完复选框盯着列表会以为没生效。
setInterval(() => {
  if (!document.hidden) post({ op: "config" });
}, 5_000);
document.addEventListener("visibilitychange", () => {
  if (!document.hidden) post({ op: "config" });
});
