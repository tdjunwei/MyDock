//! AI usage for the menu bar: how fast Claude Code and Codex are burning tokens, read from
//! their local logs (`~/.claude/projects`, `~/.codex/sessions`). Nothing is sent anywhere.
//!
//! A background thread re-reads the logs every few seconds, only the bytes appended since the
//! last pass, and keeps the last 24 hours of usage in memory.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// One model reply's tokens.
#[derive(Clone)]
struct Event {
    at: f64,
    tokens: u64,
    session: String,
}

#[derive(Clone, Default)]
struct SessionMeta {
    project: String,
    branch: String,
    model: String,
    title: String,
    agent: &'static str,
}

/// A rate limit an agent reports (Codex): used fraction, window and when it resets.
#[derive(Clone, Debug, PartialEq)]
pub struct Limit {
    pub name: String,
    pub used: f32,
    pub window_minutes: u32,
    pub resets_at: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    pub agent: &'static str,
    pub title: String,
    pub project: String,
    pub model: String,
    pub branch: String,
    pub rate: f32,
}

/// What the menu bar shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Summary {
    /// Tokens per second over the last 5 and 30 minutes.
    pub rate5: f32,
    pub rate30: f32,
    /// Tokens in the last 24 hours, and per hour (oldest first) for a small chart.
    pub day: u64,
    pub hours: Vec<u64>,
    pub limits: Vec<Limit>,
    /// Sessions that used tokens in the last 30 minutes, busiest first.
    pub sessions: Vec<Session>,
    /// Any logs at all (else the menu bar leaves the item out).
    pub present: bool,
}

impl Summary {
    /// The limit closest to running out (0..1), if an agent reports any.
    pub fn tightest(&self) -> Option<f32> {
        self.limits.iter().map(|l| l.used).fold(None, |m: Option<f32>, u| Some(m.map_or(u, |m| m.max(u))))
    }
}

pub struct AiUsage {
    pub summary: Arc<Mutex<Summary>>,
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Seconds since 1970 for "2026-12-02T05:44:12.123Z".
fn parse_time(t: &str) -> Option<f64> {
    let b = t.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |r: std::ops::Range<usize>| t.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hh, mm, ss) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let frac = t.get(19..).and_then(|r| r.strip_prefix('.')).map(|r| r.trim_end_matches('Z')).and_then(|r| format!("0.{r}").parse::<f64>().ok()).unwrap_or(0.0);
    // Days from civil (Howard Hinnant).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some((days * 86400 + hh * 3600 + mm * 60 + ss) as f64 + frac)
}

fn home() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE").map(PathBuf::from)
}

/// `.jsonl` files under `dir` changed in the last day.
fn recent_logs(dir: &Path, out: &mut Vec<PathBuf>, depth: u32) {
    let Ok(read) = std::fs::read_dir(dir) else { return };
    let cutoff = SystemTime::now() - Duration::from_secs(86400);
    for e in read.flatten() {
        let p = e.path();
        let Ok(meta) = e.metadata() else { continue };
        if meta.is_dir() {
            if depth > 0 {
                recent_logs(&p, out, depth - 1);
            }
        } else if p.extension().is_some_and(|x| x == "jsonl") && meta.modified().is_ok_and(|t| t >= cutoff) {
            out.push(p);
        }
    }
}

struct Scanner {
    /// Bytes already read of each file.
    offsets: HashMap<PathBuf, u64>,
    events: Vec<Event>,
    seen: HashSet<String>,
    sessions: HashMap<String, SessionMeta>,
    limits: HashMap<String, Limit>,
    /// Codex reports cumulative totals per session: the last one seen.
    codex_totals: HashMap<String, u64>,
}

impl Scanner {
    fn new() -> Self {
        Self { offsets: HashMap::new(), events: Vec::new(), seen: HashSet::new(), sessions: HashMap::new(), limits: HashMap::new(), codex_totals: HashMap::new() }
    }

