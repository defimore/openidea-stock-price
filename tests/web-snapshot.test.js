"use strict";

/**
 * 面板脚本的行为回归，用 node 直接跑（不需要装依赖）：
 *
 *     node tests/web-snapshot.test.js
 *
 * 这里不模拟整个浏览器，只用一份够用的 DOM 桩把 web/app.js 跑起来，然后按插件真实
 * 的推送顺序喂消息，最后看 `#rows` 渲染出来的 HTML。重点是「整份快照」这件事：
 * 第二次只返回一只时，另一只不能再显示上一轮的价格。
 */

const fs = require("fs");
const path = require("path");

const APP = path.join(__dirname, "..", "web", "app.js");

/* ---------- 极简 DOM 桩 ---------- */

function makeElement(id) {
  return {
    id,
    hidden: false,
    textContent: "",
    innerHTML: "",
    value: "",
    dataset: {},
    style: { setProperty() {}, removeProperty() {} },
    classList: { add() {}, remove() {}, contains: () => false, toggle() {} },
    addEventListener() {},
    querySelector: () => null,
  };
}

function makeDocument() {
  const elements = new Map();
  // 表头里单独拿一格：关掉成交额时它要被单独隐藏。
  const headAmount = makeElement("head .col-amount");
  const ids = [
    "search",
    "dropdown",
    "refresh",
    "rows",
    "head",
    "empty",
    "notice",
    "count",
    "updated",
    "cadence",
  ];
  for (const id of ids) elements.set(id, makeElement(id));
  const documentElement = makeElement("html");
  return {
    elements,
    document: {
      hidden: false,
      documentElement,
      getElementById: (id) => elements.get(id) || makeElement(id),
      querySelector: (selector) =>
        selector === "#head .col-amount" ? headAmount : null,
      addEventListener() {},
    },
  };
}

const noTimer = () => 0;

/* ---------- 把 app.js 装进桩里 ---------- */

function loadPanel() {
  const dom = makeDocument();
  const posted = [];
  let onMessage = null;

  const window = {
    openidea: {
      postMessage(message) {
        posted.push(JSON.parse(message));
      },
      onMessage(callback) {
        onMessage = callback;
      },
    },
  };

  const source = fs.readFileSync(APP, "utf8");
  // app.js 是普通脚本，顶层 const 在函数体里同样成立；末尾多 return 一句把内部函数递出来。
  const factory = new Function(
    "window",
    "document",
    "setInterval",
    "clearInterval",
    "setTimeout",
    "clearTimeout",
    `${source}\nreturn { applyQuotes, applyState, render, state, el };`,
  );
  const app = factory(window, dom.document, noTimer, noTimer, noTimer, noTimer);

  return {
    app,
    posted,
    rows: dom.elements.get("rows"),
    updated: dom.elements.get("updated"),
    count: dom.elements.get("count"),
    /** 模拟插件推一条消息。 */
    push(message) {
      onMessage(JSON.stringify(message));
    },
  };
}

/* ---------- 断言 ---------- */

let failures = 0;
let checks = 0;

function check(name, condition, detail) {
  checks += 1;
  if (condition) {
    console.log(`  ok   ${name}`);
    return;
  }
  failures += 1;
  console.log(`  FAIL ${name}${detail ? `\n       ${detail}` : ""}`);
}

/** 从整段 HTML 里切出某一行的片段。 */
function rowOf(html, symbol) {
  const parts = html.split('<li class="row"');
  return parts.find((part) => part.includes(`data-symbol="${symbol}"`)) || "";
}

/* ---------- 用例 ---------- */

const SETTINGS = {
  autoRefresh: false,
  refreshSecs: 15,
  redUp: true,
  pctColor: true,
  showAmount: true,
  showRange: true,
};

const A = { symbol: "sh600519", name: "贵州茅台" };
const B = { symbol: "sz000001", name: "平安银行" };

function quote(entry, price, pct) {
  return {
    symbol: entry.symbol,
    name: entry.name,
    price,
    prev: price,
    change: 0,
    pct,
    open: price,
    high: price,
    low: price,
    volume: 1,
    amount: 1e8,
    stale: false,
  };
}

