//! 5h / 7d quota, and this 7d window's API-equivalent spend on this machine.

use crate::ansi::{bold, by_load, cyan, dim, yellow};
use crate::fmt::{fmt_k, fmt_usd};
use crate::js::{self, HOUR_MS, MINUTE_MS};
use crate::paths;
use crate::store::{read_json, write_json_atomic};
use chrono::{Local, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub fn parse_reset_ms(v: Option<&Value>) -> f64 {
    match v {
        None | Some(Value::Null) => f64::NAN,
        Some(Value::Number(n)) => {
            let x = n.as_f64().unwrap_or(f64::NAN);
            if x < 1e12 {
                x * 1000.0
            } else {
                x
            }
        }
        Some(Value::String(s)) if s.is_empty() => f64::NAN,
        Some(other) => {
            let s = js::to_string(other);
            let s = s.trim();
            let mut parts = s.splitn(2, '.');
            let int = parts.next().unwrap_or("");
            let frac = parts.next();
            let numeric = !int.is_empty()
                && int.bytes().all(|b| b.is_ascii_digit())
                && frac.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()));
            if numeric {
                let x = js::parse_number(s);
                if x < 1e12 {
                    x * 1000.0
                } else {
                    x
                }
            } else {
                js::parse_date_str(s)
            }
        }
    }
}

/// Countdown to a reset: "1d20h", "3h29m", "12m".
pub fn until_reset(v: Option<&Value>) -> String {
    let t = parse_reset_ms(v);
    if !t.is_finite() {
        return String::new();
    }
    let ms = t - js::now_ms();
    if ms <= 0.0 {
        return String::new();
    }
    let total_min = (ms / 60_000.0).floor().max(1.0) as u64;
    let d = total_min / (60 * 24);
    let h = (total_min % (60 * 24)) / 60;
    let m = total_min % 60;
    if d >= 1 {
        format!("{d}d{h}h")
    } else if h > 0 {
        format!("{h}h{m:02}m")
    } else {
        format!("{m}m")
    }
}

pub fn has_window(w: Option<&Value>) -> bool {
    js::truthy(w) && js::as_number(js::get(w, &["used_percentage"])).is_some()
}

fn write_quota_cache(rl: &Value) {
    if !has_window(rl.get("five_hour")) && !has_window(rl.get("seven_day")) {
        return;
    }
    let mut m = rl.as_object().cloned().unwrap_or_default();
    m.insert("cached_at".into(), js::json_num(js::now_ms()));
    write_json_atomic(&paths::quota_cache(), &Value::Object(m));
}

/// The usage cache CCometixLine's own usage segment writes.
fn from_ccline_api_cache(raw: Option<Value>) -> Option<Value> {
    let raw = raw?;
    let raw = raw.as_object()?;
    let mut rl = Map::new();
    let window = |pct: &str, reset: &str| {
        let mut w = Map::new();
        w.insert("used_percentage".into(), raw.get(pct).cloned().unwrap_or(Value::Null));
        if let Some(r) = raw.get(reset) {
            w.insert("resets_at".into(), r.clone());
        }
        Value::Object(w)
    };
    if js::as_number(raw.get("five_hour_utilization")).is_some() {
        rl.insert("five_hour".into(), window("five_hour_utilization", "five_hour_resets_at"));
    }
    if js::as_number(raw.get("seven_day_utilization")).is_some() {
        rl.insert("seven_day".into(), window("seven_day_utilization", "resets_at"));
    }
    if rl.is_empty() {
        None
    } else {
        Some(Value::Object(rl))
    }
}

/// Account-wide 5h/7d: stdin first, then the last stdin snapshot, then the ccline usage cache.
pub fn resolve_rate_limits(stdin_rl: Option<&Value>) -> Option<Value> {
    if let Some(rl) = stdin_rl {
        if has_window(rl.get("five_hour")) || has_window(rl.get("seven_day")) {
            write_quota_cache(rl);
            return Some(rl.clone());
        }
    }
    let cached = read_json(&paths::quota_cache());
    if let Some(c) = &cached {
        if has_window(c.get("five_hour")) || has_window(c.get("seven_day")) {
            return cached;
        }
    }
    from_ccline_api_cache(read_json(&paths::ccline_api_cache()))
}

// ---- this window's spend ----

