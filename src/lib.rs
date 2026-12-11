//! Stock Watch —— 底部「自选股」工具窗口。
//!
//! 页面（`web/index.html`）跑在沙箱 iframe 里，没有网络，所以行情都由本插件
//! 抓取后经 `postMessage` 推过去：
//!
//! - `smartbox.gtimg.cn/s3/`：按名称或代码搜索，返回市场、代码、名称；
//! - `push2.eastmoney.com/api/qt/ulist.np/get`：按证券代码批量取实时快照；
//! - `qt.gtimg.cn/q=`：备用行情源，东财拿不到价（盘前、限流）时补上。
//!
//! 自选列表存在插件的私有目录（`host::fs::plugin_dir()`），增删不需要任何授权；
//! 卸载插件时随目录一起删除。

use std::fmt::Write as _;

use openidea_plugin::views::{Body, View, ViewEvent, Viewport, Views};
use openidea_plugin::{
    Context, Error, Event, HttpRequest, Invocation, Plugin, host, register_plugin,
};

/// 工具窗口 id，与 `plugin.toml` 的 `[[contributes.views]]` 一致。
const VIEW: &str = "watchlist";
/// 自选文件，放在插件私有目录下。
const LIST_FILE: &str = "watchlist.json";
/// 一次行情请求最多带多少只（接口按 `secids` 批量，太长会超时）。
const BATCH: usize = 40;
/// 请求超时：宿主对事件整体限制 5 秒，留一点余量。
const TIMEOUT_MS: u32 = 4_000;
/// 搜索最多返回几条候选。
const SEARCH_LIMIT: usize = 12;

const SEARCH_URL: &str = "https://smartbox.gtimg.cn/s3/?v=2&t=all&q=";
const EM_URL: &str = "https://push2.eastmoney.com/api/qt/ulist.np/get";
/// 东财公开接口的固定 ut，缺了它会少给字段。
const EM_UT: &str = "bd1d9ddb04089700cf9c27f6f7426281";
const EM_FIELDS: &str = "f2,f3,f4,f5,f6,f12,f13,f14,f15,f16,f17,f18";
const TX_URL: &str = "https://qt.gtimg.cn/q=";

const DEFAULT_LIST: [(&str, &str); 3] = [
    ("sh600519", "贵州茅台"),
    ("sz300750", "宁德时代"),
    ("sz000001", "平安银行"),
];

/// `reveal_view` 失败时给一句能照着做的提示（设置页会把命令错误显示在按钮旁边）。
fn reveal_failed() -> Error {
    Error::Failed("打不开自选面板：请用「查看 › 工具窗口」手动显示。".to_owned())
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Entry {
    /// `sh600519` / `sz000001` / `bj430047`。
    symbol: String,
    name: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Quote {
    symbol: String,
    name: String,
    price: Option<f64>,
    prev: Option<f64>,
    change: Option<f64>,
    pct: Option<f64>,
    open: Option<f64>,
    high: Option<f64>,
    low: Option<f64>,
    /// 成交量，手。
    volume: Option<f64>,
    /// 成交额，元。
    amount: Option<f64>,
    /// 只有昨收（盘前、停牌、接口只给了静态字段）。
    stale: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct Settings {
    auto_refresh: bool,
    refresh_secs: u64,
    red_up: bool,
    /// 涨跌幅是否跟着涨跌染色；关掉后与名称、现价同色。
    pct_color: bool,
    show_amount: bool,
    show_range: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            auto_refresh: true,
            refresh_secs: 15,
            red_up: true,
            pct_color: true,
            show_amount: true,
            show_range: true,
        }
    }
}

impl Settings {
    fn read() -> Self {
        let clamp = |n: f64| n.clamp(5.0, 600.0) as u64;
        Self {
            auto_refresh: host::setting_bool("auto_refresh").unwrap_or(true),
            refresh_secs: host::setting_number("refresh_secs").map(clamp).unwrap_or(15),
            red_up: host::setting_bool("red_up").unwrap_or(true),
            pct_color: host::setting_bool("pct_color").unwrap_or(true),
            show_amount: host::setting_bool("show_amount").unwrap_or(true),
            show_range: host::setting_bool("show_range").unwrap_or(true),
        }
    }

    fn signature(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}",
            self.auto_refresh,
            self.refresh_secs,
            self.red_up,
            self.pct_color,
            self.show_amount,
            self.show_range
        )
    }

    fn json(&self) -> String {
        format!(
            r#"{{"autoRefresh":{},"refreshSecs":{},"redUp":{},"pctColor":{},"showAmount":{},"showRange":{}}}"#,
            self.auto_refresh,
            self.refresh_secs,
            self.red_up,
            self.pct_color,
            self.show_amount,
            self.show_range
        )
    }
}