    /// Read what was appended to `path` since the last pass.
    fn read_new(&mut self, path: &Path) -> Vec<String> {
        use std::io::{Read, Seek, SeekFrom};
        let Ok(mut f) = std::fs::File::open(path) else { return Vec::new() };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let start = self.offsets.get(path).copied().unwrap_or(0);
        if len <= start {
            if len < start {
                self.offsets.insert(path.to_path_buf(), 0);
            }
            return Vec::new();
        }
        if f.seek(SeekFrom::Start(start)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::new();
        if f.take(len - start).read_to_end(&mut buf).is_err() {
            return Vec::new();
        }
        // Only whole lines; a half-written last line is read next time.
        let end = buf.iter().rposition(|&b| b == b'\n').map(|i| i + 1).unwrap_or(0);
        self.offsets.insert(path.to_path_buf(), start + end as u64);
        String::from_utf8_lossy(&buf[..end]).lines().map(str::to_string).collect()
    }

    fn claude_line(&mut self, line: &str, cutoff: f64) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { return };
        let session = v.get("sessionId").and_then(|x| x.as_str()).unwrap_or("").to_string();
        if session.is_empty() {
            return;
        }
        let meta = self.sessions.entry(session.clone()).or_insert_with(|| SessionMeta { agent: "Claude Code", ..Default::default() });
        if let Some(cwd) = v.get("cwd").and_then(|x| x.as_str()) {
            meta.project = Path::new(cwd).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
        }
        if let Some(b) = v.get("gitBranch").and_then(|x| x.as_str()) {
            meta.branch = b.to_string();
        }
        if let Some(t) = v.get("customTitle").and_then(|x| x.as_str()) {
            meta.title = t.to_string();
        }
        if v.get("type").and_then(|x| x.as_str()) != Some("assistant") {
            return;
        }
        let Some(msg) = v.get("message") else { return };
        let Some(usage) = msg.get("usage") else { return };
        if let Some(m) = msg.get("model").and_then(|x| x.as_str()) {
            meta.model = m.trim_start_matches("claude-").to_string();
        }
        // A reply is logged once per content block with the same usage: count it once.
        let id = msg.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
        if !id.is_empty() && !self.seen.insert(id) {
            return;
        }
        let Some(at) = v.get("timestamp").and_then(|x| x.as_str()).and_then(parse_time) else { return };
        if at < cutoff {
            return;
        }
        let n = |k: &str| usage.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
        let tokens = n("input_tokens") + n("output_tokens") + n("cache_creation_input_tokens");
        if tokens > 0 {
            self.events.push(Event { at, tokens, session });
        }
    }