const SEVEN_DAYS_MS: f64 = 7.0 * 24.0 * HOUR_MS;
const WEEK_SCAN_EVERY_MS: f64 = MINUTE_MS;
// Bumped when week-spend.json changes shape, or when what is counted or its
// price changes; an older file is rebuilt.
const WEEK_SPEND_VERSION: u32 = 3;
// Bytes read in one scan while catching up, over all files.
const WEEK_READ_CAP: u64 = 32 * 1024 * 1024;

/// USD per million tokens: input, output, cache read. Cache writes: 5 min 1.25x input, 1 h 2x.
/// https://platform.claude.com/docs/en/about-claude/pricing, checked 2026-12-22.
const PRICES: &[(&str, [f64; 3])] = &[
    ("claude-fable-5-2", [8.0, 40.0, 0.2]),
    ("claude-opus-5-6", [4.0, 20.0, 0.2]),
    ("claude-sonnet-5-6", [2.0, 10.0, 0.1]),
    ("claude-sonnet-5-5", [2.0, 10.0, 0.1]),
    ("claude-sonnet-4-6", [3.0, 15.0, 0.3]),
    ("claude-fable-5-1", [10.0, 50.0, 0.25]),
    ("claude-haiku-5-5", [0.1, 0.5, 0.01]),
    ("claude-haiku-4-5", [1.0, 5.0, 0.1]),
    ("claude-opus-5-5", [4.0, 20.0, 0.2]),
    ("claude-opus-4-8", [5.0, 25.0, 0.5]),
    ("claude-opus-4-7", [5.0, 25.0, 0.5]),
    ("claude-opus-4-6", [5.0, 25.0, 0.5]),
    ("claude-sonnet-5", [2.0, 10.0, 0.2]),
    ("claude-fable-5", [10.0, 50.0, 1.0]),
    ("claude-opus-5", [5.0, 25.0, 0.5]),
];

/// "claude-opus-5-6-20261201" as ("opus", 5, 6); no minor version is 0.
fn model_version(m: &str) -> Option<(&str, u32, u32)> {
    let mut it = m.strip_prefix("claude-")?.split('-');
    let family = it.next()?;
    let major = it.next()?.parse().ok()?;
    // A longer number is the release date.
    let minor = it.next().filter(|s| s.len() <= 2).and_then(|s| s.parse().ok()).unwrap_or(0);
    Some((family, major, minor))
}

/// The model's row in PRICES. A version newer than the table takes the row of
/// the closest older one of its family and major version, the best guess until
/// the table is updated.
fn price_row(m: &str) -> Option<&'static (&'static str, [f64; 3])> {
    let (family, major, minor) = model_version(m)?;
    PRICES
        .iter()
        .filter_map(|row| Some((model_version(row.0)?, row)))
        .filter(|((f, ma, mi), _)| *f == family && *ma == major && *mi <= minor)
        .max_by_key(|((_, _, mi), _)| *mi)
        .map(|(_, row)| row)
}

/// API list price of one response's usage, or None for a model PRICES does not cover.
pub fn usage_cost(model: Option<&Value>, u: &Value) -> Option<f64> {
    let m = model.filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default().to_lowercase();
    let m = m.split('[').next().unwrap_or("");
    let &(key, prices) = price_row(m)?;
    let [mut p_in, mut p_out, mut p_read] = prices;
    let n = |k: &str| js::number_or0(u.get(k));
    let inp = n("input_tokens");
    let out = n("output_tokens");
    let read = n("cache_read_input_tokens");
    let cc = u.get("cache_creation");
    let (w5, w1) = if js::truthy(cc) {
        (
            js::number_or0(js::get(cc, &["ephemeral_5m_input_tokens"])),
            js::number_or0(js::get(cc, &["ephemeral_1h_input_tokens"])),
        )
    } else {
        (n("cache_creation_input_tokens"), 0.0)
    };
    // Claude Haiku 5.5 costs more for prompts over 100K tokens.
    if key == "claude-haiku-5-5" && inp + read + w5 + w1 > 100_000.0 {
        (p_in, p_out, p_read) = (0.5, 2.5, 0.05);
    }
    // Fast mode costs twice as much, cache reads and writes included.
    if u.get("speed").and_then(Value::as_str) == Some("fast") {
        (p_in, p_out, p_read) = (p_in * 2.0, p_out * 2.0, p_read * 2.0);
    }
    let searches = js::number_or0(js::get(Some(u), &["server_tool_use", "web_search_requests"]));
    Some((inp * p_in + out * p_out + read * p_read + w5 * 1.25 * p_in + w1 * 2.0 * p_in) / 1e6 + searches * 0.01)
}

