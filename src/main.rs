// AI Stats Menubar: AI subscription limits (5h / weekly / monthly) with reset times in the macOS menu bar.
// Claude and ChatGPT here; other providers and the registry live in providers.rs.
// Usage: ai-stats-menubar            menu bar app
//        ai-stats-menubar --cli      print once;  --watch [secs] to repeat in the terminal
mod providers;

use chrono::{DateTime, Local, TimeZone};
use providers::{Auth, Provider, PROVIDERS};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        mpsc::{self, RecvTimeoutError},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

#[derive(Clone)]
struct Window {
    label: String,
    pct: f64,
    reset: Option<i64>, // unix seconds
    secs: i64,          // window length
    scoped: bool,       // limit for one model only (e.g. Claude Fable weekly)
}

type Usage = Result<(String, Vec<Window>), String>;

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

fn now() -> i64 {
    Local::now().timestamp()
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .build()
        .into()
}

fn read_json(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<Value, String> {
    let body = r
        .map_err(|e| match e {
            ureq::Error::StatusCode(401) => "401 unauthorized: login expired, sign in again".into(),
            ureq::Error::StatusCode(429) => "429 rate limited".into(),
            e => e.to_string(),
        })?
        .into_body()
        .read_to_string()
        .map_err(|e| e.to_string())?;
    serde_json::from_str(&body).map_err(|e| e.to_string())
}

fn get_json(url: &str, headers: &[(&str, &str)]) -> Result<Value, String> {
    let mut req = agent().get(url).header("User-Agent", "ai-stats-menubar");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    read_json(req.call())
}

// ---------- Claude ----------

const CLAUDE_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

enum Store {
    Keychain { service: String, account: String },
    File(PathBuf),
}

struct Cred {
    store: Store,
    blob: Value,
}

impl Cred {
    fn expires_ms(&self) -> i64 {
        self.blob["claudeAiOauth"]["expiresAt"].as_i64().unwrap_or(0)
    }
}

fn keychain_read(service: &str) -> Option<String> {
    let o = Command::new("security").args(["find-generic-password", "-s", service, "-w"]).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Every Claude Code login on this machine (keychain entries + credentials file).
fn claude_creds() -> Vec<Cred> {
    let mut out = vec![];
    if let Ok(dump) = Command::new("security").arg("dump-keychain").output() {
        let text = String::from_utf8_lossy(&dump.stdout);
        let mut services: Vec<&str> = text
            .lines()
            .filter_map(|l| l.split("\"svce\"<blob>=\"").nth(1))
            .map(|s| s.trim_end_matches('"'))
            .filter(|s| s.starts_with("Claude Code-credentials"))
            .collect();
        services.sort();
        services.dedup();
        for service in services {
            let Some(blob) = keychain_read(service).and_then(|s| serde_json::from_str(&s).ok()) else { continue };
            let meta = Command::new("security").args(["find-generic-password", "-s", service]).output();
            let account = meta
                .ok()
                .and_then(|m| {
                    let t = String::from_utf8_lossy(&m.stdout).into_owned();
                    t.split("\"acct\"<blob>=\"").nth(1).and_then(|s| s.split('"').next()).map(String::from)
                })
                .unwrap_or_default();
            out.push(Cred { store: Store::Keychain { service: service.into(), account }, blob });
        }
    }
    let file = home().join(".claude/.credentials.json");
    if let Some(blob) = std::fs::read_to_string(&file).ok().and_then(|s| serde_json::from_str(&s).ok()) {
        out.push(Cred { store: Store::File(file), blob });
    }
    out.retain(|c| c.blob["claudeAiOauth"]["accessToken"].is_string());
    out
}

fn save_cred(c: &Cred) -> Result<(), String> {
    let text = c.blob.to_string();
    match &c.store {
        Store::File(p) => std::fs::write(p, text).map_err(|e| e.to_string()),
        Store::Keychain { service, account } => {
            // Same as Claude Code: hex password via `security -i` stdin (keeps the token out of argv).
            let hex: String = text.bytes().map(|b| format!("{b:02x}")).collect();
            let mut child = Command::new("security")
                .arg("-i")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| e.to_string())?;
            writeln!(child.stdin.take().unwrap(), "add-generic-password -U -a \"{account}\" -s \"{service}\" -X \"{hex}\"")
                .map_err(|e| e.to_string())?;
            child.wait().map_err(|e| e.to_string())?;
            // `security -i` exits 0 even when a command fails: verify by reading back.
            (keychain_read(service).as_deref() == Some(text.as_str()))
                .then_some(())
                .ok_or_else(|| "could not write refreshed Claude token to keychain".into())
        }
    }
}

/// Refreshes the token the way Claude Code does and writes it back, so the CLI stays logged in.
/// ponytail: no cross-process lock; if Claude Code refreshes in the same second, one side may need /login.
fn refresh_claude(c: &mut Cred) -> Result<(), String> {
    let o = &c.blob["claudeAiOauth"];
    let refresh = o["refreshToken"].as_str().ok_or("no refresh token")?;
    let scope = o["scopes"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    let body = json!({"grant_type": "refresh_token", "refresh_token": refresh, "client_id": CLAUDE_CLIENT_ID, "scope": scope});
    let r = read_json(
        agent()
            .post(CLAUDE_TOKEN_URL)
            .header("Content-Type", "application/json")
            .header("User-Agent", "ai-stats-menubar")
            .send(body.to_string()),
    )?;
    let access = r["access_token"].as_str().ok_or("refresh response has no access_token")?;
    let o = c.blob["claudeAiOauth"].as_object_mut().unwrap();
    o.insert("accessToken".into(), access.into());
    if let Some(rt) = r["refresh_token"].as_str() {
        o.insert("refreshToken".into(), rt.into());
    }
    let ttl = r["expires_in"].as_i64().unwrap_or(3600);
    o.insert("expiresAt".into(), (Local::now().timestamp_millis() + ttl * 1000).into());
    save_cred(c)
}

fn claude_token() -> Result<(String, String), String> {
    let force = std::env::var_os("AI_STATS_FORCE_REFRESH").is_some();
    let mut best = claude_creds()
        .into_iter()
        .max_by_key(Cred::expires_ms)
        .ok_or("no Claude Code login: run `claude auth login` in Terminal")?;
    if force || best.expires_ms() / 1000 < now() + 300 {
        refresh_claude(&mut best).map_err(|e| format!("Claude login expired ({e}): run `claude auth login` in Terminal"))?;
    }
    let o = &best.blob["claudeAiOauth"];
    Ok((
        o["accessToken"].as_str().unwrap_or_default().to_string(),
        o["subscriptionType"].as_str().unwrap_or("?").to_string(),
    ))
}

fn parse_claude(v: &Value) -> Vec<Window> {
    let ts = |s: &Value| s.as_str().and_then(|s| DateTime::parse_from_rfc3339(s).ok()).map(|d| d.timestamp());
    // `limits` lists every window, including per-model ones (scope.model.display_name, e.g. "Fable").
    let mut ws: Vec<Window> = v["limits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| {
            let scoped = !l["scope"].is_null();
            let model = l["scope"]["model"]["display_name"].as_str().or(l["scope_key"].as_str()).unwrap_or("Model");
            let (label, secs) = match (l["group"].as_str()?, scoped) {
                ("session", false) => ("5h".to_string(), 18000),
                ("weekly", false) => ("Weekly".to_string(), 604800),
                ("session", true) => (format!("{model} 5h"), 18000),
                ("weekly", true) => (model.to_string(), 604800),
                _ => return None,
            };
            let pct = l["percent_precise"].as_f64().or(l["percent"].as_f64())?;
            Some(Window { label, pct, reset: ts(&l["resets_at"]), secs, scoped })
        })
        .collect();
    if ws.is_empty() {
        // Older response shape.
        ws = [("5h", "five_hour", 18000), ("Weekly", "seven_day", 604800)]
            .iter()
            .filter_map(|(label, key, secs)| {
                let w = &v[key];
                Some(Window { label: label.to_string(), pct: w["utilization"].as_f64()?, reset: ts(&w["resets_at"]), secs: *secs, scoped: false })
            })
            .collect();
    }
    ws.sort_by_key(|w| (w.scoped, w.secs)); // 5h, Weekly, then per-model limits
    ws
}

fn claude() -> Usage {
    let (token, plan) = claude_token()?;
    let v = get_json(
        "https://api.anthropic.com/api/oauth/usage",
        &[("Authorization", &format!("Bearer {token}")), ("anthropic-beta", "oauth-2025-04-20")],
    )?;
    Ok((plan, parse_claude(&v)))
}

// ---------- ChatGPT / Codex ----------

fn window_label(secs: i64) -> String {
    match secs {
        604800 => "Weekly".into(),
        s if s % 86400 == 0 => format!("{}d", s / 86400),
        s => format!("{}h", s / 3600),
    }
}

fn parse_codex(v: &Value) -> Vec<Window> {
    ["primary_window", "secondary_window"]
        .iter()
        .filter_map(|key| {
            let w = &v["rate_limit"][key];
            let secs = w["limit_window_seconds"].as_i64()?;
            Some(Window { label: window_label(secs), pct: w["used_percent"].as_f64()?, reset: w["reset_at"].as_i64(), secs, scoped: false })
        })
        .collect()
}

fn codex_home() -> PathBuf {
    std::env::var_os("CODEX_HOME").map(PathBuf::from).unwrap_or(home().join(".codex"))
}

/// ponytail: no token refresh; Codex CLI refreshes ~/.codex/auth.json itself when used.
fn codex() -> Usage {
    let auth: Value = std::fs::read_to_string(codex_home().join("auth.json"))
        .map_err(|_| "no Codex login: run `codex login`".to_string())
        .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))?;
    let t = &auth["tokens"];
    let token = t["access_token"].as_str().ok_or("Codex auth.json has no ChatGPT token (API-key mode?)")?;
    let v = get_json(
        "https://chatgpt.com/backend-api/wham/usage",
        &[
            ("Authorization", &format!("Bearer {token}")),
            ("ChatGPT-Account-Id", t["account_id"].as_str().unwrap_or("")),
        ],
    )?;
    Ok((v["plan_type"].as_str().unwrap_or("?").to_string(), parse_codex(&v)))
}