    fn codex_line(&mut self, line: &str, session: &str, cutoff: f64) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { return };
        let payload = v.get("payload").unwrap_or(&serde_json::Value::Null);
        let meta = self.sessions.entry(session.to_string()).or_insert_with(|| SessionMeta { agent: "Codex", ..Default::default() });
        if let Some(cwd) = payload.get("cwd").and_then(|x| x.as_str()) {
            meta.project = Path::new(cwd).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
        }
        if let Some(m) = payload.get("model").and_then(|x| x.as_str()) {
            meta.model = m.to_string();
        }
        if payload.get("type").and_then(|x| x.as_str()) != Some("token_count") {
            return;
        }
        let at = v.get("timestamp").and_then(|x| x.as_str()).and_then(parse_time).unwrap_or_else(now);
        if let Some(total) = payload.pointer("/info/total_token_usage/total_tokens").and_then(|x| x.as_u64()) {
            let last = self.codex_totals.insert(session.to_string(), total).unwrap_or(total);
            let tokens = total.saturating_sub(last);
            if tokens > 0 && at >= cutoff {
                self.events.push(Event { at, tokens, session: session.to_string() });
            }
        }
        for (key, name) in [("primary", "Codex 5h"), ("secondary", "Codex 7d")] {
            let Some(l) = payload.get("rate_limits").and_then(|r| r.get(key)) else { continue };
            let used = l.get("used_percent").and_then(|x| x.as_f64()).unwrap_or(0.0) as f32 / 100.0;
            let window = l.get("window_minutes").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
            let resets = l.get("resets_in_seconds").and_then(|x| x.as_f64()).map(|s| at + s).unwrap_or(0.0);
            self.limits.insert(key.to_string(), Limit { name: name.to_string(), used, window_minutes: window, resets_at: resets });
        }
    }

    fn pass(&mut self) -> Summary {
        let t = now();
        let cutoff = t - 86400.0;
        let Some(home) = home() else { return Summary::default() };
        let claude = home.join(".claude").join("projects");
        let codex = home.join(".codex").join("sessions");
        let present = claude.is_dir() || codex.is_dir();
        let mut files = Vec::new();
        recent_logs(&claude, &mut files, 3);
        for f in files {
            for line in self.read_new(&f) {
                self.claude_line(&line, cutoff);
            }
        }
        let mut files = Vec::new();
        recent_logs(&codex, &mut files, 4);
        for f in files {
            let session = f.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            for line in self.read_new(&f) {
                self.codex_line(&line, &session, cutoff);
            }
        }
        self.events.retain(|e| e.at >= cutoff);
        if self.seen.len() > 50_000 {
            self.seen.clear();
        }
        let sum_since = |secs: f64| self.events.iter().filter(|e| e.at >= t - secs).map(|e| e.tokens).sum::<u64>();
        let mut hours = vec![0u64; 24];
        for e in &self.events {
            let h = ((t - e.at) / 3600.0) as usize;
            if h < 24 {
                hours[23 - h] += e.tokens;
            }
        }
        let mut per: HashMap<&str, u64> = HashMap::new();
        for e in self.events.iter().filter(|e| e.at >= t - 1800.0) {
            *per.entry(e.session.as_str()).or_default() += e.tokens;
        }
        let mut sessions: Vec<Session> = per
            .into_iter()
            .map(|(id, tokens)| {
                let m = self.sessions.get(id).cloned().unwrap_or_default();
                Session { agent: if m.agent.is_empty() { "AI" } else { m.agent }, title: m.title, project: m.project, model: m.model, branch: m.branch, rate: tokens as f32 / 1800.0 }
            })
            .collect();
        sessions.sort_by(|a, b| b.rate.partial_cmp(&a.rate).unwrap_or(std::cmp::Ordering::Equal));
        sessions.truncate(6);
        let mut limits: Vec<Limit> = self.limits.values().filter(|l| l.resets_at == 0.0 || l.resets_at > t).cloned().collect();
        limits.sort_by(|a, b| a.name.cmp(&b.name));
        Summary {
            rate5: sum_since(300.0) as f32 / 300.0,
            rate30: sum_since(1800.0) as f32 / 1800.0,
            day: self.events.iter().map(|e| e.tokens).sum(),
            hours,
            limits,
            sessions,
            present,
        }
    }
}

impl AiUsage {
    /// Start watching the logs (a pass every 15 s; `notify` after each one that changed).
    pub fn start(notify: impl Fn() + Send + 'static) -> Self {
        let summary = Arc::new(Mutex::new(Summary::default()));
        let shared = summary.clone();
        std::thread::spawn(move || {
            let mut scanner = Scanner::new();
            loop {
                let s = scanner.pass();
                let changed = shared.lock().map(|mut cur| {
                    let changed = *cur != s;
                    *cur = s;
                    changed
                });
                if changed.unwrap_or(false) {
                    notify();
                }
                std::thread::sleep(Duration::from_secs(15));
            }
        });
        Self { summary }
    }