/// All tokens of one response: input, output, cache reads and cache writes.
fn usage_tokens(u: &Value) -> f64 {
    ["input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"]
        .iter()
        .map(|k| js::number_or0(u.get(*k)))
        .sum()
}

/// The .jsonl files in a subagents folder and below: a workflow keeps its
/// agents in subagents/workflows/<run>/.
fn list_subagents(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(ents) = fs::read_dir(dir) else { return };
    for e in ents.flatten() {
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            list_subagents(&e.path(), out);
        } else if e.file_name().to_string_lossy().ends_with(".jsonl") {
            out.push(e.path());
        }
    }
}

/// Every transcript and subagent file under ~/.claude/projects.
fn list_transcripts(projects: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(dirs) = fs::read_dir(projects) else { return out };
    for d in dirs.flatten() {
        if !d.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(ents) = fs::read_dir(d.path()) else { continue };
        for e in ents.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let name = e.file_name();
            if ft.is_file() && name.to_string_lossy().ends_with(".jsonl") {
                out.push(e.path());
            } else if ft.is_dir() {
                list_subagents(&e.path().join("subagents"), &mut out);
            }
        }
    }
    out
}

#[derive(Serialize, Deserialize)]
struct FileState {
    off: u64,
}

#[derive(Serialize, Deserialize)]
struct WeekState {
    v: u32,
    window: i64,
    total: f64,
    tokens: f64,
    #[serde(rename = "scannedAt")]
    scanned_at: f64,
    behind: bool,
    files: HashMap<String, FileState>,
    /// The cost and tokens counted for each message id in this window.
    seen: HashMap<String, (f64, f64)>,
}

pub struct Week {
    pub usd: f64,
    pub tokens: f64,
    pub behind: bool,
}

/// Adds the cost and tokens of responses in complete lines from the window's
/// start, once per message id. A message has several records, and a forked
/// conversation repeats the messages it was forked from, some with a usage of
/// 0; the largest figure counts, whichever file is read first.
fn tally_spend(text: &str, start: f64, st: &mut WeekState) {
    for line in text.split('\n') {
        if !line.contains("\"usage\"") {
            continue;
        }
        let Ok(r) = serde_json::from_str::<Value>(line) else { continue };
        let m = r.get("message");
        let id = js::get(m, &["id"]);
        let usage = js::get(m, &["usage"]);
        if r.get("type").and_then(Value::as_str) != Some("assistant") || !js::truthy(id) || !js::truthy(usage) {
            continue;
        }
        let model = js::get(m, &["model"]);
        if model.and_then(Value::as_str) == Some("<synthetic>") {
            continue;
        }
        let ts = js::date_parse(r.get("timestamp"));
        if ts.is_nan() || ts < start {
            continue;
        }
        let (Some(id), Some(usage)) = (id.and_then(Value::as_str), usage) else { continue };
        let Some(c) = usage_cost(model, usage) else { continue };
        let n = usage_tokens(usage);
        let chars: Vec<char> = id.chars().collect();
        let tag: String = chars[chars.len().saturating_sub(12)..].iter().collect();
        let e = st.seen.entry(tag).or_insert((0.0, 0.0));
        st.total += (c - e.0).max(0.0);
        st.tokens += (n - e.1).max(0.0);
        *e = (c.max(e.0), n.max(e.1));
    }
}

fn read_bytes(file: &Path, start: u64, len: u64) -> std::io::Result<Vec<u8>> {
    let mut f = fs::File::open(file)?;
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity(len as usize);
    f.take(len).read_to_end(&mut buf)?;
    Ok(buf)
}