/// Runs every given provider's fetch in parallel.
fn fetch_many<'a>(ps: &[&'a Provider]) -> Vec<(&'a Provider, Usage)> {
    std::thread::scope(|s| {
        let hs: Vec<_> = ps.iter().map(|p| (*p, s.spawn(p.fetch))).collect();
        hs.into_iter().map(|(p, h)| (p, h.join().unwrap_or_else(|_| Err(format!("{} fetch crashed", p.name))))).collect()
    })
}

// ---------- settings ----------

#[derive(Clone, Copy)]
struct Toggle {
    enabled: bool, // shown in the popover (and fetched)
    menubar: bool, // also shown in the menu bar
}

type Settings = HashMap<&'static str, Toggle>;

fn settings_path() -> PathBuf {
    let dir = home().join("Library/Application Support/AI Stats Menubar");
    let old = home().join("Library/Application Support/Token Usage"); // name before 1.0
    if !dir.exists() && old.exists() {
        let _ = std::fs::rename(old, &dir);
    }
    dir.join("settings.json")
}

/// Saved toggles; a provider not saved yet is enabled if it has a login, and in the menu bar only for Claude/ChatGPT.
fn load_settings() -> Settings {
    let saved: Value = std::fs::read_to_string(settings_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let mut fresh = false;
    let out = PROVIDERS
        .iter()
        .map(|p| {
            let t = match (saved[p.id]["enabled"].as_bool(), saved[p.id]["menubar"].as_bool()) {
                (Some(enabled), Some(menubar)) => Toggle { enabled, menubar },
                _ => {
                    fresh = true;
                    let enabled = (p.detect)();
                    Toggle { enabled, menubar: enabled && matches!(p.id, "claude" | "openai") }
                }
            };
            (p.id, t)
        })
        .collect();
    if fresh {
        save_settings(&out);
    }
    out
}

fn save_settings(s: &Settings) {
    let v: serde_json::Map<String, Value> = s.iter().map(|(id, t)| (id.to_string(), json!({"enabled": t.enabled, "menubar": t.menubar}))).collect();
    let path = settings_path();
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    let _ = std::fs::write(path, serde_json::to_string_pretty(&v).unwrap_or_default());
}

// ---------- terminal output ----------

fn countdown(secs: i64) -> String {
    let s = secs.max(0);
    let (d, h, m) = (s / 86400, s % 86400 / 3600, s % 3600 / 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m:02}m")
    } else {
        format!("{m}m")
    }
}