#[derive(Default)]
struct StockWatch {
    entries: Vec<Entry>,
    quotes: Vec<Quote>,
    settings: Settings,
    /// 上次推给面板的设置指纹，用于心跳时发现用户在设置页改了东西。
    settings_signature: String,
    loaded: bool,
}

impl StockWatch {
    /// 首次用到时从插件私有目录读自选；读不到就给三只默认股。
    fn ensure_loaded(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        self.settings = Settings::read();
        self.settings_signature = self.settings.signature();
        self.entries = load_entries().unwrap_or_else(|| {
            DEFAULT_LIST
                .iter()
                .map(|(s, n)| Entry { symbol: (*s).to_owned(), name: (*n).to_owned() })
                .collect()
        });
    }

    fn save(&self) {
        let _ = save_entries(&self.entries);
    }

    fn send(&self, json: &str) {
        // 面板没开时发不出去，属正常。
        let _ = host::post_view_message(VIEW, json);
    }

    fn send_state(&self) {
        let list: Vec<String> = self
            .entries
            .iter()
            .map(|e| {
                format!(
                    r#"{{"symbol":"{}","name":"{}"}}"#,
                    escape(&e.symbol),
                    escape(&e.name)
                )
            })
            .collect();
        self.send(&format!(
            r#"{{"op":"state","settings":{},"symbols":[{}]}}"#,
            self.settings.json(),
            list.join(",")
        ));
        if !self.quotes.is_empty() {
            self.send_quotes();
        }
    }

    fn send_quotes(&self) {
        let items: Vec<String> = self.quotes.iter().map(quote_json).collect();
        self.send(&format!(
            r#"{{"op":"quotes","items":[{}],"source":"{}"}}"#,
            items.join(","),
            if self.quotes.iter().any(|q| q.stale) { "mixed" } else { "live" }
        ));
    }

