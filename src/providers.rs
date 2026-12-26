// Provider registry plus the providers beyond Claude/ChatGPT. Every fetch returns `Usage`.
// Endpoints are the vendors' own (mostly undocumented) usage APIs, as used by their CLIs/apps;
// field names follow the CodexBar implementations.
use crate::{agent, get_json, home, now, read_json, window_label, Usage, Window};
use chrono::{DateTime, NaiveDate};
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[derive(PartialEq)]
pub enum Auth {
    Local,  // reads an existing CLI/app login
    ApiKey, // user pastes a key in Settings (stored in the macOS Keychain)
}

pub struct Provider {
    pub id: &'static str,
    pub name: &'static str,  // popover title
    pub short: &'static str, // menu bar label
    pub every: u64,          // poll interval, seconds (Claude 429s at 60s; a 429 backs off x2 up to 30 min)
    pub auth: Auth,
    pub hint: &'static str, // how to sign in
    pub fetch: fn() -> Usage,
    pub detect: fn() -> bool,
}

pub const PROVIDERS: &[Provider] = &[
    Provider { id: "claude", name: "Claude", short: "Claude", every: 120, auth: Auth::Local, hint: "Run `claude auth login` in Terminal", fetch: crate::claude, detect: detect_claude },
    Provider { id: "openai", name: "ChatGPT · Codex", short: "GPT", every: 60, auth: Auth::Local, hint: "Run `codex login`", fetch: crate::codex, detect: detect_codex },
    Provider { id: "copilot", name: "GitHub Copilot", short: "Copilot", every: 120, auth: Auth::Local, hint: "Run `gh auth login`", fetch: copilot, detect: detect_copilot },
    Provider { id: "gemini", name: "Gemini CLI", short: "Gemini", every: 120, auth: Auth::Local, hint: "Run `gemini` and sign in with Google", fetch: gemini, detect: detect_gemini },
    Provider { id: "cursor", name: "Cursor", short: "Cursor", every: 120, auth: Auth::Local, hint: "Sign in to the Cursor app", fetch: cursor, detect: detect_cursor },
    Provider { id: "antigravity", name: "Antigravity", short: "Agy", every: 120, auth: Auth::Local, hint: "Install agy ≥ 1.5.22 and sign in", fetch: antigravity, detect: detect_antigravity },
    Provider { id: "grok", name: "Grok", short: "Grok", every: 120, auth: Auth::Local, hint: "Run `grok login`", fetch: grok, detect: detect_grok },
    Provider { id: "zai", name: "z.ai GLM Coding Plan", short: "GLM", every: 120, auth: Auth::ApiKey, hint: "Paste your GLM Coding Plan key", fetch: zai, detect: detect_zai },
    Provider { id: "kimi", name: "Kimi Code", short: "Kimi", every: 120, auth: Auth::ApiKey, hint: "Paste your Kimi Code membership key", fetch: kimi, detect: detect_kimi },
    Provider { id: "minimax", name: "MiniMax Coding Plan", short: "MiniMax", every: 120, auth: Auth::ApiKey, hint: "Paste your MiniMax Coding Plan key", fetch: minimax, detect: detect_minimax },
];

fn detect_claude() -> bool {
    !crate::claude_creds().is_empty()
}
fn detect_codex() -> bool {
    crate::codex_home().join("auth.json").exists()
}
fn detect_copilot() -> bool {
    find_bin("gh").is_some() || std::env::var_os("GH_TOKEN").is_some()
}
fn detect_gemini() -> bool {
    home().join(".gemini/oauth_creds.json").exists()
}
fn detect_cursor() -> bool {
    cursor_db().exists()
}
fn detect_antigravity() -> bool {
    agy_bin().is_some()
}
fn detect_grok() -> bool {
    grok_home().join("auth.json").exists()
}
fn detect_zai() -> bool {
    api_key("zai").is_some()
}
fn detect_kimi() -> bool {
    api_key("kimi").is_some()
}
fn detect_minimax() -> bool {
    api_key("minimax").is_some()
}

// ---------- shared helpers ----------

/// Apps started by launchd get PATH=/usr/bin:/bin:/usr/sbin:/sbin; add where CLIs usually live.
/// ponytail: fixed list; a custom install dir needs adding here (or a symlink into ~/.local/bin).
pub fn augment_path() {
    let h = home();
    let mut dirs: Vec<PathBuf> = ["/opt/homebrew/bin", "/usr/local/bin"].iter().map(PathBuf::from).collect();
    for d in [".local/bin", ".npm-global/bin", ".bun/bin", ".volta/bin", ".cargo/bin", ".grok/bin", ".antigravity/bin"] {
        dirs.push(h.join(d));
    }
    if let Ok(rd) = std::fs::read_dir(h.join(".nvm/versions/node")) {
        dirs.extend(rd.flatten().map(|e| e.path().join("bin")));
    }
    let old = std::env::var_os("PATH").unwrap_or_default();
    dirs.extend(std::env::split_paths(&old));
    if let Ok(p) = std::env::join_paths(dirs) {
        // SAFETY: called once at startup, before any other thread exists.
        unsafe { std::env::set_var("PATH", p) };
    }
}

pub fn find_bin(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|p| p.is_file())
}