    pub fn latest(&self) -> Summary {
        self.summary.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

/// "1.2k" / "3.4M".
pub fn short(n: f64) -> String {
    if n >= 1e6 {
        format!("{:.1}M", n / 1e6)
    } else if n >= 1e4 {
        format!("{:.0}k", n / 1e3)
    } else if n >= 1e3 {
        format!("{:.1}k", n / 1e3)
    } else {
        format!("{n:.0}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(parse_time("2026-12-02T05:44:12Z"), Some(1796190252.0));
        assert!(parse_time("2026-12-02T05:44:12.500Z").is_some_and(|t| (t - 1796190252.5).abs() < 1e-6));
        assert_eq!(short(1234.0), "1.2k");
        assert_eq!(short(3_400_000.0), "3.4M");
    }
}

/// The flyout under the menu bar's AI item: burn rates, the last day, limits and sessions.
pub mod panel {
    use super::{short, Summary};
    use crate::gfx::Gfx;
    use crate::popup::Popup;
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
    use windows::Win32::Graphics::Direct2D::*;
    use windows::Win32::Graphics::DirectWrite::*;

    const W: f32 = 340.0;
    const PAD: f32 = 16.0;
    const LINE: f32 = 24.0;
    const UI_FONT: &str = "Segoe UI Variable Text";

    pub struct AiPanel {
        pub popup: Popup,
        summary: Summary,
    }

    fn height(s: &Summary) -> f32 {
        PAD + 26.0 + 3.0 * LINE + 8.0 + 46.0 + 24.0 + if s.limits.is_empty() { 0.0 } else { 22.0 + s.limits.len() as f32 * 30.0 } + 22.0 + s.sessions.len().max(1) as f32 * 40.0 + PAD
    }

    /// Popup rectangle below `anchor`, kept on its screen.
    pub fn rect_for(anchor: POINT, s: f32, summary: &Summary) -> RECT {
        let (w, h) = ((W * s).round() as i32, (height(summary) * s).round() as i32);
        let mut left = anchor.x - w / 2;
        unsafe {
            use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            if GetMonitorInfoW(MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() {
                let margin = (8.0 * s) as i32;
                left = left.min(mi.rcMonitor.right - w - margin).max(mi.rcMonitor.left + margin);
            }
        }
        let top = anchor.y + (6.0 * s) as i32;
        RECT { left, top, right: left + w, bottom: top + h }
    }

    impl AiPanel {
        pub fn new(popup: Popup, summary: Summary) -> Self {
            Self { popup, summary }
        }

        /// New numbers (redrawn by the caller), as long as they fit the popup's size.
        pub fn set_summary(&mut self, s: Summary) {
            if s.sessions.len().max(1) <= self.summary.sessions.len().max(1) && s.limits.len() == self.summary.limits.len() {
                self.summary = s;
            }
        }

        pub fn draw(&self, gfx: &Gfx) {
            let s = self.popup.s;
            let w = self.popup.w;
            let sum = self.summary.clone();
            let tr = crate::i18n::tr;
            let fmt = |size: f32, weight: DWRITE_FONT_WEIGHT, align: DWRITE_TEXT_ALIGNMENT| gfx.text_format(UI_FONT, size * s, weight, align, false);
            let title = fmt(15.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING);
            let left = fmt(12.5, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING);
            let right = fmt(12.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_TRAILING);
            let small = fmt(11.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING);
            let head = fmt(11.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING);
            let _ = self.popup.redraw(|dc| unsafe {
                dc.Clear(None);
                let brush = |c: D2D1_COLOR_F| dc.CreateSolidColorBrush(&c, None).ok();
                let ink = |a: f32| D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a };
                let text = |t: &str, f: &Option<IDWriteTextFormat>, r: D2D_RECT_F, c: D2D1_COLOR_F| {
                    if let (Some(f), Some(b)) = (f, brush(c)) {
                        let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                        let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                        let t: Vec<u16> = t.encode_utf16().collect();
                        dc.DrawText(&t, f, &r, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                    }
                };
                let (l, r) = (PAD * s, w - PAD * s);
                let mut y = PAD * s;
                text(tr("AI 用量"), &title, D2D_RECT_F { left: l, top: y, right: r, bottom: y + 26.0 * s }, ink(0.95));
                y += 26.0 * s;
                let rows: [(&str, String); 3] = [
                    (tr("最近 5 分钟"), format!("{} tok/s", short(sum.rate5 as f64))),
                    (tr("最近 30 分钟"), format!("{} tok/s", short(sum.rate30 as f64))),
                    (tr("最近 24 小时"), format!("{} tokens", short(sum.day as f64))),
                ];
                for (name, value) in rows {
                    let row = D2D_RECT_F { left: l, top: y, right: r, bottom: y + LINE * s };
                    text(name, &left, row, ink(0.7));
                    text(&value, &right, row, ink(0.95));
                    y += LINE * s;
                }
                // Tokens per hour over the day.
                y += 8.0 * s;
                let chart_h = 40.0 * s;
                let max = sum.hours.iter().copied().max().unwrap_or(0).max(1) as f32;
                let n = sum.hours.len().max(1) as f32;
                let bw = (r - l) / n;
                if let (Some(dim), Some(bar)) = (brush(ink(0.08)), brush(D2D1_COLOR_F { r: 0.04, g: 0.52, b: 1.0, a: 0.9 })) {
                    dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: l, top: y, right: r, bottom: y + chart_h }, radiusX: 6.0 * s, radiusY: 6.0 * s }, &dim);
                    for (k, &v) in sum.hours.iter().enumerate() {
                        if v == 0 {
                            continue;
                        }
                        let bh = (chart_h - 6.0 * s) * (v as f32 / max).max(0.04);
                        let x = l + k as f32 * bw;
                        dc.FillRectangle(&D2D_RECT_F { left: x + 1.5 * s, top: y + chart_h - 3.0 * s - bh, right: x + bw - 1.5 * s, bottom: y + chart_h - 3.0 * s }, &bar);
                    }
                }
                y += chart_h + 6.0 * s;
                text(tr("每小时，最近 24 小时"), &small, D2D_RECT_F { left: l, top: y, right: r, bottom: y + 14.0 * s }, ink(0.45));
                y += 24.0 * s;
                if !sum.limits.is_empty() {
                    text(tr("限额"), &head, D2D_RECT_F { left: l, top: y, right: r, bottom: y + 22.0 * s }, ink(0.55));
                    y += 22.0 * s;
                    for lim in &sum.limits {
                        let row = D2D_RECT_F { left: l, top: y, right: r, bottom: y + 16.0 * s };
                        text(&lim.name, &left, row, ink(0.85));
                        text(&format!("{:.0}%", lim.used * 100.0), &right, row, ink(0.95));
                        let track = D2D_RECT_F { left: l, top: y + 19.0 * s, right: r, bottom: y + 24.0 * s };
                        let color = if lim.used >= 0.9 {
                            D2D1_COLOR_F { r: 1.0, g: 0.27, b: 0.23, a: 1.0 }
                        } else if lim.used >= 0.7 {
                            D2D1_COLOR_F { r: 1.0, g: 0.62, b: 0.04, a: 1.0 }
                        } else {
                            D2D1_COLOR_F { r: 0.2, g: 0.78, b: 0.35, a: 1.0 }
                        };
                        if let (Some(t), Some(f)) = (brush(ink(0.12)), brush(color)) {
                            dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: track, radiusX: 2.5 * s, radiusY: 2.5 * s }, &t);
                            let fill = D2D_RECT_F { right: track.left + (track.right - track.left) * lim.used.clamp(0.0, 1.0), ..track };
                            dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: fill, radiusX: 2.5 * s, radiusY: 2.5 * s }, &f);
                        }
                        y += 30.0 * s;
                    }
                }
                text(tr("最近 30 分钟的会话"), &head, D2D_RECT_F { left: l, top: y, right: r, bottom: y + 22.0 * s }, ink(0.55));
                y += 22.0 * s;
                if sum.sessions.is_empty() {
                    text(tr("没有活动的会话"), &left, D2D_RECT_F { left: l, top: y, right: r, bottom: y + 40.0 * s }, ink(0.5));
                }
                for sess in &sum.sessions {
                    let name = if !sess.title.is_empty() {
                        sess.title.clone()
                    } else if !sess.project.is_empty() {
                        sess.project.clone()
                    } else {
                        sess.agent.to_string()
                    };
                    let top_row = D2D_RECT_F { left: l, top: y + 2.0 * s, right: r, bottom: y + 20.0 * s };
                    text(&name, &left, D2D_RECT_F { right: r - 80.0 * s, ..top_row }, ink(0.92));
                    text(&format!("{} tok/s", short(sess.rate as f64)), &right, top_row, ink(0.95));
                    let mut detail = vec![sess.agent.to_string()];
                    for part in [&sess.project, &sess.model, &sess.branch] {
                        if !part.is_empty() && *part != name {
                            detail.push(part.clone());
                        }
                    }
                    text(&detail.join(" · "), &small, D2D_RECT_F { left: l, top: y + 20.0 * s, right: r, bottom: y + 36.0 * s }, ink(0.5));
                    y += 40.0 * s;
                }
            });
        }
    }
}