/// API-equivalent spend of all Claude Code use on this machine in the current
/// 7d window, priced from the transcripts' token usage. A scan runs at most
/// once a minute and reads only what was appended since the last one;
/// week-spend.json keeps the offsets, the ids and the total, and starts over
/// when the window resets. Transcripts leave out some requests CC pays for
/// (background compaction, for one), so the figure runs a few percent low.
pub fn week_spend(w: Option<&Value>) -> Option<Week> {
    if !has_window(w) {
        return None;
    }
    let reset = parse_reset_ms(js::get(w, &["resets_at"]));
    let now = js::now_ms();
    if reset.is_nan() || reset <= now {
        return None;
    }
    let win = js::round(reset / MINUTE_MS) as i64;
    let start = reset - SEVEN_DAYS_MS;
    let file = paths::week_spend();
    let st: Option<WeekState> = read_json(&file).and_then(|v| serde_json::from_value(v).ok());
    let mut st = match st {
        Some(s) if s.window == win && s.v == WEEK_SPEND_VERSION => s,
        _ => WeekState {
            v: WEEK_SPEND_VERSION,
            window: win,
            total: 0.0,
            tokens: 0.0,
            scanned_at: 0.0,
            behind: true,
            files: HashMap::new(),
            seen: HashMap::new(),
        },
    };
    if !st.behind && now - st.scanned_at < WEEK_SCAN_EVERY_MS {
        return Some(Week { usd: st.total, tokens: st.tokens, behind: false });
    }
    let mut budget = WEEK_READ_CAP;
    let mut behind = false;
    let projects = paths::projects();
    for file in list_transcripts(&projects) {
        let Ok(stat) = fs::metadata(&file) else { continue };
        let mtime = stat.modified().map(js::time_ms).unwrap_or(0.0);
        if mtime < start {
            continue;
        }
        let rel = file.strip_prefix(&projects).unwrap_or(&file).to_string_lossy().into_owned();
        let size = stat.len();
        let mut f = match st.files.remove(&rel) {
            Some(f) if size >= f.off => f,
            _ => FileState { off: 0 },
        };
        if size == f.off {
            st.files.insert(rel, f);
            continue;
        }
        if budget == 0 {
            behind = true;
            st.files.insert(rel, f);
            continue;
        }
        let len = (size - f.off).min(budget);
        if len < size - f.off {
            behind = true;
        }
        let Ok(buf) = read_bytes(&file, f.off, len) else {
            st.files.insert(rel, f);
            continue;
        };
        // The last line may still be being written.
        if let Some(end) = buf.iter().rposition(|&b| b == b'\n') {
            budget -= end as u64 + 1;
            tally_spend(&String::from_utf8_lossy(&buf[..=end]), start, &mut st);
            f.off += end as u64 + 1;
        }
        st.files.insert(rel, f);
    }
    st.scanned_at = now;
    st.behind = behind;
    if let Ok(v) = serde_json::to_value(&st) {
        write_json_atomic(&file, &v);
    }
    Some(Week { usd: st.total, tokens: st.tokens, behind })
}

/// Local reset time as "Wed 10:00", rounded to the minute.
fn reset_clock(t: f64) -> String {
    let ms = (js::round(t / MINUTE_MS) * MINUTE_MS) as i64;
    match Local.timestamp_millis_opt(ms).single() {
        Some(d) => d.format("%a %H:%M").to_string(),
        None => String::new(),
    }
}