/// Runs a command with stdin closed and a timeout; returns stdout.
fn run(bin: &std::path::Path, args: &[&str], env: &[(&str, &str)], timeout: u64) -> Result<String, String> {
    let mut cmd = Command::new(bin);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).current_dir(std::env::temp_dir());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().map_err(|e| format!("{}: {e}", bin.display()))?;
    let mut out = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            break st;
        }
        if start.elapsed() > Duration::from_secs(timeout) {
            let _ = child.kill();
            return Err(format!("{} timed out", bin.display()));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let stdout = reader.join().unwrap_or_default();
    if status.success() {
        Ok(stdout)
    } else {
        let mut err = String::new();
        let _ = child.stderr.take().map(|mut e| e.read_to_string(&mut err));
        Err(format!("{}{}", stdout.trim(), err.trim()))
    }
}

fn post_json(url: &str, body: &Value, headers: &[(&str, &str)]) -> Result<Value, String> {
    let mut req = agent().post(url).header("User-Agent", "ai-stats-menubar").header("Content-Type", "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    read_json(req.send(body.to_string()))
}

/// Standard or URL-safe base64, padding optional.
fn b64(s: &str) -> Option<Vec<u8>> {
    let mut out = vec![];
    let (mut buf, mut bits) = (0u32, 0);
    for c in s.trim_end_matches('=').bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        } as u32;
        buf = buf << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

fn jwt_payload(token: &str) -> Option<Value> {
    serde_json::from_slice(&b64(token.split('.').nth(1)?)?).ok()
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.trim().parse().ok())
}

/// ISO-8601 string, or epoch seconds / milliseconds (number or numeric string).
fn ts_any(v: &Value) -> Option<i64> {
    if let Some(s) = v.as_str() {
        if let Ok(d) = DateTime::parse_from_rfc3339(s) {
            return Some(d.timestamp());
        }
    }
    let n = num(v)?;
    Some(if n > 1e12 { (n / 1000.0) as i64 } else { n as i64 })
}

/// "5h", "Weekly", "Daily", "Monthly" or a generic length label.
fn label_for(secs: i64) -> String {
    let m = (secs + 30) / 60;
    match m {
        300 => "5h".into(),
        1440 => "Daily".into(),
        10080 => "Weekly".into(),
        40320..=44640 => "Monthly".into(),
        _ => window_label(m * 60),
    }
}

fn win(label: impl Into<String>, pct: f64, reset: Option<i64>, secs: i64, scoped: bool) -> Window {
    Window { label: label.into(), pct: pct.clamp(0.0, 100.0), reset, secs, scoped }
}

fn first_str<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| v[*k].as_str().filter(|s| !s.is_empty()))
}

// ---------- API keys (Keychain: service "AI Stats Menubar", account = provider id) ----------

const KEY_SERVICE: &str = "AI Stats Menubar";
const NO_KEY: &str = "No plan key: open Settings (gear icon) and paste your subscription key";

pub fn api_key(id: &str) -> Option<String> {
    let o = Command::new("security").args(["find-generic-password", "-s", KEY_SERVICE, "-a", id, "-w"]).output().ok()?;
    let k = String::from_utf8_lossy(&o.stdout).trim().to_string();
    (o.status.success() && !k.is_empty()).then_some(k)
}

/// Saves (or, with an empty key, deletes) a provider's API key.
pub fn set_api_key(id: &str, key: &str) -> Result<(), String> {
    let key = key.trim();
    if key.is_empty() {
        let _ = Command::new("security").args(["delete-generic-password", "-s", KEY_SERVICE, "-a", id]).output();
        return Ok(());
    }
    let hex: String = key.bytes().map(|b| format!("{b:02x}")).collect();
    let mut child = Command::new("security")
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    writeln!(child.stdin.take().unwrap(), "add-generic-password -U -a \"{id}\" -s \"{KEY_SERVICE}\" -X \"{hex}\"").map_err(|e| e.to_string())?;
    child.wait().map_err(|e| e.to_string())?;
    (api_key(id).as_deref() == Some(key)).then_some(()).ok_or_else(|| "could not save the key to Keychain".into())
}

// ---------- GitHub Copilot ----------

fn copilot() -> Usage {
    let token = match std::env::var("GH_TOKEN").ok().filter(|t| !t.is_empty()) {
        Some(t) => t,
        None => {
            let gh = find_bin("gh").ok_or("GitHub CLI not found: install it and run `gh auth login`")?;
            run(&gh, &["auth", "token"], &[], 10).map_err(|_| "GitHub CLI not signed in: run `gh auth login`")?.trim().to_string()
        }
    };
    let v = get_json("https://api.github.com/copilot_internal/user", &[("Authorization", &format!("token {token}")), ("Accept", "application/json")])?;
    parse_copilot(&v)
}

fn parse_copilot(v: &Value) -> Usage {
    let reset = ts_any(&v["quota_reset_date_utc"]).or_else(|| {
        let d = NaiveDate::parse_from_str(v["quota_reset_date"].as_str()?, "%Y-%m-%d").ok()?;
        Some(d.and_hms_opt(0, 0, 0)?.and_utc().timestamp())
    });
    let ws: Vec<Window> = [("premium_interactions", "Premium"), ("chat", "Chat"), ("completions", "Completions")]
        .iter()
        .filter_map(|(key, label)| {
            let q = &v["quota_snapshots"][key];
            if q["unlimited"].as_bool() == Some(true) || num(&q["entitlement"]).unwrap_or(0.0) <= 0.0 {
                return None;
            }
            Some(win(*label, 100.0 - num(&q["percent_remaining"])?, reset, 30 * 86400, false))
        })
        .collect();
    if ws.is_empty() {
        return Err("No limited Copilot quota on this account (unlimited, or no Copilot)".into());
    }
    Ok((v["copilot_plan"].as_str().unwrap_or("copilot").to_string(), ws))
}

// ---------- Gemini CLI ----------

