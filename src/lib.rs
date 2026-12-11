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
    /// 这一轮没拿到价，沿用的是上一次的价格（接口漏返回、备用源也失败）。
    delayed: bool,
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

    /// 拉一轮行情并推给面板；东财为主，哪只没价就单独补哪只。
    fn refresh(&mut self) {
        self.ensure_loaded();
        if self.entries.is_empty() {
            self.quotes.clear();
            self.send_quotes();
            return;
        }
        let mut round = fetch_eastmoney(&self.entries).unwrap_or_default();
        // 缺价要按「只」算：东财完全可能给 A 现价、却把 B 的 f2 留成 "-" 甚至整只不返回。
        // 只要还有一只没有现价，就拿腾讯单独补这几只 —— 不能等全部缺价才补，否则
        // 一条有效行情就会把其他行的兜底一起关掉。
        let missing = missing_entries(&round, &self.entries);
        if !missing.is_empty() {
            if let Ok(fallback) = fetch_tencent(&missing) {
                round = merge(round, fallback, &self.entries);
            }
        }
        if round.is_empty() && self.quotes.is_empty() {
            self.send_error("行情接口没有返回数据，稍后重试");
            return;
        }
        // 推给面板的一定是整份快照：接口这轮漏了谁，就用上一轮的值顶上并标 delayed。
        self.quotes = snapshot(&self.entries, round, &self.quotes);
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
                delayed: false,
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
        out.extend(parse_tencent(&String::from_utf8_lossy(&response.body), chunk));
    }
    Ok(out)
}

/// 把腾讯正文里属于 `chunk` 的每一段解成行情。
///
/// 正文形如 `v_sz002272="…";\nv_sz002368="…";\n` —— 每条之间是 `;\n`，所以第 2 条起 key
/// 前面带着换行。不 trim 就只有第一只能匹配上：东财一轮失败时，列表里只剩最上面那只有价，
/// 其余永远补不上，一直挂在「延迟」上。
fn parse_tencent(body: &str, chunk: &[Entry]) -> Vec<Quote> {
    let mut out = Vec::new();
    for line in body.split(';') {
        let Some(eq) = line.find('=') else { continue };
        let Some(symbol) = line[..eq].trim().strip_prefix("v_") else { continue };
        let rest = &line[eq + 1..];
        let payload = rest.trim().trim_matches('"');
        let parts: Vec<&str> = payload.split('~').collect();
        if parts.len() < 35 {
            continue;
        }
        let Some(entry) = chunk.iter().find(|e| e.symbol == symbol) else {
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
            delayed: false,
        });
    }
    out
}