fn print_provider(name: &str, result: &Usage) {
    match result {
        Err(e) => println!("\x1b[1m{name}\x1b[0m\n  \x1b[31m{e}\x1b[0m\n"),
        Ok((plan, windows)) => {
            println!("\x1b[1m{name}\x1b[0m ({plan})");
            let lw = windows.iter().map(|w| w.label.chars().count() + 1).max().unwrap_or(7).max(7);
            for w in windows {
                let n = (w.pct / 10.0).round().clamp(0.0, 10.0) as usize;
                let color = if w.pct >= 90.0 { 31 } else if w.pct >= 70.0 { 33 } else { 32 };
                let reset = w
                    .reset
                    .and_then(|ts| Local.timestamp_opt(ts, 0).single())
                    .map(|t| format!("reset {}  (in {})", t.format("%a %d/%m %H:%M"), countdown(t.timestamp() - now())))
                    .unwrap_or_default();
                println!("  {:<lw$}\x1b[{color}m{}{}\x1b[0m {:>4.0}%   {reset}", w.label, "█".repeat(n), "░".repeat(10 - n), w.pct);
            }
            println!();
        }
    }
}

fn run_cli(watch: Option<u64>) {
    let settings = load_settings();
    let enabled: Vec<&Provider> = PROVIDERS.iter().filter(|p| settings[p.id].enabled).collect();
    loop {
        let results = fetch_many(&enabled);
        if watch.is_some() {
            print!("\x1b[2J\x1b[H");
        }
        for (p, r) in &results {
            print_provider(p.name, r);
        }
        let Some(secs) = watch else { break };
        println!("updated {}  (every {secs}s, Ctrl+C to quit)", Local::now().format("%H:%M:%S"));
        std::thread::sleep(Duration::from_secs(secs));
    }
}

// ---------- menu bar app ----------

fn provider_json(id: &str, name: &str, r: &Usage, note: Option<&str>, fetched: i64) -> Value {
    match r {
        Err(e) => json!({"id": id, "name": name, "error": e}),
        Ok((plan, ws)) => json!({
            "id": id, "name": name, "plan": plan, "note": note, "fetched": fetched,
            "windows": ws.iter().map(|w| json!({"label": w.label, "pct": w.pct, "reset": w.reset, "secs": w.secs, "scoped": w.scoped})).collect::<Vec<_>>(),
        }),
    }
}