/// Gemini CLI's public installed-app OAuth client, read from the installed package (as CodexBar does).
fn gemini_client() -> Option<(String, String)> {
    if let (Ok(id), Ok(secret)) = (std::env::var("GEMINI_OAUTH_CLIENT_ID"), std::env::var("GEMINI_OAUTH_CLIENT_SECRET")) {
        return Some((id, secret));
    }
    let bin = std::fs::canonicalize(find_bin("gemini")?).ok()?;
    const FILES: [&str; 4] = [
        "bundle/gemini.js",
        "dist/src/code_assist/oauth2.js",
        "node_modules/@google/gemini-cli-core/dist/src/code_assist/oauth2.js",
        "libexec/lib/node_modules/@google/gemini-cli/bundle/gemini.js",
    ];
    let grab = |text: &str, name: &str| -> Option<String> {
        let rest = &text[text.find(&format!("{name} = "))? + name.len() + 3..];
        let q = rest.chars().next().filter(|c| *c == '\'' || *c == '"')?;
        Some(rest[1..].split(q).next()?.to_string())
    };
    bin.ancestors().flat_map(|dir| FILES.iter().map(move |f| dir.join(f))).find_map(|f| {
        let text = std::fs::read_to_string(f).ok()?;
        Some((grab(&text, "OAUTH_CLIENT_ID")?, grab(&text, "OAUTH_CLIENT_SECRET")?))
    })
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    let enc = |s: &str| -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect()
    };
    pairs.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect::<Vec<_>>().join("&")
}