/// The 5h and 7d parts, to be joined with dim(' | ').
/// A window whose reset time has passed is back at 0%: CC keeps the old figure
/// until the next request. The 7d reset shows the countdown and the local
/// weekday and time it resets, then this window's API-equivalent spend and
/// tokens, and the whole weekly limit they imply (from 5% used on, while the
/// earlier figure would be too rough):
/// "1d21h · Wed 10:00 · $651 2.3B tok/~$1.3k 4.5B tok".
pub fn fmt_quota(rl: Option<&Value>, week: Option<&Week>) -> Vec<String> {
    let mut parts = Vec::new();
    for (key, label) in [("five_hour", "5h"), ("seven_day", "7d")] {
        let w = js::get(rl, &[key]);
        if !has_window(w) {
            parts.push(format!("{label} {}", dim("--")));
            continue;
        }
        let used = js::as_number(js::get(w, &["used_percentage"])).unwrap_or(0.0);
        let resets_at = js::get(w, &["resets_at"]);
        let t = parse_reset_ms(resets_at);
        let passed = t.is_finite() && t - js::now_ms() <= 0.0;
        let pct = if passed { 0.0 } else { js::round(used) };
        let mut left = if passed { String::new() } else { until_reset(resets_at) };
        let mut spend = String::new();
        if !left.is_empty() && key == "seven_day" {
            left += &format!(" · {}", reset_clock(t));
            if let Some(week) = week {
                // Used this week in bold yellow, the estimated limit in cyan.
                spend = format!(
                    "{}{}",
                    dim(" · "),
                    bold(&yellow(&format!("{} {} tok", fmt_usd(week.usd), fmt_k(week.tokens))))
                );
                if week.behind {
                    spend += &dim("…");
                } else if used >= 5.0 {
                    let f = used / 100.0;
                    spend += &format!(
                        "{}{}",
                        dim("/"),
                        cyan(&format!("~{} {} tok", fmt_usd(week.usd / f), fmt_k(week.tokens / f)))
                    );
                }
            }
        }
        let arrow = if left.is_empty() { String::new() } else { dim(&format!("→{left}")) };
        parts.push(format!("{label} {}{arrow}{spend}", by_load(pct, &format!("{}%", js::num_str(pct)))));
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prices_match_the_version() {
        let u = json!({ "input_tokens": 1_000_000, "output_tokens": 0 });
        assert_eq!(usage_cost(Some(&json!("claude-opus-5-5[1m]")), &u), Some(4.0));
        assert_eq!(usage_cost(Some(&json!("claude-opus-5-20260101")), &u), Some(5.0));
        assert_eq!(usage_cost(Some(&json!("claude-opus-5-6")), &u), Some(4.0));
        assert_eq!(usage_cost(Some(&json!("claude-fable-5-2")), &u), Some(8.0));
        assert_eq!(usage_cost(Some(&json!("claude-opus-5-9")), &u), Some(4.0)); // not listed: as 5.6
        assert_eq!(usage_cost(Some(&json!("claude-opus-4-1")), &u), None);
        assert_eq!(usage_cost(Some(&json!("claude-opus-9")), &u), None);
        assert_eq!(usage_cost(Some(&json!("gpt-5")), &u), None);
    }

    #[test]
    fn repeated_messages_count_once_in_any_order() {
        let line = |n: u32| {
            json!({ "type": "assistant", "timestamp": "2026-12-20T00:00:00Z", "message": {
                "id": "msg_1", "model": "claude-opus-5-6", "usage": { "input_tokens": n } } })
            .to_string()
        };
        for order in [[0, 500, 1000], [1000, 0, 500]] {
            let mut st = WeekState {
                v: WEEK_SPEND_VERSION,
                window: 0,
                total: 0.0,
                tokens: 0.0,
                scanned_at: 0.0,
                behind: true,
                files: HashMap::new(),
                seen: HashMap::new(),
            };
            for n in order {
                tally_spend(&line(n), 0.0, &mut st);
            }
            assert_eq!(st.tokens, 1000.0);
            assert!((st.total - 0.004).abs() < 1e-12);
        }
    }

    #[test]
    fn fast_mode_doubles_the_price() {
        let u = json!({ "input_tokens": 1_000_000, "cache_read_input_tokens": 1_000_000, "speed": "fast" });
        assert_eq!(usage_cost(Some(&json!("claude-opus-5-6")), &u), Some(8.4));
    }

    #[test]
    fn lists_workflow_subagents() {
        let root = std::env::temp_dir().join(format!("ccline-list-{}", std::process::id()));
        let run = root.join("proj/session/subagents/workflows/wf_1");
        fs::create_dir_all(&run).unwrap();
        for f in ["proj/session.jsonl", "proj/session/subagents/agent-a.jsonl"] {
            fs::write(root.join(f), "").unwrap();
        }
        fs::write(run.join("agent-b.jsonl"), "").unwrap();
        fs::write(run.join("agent-b.meta.json"), "").unwrap();
        let n = list_transcripts(&root).len();
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(n, 3);
    }

    #[test]
    fn cache_writes_cost_more() {
        let u = json!({ "cache_creation": { "ephemeral_5m_input_tokens": 1_000_000, "ephemeral_1h_input_tokens": 1_000_000 } });
        assert_eq!(usage_cost(Some(&json!("claude-opus-5-5")), &u), Some(4.0 * 1.25 + 4.0 * 2.0));
    }

    #[test]
    fn reset_times() {
        assert_eq!(parse_reset_ms(Some(&json!(1_800_000_000))), 1_800_000_000_000.0);
        assert_eq!(parse_reset_ms(Some(&json!("1800000000"))), 1_800_000_000_000.0);
        assert!(parse_reset_ms(Some(&json!(""))).is_nan());
        assert_eq!(until_reset(Some(&json!(1.0))), "");
    }
}