/// Two-line menu bar title, per provider: 5h on top and weekly below, in tab-aligned columns,
/// then one column per model-specific limit (model name on top, percent below).
/// Monochrome provider logos for the menu bar (LobeHub Icons, MIT), tinted at draw time.
fn bar_icon(id: &str) -> Option<&'static [u8]> {
    Some(match id {
        "claude" => include_bytes!("icons/claude.svg"),
        "openai" => include_bytes!("icons/openai.svg"),
        "copilot" => include_bytes!("icons/copilot.svg"),
        "gemini" => include_bytes!("icons/gemini.svg"),
        "cursor" => include_bytes!("icons/cursor.svg"),
        "antigravity" => include_bytes!("icons/antigravity.svg"),
        "grok" => include_bytes!("icons/grok.svg"),
        "zai" => include_bytes!("icons/zai.svg"),
        "kimi" => include_bytes!("icons/kimi.svg"),
        "minimax" => include_bytes!("icons/minimax.svg"),
        _ => return None,
    })
}

const ICON: f64 = 15.0;

/// Menu bar text plus where each provider's icon goes (id, x). Blocks are (provider id, usage);
/// a provider without an icon shows its short name instead.
fn bar_title(blocks: &[(&str, &Usage)]) -> (objc2::rc::Retained<objc2_foundation::NSAttributedString>, Vec<(String, f64)>) {
    use objc2::{rc::Retained, runtime::AnyObject, AllocAnyThread};
    use objc2_app_kit::{
        NSAttributedStringNSStringDrawing, NSColor, NSFont, NSFontAttributeName, NSFontWeightRegular, NSFontWeightSemibold,
        NSForegroundColorAttributeName, NSLineBreakMode, NSMutableParagraphStyle, NSParagraphStyleAttributeName, NSTextAlignment,
        NSTextTab,
    };
    use objc2_foundation::{NSArray, NSAttributedString, NSDictionary, NSMutableAttributedString, NSString};

    let font = |bold: bool| unsafe { NSFont::monospacedDigitSystemFontOfSize_weight(9.5, if bold { NSFontWeightSemibold } else { NSFontWeightRegular }) };
    let width = |text: &str, bold: bool| unsafe {
        let f = font(bold);
        let attrs = NSDictionary::from_slices(&[NSFontAttributeName], &[&*f as &AnyObject]);
        NSAttributedString::initWithString_attributes(NSAttributedString::alloc(), &NSString::from_str(text), Some(&attrs)).size().width
    };
    let main = |r: &Usage, line: usize| r.as_ref().ok().and_then(|(_, ws)| ws.iter().filter(|w| !w.scoped).nth(line).cloned());
    let scoped = |r: &Usage| r.as_ref().map(|(_, ws)| ws.iter().filter(|w| w.scoped).cloned().collect()).unwrap_or_else(|_| vec![]);
    let short = |label: &str| match label {
        "Weekly" => "W".to_string(),
        "Monthly" => "M".to_string(),
        "Daily" => "D".to_string(),
        "Premium" => "Prem".to_string(),
        "Completions" => "Comp".to_string(),
        l => l.to_string(),
    };
    let left = |w: &Window| w.reset.map(|t| countdown(t - now()).replace(' ', "")).unwrap_or_default();
    let name_of = |id: &str| if bar_icon(id).is_some() { String::new() } else { PROVIDERS.iter().find(|p| p.id == id).map_or(id, |p| p.short).to_string() };
    let mut icons = vec![];

    // Column positions, measured: (right-aligned, x).
    let (pct_w, gap) = (width("100%", true), 10.0);
    let mut stops: Vec<(bool, f64)> = vec![];
    let mut x = 0.0;
    for (i, (name, r)) in blocks.iter().enumerate() {
        let mains: Vec<Window> = (0..2).filter_map(|l| main(r, l)).collect();
        let label_w = mains.iter().map(|w| width(&short(&w.label), false)).fold(width("5h", false), f64::max);
        let left_w = mains.iter().map(|w| width(&left(w), false)).fold(width("0h00m", false), f64::max);
        if i > 0 {
            stops.push((false, x));
        }
        if bar_icon(name).is_some() {
            icons.push((name.to_string(), x));
            x += ICON + 5.0;
        } else {
            x += width(&name_of(name), true) + 6.0;
        }
        stops.push((false, x));
        x += label_w + 4.0 + pct_w;
        stops.push((true, x));
        x += 5.0;
        stops.push((false, x));
        x += left_w + gap;
        for w in scoped(r) {
            stops.push((false, x));
            x += width(&w.label, false).max(pct_w) + gap;
        }
        x += 4.0;
    }

    let style = NSMutableParagraphStyle::new();
    style.setMaximumLineHeight(10.5);
    style.setMinimumLineHeight(10.5);
    style.setLineBreakMode(NSLineBreakMode::ByClipping);
    let tabs: Vec<Retained<NSTextTab>> = stops
        .iter()
        .map(|&(right, x)| unsafe {
            let align = if right { NSTextAlignment::Right } else { NSTextAlignment::Left };
            NSTextTab::initWithTextAlignment_location_options(NSTextTab::alloc(), align, x, &NSDictionary::new())
        })
        .collect();
    style.setTabStops(Some(&NSArray::from_retained_slice(&tabs)));

    let out = NSMutableAttributedString::new();
    let push = |text: &str, bold: bool, color: &NSColor| unsafe {
        let f = font(bold);
        let keys = [NSFontAttributeName, NSForegroundColorAttributeName, NSParagraphStyleAttributeName];
        let vals: [&AnyObject; 3] = [&f, color, &style];
        let attrs = NSDictionary::from_slices(&keys, &vals);
        let seg = NSAttributedString::initWithString_attributes(NSAttributedString::alloc(), &NSString::from_str(text), Some(&attrs));
        out.appendAttributedString(&seg);
    };
    let (fg, dim, red) = (NSColor::labelColor(), NSColor::secondaryLabelColor(), NSColor::systemRedColor());
    let level = |p: f64| if p >= 90.0 { red.clone() } else if p >= 70.0 { NSColor::systemOrangeColor() } else { fg.clone() };
    if blocks.is_empty() {
        push("AI Stats", true, &fg);
        return (out.into_super(), icons);
    }
    for line in 0..2 {
        if line > 0 {
            push("\n", false, &fg);
        }
        for (i, (name, r)) in blocks.iter().enumerate() {
            let lead = if i > 0 { "\t" } else { "" };
            push(&format!("{lead}{}", if line == 0 { name_of(name) } else { String::new() }), true, &fg);
            match (r, main(r, line)) {
                (_, Some(w)) => {
                    push(&format!("\t{}", short(&w.label)), false, &dim);
                    push(&format!("\t{:.0}%", w.pct), true, &level(w.pct));
                    push(&format!("\t{}", left(&w)), false, &dim);
                }
                (Err(_), None) if line == 0 => push("\t⚠︎\t\t", false, &red),
                _ => push("\t\t\t", false, &fg),
            }
            for w in scoped(r) {
                if line == 0 {
                    push(&format!("\t{}", w.label), false, &dim);
                } else {
                    push(&format!("\t{:.0}%", w.pct), true, &level(w.pct));
                }
            }
        }
    }
    (out.into_super(), icons)
}