fn gemini() -> Usage {
    let dir = home().join(".gemini");
    let settings: Value = std::fs::read_to_string(dir.join("settings.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    if let Some(t @ ("gemini-api-key" | "vertex-ai")) = settings["security"]["auth"]["selectedType"].as_str() {
        return Err(format!("Gemini CLI uses {t}: no subscription quota to show"));
    }
    let path = dir.join("oauth_creds.json");
    let mut creds: Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .ok_or("No Gemini CLI login: run `gemini` and sign in with Google")?;
    let expired = num(&creds["expiry_date"]).unwrap_or(0.0) / 1000.0 < (now() + 60) as f64;
    if expired || creds["access_token"].as_str().unwrap_or("").is_empty() {
        // Google access tokens last 1h; refresh like the CLI does and write back (the refresh token does not rotate).
        let (id, secret) = gemini_client().ok_or("Gemini login expired and the Gemini CLI package was not found: run `gemini` once")?;
        let refresh = creds["refresh_token"].as_str().ok_or("No Gemini refresh token: run `gemini` and sign in")?.to_string();
        let body = form_encode(&[("client_id", &id), ("client_secret", &secret), ("refresh_token", &refresh), ("grant_type", "refresh_token")]);
        let r = read_json(agent().post("https://oauth2.googleapis.com/token").header("Content-Type", "application/x-www-form-urlencoded").send(body))
            .map_err(|e| format!("Gemini login expired ({e}): run `gemini` and sign in"))?;
        let o = creds.as_object_mut().ok_or("bad oauth_creds.json")?;
        o.insert("access_token".into(), r["access_token"].clone());
        o.insert("expiry_date".into(), json!((now() + r["expires_in"].as_i64().unwrap_or(3600)) * 1000));
        if r["id_token"].is_string() {
            o.insert("id_token".into(), r["id_token"].clone());
        }
        let _ = std::fs::write(&path, serde_json::to_string_pretty(&creds).unwrap_or_default());
    }
    let auth = format!("Bearer {}", creds["access_token"].as_str().unwrap_or(""));
    let h = [("Authorization", auth.as_str())];
    let la = post_json("https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist", &json!({"metadata": {"ideType": "GEMINI_CLI", "pluginType": "GEMINI"}}), &h)?;
    let project = la["cloudaicompanionProject"].as_str().or(la["cloudaicompanionProject"]["id"].as_str()).or(la["cloudaicompanionProject"]["projectId"].as_str());
    let unsupported = la["ineligibleTiers"].as_array().is_some_and(|a| a.iter().any(|t| t["reasonCode"] == "UNSUPPORTED_CLIENT"));
    if project.is_none() && unsupported {
        return Err("Google stopped serving Gemini CLI quota to personal, AI Pro and Ultra accounts (Jun 2026); Workspace/Standard still work".into());
    }
    let q = post_json("https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota", &project.map_or(json!({}), |p| json!({"project": p})), &h)?;
    let plan = la["paidTier"]["name"].as_str().map(String::from).unwrap_or_else(|| {
        let hd = jwt_payload(creds["id_token"].as_str().unwrap_or("")).is_some_and(|p| p["hd"].is_string());
        match la["currentTier"]["id"].as_str() {
            Some("standard-tier") => "Paid",
            Some("legacy-tier") => "Legacy",
            Some("free-tier") if hd => "Workspace",
            _ => "Free",
        }
        .into()
    });
    let ws = parse_gemini(&q);
    if ws.is_empty() {
        return Err("Gemini returned no quota buckets".into());
    }
    Ok((plan, ws))
}

/// Daily quota per model family: lowest remaining fraction among that family's models.
fn parse_gemini(q: &Value) -> Vec<Window> {
    let mut tiers: Vec<(&str, f64, Option<i64>)> = vec![];
    for b in q["buckets"].as_array().into_iter().flatten() {
        let (Some(model), Some(frac)) = (b["modelId"].as_str(), num(&b["remainingFraction"])) else { continue };
        let m = model.to_lowercase();
        let tier = if m.contains("flash-lite") {
            "Flash Lite"
        } else if m.contains("flash") {
            "Flash"
        } else if m.contains("pro") {
            "Pro"
        } else {
            continue;
        };
        let reset = ts_any(&b["resetTime"]);
        match tiers.iter_mut().find(|t| t.0 == tier) {
            Some(t) if frac < t.1 => *t = (tier, frac, reset),
            Some(_) => {}
            None => tiers.push((tier, frac, reset)),
        }
    }
    let order = |t: &str| ["Pro", "Flash", "Flash Lite"].iter().position(|x| *x == t).unwrap_or(9);
    tiers.sort_by_key(|t| order(t.0));
    tiers.iter().map(|(tier, frac, reset)| win(*tier, 100.0 - frac * 100.0, *reset, 86400, *tier == "Flash Lite")).collect()
}

// ---------- Cursor ----------

fn cursor_db() -> PathBuf {
    home().join("Library/Application Support/Cursor/User/globalStorage/state.vscdb")
}

#[link(name = "System")]
unsafe extern "C" {
    fn CCKeyDerivationPBKDF(alg: u32, pw: *const u8, pw_len: usize, salt: *const u8, salt_len: usize, prf: u32, rounds: u32, out: *mut u8, out_len: usize) -> i32;
    fn CCCrypt(op: u32, alg: u32, opts: u32, key: *const u8, key_len: usize, iv: *const u8, data: *const u8, data_len: usize, out: *mut u8, out_cap: usize, moved: *mut usize) -> i32;
}

/// Chromium/Electron "safe storage" (v10): AES-128-CBC, key = PBKDF2-SHA1(keychain password, "saltysalt", 1003).
fn chromium_crypt(encrypt: bool, password: &str, data: &[u8]) -> Option<Vec<u8>> {
    let mut key = [0u8; 16];
    let iv = [b' '; 16];
    let mut out = vec![0u8; data.len() + 16];
    let mut moved = 0usize;
    // kCCPBKDF2 = 2, kCCPRFHmacAlgSHA1 = 1; kCCEncrypt = 0 / kCCDecrypt = 1, kCCAlgorithmAES = 0, kCCOptionPKCS7Padding = 1
    unsafe {
        if CCKeyDerivationPBKDF(2, password.as_ptr(), password.len(), b"saltysalt".as_ptr(), 9, 1, 1003, key.as_mut_ptr(), 16) != 0 {
            return None;
        }
        let op = if encrypt { 0 } else { 1 };
        if CCCrypt(op, 0, 1, key.as_ptr(), 16, iv.as_ptr(), data.as_ptr(), data.len(), out.as_mut_ptr(), out.len(), &mut moved) != 0 {
            return None;
        }
    }
    out.truncate(moved);
    Some(out)
}

fn cursor_token() -> Result<String, String> {
    let sqlite = find_bin("sqlite3").unwrap_or_else(|| PathBuf::from("/usr/bin/sqlite3"));
    let db = cursor_db();
    let hex = run(&sqlite, &["-readonly", &db.to_string_lossy(), "SELECT hex(value) FROM ItemTable WHERE key='cursorAuth/accessToken' LIMIT 1;"], &[], 10)?;
    let bytes: Vec<u8> = (0..hex.trim().len() / 2).filter_map(|i| u8::from_str_radix(&hex.trim()[i * 2..i * 2 + 2], 16).ok()).collect();
    // Stored as UTF-8 text, or as UTF-16LE in a BLOB.
    let text = if bytes.len() > 1 && bytes.len() % 2 == 0 && bytes.iter().skip(1).step_by(2).all(|b| *b == 0) {
        String::from_utf16_lossy(&bytes.chunks(2).map(|c| c[0] as u16 | (c[1] as u16) << 8).collect::<Vec<_>>())
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let text = text.trim().trim_matches('"').to_string();
    if text.is_empty() {
        return Err("Cursor is not signed in: open Cursor and sign in".into());
    }
    let Some(enc) = text.strip_prefix("cursor-safe-storage:v1:") else { return Ok(text) };
    let data = b64(enc).ok_or("bad Cursor token encoding")?;
    let data = data.strip_prefix(b"v10").ok_or("unsupported Cursor token encryption")?;
    let password = ["Cursor Key", "Cursor"]
        .iter()
        .find_map(|acct| {
            let o = Command::new("security").args(["find-generic-password", "-s", "Cursor Safe Storage", "-a", acct, "-w"]).output().ok()?;
            o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
        .ok_or("Allow access to \"Cursor Safe Storage\" in Keychain to read the Cursor login")?;
    let plain = chromium_crypt(false, &password, data).ok_or("could not decrypt the Cursor token")?;
    Ok(String::from_utf8_lossy(&plain).into_owned())
}

/// ponytail: no token refresh; the Cursor app renews its own token while it runs.
fn cursor() -> Usage {
    let token = cursor_token()?;
    let claims = jwt_payload(&token).ok_or("Cursor token is not a JWT")?;
    if num(&claims["exp"]).is_some_and(|e| (e as i64) < now() + 60) {
        return Err("Cursor login expired: open Cursor to renew it".into());
    }
    let sub = claims["sub"].as_str().unwrap_or("");
    let user = sub.rsplit('|').next().unwrap_or(sub);
    let cookie = format!("WorkosCursorSessionToken={user}%3A%3A{token}");
    let v = get_json("https://cursor.com/api/usage-summary", &[("Cookie", &cookie), ("Accept", "application/json")])?;
    parse_cursor(&v)
}

fn parse_cursor(v: &Value) -> Usage {
    let plan = match v["membershipType"].as_str().unwrap_or("") {
        "enterprise" => "Enterprise",
        "express" => "Start",
        "free" => "Free",
        "free_trial" => "Pro Trial",
        "hobby" => "Hobby",
        "pro" | "pro_student" => "Pro",
        "pro_plus" => "Pro+",
        "team" => "Team",
        "ultra" => "Ultra",
        other if !other.is_empty() => other,
        _ => "Cursor",
    };
    let p = &v["individualUsage"]["plan"];
    // ponytail: percent = used/limit of the included plan (cents), else Cursor's own totalPercentUsed.
    let pct = match (num(&p["used"]), num(&p["limit"])) {
        (Some(u), Some(l)) if l > 0.0 => u / l * 100.0,
        _ => num(&p["totalPercentUsed"]).ok_or("Cursor returned no plan usage")?,
    };
    let end = ts_any(&v["billingCycleEnd"]);
    let secs = match (ts_any(&v["billingCycleStart"]), end) {
        (Some(s), Some(e)) if e > s => e - s,
        _ => 30 * 86400,
    };
    let mut ws = vec![win("Monthly", pct, end, secs, false)];
    for (key, label) in [("autoPercentUsed", "Auto"), ("apiPercentUsed", "API")] {
        if let Some(x) = num(&p[key]) {
            ws.push(win(label, x, end, secs, true));
        }
    }
    Ok((plan.into(), ws))
}

// ---------- Antigravity (agy CLI) ----------

fn agy_bin() -> Option<PathBuf> {
    std::env::var_os("ANTIGRAVITY_CLI_PATH").map(PathBuf::from).or_else(|| find_bin("agy"))
}

fn antigravity() -> Usage {
    let bin = agy_bin().ok_or("Antigravity CLI not found: `brew install --cask antigravity-cli`")?;
    let out = run(&bin, &["usage", "--json"], &[("AGY_CLI_DISABLE_AUTO_UPDATE", "true")], 90)
        .map_err(|e| if e.to_lowercase().contains("sign") { "Antigravity CLI is signed out: run `agy` and sign in".into() } else { format!("`agy usage --json` failed (needs agy ≥ 1.5.22): {e}") })?;
    let v: Value = serde_json::from_str(out.get(out.find('{').unwrap_or(0)..).unwrap_or("")).map_err(|_| "Unexpected `agy usage --json` output")?;
    parse_antigravity(&v)
}

fn parse_antigravity(v: &Value) -> Usage {
    if let Some(st) = v["status"].as_str().filter(|s| *s != "SUCCESS") {
        return Err(format!("agy usage: {st}"));
    }
    let groups = [&v["command"]["data"]["groups"], &v["groups"], &v["response"]["groups"], &v["summary"]["groups"]]
        .into_iter()
        .find_map(|g| g.as_array())
        .ok_or("agy usage returned no quota groups")?;
    let title = |g: &Value| {
        let n = first_str(g, &["displayName", "display_name", "name"]).unwrap_or("Models");
        let l = n.to_lowercase();
        if l.contains("gemini") && !l.chars().any(|c| c.is_ascii_digit()) {
            "Gemini".to_string()
        } else if l.contains("claude") || l.contains("gpt") {
            "Claude/GPT".to_string()
        } else {
            n.to_string()
        }
    };
    let mut ws = vec![];
    for (gi, g) in groups.iter().enumerate() {
        let gname = title(g);
        for b in g["buckets"].as_array().into_iter().flatten() {
            if b["disabled"].as_bool() == Some(true) {
                continue;
            }
            let Some(frac) = [&b["remainingFraction"], &b["remaining_fraction"], &b["remaining"]["remainingFraction"], &b["remaining"]["remaining_fraction"]]
                .into_iter()
                .find_map(num)
            else {
                continue;
            };
            let window = b["window"].as_str().unwrap_or("").to_lowercase();
            let (kind, secs) = if ["session", "5h", "5-hour", "five hour", "five-hour"].iter().any(|k| window.contains(k)) {
                ("5h".to_string(), 18000)
            } else if window.contains("week") {
                ("Weekly".to_string(), 604800)
            } else {
                (first_str(b, &["displayName", "display_name", "bucketId", "bucket_id"]).unwrap_or("Quota").to_string(), 86400)
            };
            let reset = ts_any(&b["resetTime"]).or_else(|| ts_any(&b["reset_time"]));
            let (label, scoped) = match (gi, kind.as_str()) {
                (0, _) => (kind.clone(), false),
                (_, "Weekly") => (gname.clone(), true),
                _ => (format!("{gname} {kind}"), true),
            };
            ws.push(win(label, 100.0 - frac * 100.0, reset, secs, scoped));
        }
    }
    if ws.is_empty() {
        return Err("agy usage returned no quota buckets".into());
    }
    ws.sort_by_key(|w| (w.scoped, w.secs));
    Ok((groups.first().map(title).unwrap_or_default(), ws))
}

// ---------- Grok (xAI) ----------

fn grok_home() -> PathBuf {
    std::env::var_os("GROK_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".grok"))
}

/// ponytail: HTTP path only (CodexBar's fallback); the CLI renews ~/.grok/auth.json itself.
fn grok() -> Usage {
    let auth: Value = std::fs::read_to_string(grok_home().join("auth.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .ok_or("No Grok CLI login: run `grok login`")?;
    let entries = auth.as_object().ok_or("bad ~/.grok/auth.json")?;
    let pick = |f: &dyn Fn(&str) -> bool| entries.iter().find(|(k, v)| f(k) && v["key"].as_str().is_some_and(|s| !s.is_empty())).map(|(_, v)| v);
    let entry = pick(&|k| k.starts_with("https://auth.x.ai::")).or_else(|| pick(&|k| k.contains("/sign-in"))).ok_or("No Grok CLI login: run `grok login`")?;
    if ts_any(&entry["expires_at"]).is_some_and(|e| e < now()) {
        return Err("Grok login expired: run `grok` to renew it".into());
    }
    let bearer = format!("Bearer {}", entry["key"].as_str().unwrap_or(""));
    let h = [("Authorization", bearer.as_str()), ("x-xai-token-auth", "xai-grok-cli"), ("Accept", "application/json")];
    let v = get_json("https://cli-chat-proxy.grok.com/v1/billing?format=credits", &h)?;
    let plan = get_json("https://cli-chat-proxy.grok.com/v1/settings", &h)
        .ok()
        .and_then(|s| s["subscription_tier_display"].as_str().map(String::from))
        .unwrap_or_else(|| "Grok".into());
    Ok((plan, parse_grok(&v)?))
}

fn parse_grok(v: &Value) -> Result<Vec<Window>, String> {
    let c = if v["config"].is_object() { &v["config"] } else { v };
    let pct = num(&c["creditUsagePercent"])
        .or_else(|| {
            let cap = num(&c["onDemandCap"]["val"]).filter(|x| *x > 0.0)?;
            Some(num(&c["onDemandUsed"]["val"])? / cap * 100.0)
        })
        .or_else(|| {
            let limit = num(&v["monthlyLimit"]["val"]).filter(|x| *x > 0.0)?;
            Some(num(&v["usage"]["totalUsed"]["val"])? / limit * 100.0)
        })
        .ok_or("Grok returned no usage")?;
    let end = ts_any(&c["currentPeriod"]["end"]).or_else(|| ts_any(&c["billingPeriodEnd"])).or_else(|| ts_any(&v["billingCycle"]["billingPeriodEnd"]));
    let start = ts_any(&c["currentPeriod"]["start"]).or_else(|| ts_any(&c["billingPeriodStart"]));
    let secs = match (start, end) {
        (Some(s), Some(e)) if e > s => e - s,
        _ => 604800,
    };
    Ok(vec![win(label_for(secs), pct, end, secs, false)])
}

// ---------- z.ai GLM Coding Plan ----------

fn zai() -> Usage {
    let key = api_key("zai").ok_or(NO_KEY)?;
    let auth = format!("Bearer {key}");
    let mut err = String::new();
    for host in ["https://api.z.ai", "https://open.bigmodel.cn"] {
        match get_json(&format!("{host}/api/monitor/usage/quota/limit"), &[("Authorization", &auth), ("accept", "application/json")]) {
            Ok(v) if v["success"] == true => return parse_zai(&v),
            Ok(v) => err = v["msg"].as_str().unwrap_or("z.ai rejected the key").to_string(),
            Err(e) => err = e,
        }
    }
    Err(err)
}

fn parse_zai(v: &Value) -> Usage {
    let d = &v["data"];
    let mut ws = vec![];
    for l in d["limits"].as_array().into_iter().flatten() {
        let minutes = match (num(&l["unit"]).unwrap_or(0.0) as i64, num(&l["number"]).unwrap_or(0.0) as i64) {
            (1, n) => n * 1440,
            (3, n) => n * 60,
            (5, n) => n,
            (6, n) => n * 10080,
            _ => 0,
        };
        let Some(pct) = num(&l["percentage"]) else { continue };
        let reset = num(&l["nextResetTime"]).map(|ms| (ms / 1000.0) as i64);
        match l["type"].as_str() {
            Some("TOKENS_LIMIT" | "CREDIT_LIMIT") if minutes > 0 => ws.push(win(label_for(minutes * 60), pct, reset, minutes * 60, false)),
            Some("TIME_LIMIT") => ws.push(win("MCP", pct, reset, 30 * 86400, true)),
            _ => {}
        }
    }
    if ws.is_empty() {
        return Err("z.ai returned no Coding Plan limits".into());
    }
    ws.sort_by_key(|w| (w.scoped, w.secs));
    let plan = first_str(d, &["planName", "plan", "plan_type", "packageName", "level"]).unwrap_or("GLM");
    Ok((plan.into(), ws))
}

// ---------- Kimi Code ----------

fn kimi() -> Usage {
    let key = api_key("kimi").ok_or(NO_KEY)?;
    let auth = format!("Bearer {key}");
    let mut err = String::new();
    for host in ["https://api.kimi.ai", "https://api.kimi.com"] {
        match get_json(&format!("{host}/coding/v1/usages"), &[("Authorization", &auth), ("Accept", "application/json")]).and_then(|v| parse_kimi(&v)) {
            Ok(u) => return Ok(u),
            Err(e) => err = e,
        }
    }
    Err(err)
}

fn parse_kimi(v: &Value) -> Usage {
    let pct_of = |d: &Value| -> Option<f64> {
        let limit = num(&d["limit"]).filter(|l| *l > 0.0)?;
        let used = num(&d["used"]).or_else(|| Some(limit - num(&d["remaining"])?))?;
        Some(used / limit * 100.0)
    };
    let mut ws = vec![];
    if v["usages"].is_object() {
        // Newer ratio pools.
        for (key, label, secs, scoped) in [("limit_5h", "5h", 18000, false), ("limit_7d", "Weekly", 604800, false), ("limit_month_total", "Monthly", 30 * 86400, true), ("limit_month_code", "Code monthly", 30 * 86400, true)] {
            let p = &v["usages"][key];
            if let Some(r) = num(&p["used_ratio"]) {
                ws.push(win(label, r.min(1.0) * 100.0, ts_any(&p["reset_time"]), secs, scoped));
            }
        }
    } else {
        if let Some(d) = v["limits"].get(0).map(|l| &l["detail"]) {
            if let Some(p) = pct_of(d) {
                let mins = num(&v["limits"][0]["window"]["duration"]).unwrap_or(300.0) as i64;
                ws.push(win(label_for(mins * 60), p, ts_any(&d["resetTime"]), mins * 60, false));
            }
        }
        if let Some(p) = pct_of(&v["usage"]) {
            ws.push(win("Weekly", p, ts_any(&v["usage"]["resetTime"]), 604800, false));
        }
    }
    if ws.is_empty() {
        return Err(v["message"].as_str().or(v["error"]["message"].as_str()).unwrap_or("Kimi returned no usage").to_string());
    }
    let plan = match v["user"]["membership"]["level"].as_str() {
        Some("LEVEL_FREE") => "Adagio",
        Some("LEVEL_TRIAL") => "Andante",
        Some("LEVEL_BASIC") => "Moderato",
        Some("LEVEL_INTERMEDIATE") => "Allegretto",
        Some("LEVEL_ADVANCED") => "Allegro",
        Some(other) => other,
        None => "Kimi Code",
    };
    Ok((plan.into(), ws))
}

// ---------- MiniMax Coding Plan ----------

fn minimax() -> Usage {
    let key = api_key("minimax").ok_or(NO_KEY)?;
    let auth = format!("Bearer {key}");
    let h = [("Authorization", auth.as_str()), ("accept", "application/json"), ("Content-Type", "application/json"), ("MM-API-Source", "ai-stats-menubar")];
    let mut err = String::new();
    for host in ["https://api.minimax.io", "https://api.minimaxi.com"] {
        for path in ["/v1/token_plan/remains", "/v1/api/openplatform/coding_plan/remains"] {
            match get_json(&format!("{host}{path}"), &h) {
                Ok(v) if num(&v["base_resp"]["status_code"]).unwrap_or(0.0) == 0.0 => return parse_minimax(&v),
                Ok(v) => err = v["base_resp"]["status_msg"].as_str().unwrap_or("MiniMax rejected the key").to_string(),
                Err(e) => err = e,
            }
        }
    }
    Err(err)
}

fn parse_minimax(v: &Value) -> Usage {
    let items = v["model_remains"].as_array().or(v["data"]["model_remains"].as_array()).ok_or("MiniMax returned no plan data")?;
    let item = items
        .iter()
        .find(|i| i["model_name"].as_str().is_some_and(|n| n.to_lowercase().contains("text")))
        .or(items.first())
        .ok_or("MiniMax returned no plan data")?;
    // `*_usage_count` is the REMAINING count (per CodexBar's reading of the API).
    let window = |total: &str, remaining: &str, rem_pct: &str, start: &str, end: &str, left: &str| -> Option<(f64, Option<i64>, i64)> {
        let pct = match (num(&item[total]), num(&item[remaining])) {
            (Some(t), Some(r)) if t > 0.0 => (t - r).max(0.0) / t * 100.0,
            _ => 100.0 - num(&item[rem_pct])?,
        };
        let (s, e) = (ts_any(&item[start]), ts_any(&item[end]));
        let reset = e.filter(|e| *e > now()).or_else(|| {
            let l = num(&item[left])?;
            Some(now() + if l > 1e6 { (l / 1000.0) as i64 } else { l as i64 })
        });
        let secs = match (s, e) {
            (Some(s), Some(e)) if e > s => e - s,
            _ => 18000,
        };
        Some((pct, reset, secs))
    };
    let mut ws = vec![];
    if let Some((p, r, s)) = window("current_interval_total_count", "current_interval_usage_count", "current_interval_remaining_percent", "start_time", "end_time", "remains_time") {
        ws.push(win(label_for(s), p, r, s, false));
    }
    if let Some((p, r, s)) = window("current_weekly_total_count", "current_weekly_usage_count", "current_weekly_remaining_percent", "weekly_start_time", "weekly_end_time", "weekly_remains_time") {
        ws.push(win(label_for(s), p, r, s, false));
    }
    if ws.is_empty() {
        return Err("MiniMax returned no usage windows".into());
    }
    let plan = first_str(item, &["current_subscribe_title", "plan_name", "combo_title", "current_plan_title"])
        .or(item["current_combo_card"]["title"].as_str())
        .or(first_str(v, &["current_subscribe_title", "plan_name", "combo_title", "current_plan_title"]))
        .unwrap_or("Coding Plan");
    Ok((plan.into(), ws))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(u: &Usage) -> Vec<(String, i64, bool)> {
        u.as_ref().unwrap().1.iter().map(|w| (w.label.clone(), w.pct.round() as i64, w.scoped)).collect()
    }

    #[test]
    fn parses_new_providers() {
        let copilot: Value = serde_json::from_str(r#"{"copilot_plan":"individual","quota_reset_date":"2027-01-01","quota_snapshots":{
            "chat":{"entitlement":200,"remaining":150,"percent_remaining":75.0,"unlimited":false},
            "completions":{"entitlement":2000,"remaining":2000,"percent_remaining":100.0,"unlimited":false},
            "premium_interactions":{"entitlement":0,"remaining":0,"percent_remaining":0.0,"unlimited":false}}}"#).unwrap();
        let u = parse_copilot(&copilot);
        assert_eq!(labels(&u), [("Chat".into(), 25, false), ("Completions".into(), 0, false)]);
        assert_eq!(u.unwrap().1[0].reset, Some(1798761600));

        let gemini: Value = serde_json::from_str(r#"{"buckets":[
            {"modelId":"gemini-3-pro","remainingFraction":0.6,"resetTime":"2026-12-21T00:00:00Z"},
            {"modelId":"gemini-3.5-pro","remainingFraction":0.4,"resetTime":"2026-12-21T00:00:00Z"},
            {"modelId":"gemini-3-flash","remainingFraction":0.9},{"modelId":"gemini-3-flash-lite","remainingFraction":1.0}]}"#).unwrap();
        let w: Vec<_> = parse_gemini(&gemini).iter().map(|w| (w.label.clone(), w.pct.round() as i64, w.scoped)).collect();
        assert_eq!(w, [("Pro".into(), 60, false), ("Flash".into(), 10, false), ("Flash Lite".into(), 0, true)]);

        let cursor: Value = serde_json::from_str(r#"{"membershipType":"pro","billingCycleStart":"2026-12-01T00:00:00Z","billingCycleEnd":"2026-12-31T00:00:00Z",
            "individualUsage":{"plan":{"used":1500,"limit":2000,"autoPercentUsed":40,"apiPercentUsed":10}}}"#).unwrap();
        let u = parse_cursor(&cursor);
        assert_eq!(labels(&u), [("Monthly".into(), 75, false), ("Auto".into(), 40, true), ("API".into(), 10, true)]);
        assert_eq!(u.unwrap().0, "Pro");

        let agy: Value = serde_json::from_str(r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[
            {"displayName":"Gemini Models","buckets":[{"bucketId":"g5","window":"5h","remainingFraction":0.8,"resetTime":"2026-12-20T18:00:00Z"},
                                                     {"bucketId":"gw","window":"weekly","remaining_fraction":0.5}]},
            {"display_name":"Claude and GPT","buckets":[{"window":"session","remainingFraction":0.0},{"window":"weekly","disabled":true,"remainingFraction":1}]}]}}}"#).unwrap();
        let u = parse_antigravity(&agy);
        assert_eq!(labels(&u), [("5h".into(), 20, false), ("Weekly".into(), 50, false), ("Claude/GPT 5h".into(), 100, true)]);
        assert_eq!(u.unwrap().0, "Gemini");

        let grok: Value = serde_json::from_str(r#"{"config":{"creditUsagePercent":37.5,
            "currentPeriod":{"start":"2026-12-15T00:00:00Z","end":"2026-12-22T00:00:00Z"}}}"#).unwrap();
        let w = parse_grok(&grok).unwrap();
        assert_eq!((w[0].label.as_str(), w[0].pct, w[0].secs), ("Weekly", 37.5, 604800));

        let zai: Value = serde_json::from_str(r#"{"success":true,"code":200,"data":{"planName":"Pro","limits":[
            {"type":"TOKENS_LIMIT","unit":6,"number":1,"percentage":30,"nextResetTime":1798000000000},
            {"type":"TOKENS_LIMIT","unit":3,"number":5,"percentage":12,"nextResetTime":1797780000000},
            {"type":"TIME_LIMIT","unit":5,"number":1,"percentage":4}]}}"#).unwrap();
        let u = parse_zai(&zai);
        assert_eq!(labels(&u), [("5h".into(), 12, false), ("Weekly".into(), 30, false), ("MCP".into(), 4, true)]);
        assert_eq!(u.unwrap().1[0].reset, Some(1797780000));

        let kimi: Value = serde_json::from_str(r#"{"usage":{"limit":"100","used":"40","remaining":"60","resetTime":"2026-01-09T15:23:13.716839300Z"},
            "limits":[{"window":{"duration":300,"timeUnit":"TIME_UNIT_MINUTE"},"detail":{"limit":"20","remaining":"5","resetTime":"2026-01-09T10:00:00Z"}}],
            "user":{"membership":{"level":"LEVEL_BASIC"}}}"#).unwrap();
        let u = parse_kimi(&kimi);
        assert_eq!(labels(&u), [("5h".into(), 75, false), ("Weekly".into(), 40, false)]);
        assert_eq!(u.unwrap().0, "Moderato");
        let kimi2: Value = serde_json::from_str(r#"{"usages":{"limit_5h":{"used_ratio":0.25,"reset_time":"2026-01-09T10:00:00Z"},"limit_7d":{"used_ratio":1.2}}}"#).unwrap();
        assert_eq!(labels(&parse_kimi(&kimi2)), [("5h".into(), 25, false), ("Weekly".into(), 100, false)]);

        let mm: Value = serde_json::from_str(r#"{"base_resp":{"status_code":0},"model_remains":[{"model_name":"MiniMax-Text",
            "current_interval_total_count":100,"current_interval_usage_count":70,"start_time":1797750000000,"end_time":1797768000000,
            "current_weekly_total_count":1000,"current_weekly_usage_count":900,"weekly_start_time":1797400000,"weekly_end_time":1798004800,
            "current_subscribe_title":"Plus"}]}"#).unwrap();
        let u = parse_minimax(&mm);
        assert_eq!(labels(&u), [("5h".into(), 30, false), ("Weekly".into(), 10, false)]);
        assert_eq!(u.unwrap().0, "Plus");

        assert_eq!(b64("eyJhIjoxfQ").unwrap(), br#"{"a":1}"#);
        assert_eq!(form_encode(&[("t", "1//0g a")]), "t=1%2F%2F0g%20a");
        let enc = chromium_crypt(true, "pw", b"hello token").unwrap();
        assert_eq!(chromium_crypt(false, "pw", &enc).unwrap(), b"hello token");
    }
}