/// 这一轮还拿不到现价的自选：主源整只没返回，或只给了昨收这类静态字段。
///
/// 判断粒度是单只，不是整批 —— 一只有效行情不该让其他行失去兜底。
fn missing_entries(quotes: &[Quote], entries: &[Entry]) -> Vec<Entry> {
    entries
        .iter()
        .filter(|entry| {
            !quotes
                .iter()
                .any(|q| q.symbol == entry.symbol && q.price.is_some())
        })
        .cloned()
        .collect()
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

/// 把这一轮的结果补齐成整份快照。
///
/// 接口不保证每轮都把每只都返回：主源可能少了某只，备用源也可能失败。缺的行沿用上一次
/// 拿到的价格并标 `delayed`，面板据此显示「延迟」而不是让价格凭空消失；从没拿到过的
/// 才留空价（显示 `—`）。行数永远是自选的行数，不多不少。
fn snapshot(entries: &[Entry], round: Vec<Quote>, previous: &[Quote]) -> Vec<Quote> {
    entries
        .iter()
        .map(|entry| {
            let fresh = round.iter().find(|q| q.symbol == entry.symbol);
            let carried = previous
                .iter()
                .find(|q| q.symbol == entry.symbol && q.price.is_some())
                .map(|old| {
                    let mut quote = old.clone();
                    quote.delayed = true;
                    quote
                });
            match fresh {
                // 这一轮真拿到了价：用新值。
                Some(quote) if quote.price.is_some() => quote.clone(),
                // 这一轮只给了静态字段（昨收）：有旧价就顶上去，没有就如实显示昨收。
                Some(quote) => carried.unwrap_or_else(|| quote.clone()),
                // 整只没返回：沿用上一次的价，没有就留空价。
                // 「延迟」说的是「这个是上一次的价」，从没拿到过价就没得延迟，空着即可。
                None => carried.unwrap_or_else(|| Quote {
                    symbol: entry.symbol.clone(),
                    name: entry.name.clone(),
                    ..Quote::default()
                }),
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
        r#"{{"symbol":"{}","name":"{}","price":{},"prev":{},"change":{},"pct":{},"open":{},"high":{},"low":{},"volume":{},"amount":{},"stale":{},"delayed":{}}}"#,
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
        q.stale,
        q.delayed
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

    /* ---------- 备用行情按只补齐 ---------- */

    use openidea_plugin::HttpResponse;

    fn two_entries() -> Vec<Entry> {
        vec![
            Entry { symbol: "sh600519".into(), name: "贵州茅台".into() },
            Entry { symbol: "sz000001".into(), name: "平安银行".into() },
        ]
    }

    /// 装上只给三个行情域名的 mock，并交出一份自选（绕开写盘）。
    fn plugin_with(entries: Vec<Entry>) -> StockWatch {
        let mut plugin = StockWatch::default();
        plugin.ensure_loaded();
        plugin.entries = entries;
        plugin.quotes.clear();
        plugin
    }

    fn net_host(
        handler: impl Fn(&HttpRequest) -> Result<HttpResponse, Error> + 'static,
    ) -> MockHost {
        let host = MockHost::install().with_capabilities(&[
            "net:push2.eastmoney.com",
            "net:qt.gtimg.cn",
            "net:smartbox.gtimg.cn",
        ]);
        host.on_fetch(handler);
        host
    }

    fn ok_text(body: String) -> Result<HttpResponse, Error> {
        Ok(HttpResponse { status: 200, headers: vec![], body: body.into_bytes() })
    }

    /// 东财 `data.diff` 里的一行；`price` 传 `"-"` 就是「只有昨收」。
    fn em_row(code: &str, market: f64, price: &str, prev: f64) -> serde_json::Value {
        serde_json::json!({
            "f2": price, "f3": "-", "f4": "-", "f5": 1200, "f6": 240000,
            "f12": code, "f13": market, "f14": "", "f15": "-", "f16": "-", "f17": "-", "f18": prev
        })
    }

    /// 腾讯 `v_<symbol>="1~名称~代码~现价~昨收~…"`，凑够解析器要的 35 段。
    ///
    /// 每条之间必须是 `;\n` —— 真实接口就是这么回的，用 `;` 拼会把这个坑盖掉。
    fn tx_body(rows: &[(&str, &str, &str)]) -> String {
        rows.iter()
            .map(|(symbol, price, prev)| {
                let mut parts: Vec<String> = vec![
                    "1".into(),
                    "股票".into(),
                    symbol[2..].to_owned(),
                    (*price).into(),
                    (*prev).into(),
                    (*price).into(),
                    "1200".into(),
                ];
                while parts.len() < 29 {
                    parts.push("-".into());
                }
                // 14 位时间戳后面紧跟涨跌、涨跌幅、最高、最低。
                parts.push("20261211150000".into());
                for value in ["0.00", "0.00", "0.00", "0.00"] {
                    parts.push(value.into());
                }
                while parts.len() < 35 {
                    parts.push("-".into());
                }
                format!("v_{symbol}=\"{}\";\n", parts.join("~"))
            })
            .collect()
    }

    /// 面板收到的最后一条推送，当成 JSON 读。
    fn last_push(host: &MockHost) -> serde_json::Value {
        let (view, text) = host.view_messages().pop().expect("一条推送");
        assert_eq!(view, VIEW);
        serde_json::from_str(&text).expect("推送是 JSON")
    }

    fn price_of(push: &serde_json::Value, symbol: &str) -> Option<f64> {
        push.get("items")?
            .as_array()?
            .iter()
            .find(|q| q.get("symbol").and_then(|s| s.as_str()) == Some(symbol))?
            .get("price")?
            .as_f64()
    }

    fn delayed_of(push: &serde_json::Value, symbol: &str) -> Option<bool> {
        push.get("items")?
            .as_array()?
            .iter()
            .find(|q| q.get("symbol").and_then(|s| s.as_str()) == Some(symbol))?
            .get("delayed")?
            .as_bool()
    }

    fn symbols_returned(host: &MockHost) -> Vec<String> {
        host.requests()
            .iter()
            .map(|r| r.url.clone())
            .collect()
    }

    /// 东财给了 A 现价、B 只有 `f2: "-"`：B 必须用腾讯补上，A 的东财价不能被动。
    #[test]
    fn refresh_fills_the_symbol_that_has_no_primary_price() {
        let host = net_host(|req| {
            if req.url.starts_with("https://push2.eastmoney.com") {
                let body = serde_json::json!({ "data": { "diff": [
                    em_row("600519", 1.0, "100.0", 99.0),
                    em_row("000001", 0.0, "-", 20.0),
                ]}});
                return ok_text(body.to_string());
            }
            if req.url.starts_with("https://qt.gtimg.cn") {
                return ok_text(tx_body(&[("sz000001", "21.0", "20.0")]));
            }
            panic!("不该请求 {}", req.url);
        });
        let mut plugin = plugin_with(two_entries());
        let ctx = host.invocation();
        plugin.handle(VIEW, ViewEvent::Message(r#"{"op":"refresh"}"#.to_owned()), &ctx).unwrap();

        let push = last_push(&host);
        assert_eq!(price_of(&push, "sh600519"), Some(100.0), "A 的东财价要原样保留");
        assert_eq!(price_of(&push, "sz000001"), Some(21.0), "B 缺现价，要用腾讯补齐");

        // 兜底只问缺的那一只，不把整张自选再抓一遍。
        let tx: Vec<String> = symbols_returned(&host)
            .into_iter()
            .filter(|url| url.starts_with("https://qt.gtimg.cn"))
            .collect();
        assert_eq!(tx.len(), 1, "{tx:?}");
        assert!(tx[0].contains("sz000001") && !tx[0].contains("sh600519"), "{}", tx[0]);
    }

    /// 东财整轮失败（连接被掐断是常事）：腾讯一段正文就够，三只都必须拿到价。
    ///
    /// 正文里第 2 条起 key 前面带换行，曾经只有第一条能匹配上 —— 表现就是「只有最上面
    /// 那只有价，下面两只一直显示延迟」。
    #[test]
    fn fallback_fills_every_symbol_from_one_tencent_response() {
        let host = net_host(|req| {
            if req.url.starts_with("https://push2.eastmoney.com") {
                return Err(Error::Failed("连接被重置".to_owned()));
            }
            if req.url.starts_with("https://qt.gtimg.cn") {
                return ok_text(tx_body(&[
                    ("sz002272", "12.56", "13.95"),
                    ("sz002368", "12.35", "12.59"),
                    ("sz002384", "72.79", "74.43"),
                ]));
            }
            panic!("不该请求 {}", req.url);
        });
        let mut plugin = plugin_with(three_entries());
        let ctx = host.invocation();
        plugin.handle(VIEW, ViewEvent::Message(r#"{"op":"refresh"}"#.to_owned()), &ctx).unwrap();

        let push = last_push(&host);
        assert_eq!(price_of(&push, "sz002272"), Some(12.56));
        assert_eq!(price_of(&push, "sz002368"), Some(12.35), "第 2 只要能解析");
        assert_eq!(price_of(&push, "sz002384"), Some(72.79), "第 3 只要能解析");
        for symbol in ["sz002272", "sz002368", "sz002384"] {
            assert_eq!(delayed_of(&push, symbol), Some(false), "{symbol} 有实时价就不该标延迟");
        }
    }

    /// 腾讯正文用 `\r\n` 分隔时同样要认。
    #[test]
    fn fallback_trims_crlf_between_tencent_lines() {
        let body = tx_body(&[("sz002272", "12.56", "13.95"), ("sz002368", "12.35", "12.59")])
            .replace('\n', "\r\n");
        let quotes = parse_tencent_body(&body, &three_entries());
        assert_eq!(quotes.len(), 2, "{quotes:?}");
        assert_eq!(quotes[1].symbol, "sz002368");
    }

    /// 拿一段腾讯正文走一遍解析（只测解析本身，不发请求）。
    fn parse_tencent_body(body: &str, entries: &[Entry]) -> Vec<Quote> {
        parse_tencent(body, entries)
    }

    /// 东财整只没返回 B：同样要补，不能因为 A 有价就跳过。
    #[test]
    fn refresh_fills_a_symbol_the_primary_response_omits() {
        let host = net_host(|req| {
            if req.url.starts_with("https://push2.eastmoney.com") {
                let body = serde_json::json!({ "data": { "diff": [
                    em_row("600519", 1.0, "101.0", 99.0),
                ]}});
                return ok_text(body.to_string());
            }
            if req.url.starts_with("https://qt.gtimg.cn") {
                return ok_text(tx_body(&[("sz000001", "20.5", "20.0")]));
            }
            panic!("不该请求 {}", req.url);
        });
        let mut plugin = plugin_with(two_entries());
        let ctx = host.invocation();
        plugin.handle(VIEW, ViewEvent::Message(r#"{"op":"refresh"}"#.to_owned()), &ctx).unwrap();

        let push = last_push(&host);
        assert_eq!(price_of(&push, "sh600519"), Some(101.0));
        assert_eq!(price_of(&push, "sz000001"), Some(20.5), "没返回的行也要兜底");
    }

    /// 两只都缺价时（盘前／限流），腾讯那一次请求就把两只一起带上。
    #[test]
    fn refresh_asks_the_fallback_once_for_every_priceless_symbol() {
        let host = net_host(|req| {
            if req.url.starts_with("https://push2.eastmoney.com") {
                let body = serde_json::json!({ "data": { "diff": [
                    em_row("600519", 1.0, "-", 99.0),
                    em_row("000001", 0.0, "-", 20.0),
                ]}});
                return ok_text(body.to_string());
            }
            if req.url.starts_with("https://qt.gtimg.cn") {
                return ok_text(tx_body(&[("sh600519", "98.0", "99.0"), ("sz000001", "20.1", "20.0")]));
            }
            panic!("不该请求 {}", req.url);
        });
        let mut plugin = plugin_with(two_entries());
        let ctx = host.invocation();
        plugin.handle(VIEW, ViewEvent::Message(r#"{"op":"refresh"}"#.to_owned()), &ctx).unwrap();

        let push = last_push(&host);
        assert_eq!(price_of(&push, "sh600519"), Some(98.0));
        assert_eq!(price_of(&push, "sz000001"), Some(20.1));
        let tx: Vec<String> = symbols_returned(&host)
            .into_iter()
            .filter(|url| url.starts_with("https://qt.gtimg.cn"))
            .collect();
        assert_eq!(tx.len(), 1, "缺两只也只请求一次：{tx:?}");
        assert!(tx[0].contains("sh600519") && tx[0].contains("sz000001"), "{}", tx[0]);
    }

    /* ---------- 快照必须覆盖整张自选 ---------- */

    fn three_entries() -> Vec<Entry> {
        vec![
            Entry { symbol: "sz002272".into(), name: "川润股份".into() },
            Entry { symbol: "sz002368".into(), name: "太极股份".into() },
            Entry { symbol: "sz002384".into(), name: "东山精密".into() },
        ]
    }

    fn priced(symbol: &str, name: &str, price: f64) -> Quote {
        Quote { symbol: symbol.into(), name: name.into(), price: Some(price), ..Quote::default() }
    }

    /// 东财这轮只回第一只、备用源又失败：其余各项必须沿用上一轮的价并标 delayed，
    /// 不能让面板把价格清空（用户报的就是「只剩最上面一只有价」）。
    #[test]
    fn refresh_keeps_prices_the_round_could_not_fill() {
        let host = net_host(|req| {
            if req.url.starts_with("https://push2.eastmoney.com") {
                let body = serde_json::json!({ "data": { "diff": [
                    em_row("002272", 0.0, "12.56", 13.95),
                ]}});
                return ok_text(body.to_string());
            }
            if req.url.starts_with("https://qt.gtimg.cn") {
                return Err(Error::Failed("备用行情超时".to_owned()));
            }
            panic!("不该请求 {}", req.url);
        });
        let mut plugin = plugin_with(three_entries());
        plugin.quotes = vec![
            priced("sz002272", "川润股份", 12.40),
            priced("sz002368", "太极股份", 12.35),
            priced("sz002384", "东山精密", 73.22),
        ];
        let ctx = host.invocation();
        plugin.handle(VIEW, ViewEvent::Message(r#"{"op":"refresh"}"#.to_owned()), &ctx).unwrap();

        let push = last_push(&host);
        assert_eq!(push["items"].as_array().unwrap().len(), 3, "快照要覆盖整张自选");
        assert_eq!(price_of(&push, "sz002272"), Some(12.56), "这轮拿到的用新价");
        assert_eq!(delayed_of(&push, "sz002272"), Some(false));
        assert_eq!(price_of(&push, "sz002368"), Some(12.35), "没返回的沿用上一轮");
        assert_eq!(delayed_of(&push, "sz002368"), Some(true), "沿用的要标 delayed");
        assert_eq!(price_of(&push, "sz002384"), Some(73.22));
        assert_eq!(delayed_of(&push, "sz002384"), Some(true));
    }

    /// 从没拿到过价的股票也要占一行（空价），不能从快照里消失。
    ///
    /// 但别标「延迟」：延迟的意思是「这一轮用的是上一次的价」，从没有过价就没得延迟，
    /// 面板只显示一个「—」。
    #[test]
    fn snapshot_never_drops_a_watchlist_row() {
        let entries = three_entries();
        let snapshot = snapshot(&entries, vec![priced("sz002272", "川润股份", 12.56)], &[]);
        assert_eq!(snapshot.len(), entries.len());
        assert_eq!(snapshot[0].price, Some(12.56));
        assert!(snapshot[1].price.is_none(), "{:?}", snapshot[1]);
        assert!(!snapshot[1].delayed, "没有旧价就不是延迟");
        assert_eq!(snapshot[2].symbol, "sz002384");
    }

    /// 两个源都失败、之前也没价：这时候才该报错，而不是推一份空快照。
    #[test]
    fn refresh_reports_an_error_only_when_there_is_nothing_at_all() {
        let host = net_host(|req| {
            if req.url.starts_with("https://push2.eastmoney.com")
                || req.url.starts_with("https://qt.gtimg.cn")
            {
                return Err(Error::Failed("连不上".to_owned()));
            }
            panic!("不该请求 {}", req.url);
        });
        let mut plugin = plugin_with(two_entries());
        let ctx = host.invocation();
        plugin.handle(VIEW, ViewEvent::Message(r#"{"op":"refresh"}"#.to_owned()), &ctx).unwrap();
        let (_, text) = host.view_messages().pop().expect("一条推送");
        let msg: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(msg["op"], "error");
    }
}