/// Draws the title into an image sized to the text: a status bar button can't lay out two lines itself.
/// The image draws lazily, so labelColor etc. follow the menu bar's light/dark appearance.
fn set_bar_image(tray: &tray_icon::TrayIcon, title: &objc2_foundation::NSAttributedString, icons: &[(String, f64)]) {
    use objc2::{runtime::Bool, AllocAnyThread, MainThreadMarker};
    use objc2_app_kit::{
        NSAttributedStringNSExtendedStringDrawing, NSColor, NSCompositingOperation, NSImage, NSRectFillUsingOperation, NSStatusBar,
        NSStringDrawingOptions,
    };
    use objc2_foundation::{NSCopying, NSData, NSPoint, NSRect, NSSize};
    let (Some(item), Some(mtm)) = (tray.ns_status_item(), MainThreadMarker::new()) else { return };
    let h = NSStatusBar::systemStatusBar().thickness();
    let opts = NSStringDrawingOptions::UsesLineFragmentOrigin;
    let text = title.boundingRectWithSize_options_context(NSSize::new(1000.0, h), opts, None).size;
    let size = NSSize::new(text.width.ceil() + 2.0, h);
    let title = title.copy();
    // NSImage reads SVG natively (macOS 14+).
    let logos: Vec<_> = icons
        .iter()
        .filter_map(|(id, x)| Some((NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(bar_icon(id)?))?, *x)))
        .collect();
    let draw = block2::RcBlock::new(move |_: NSRect| {
        let origin = NSPoint::new(1.0, ((h - text.height) / 2.0).round());
        title.drawWithRect_options_context(NSRect::new(origin, text), opts, None);
        for (img, x) in &logos {
            let r = NSRect::new(NSPoint::new(1.0 + x, ((h - ICON) / 2.0).round()), NSSize::new(ICON, ICON));
            img.drawInRect(r);
            // Recolor the logo's pixels with the menu bar text color (light/dark aware).
            NSColor::labelColor().set();
            NSRectFillUsingOperation(r, NSCompositingOperation::SourceAtop);
        }
        Bool::YES
    });
    let image = NSImage::imageWithSize_flipped_drawingHandler(size, true, &draw);
    if let Some(button) = item.button(mtm) {
        button.setImage(Some(&image));
    }
    item.setLength(size.width + 10.0);
    tray.set_title(Some("")); // makes tray-icon resize its click target to the new button frame
}

enum Cmd {
    Refresh,             // user asked for fresh numbers
    Force(&'static str), // refetch one provider now (key or toggle changed)
    Redraw,              // settings changed: rebuild menu bar/popover without fetching
}

enum UserEvent {
    Tray(tray_icon::TrayIconEvent),
    Menu(tray_icon::menu::MenuEvent),
    Data(Value, Vec<(&'static str, Usage)>), // popover JSON, menu bar blocks (provider id, usage)
    Ipc(String),
}

const WIDTH: f64 = 380.0;

fn run_menubar() {
    use tao::{
        dpi::{LogicalSize, PhysicalPosition},
        event::{Event, StartCause, WindowEvent},
        event_loop::{ControlFlow, EventLoopBuilder},
        platform::macos::{ActivationPolicy, EventLoopExtMacOS},
        window::WindowBuilder,
    };
    use tray_icon::{
        menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
        MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
    };

    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    event_loop.set_activation_policy(ActivationPolicy::Accessory); // menu bar only, no Dock icon
    let proxy = event_loop.create_proxy();
    let p = proxy.clone();
    TrayIconEvent::set_event_handler(Some(move |e| drop(p.send_event(UserEvent::Tray(e)))));
    let p = proxy.clone();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e| drop(p.send_event(UserEvent::Menu(e))))));