    fn send_error(&self, message: &str) {
        self.send(&format!(r#"{{"op":"error","message":"{}"}}"#, escape(message)));
    }

    /// 只推设置。面板每 20 秒问一次，改完不必等心跳。
    fn send_settings(&self) {
        self.send(&format!(r#"{{"op":"settings","settings":{}}}"#, self.settings.json()));
    }

    /// 把内存里的设置快照与 settings.toml 对齐；真的变了返回 true。
    ///
    /// 设置页写盘不会通知插件（`on-schedule` 心跳要等实例被回收，面板开着时永远等不到），
    /// 所以每条 web 消息进来都重读一次 —— 否则 `config` 回的是激活时的旧快照，面板看起来"没生效"。
    fn sync_settings(&mut self) -> bool {
        let latest = Settings::read();
        if latest.signature() == self.settings_signature {
            return false;
        }
        self.settings = latest;
        self.settings_signature = self.settings.signature();
        true
    }

    /// 拉一轮行情并推给面板；先东方财富，缺价再补腾讯。
    fn refresh(&mut self) {
        self.ensure_loaded();
        if self.entries.is_empty() {
            self.quotes.clear();
            self.send_quotes();
            return;
        }
        let mut quotes = fetch_eastmoney(&self.entries).unwrap_or_default();
        // 东财在盘前只给静态字段：用腾讯补一次，至少显示昨收。
        if quotes.is_empty() || quotes.iter().all(|q| q.price.is_none()) {
            if let Ok(fallback) = fetch_tencent(&self.entries) {
                quotes = merge(quotes, fallback, &self.entries);
            }
        }
        if quotes.is_empty() {
            self.send_error("行情接口没有返回数据，稍后重试");
            return;
        }
        self.quotes = quotes;
        self.send_quotes();
    }

    fn add(&mut self, symbol: &str, name: &str) {
        self.ensure_loaded();
        let symbol = symbol.trim().to_ascii_lowercase();
        if symbol.len() < 4 || !is_a_share(&symbol) {
            self.send_error("只支持沪深京 A 股的代码");
            return;
        }
        if self.entries.iter().any(|e| e.symbol == symbol) {
            self.send_error("这只已经在自选里了");
            return;
        }
        let name = if name.trim().is_empty() { symbol.clone() } else { name.trim().to_owned() };
        self.entries.push(Entry { symbol, name });
        self.save();
        self.send_state();
        self.refresh();
    }

    fn remove(&mut self, symbol: &str) {
        self.ensure_loaded();
        self.entries.retain(|e| e.symbol != symbol);
        self.quotes.retain(|q| q.symbol != symbol);
        self.save();
        self.send_state();
        self.send_quotes();
    }
}

impl Plugin for StockWatch {
    fn activate(&mut self, _ctx: &Context) -> Result<(), Error> {
        self.ensure_loaded();
        Ok(())
    }

    fn run_command(
        &mut self,
        command: &str,
        _ctx: &Invocation,
        _arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        match command {
            "refresh" => {
                self.refresh();
                host::reveal_view(VIEW).map_err(|_| reveal_failed())?;
                Ok(Some("已刷新自选".to_owned()))
            }
            // 设置页的「显示自选面板」按钮走这里：面板被关掉后不用记 View 菜单。
            // 设置页是覆盖在窗口上的，按钮点完还得关掉设置才看得见面板，所以给一句提示。
            "open" => {
                host::reveal_view(VIEW).map_err(|_| reveal_failed())?;
                Ok(Some("自选面板已显示，关掉设置页就能看到。".to_owned()))
            }
            other => Err(Error::NotFound(format!("command {other}"))),
        }
    }

    fn handle_events(&mut self, events: &[Event], _ctx: &Invocation) {
        for event in events {
            if !matches!(event, Event::Scheduled) {
                continue;
            }
            // 60 秒心跳兜底：面板平时自己每 20 秒问一次设置，这里只在网页没问的空档补一下。
            self.ensure_loaded();
            if self.sync_settings() {
                self.send_state();
            }
        }
    }
}

impl Views for StockWatch {
    fn render(&mut self, _view: &str, _viewport: Option<Viewport>, _ctx: &Invocation) -> Result<View, Error> {
        // 正文由 web 页取代，这里只给一个空列表兜底。
        Ok(View::new(Body::List(Vec::new())))
    }

    fn handle(&mut self, _view: &str, event: ViewEvent, _ctx: &Invocation) -> Result<(), Error> {
        let ViewEvent::Message(text) = event else { return Ok(()) };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else { return Ok(()) };
        let field = |key: &str| value.get(key).and_then(|v| v.as_str()).unwrap_or("").to_owned();
        self.ensure_loaded();
        // 设置页改完只落盘，不通知插件；先对齐一次，下面每条回复才带得上新值。
        self.sync_settings();
        match value.get("op").and_then(|v| v.as_str()).unwrap_or("") {
            "ready" => {
                self.send_state();
                self.refresh();
            }
            // 面板轮询：设置页一改就能马上知道。心跳（on-schedule）只在插件空闲被回收后
            // 才触发，实例活着时最多要等 5 分钟，指望不上。
            "config" => self.send_settings(),
            "refresh" => self.refresh(),
            "search" => {
                let q = field("q");
                if q.trim().is_empty() {
                    return Ok(());
                }
                match search(&q, SEARCH_LIMIT) {
                    Ok(items) => {
                        let list: Vec<String> = items
                            .iter()
                            .map(|c| {
                                format!(
                                    r#"{{"symbol":"{}","code":"{}","name":"{}","market":"{}"}}"#,
                                    escape(&c.symbol),
                                    escape(&c.code),
                                    escape(&c.name),
                                    escape(&c.market)
                                )
                            })
                            .collect();
                        self.send(&format!(
                            r#"{{"op":"searchResult","q":"{}","items":[{}]}}"#,
                            escape(&q),
                            list.join(",")
                        ));
                    }
                    Err(problem) => self.send_error(&problem),
                }
            }
            "add" => self.add(&field("symbol"), &field("name")),
            "remove" => self.remove(&field("symbol")),
            _ => {}
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Candidate {
    symbol: String,
    code: String,
    name: String,
    market: String,
}

/// `smartbox.gtimg.cn/s3/` 的搜索联想。
///
/// 返回形如 `v_hint="sh~600519~\u8d35\u5dde\u8305\u53f0~gzmt~GP-A^sz~..."`：
/// 多条用 `^` 分隔，每条 `市场~代码~名称（JS 转义）~拼音~类型`。
fn search(q: &str, limit: usize) -> Result<Vec<Candidate>, String> {
    let url = format!("{SEARCH_URL}{}", url_encode(q.trim()));
    let request = HttpRequest {
        timeout_ms: Some(TIMEOUT_MS),
        ..HttpRequest::get(&url).header("Accept", "*/*")
    };
    let response = host::fetch(&request).map_err(describe_error)?;
    if response.status != 200 {
        return Err(format!("搜索接口返回 HTTP {}", response.status));
    }
    let body = String::from_utf8_lossy(&response.body);
    let mut items = parse_smartbox(&body);
    items.truncate(limit);
    Ok(items)
}

fn parse_smartbox(body: &str) -> Vec<Candidate> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(start) = rest.find("v_hint=\"") {
        let after = &rest[start + 8..];
        let Some(end) = after.find('"') else { break };
        push_hints(&after[..end], &mut out);
        rest = &after[end..];
    }
    out
}

fn push_hints(hints: &str, out: &mut Vec<Candidate>) {
    for hint in hints.split('^') {
        let parts: Vec<&str> = hint.split('~').collect();
        if parts.len() < 3 {
            continue;
        }
        let (market, code, name) = (parts[0], parts[1], parts[2]);
        let kind = parts.get(4).copied().unwrap_or("");
        // 只留 A 股（GP-A / GP-B），基金、债券、港美股先不接。
        if !matches!(market, "sh" | "sz" | "bj") || !kind.starts_with("GP") {
            continue;
        }
        let symbol = format!("{market}{code}");
        if out.iter().any(|c: &Candidate| c.symbol == symbol) {
            continue;
        }
        out.push(Candidate {
            symbol,
            code: code.to_owned(),
            name: unescape_js(name),
            market: market.to_owned(),
        });
    }
}

/// 东方财富批量快照。`data.diff` 里按 `f12` 对回自选，字段可能是数字或 `"-"`。
fn fetch_eastmoney(entries: &[Entry]) -> Result<Vec<Quote>, String> {
    let mut out = Vec::new();
    for chunk in entries.chunks(BATCH) {
        let secids: Vec<String> = chunk
            .iter()
            .map(|e| format!("{}.{}", if e.symbol.starts_with("sh") { 1 } else { 0 }, &e.symbol[2..]))
            .collect();
        let url = format!(
            "{EM_URL}?fltt=2&invt=2&ut={EM_UT}&fields={EM_FIELDS}&secids={}",
            secids.join(",")
        );
        let request = HttpRequest {
            timeout_ms: Some(TIMEOUT_MS),
            ..HttpRequest::get(&url).header("Accept", "application/json").header("Referer", "https://quote.eastmoney.com/")
        };
        let response = host::fetch(&request).map_err(describe_error)?;
        if response.status != 200 {
            return Err(format!("行情接口返回 HTTP {}", response.status));
        }
        let body = String::from_utf8_lossy(&response.body);
        let value: serde_json::Value =
            serde_json::from_str(&body).map_err(|e| format!("行情数据解析失败：{e}"))?;
        let Some(diff) = value.get("data").and_then(|d| d.get("diff")).and_then(|d| d.as_array()) else {
            continue;
        };
        for row in diff {
            let code = text_field(row, "f12");
            if code.is_empty() {
                continue;
            }
            let prefix = if number_field(row, "f13") == Some(1.0) { "sh" } else { "sz" };
            let symbol = format!("{prefix}{code}");
            let Some(entry) = chunk.iter().find(|e| e.symbol == symbol || e.symbol.ends_with(&code)) else {
                continue;
            };
            let price = number_field(row, "f2");
            let prev = number_field(row, "f18");
            let name = {
                let n = text_field(row, "f14");
                if n.is_empty() { entry.name.clone() } else { n }
            };
            out.push(Quote {
                symbol: entry.symbol.clone(),
                name,
                price,
                prev,
                change: number_field(row, "f4"),
                pct: number_field(row, "f3"),
                open: number_field(row, "f17"),
                high: number_field(row, "f15"),
                low: number_field(row, "f16"),
                volume: number_field(row, "f5"),
                amount: number_field(row, "f6"),
                stale: price.is_none() && prev.is_some(),
            });
        }
    }
    Ok(out)
}

/// 腾讯备用行情：`v_sh600519="1~贵州茅台~600519~现价~昨收~今开~成交量~..."`
fn fetch_tencent(entries: &[Entry]) -> Result<Vec<Quote>, String> {
    let mut out = Vec::new();
    for chunk in entries.chunks(BATCH) {
        let symbols: Vec<&str> = chunk.iter().map(|e| e.symbol.as_str()).collect();
        let url = format!("{TX_URL}{}", symbols.join(","));
        let request = HttpRequest { timeout_ms: Some(TIMEOUT_MS), ..HttpRequest::get(&url) };
        let response = host::fetch(&request).map_err(describe_error)?;
        if response.status != 200 {
            return Err(format!("备用行情接口返回 HTTP {}", response.status));
        }
        // 正文是 GBK：只取 ASCII 的数字段，名称用自选里的。
        let body = String::from_utf8_lossy(&response.body);
        for line in body.split(';') {
            let Some(eq) = line.find('=') else { continue };
            let head = &line[..eq];
            let rest = &line[eq + 1..];
            let payload = rest.trim().trim_matches('"');
            let parts: Vec<&str> = payload.split('~').collect();
            if parts.len() < 35 {
                continue;
            }
            let Some(entry) = chunk.iter().find(|e| e.symbol == head.trim_start_matches("v_")) else {
                continue;
            };
            let price = parse_num(parts[3]);
            let prev = parse_num(parts[4]);
            // 涨跌、涨跌幅、最高、最低紧跟 14 位时间戳。
            let stamp = parts.iter().position(|p| p.len() == 14 && p.chars().all(|c| c.is_ascii_digit()));
            let (change, pct, high, low) = match stamp {
                Some(i) => (
                    parts.get(i + 1).and_then(|v| parse_num(v)),
                    parts.get(i + 2).and_then(|v| parse_num(v)),
                    parts.get(i + 3).and_then(|v| parse_num(v)),
                    parts.get(i + 4).and_then(|v| parse_num(v)),
                ),
                None => (None, None, None, None),
            };
            let amount = parts.iter().find(|p| p.contains('/')).and_then(|p| {
                let mut it = p.split('/');
                let _ = it.next();
                let _ = it.next();
                it.next().and_then(parse_num)
            });
            out.push(Quote {
                symbol: entry.symbol.clone(),
                name: entry.name.clone(),
                price,
                prev,
                change,
                pct,
                open: parse_num(parts[5]),
                high,
                low,
                volume: parse_num(parts[6]),
                amount,
                stale: price.is_none() && prev.is_some(),
            });
        }
    }
    Ok(out)
}

/// 东财与腾讯合并：东财有价的优先，缺的用腾讯补。
fn merge(primary: Vec<Quote>, fallback: Vec<Quote>, entries: &[Entry]) -> Vec<Quote> {
    entries
        .iter()
        .filter_map(|entry| {
            let a = primary.iter().find(|q| q.symbol == entry.symbol);
            let b = fallback.iter().find(|q| q.symbol == entry.symbol);
            match (a, b) {
                (Some(x), Some(y)) => Some(if x.price.is_none() && y.price.is_some() {
                    y.clone()
                } else {
                    let mut x = x.clone();
                    if x.high.is_none() {
                        x.high = y.high;
                    }
                    if x.low.is_none() {
                        x.low = y.low;
                    }
                    if x.amount.is_none() {
                        x.amount = y.amount;
                    }
                    if x.volume.is_none() {
                        x.volume = y.volume;
                    }
                    x
                }),
                (Some(x), None) => Some(x.clone()),
                (None, Some(y)) => Some(y.clone()),
                (None, None) => None,
            }
        })
        .collect()
}

fn quote_json(q: &Quote) -> String {
    let num = |v: Option<f64>| match v {
        Some(n) => format!("{n}"),
        None => "null".to_owned(),
    };
    format!(
        r#"{{"symbol":"{}","name":"{}","price":{},"prev":{},"change":{},"pct":{},"open":{},"high":{},"low":{},"volume":{},"amount":{},"stale":{}}}"#,
        escape(&q.symbol),
        escape(&q.name),
        num(q.price),
        num(q.prev),
        num(q.change),
        num(q.pct),
        num(q.open),
        num(q.high),
        num(q.low),
        num(q.volume),
        num(q.amount),
        q.stale
    )
}

fn load_entries() -> Option<Vec<Entry>> {
    let dir = host::fs::plugin_dir().ok()?;
    let text = host::fs::read_file(&format!("{dir}/{LIST_FILE}")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let items = value.get("symbols")?.as_array()?;
    let entries: Vec<Entry> = items
        .iter()
        .filter_map(|item| {
            let symbol = item.get("symbol")?.as_str()?.to_owned();
            let name = item.get("name").and_then(|n| n.as_str()).unwrap_or("").to_owned();
            is_a_share(&symbol).then_some(Entry { symbol, name })
        })
        .collect();
    Some(entries)
}

fn save_entries(entries: &[Entry]) -> Result<(), String> {
    let dir = host::fs::plugin_dir().map_err(describe_error)?;
    let items: Vec<String> = entries
        .iter()
        .map(|e| format!(r#"{{"symbol":"{}","name":"{}"}}"#, escape(&e.symbol), escape(&e.name)))
        .collect();
    let text = format!(r#"{{"symbols":[{}]}}"#, items.join(","));
    host::fs::write_file(&format!("{dir}/{LIST_FILE}"), &text).map_err(describe_error)
}

fn is_a_share(symbol: &str) -> bool {
    if symbol.len() < 8 {
        return false;
    }
    let (market, code) = symbol.split_at(2);
    matches!(market, "sh" | "sz" | "bj") && code.len() == 6 && code.chars().all(|c| c.is_ascii_digit())
}

fn describe_error(error: Error) -> String {
    match error {
        Error::Denied(capability) => format!(
            "没有 {capability} 授权：设置 › 插件 › Stock Watch › 查看权限… 里允许后重试"
        ),
        other => format!("{other}"),
    }
}

/// 从 `{"f2":"1525.52"}` 或 `{"f2":1525.52}` 里取数；`"-"`、`null` 算缺。
fn number_field(row: &serde_json::Value, key: &str) -> Option<f64> {
    match row.get(key)? {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => parse_num(s),
        _ => None,
    }
}

fn text_field(row: &serde_json::Value, key: &str) -> String {
    match row.get(key) {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn parse_num(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.is_empty() || text == "-" {
        return None;
    }
    text.parse::<f64>().ok()
}

fn url_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            other => {
                let _ = write!(out, "%{other:02X}");
            }
        }
    }
    out
}

/// `\u8d35\u5dde` → `贵州`；`\/` 等一并还原。
fn unescape_js(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                if let Ok(n) = u32::from_str_radix(&hex, 16) {
                    if let Some(ch) = char::from_u32(n) {
                        out.push(ch);
                    }
                }
            }
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// 拼 JSON 字符串用的转义（行情名称里可能有引号、反斜杠）。
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

register_plugin!(StockWatch, views);

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    #[test]
    fn smartbox_hints_split_and_decode() {
        let body = r#"v_hint="sh~600519~\u8d35\u5dde\u8305\u53f0~gzmt~GP-A^sz~000001~\u5e73\u5b89\u94f6\u884c~payh~GP-A^hk~00600~\u7231\u82af\u5143\u667a~axyz~GP""#;
        let items = parse_smartbox(body);
        assert_eq!(items.len(), 2, "港股被过滤: {items:?}");
        assert_eq!(items[0].symbol, "sh600519");
        assert_eq!(items[0].name, "贵州茅台");
        assert_eq!(items[1].symbol, "sz000001");
        assert_eq!(items[1].name, "平安银行");
    }

    #[test]
    fn smartbox_ignores_funds_and_garbage() {
        let body = r#"v_hint="jj~000600~\u6c47\u6dfb\u5bcc~htfhjbhba~KJ-HB""#;
        assert!(parse_smartbox(body).is_empty());
        assert!(parse_smartbox("total=0").is_empty());
        assert!(parse_smartbox("").is_empty());
    }

    #[test]
    fn quotes_survive_dash_fields() {
        let row = serde_json::json!({
            "f2": "-", "f3": "-", "f4": "-", "f12": "600519", "f13": 1, "f14": "贵州茅台",
            "f17": "-", "f18": 1525.52, "f5": "-", "f6": "-"
        });
        let amount = number_field(&row, "f6");
        assert!(amount.is_none());
        let prev = number_field(&row, "f18");
        assert_eq!(prev, Some(1525.52));
        let prefix = if number_field(&row, "f13") == Some(1.0) { "sh" } else { "sz" };
        assert_eq!(prefix, "sh");
    }

    #[test]
    fn symbols_need_market_and_six_digits() {
        assert!(is_a_share("sh600519"));
        assert!(is_a_share("bj430047"));
        assert!(!is_a_share("sh60051"));
        assert!(!is_a_share("hk00600"));
        assert!(!is_a_share("600519"));
        assert!(!is_a_share("sh60051x"));
    }

    #[test]
    fn search_text_is_percent_encoded() {
        assert_eq!(url_encode("茅台"), "%E8%8C%85%E5%8F%B0");
        assert_eq!(url_encode("600519"), "600519");
    }

    #[test]
    fn json_escapes_quotes_and_controls() {
        assert_eq!(escape(r#"a"b\c"#), r#"a\"b\\c"#);
        assert_eq!(escape("a\nb"), r"a\nb");
        assert_eq!(unescape_js(r"\u8d35\u5dde"), "贵州");
        assert_eq!(unescape_js("abc"), "abc");
    }

    #[test]
    fn pct_color_toggle_changes_signature_and_payload() {
        let plain = Settings::default();
        assert!(plain.json().contains(r#""pctColor":true"#));
        let colored_off = Settings { pct_color: false, ..Settings::default() };
        assert_ne!(plain.signature(), colored_off.signature(), "心跳要能发现这一项被改了");
        assert!(colored_off.json().contains(r#""pctColor":false"#));
    }

    /// 面板每 20 秒问一次 `config`，答案必须带上设置页刚改的值。
    #[test]
    fn config_reply_carries_the_stored_settings() {
        let host = MockHost::install();
        host.set_setting("pct_color", "false");
        host.set_setting("red_up", "true");
        let mut plugin = StockWatch::default();
        plugin.ensure_loaded();
        plugin.send_settings();
        let (view, message) = host.view_messages().pop().expect("一条设置推送");
        assert_eq!(view, VIEW);
        assert!(message.contains(r#""op":"settings""#), "{message}");
        assert!(message.contains(r#""pctColor":false"#), "{message}");
        assert!(message.contains(r#""redUp":true"#), "{message}");
    }

    /// 设置页改完只落盘、不通知插件：已经在运行的实例必须在下次面板轮询时读到新值。
    /// 旧实现里 `config` 回的是激活时的快照，所以面板看起来"根本没生效"。
    #[test]
    fn settings_changed_while_running_reach_the_panel() {
        let host = MockHost::install();
        let mut plugin = StockWatch::default();
        plugin.ensure_loaded();
        plugin.send_settings();
        let before = host.view_messages().pop().expect("一条设置推送").1;
        assert!(before.contains(r#""redUp":true"#), "{before}");

        host.set_setting("red_up", "false");
        host.set_setting("show_amount", "false");
        assert!(plugin.sync_settings(), "改过的设置要能被发现");
        plugin.send_settings();
        let after = host.view_messages().pop().expect("第二条设置推送").1;
        assert!(after.contains(r#""redUp":false"#), "{after}");
        assert!(after.contains(r#""showAmount":false"#), "{after}");

        // 设置没再变就不该每 5 秒重建一次状态（页面会反复重排）。
        assert!(!plugin.sync_settings());
    }

    #[test]
    fn merging_prefers_a_price_over_a_stale_one() {
        let entries = vec![
            Entry { symbol: "sh600519".into(), name: "贵州茅台".into() },
            Entry { symbol: "sz000001".into(), name: "平安银行".into() },
        ];
        let primary = vec![Quote {
            symbol: "sh600519".into(),
            name: "贵州茅台".into(),
            prev: Some(1523.0),
            stale: true,
            ..Quote::default()
        }];
        let fallback = vec![
            Quote { symbol: "sh600519".into(), name: "贵州茅台".into(), price: Some(1525.5), ..Quote::default() },
            Quote { symbol: "sz000001".into(), name: "平安银行".into(), price: Some(12.09), ..Quote::default() },
        ];
        let merged = merge(primary, fallback, &entries);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].price, Some(1525.5), "东财没价，用腾讯的");
        assert_eq!(merged[1].price, Some(12.09));
    }
}