/* 1. 完整快照：两只都显示本轮价格。 */
{
  console.log("\n完整快照 → 部分快照");
  const panel = loadPanel();
  panel.push({ op: "state", settings: SETTINGS, symbols: [A, B] });
  panel.push({ op: "quotes", items: [quote(A, 100.0, 1.01), quote(B, 20.0, 0.5)] });

  const html = panel.rows.innerHTML;
  check("第一轮 A 显示 100.00", rowOf(html, A.symbol).includes("100.00"), rowOf(html, A.symbol));
  check("第一轮 B 显示 20.00", rowOf(html, B.symbol).includes("20.00"), rowOf(html, B.symbol));
  check("两行都在", html.includes(A.name) && html.includes(B.name));

  /* 2. 后端只回了 A：B 不能继续挂着 20.00 当作本轮结果。 */
  panel.push({ op: "quotes", items: [quote(A, 101.0, 2.02)] });

  const after = panel.rows.innerHTML;
  const rowB = rowOf(after, B.symbol);
  check("A 跟到本轮新价 101.00", rowOf(after, A.symbol).includes("101.00"), rowOf(after, A.symbol));
  check("B 仍留在列表里", rowB.includes(B.name), rowB);
  check("B 不再显示上一轮的 20.00", !rowB.includes("20.00"), rowB);
  check("B 的价格落回「—」", (rowB.match(/—/g) || []).length >= 1, rowB);
  check("底部时间已前进", panel.updated.textContent.endsWith("更新"), panel.updated.textContent);
}

/* 3. 快照里一只都没有：整列都要失效，而不是留着旧价。 */
{
  console.log("\n空快照");
  const panel = loadPanel();
  panel.push({ op: "state", settings: SETTINGS, symbols: [A, B] });
  panel.push({ op: "quotes", items: [quote(A, 100.0, 1.01), quote(B, 20.0, 0.5)] });
  panel.push({ op: "quotes", items: [] });

  const html = panel.rows.innerHTML;
  check("A 不再显示 100.00", !rowOf(html, A.symbol).includes("100.00"), rowOf(html, A.symbol));
  check("B 不再显示 20.00", !rowOf(html, B.symbol).includes("20.00"), rowOf(html, B.symbol));
  check("计数仍然是 2 只", panel.count.textContent === "2 只", panel.count.textContent);
}

/* 4. 回到完整快照能恢复：失效不是单向的。 */
{
  console.log("\n失效后恢复");
  const panel = loadPanel();
  panel.push({ op: "state", settings: SETTINGS, symbols: [A, B] });
  panel.push({ op: "quotes", items: [quote(A, 100.0, 1.01)] });
  panel.push({ op: "quotes", items: [quote(A, 100.0, 1.01), quote(B, 21.0, 5.0)] });
  check("B 重新出现 21.00", rowOf(panel.rows.innerHTML, B.symbol).includes("21.00"), rowOf(panel.rows.innerHTML, B.symbol));
}

/* 5. 插件说某行是「这一轮没拿到、沿用上一次」：价格还在，但要标延迟。 */
{
  console.log("\n延迟行");
  const panel = loadPanel();
  panel.push({ op: "state", settings: SETTINGS, symbols: [A, B] });
  panel.push({
    op: "quotes",
    items: [quote(A, 100.0, 1.01), { ...quote(B, 20.0, 0.5), delayed: true }],
  });
  const rowB = rowOf(panel.rows.innerHTML, B.symbol);
  check("B 的价格仍然显示 20.00", rowB.includes("20.00"), rowB);
  check("B 带「延迟」标记", rowB.includes("延迟"), rowB);
  check("A 不带延迟标记", !rowOf(panel.rows.innerHTML, A.symbol).includes("延迟"));
  check("底栏报告 1 只延迟", panel.updated.textContent.includes("1 只延迟"), panel.updated.textContent);
}

/* 6. 从没拿到过价的行：只留「—」，不要挂「延迟」——没有旧价就没得延迟。 */
{
  console.log("\n空价行");
  const panel = loadPanel();
  panel.push({ op: "state", settings: SETTINGS, symbols: [A, B] });
  panel.push({
    op: "quotes",
    items: [quote(A, 100.0, 1.01), { ...quote(B, null, null), delayed: false }],
  });
  const rowB = rowOf(panel.rows.innerHTML, B.symbol);
  check("B 的价格是「—」", rowB.includes("—"), rowB);
  check("B 不标「延迟」", !rowB.includes("延迟"), rowB);
  check("底栏不报延迟", !panel.updated.textContent.includes("延迟"), panel.updated.textContent);
}

console.log(`\n${checks - failures}/${checks} 通过`);
if (failures > 0) {
  process.exitCode = 1;
}