    let window = WindowBuilder::new()
        .with_title("AI Stats Menubar")
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top(true)
        .with_visible(false)
        .with_resizable(false)
        .with_visible_on_all_workspaces(true)
        .with_inner_size(LogicalSize::new(WIDTH, 470.0))
        .build(&event_loop)
        .expect("window");

    // The popover's WebView (and its WebKit processes, ~110 MB) exists only while the popover is open.
    let p = proxy.clone();
    let make_webview = move |w: &tao::window::Window| {
        let p = p.clone();
        wry::WebViewBuilder::new()
            .with_html(include_str!("ui.html"))
            .with_transparent(true)
            .with_ipc_handler(move |req| drop(p.send_event(UserEvent::Ipc(req.into_body()))))
            .build(w)
            .ok()
    };

    // Fetch thread: each enabled provider on its own interval (Provider::every). A 429 backs that provider
    // off x2 up to 30 min while its last good numbers stay on screen (reset times are absolute, so countdowns stay right).
    let settings = Arc::new(Mutex::new(load_settings()));
    let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
    let p = proxy.clone();
    let shared = settings.clone();
    std::thread::spawn(move || {
        struct State {
            last: Usage,
            next: Instant,
            fetched: Option<Instant>,
            fetched_at: i64,
            backoff: u64,
            note: Option<String>,
        }
        let mut states: HashMap<&'static str, State> = HashMap::new();
        loop {
            let cfg = shared.lock().unwrap().clone();
            let enabled: Vec<&Provider> = PROVIDERS.iter().filter(|p| cfg[p.id].enabled).collect();
            let due: Vec<&Provider> = enabled.iter().copied().filter(|p| states.get(p.id).is_none_or(|s| Instant::now() >= s.next)).collect();
            for (p, r) in fetch_many(&due) {
                let st = states.entry(p.id).or_insert(State { last: Err("loading…".into()), next: Instant::now(), fetched: None, fetched_at: now(), backoff: p.every, note: None });
                match r {
                    Err(e) if e.starts_with("429") => {
                        st.backoff = (st.backoff * 2).clamp(p.every, 1800);
                        st.next = Instant::now() + Duration::from_secs(st.backoff);
                        let at = (Local::now() + chrono::Duration::seconds(st.backoff as i64)).format("%H:%M");
                        st.note = Some(format!("{} rate-limited · showing last data · retry {at}", p.name));
                        if st.last.is_err() {
                            st.last = Err(format!("{} rate-limited (429), retrying at {at}", p.name));
                        }
                    }
                    r => {
                        st.backoff = p.every;
                        st.next = Instant::now() + Duration::from_secs(p.every);
                        st.fetched = Some(Instant::now());
                        st.fetched_at = now();
                        st.note = None;
                        st.last = r;
                    }
                }
            }
            let cards: Vec<Value> = enabled
                .iter()
                .filter_map(|p| states.get(p.id).map(|st| provider_json(p.id, p.name, &st.last, st.note.as_deref(), st.fetched_at)))
                .collect();
            let setting_rows: Vec<Value> = PROVIDERS
                .iter()
                .map(|p| {
                    json!({"id": p.id, "name": p.name, "key": p.auth == Auth::ApiKey, "hint": p.hint,
                           "enabled": cfg[p.id].enabled, "menubar": cfg[p.id].menubar, "detected": (p.detect)()})
                })
                .collect();
            let blocks = enabled
                .iter()
                .filter(|p| cfg[p.id].menubar)
                .filter_map(|p| states.get(p.id).map(|st| (p.id, st.last.clone())))
                .collect();
            let data = json!({"updated": now(), "interval": 60, "providers": cards, "settings": setting_rows});
            let _ = p.send_event(UserEvent::Data(data, blocks));
            match cmd_rx.recv_timeout(Duration::from_secs(60)) {
                Err(RecvTimeoutError::Disconnected) => break,
                // Manual refresh: every provider not backing off whose data is over a minute old.
                Ok(Cmd::Refresh) => {
                    for st in states.values_mut() {
                        if st.note.is_none() && st.fetched.is_none_or(|f| f.elapsed() >= Duration::from_secs(60)) {
                            st.next = Instant::now();
                        }
                    }
                }
                Ok(Cmd::Force(id)) => drop(states.remove(id)),
                Ok(Cmd::Redraw) | Err(RecvTimeoutError::Timeout) => {}
            }
        }
    });
    let refresh_tx = cmd_tx.clone();

    let menu = Menu::new();
    let refresh_item = MenuItem::new("Refresh now", true, None);
    let quit_item = MenuItem::new("Quit AI Stats Menubar", true, None);
    menu.append_items(&[&refresh_item, &PredefinedMenuItem::separator(), &quit_item]).unwrap();

    let mut tray = None;
    let mut last: Option<String> = None;
    let mut hidden_at = Instant::now();
    let show_at_start = std::env::var_os("AI_STATS_SHOW").is_some();
    let mut webview: Option<wry::WebView> = None;
    let mut pending_show = false; // window is shown once the new page has rendered and sized itself

    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        let hide = |webview: &mut Option<wry::WebView>, hidden_at: &mut Instant| {
            window.set_visible(false);
            *webview = None; // frees the WebKit content process
            *hidden_at = Instant::now();
        };
        let render = |webview: &Option<wry::WebView>, json: &str| {
            if let Some(w) = webview {
                drop(w.evaluate_script(&format!("render({json})")));
            }
        };
        match event {
            Event::NewEvents(StartCause::Init) => {
                tray = TrayIconBuilder::new()
                    .with_title(" …")
                    .with_tooltip("AI Stats Menubar: short window (top) · long window (bottom)")
                    .with_menu(Box::new(menu.clone()))
                    .with_menu_on_left_click(false)
                    .build()
                    .ok();
                if show_at_start {
                    if let Some(m) = window.current_monitor() {
                        let x = m.position().x as f64 + m.size().width as f64 - (WIDTH + 16.0) * m.scale_factor();
                        window.set_outer_position(PhysicalPosition::new(x, 40.0 * m.scale_factor()));
                    }
                    webview = make_webview(&window);
                    window.set_visible(true);
                }
            }
            Event::WindowEvent { event: WindowEvent::Focused(false), .. } if !show_at_start && window.is_visible() => {
                hide(&mut webview, &mut hidden_at);
            }
            Event::UserEvent(UserEvent::Tray(TrayIconEvent::Click {
                rect, button: MouseButton::Left, button_state: MouseButtonState::Up, ..
            })) => {
                if window.is_visible() {
                    hide(&mut webview, &mut hidden_at);
                } else if hidden_at.elapsed() > Duration::from_millis(300) && !pending_show {
                    // A click on the icon first blurs the popover; don't re-open it on that same click.
                    let scale = window.scale_factor();
                    let w = WIDTH * scale;
                    let mut x = rect.position.x + rect.size.width as f64 / 2.0 - w / 2.0;
                    if let Some(m) = window.monitor_from_point(rect.position.x, rect.position.y) {
                        let (mx, mw) = (m.position().x as f64, m.size().width as f64);
                        x = x.clamp(mx + 8.0 * scale, mx + mw - w - 8.0 * scale);
                    }
                    let y = rect.position.y + rect.size.height as f64 + 6.0 * scale;
                    window.set_outer_position(PhysicalPosition::new(x, y));
                    webview = make_webview(&window);
                    pending_show = webview.is_some();
                    if !pending_show {
                        window.set_visible(true);
                        window.set_focus();
                    }
                }
            }
            Event::UserEvent(UserEvent::Menu(e)) => {
                if &e.id == quit_item.id() {
                    *flow = ControlFlow::Exit;
                } else if &e.id == refresh_item.id() {
                    let _ = refresh_tx.send(Cmd::Refresh);
                }
            }
            Event::UserEvent(UserEvent::Data(data, blocks)) => {
                if let Some(t) = &tray {
                    let blocks: Vec<(&str, &Usage)> = blocks.iter().map(|(n, u)| (*n, u)).collect();
                    let (title, icons) = bar_title(&blocks);
                    set_bar_image(t, &title, &icons);
                }
                let json = data.to_string();
                render(&webview, &json);
                last = Some(json);
            }
            Event::UserEvent(UserEvent::Ipc(msg)) => match msg.as_str() {
                "ready" => match &last {
                    Some(j) => render(&webview, j), // its "h:" reply shows the window
                    None if pending_show => {
                        pending_show = false;
                        window.set_visible(true);
                        window.set_focus();
                    }
                    None => {}
                },
                "refresh" => drop(refresh_tx.send(Cmd::Refresh)),
                "hide" => hide(&mut webview, &mut hidden_at),
                "quit" => *flow = ControlFlow::Exit,
                m => {
                    if let Some(h) = m.strip_prefix("h:").and_then(|h| h.parse::<f64>().ok()) {
                        let max = window.current_monitor().map_or(900.0, |m| m.size().height as f64 / m.scale_factor() - 60.0);
                        window.set_inner_size(LogicalSize::new(WIDTH, h.min(max)));
                        if pending_show {
                            pending_show = false;
                            window.set_visible(true);
                            window.set_focus();
                        }
                    }
                    // {"id", "enabled", "menubar"} from the Settings toggles.
                    if let Some(v) = m.strip_prefix("settings:").and_then(|j| serde_json::from_str::<Value>(j).ok()) {
                        if let Some(p) = PROVIDERS.iter().find(|p| v["id"] == p.id) {
                            let mut s = settings.lock().unwrap();
                            let t = s.get_mut(p.id).unwrap();
                            let was = t.enabled;
                            t.enabled = v["enabled"].as_bool().unwrap_or(t.enabled);
                            t.menubar = t.enabled && v["menubar"].as_bool().unwrap_or(t.menubar);
                            let turned_on = t.enabled && !was;
                            save_settings(&s);
                            let _ = refresh_tx.send(if turned_on { Cmd::Force(p.id) } else { Cmd::Redraw });
                        }
                    }
                    // {"id", "key"} from the Settings API key field; an empty key removes it.
                    if let Some(v) = m.strip_prefix("key:").and_then(|j| serde_json::from_str::<Value>(j).ok()) {
                        if let Some(p) = PROVIDERS.iter().find(|p| v["id"] == p.id && p.auth == Auth::ApiKey) {
                            let key = v["key"].as_str().unwrap_or("");
                            let err = providers::set_api_key(p.id, key).err();
                            if err.is_none() && !key.trim().is_empty() {
                                let mut s = settings.lock().unwrap();
                                s.get_mut(p.id).unwrap().enabled = true;
                                save_settings(&s);
                            }
                            let msg = serde_json::to_string(&err.unwrap_or_default()).unwrap_or_default();
                            if let Some(w) = &webview {
                                drop(w.evaluate_script(&format!("keySaved({msg})")));
                            }
                            let _ = refresh_tx.send(Cmd::Force(p.id));
                        }
                    }
                }
            },
            _ => {}
        }
    });
}

fn main() {
    providers::augment_path();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let watch = args.iter().position(|a| a == "--watch" || a == "-w");
    if let Some(i) = watch {
        run_cli(Some(args.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(60)));
    } else if args.iter().any(|a| a == "--cli") {
        run_cli(None);
    } else {
        run_menubar();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_both_providers() {
        let c: Value = serde_json::from_str(
            r#"{"five_hour":{"utilization":42.0,"resets_at":"2026-12-20T10:00:00.123+00:00"},
                "seven_day":{"utilization":7.5,"resets_at":"2026-12-25T00:00:00Z"},"seven_day_opus":null}"#,
        )
        .unwrap();
        let w = parse_claude(&c);
        assert_eq!((w[0].label.as_str(), w[0].pct, w[0].reset, w[0].secs), ("5h", 42.0, Some(1797760800), 18000));
        assert_eq!((w[1].label.as_str(), w[1].pct), ("Weekly", 7.5));

        let c: Value = serde_json::from_str(
            r#"{"limits":[
                {"kind":"weekly_scoped","group":"weekly","percent":100,"percent_precise":100.0,"resets_at":"2026-12-22T05:00:00+00:00",
                 "scope":{"model":{"id":null,"display_name":"Fable"},"surface":null},"scope_key":"fable"},
                {"kind":"session","group":"session","percent":19,"percent_precise":18.6,"resets_at":"2026-12-20T16:40:00+00:00","scope":null},
                {"kind":"weekly_all","group":"weekly","percent":74,"resets_at":"2026-12-22T05:00:00+00:00","scope":null}]}"#,
        )
        .unwrap();
        let w = parse_claude(&c);
        let got: Vec<_> = w.iter().map(|w| (w.label.as_str(), w.pct, w.secs, w.scoped)).collect();
        assert_eq!(got, [("5h", 18.6, 18000, false), ("Weekly", 74.0, 604800, false), ("Fable", 100.0, 604800, true)]);
        assert_eq!(w[2].reset, Some(1797915600));

        let o: Value = serde_json::from_str(
            r#"{"rate_limit":{"primary_window":{"used_percent":100,"limit_window_seconds":18000,"reset_at":1797767221},
                "secondary_window":{"used_percent":31,"limit_window_seconds":604800,"reset_at":1798335969}}}"#,
        )
        .unwrap();
        let w = parse_codex(&o);
        assert_eq!((w[0].label.as_str(), w[0].pct, w[0].reset), ("5h", 100.0, Some(1797767221)));
        assert_eq!((w[1].label.as_str(), w[1].pct, w[1].secs), ("Weekly", 31.0, 604800));

        assert_eq!(countdown(90061), "1d 1h");
        assert_eq!(countdown(3720), "1h 02m");
        assert_eq!(countdown(-5), "0m");

        let ws = vec![
            Window { label: "5h".into(), pct: 23.4, reset: Some(now() + 4 * 3600 + 59 * 60 + 30), secs: 18000, scoped: false },
            Window { label: "Weekly".into(), pct: 71.0, reset: None, secs: 604800, scoped: false },
        ];
        // Providers with a logo get an empty name column (icon drawn at x); others keep their name.
        let (title, icons) = bar_title(&[("claude", &Ok(("team".into(), ws))), ("other", &Err("x".into()))]);
        // 3 tabs per block after the name keep both lines' columns aligned.
        assert_eq!(title.string().to_string(), "\t5h\t23%\t4h59m\tother\t⚠︎\t\t\n\tW\t71%\t\t\t\t\t");
        assert_eq!(icons, [("claude".to_string(), 0.0)]);
        assert!(bar_icon("minimax").is_some() && PROVIDERS.iter().all(|p| bar_icon(p.id).is_some()));

        let fable = Window { label: "Fable".into(), pct: 100.0, reset: None, secs: 604800, scoped: true };
        let ws = vec![Window { label: "Weekly".into(), pct: 74.0, reset: None, secs: 604800, scoped: false }, fable];
        let title = bar_title(&[("claude", &Ok(("team".into(), ws)))]).0.string().to_string();
        assert_eq!(title, "\tW\t74%\t\tFable\n\t\t\t\t100%");
    }
}
