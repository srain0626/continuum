//! Minimal zero-dependency RFC 8259 JSON codec (with pretty printer),
//! atomic file writes, timestamp helpers, secret redaction, and HTTP/HTTPS client.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Val>),
    Obj(BTreeMap<String, Val>),
}

pub fn jstr(s: impl Into<String>) -> Val {
    Val::Str(s.into())
}
pub fn jnum(n: f64) -> Val {
    Val::Num(n)
}
pub fn jbool(b: bool) -> Val {
    Val::Bool(b)
}
pub fn jobj(pairs: Vec<(&str, Val)>) -> Val {
    Val::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

impl Val {
    pub fn get(&self, k: &str) -> Option<&Val> {
        match self {
            Val::Obj(m) => m.get(k),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Val::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }
    #[allow(dead_code)]
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Val::Num(n) => Some(*n),
            _ => None,
        }
    }
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Val::Num(n) if *n >= 0.0 => Some(*n as u64),
            _ => None,
        }
    }
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Val::Num(n) if n.is_finite() => Some(*n as i64),
            _ => None,
        }
    }
    pub fn as_usize(&self) -> Option<usize> {
        self.as_u64().map(|v| v as usize)
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Val::Bool(b) => Some(*b),
            _ => None,
        }
    }
    pub fn as_arr(&self) -> Option<&[Val]> {
        match self {
            Val::Arr(a) => Some(a.as_slice()),
            _ => None,
        }
    }
    pub fn as_obj(&self) -> Option<&BTreeMap<String, Val>> {
        match self {
            Val::Obj(m) => Some(m),
            _ => None,
        }
    }

    pub fn to_json(&self) -> String {
        let mut out = String::new();
        self.write_to(&mut out);
        out
    }

    pub fn to_json_pretty(&self) -> String {
        let mut out = String::new();
        self.write_pretty(&mut out, 0);
        out.push('\n');
        out
    }

    fn write_to(&self, out: &mut String) {
        match self {
            Val::Null => out.push_str("null"),
            Val::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Val::Num(n) => {
                if !n.is_finite() {
                    out.push_str("null");
                } else if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
                    out.push_str(&format!("{}", *n as i64));
                } else {
                    out.push_str(&format!("{}", n));
                }
            }
            Val::Str(s) => write_json_str(s, out),
            Val::Arr(a) => {
                out.push('[');
                for (i, item) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write_to(out);
                }
                out.push(']');
            }
            Val::Obj(m) => {
                out.push('{');
                for (i, (k, v)) in m.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_str(k, out);
                    out.push(':');
                    v.write_to(out);
                }
                out.push('}');
            }
        }
    }

    fn write_pretty(&self, out: &mut String, indent: usize) {
        let pad = |o: &mut String, n: usize| {
            for _ in 0..n {
                o.push_str("  ");
            }
        };
        match self {
            Val::Arr(a) if !a.is_empty() => {
                out.push_str("[\n");
                for (i, item) in a.iter().enumerate() {
                    pad(out, indent + 1);
                    item.write_pretty(out, indent + 1);
                    if i + 1 < a.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                pad(out, indent);
                out.push(']');
            }
            Val::Obj(m) if !m.is_empty() => {
                out.push_str("{\n");
                for (i, (k, v)) in m.iter().enumerate() {
                    pad(out, indent + 1);
                    write_json_str(k, out);
                    out.push_str(": ");
                    v.write_pretty(out, indent + 1);
                    if i + 1 < m.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                pad(out, indent);
                out.push('}');
            }
            _ => self.write_to(out),
        }
    }
}

fn write_json_str(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\r' | b'\n') {
            self.i += 1;
        }
    }
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }
    fn parse_val(&mut self) -> Result<Val, String> {
        self.ws();
        match self.peek() {
            Some(b'n') => self.lit(b"null", Val::Null),
            Some(b't') => self.lit(b"true", Val::Bool(true)),
            Some(b'f') => self.lit(b"false", Val::Bool(false)),
            Some(b'"') => self.parse_str().map(Val::Str),
            Some(b'[') => self.parse_arr(),
            Some(b'{') => self.parse_obj(),
            Some(b'-' | b'0'..=b'9') => self.parse_num(),
            Some(c) => Err(format!("unexpected char '{}' at {}", c as char, self.i)),
            None => Err("unexpected EOF".to_string()),
        }
    }
    fn lit(&mut self, expected: &[u8], v: Val) -> Result<Val, String> {
        if self.b[self.i..].starts_with(expected) {
            self.i += expected.len();
            Ok(v)
        } else {
            Err(format!("invalid literal at {}", self.i))
        }
    }
    fn parse_hex4(&mut self) -> Result<u16, String> {
        if self.i + 4 > self.b.len() {
            return Err("short unicode escape".to_string());
        }
        let s = std::str::from_utf8(&self.b[self.i..self.i + 4]).map_err(|_| "bad utf8")?;
        self.i += 4;
        u16::from_str_radix(s, 16).map_err(|_| format!("bad hex escape \\u{}", s))
    }
    fn parse_str(&mut self) -> Result<String, String> {
        self.i += 1;
        let mut buf: Vec<u8> = Vec::new();
        while self.i < self.b.len() {
            let c = self.b[self.i];
            self.i += 1;
            if c == b'"' {
                return Ok(String::from_utf8_lossy(&buf).into_owned());
            }
            if c == b'\\' {
                if self.i >= self.b.len() {
                    return Err("unterminated escape".to_string());
                }
                let e = self.b[self.i];
                self.i += 1;
                match e {
                    b'"' => buf.push(b'"'),
                    b'\\' => buf.push(b'\\'),
                    b'/' => buf.push(b'/'),
                    b'b' => buf.push(0x08),
                    b'f' => buf.push(0x0c),
                    b'n' => buf.push(b'\n'),
                    b'r' => buf.push(b'\r'),
                    b't' => buf.push(b'\t'),
                    b'u' => {
                        let u1 = self.parse_hex4()?;
                        let ch = if (0xD800..=0xDBFF).contains(&u1)
                            && self.b[self.i..].starts_with(b"\\u")
                        {
                            self.i += 2;
                            let u2 = self.parse_hex4()?;
                            if (0xDC00..=0xDFFF).contains(&u2) {
                                let cp = 0x10000
                                    + (((u1 - 0xD800) as u32) << 10)
                                    + ((u2 - 0xDC00) as u32);
                                char::from_u32(cp).unwrap_or('\u{FFFD}')
                            } else {
                                '\u{FFFD}'
                            }
                        } else {
                            char::from_u32(u1 as u32).unwrap_or('\u{FFFD}')
                        };
                        let mut tmp = [0u8; 4];
                        buf.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
                    }
                    _ => buf.push(e),
                }
            } else {
                buf.push(c);
            }
        }
        Err("unterminated string".to_string())
    }
    fn parse_num(&mut self) -> Result<Val, String> {
        let st = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.i += 1;
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.i += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.i += 1;
            }
        }
        let s = std::str::from_utf8(&self.b[st..self.i]).map_err(|_| "bad num")?;
        s.parse::<f64>().map(Val::Num).map_err(|_| format!("invalid number '{}'", s))
    }
    fn parse_arr(&mut self) -> Result<Val, String> {
        self.i += 1;
        let mut out = Vec::new();
        self.ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(Val::Arr(out));
        }
        loop {
            out.push(self.parse_val()?);
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(Val::Arr(out));
                }
                _ => return Err(format!("expected ',' or ']' at {}", self.i)),
            }
        }
    }
    fn parse_obj(&mut self) -> Result<Val, String> {
        self.i += 1;
        let mut out = BTreeMap::new();
        self.ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(Val::Obj(out));
        }
        loop {
            self.ws();
            if self.peek() != Some(b'"') {
                return Err(format!("expected string key at {}", self.i));
            }
            let k = self.parse_str()?;
            self.ws();
            if self.peek() != Some(b':') {
                return Err(format!("expected ':' at {}", self.i));
            }
            self.i += 1;
            let v = self.parse_val()?;
            out.insert(k, v);
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Val::Obj(out));
                }
                _ => return Err(format!("expected ',' or '}}' at {}", self.i)),
            }
        }
    }
}

pub fn parse(input: &str) -> Result<Val, String> {
    let s = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut p = Parser { b: s.as_bytes(), i: 0 };
    let v = p.parse_val()?;
    p.ws();
    if p.i != p.b.len() {
        return Err(format!("trailing garbage at {}", p.i));
    }
    Ok(v)
}

// ---------------------------------------------------------------------------
// Time, atomic file IO, string, secret redaction helpers
// ---------------------------------------------------------------------------

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn unix_now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn iso_now() -> String {
    let secs = unix_now_secs();
    let days = (secs / 86_400) as i64;
    let tod = secs % 86_400;
    let h = tod / 3600;
    let m = (tod % 3600) / 60;
    let s = tod % 60;
    // Howard Hinnant civil_from_days
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if mo <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", yr, mo, d, h, m, s)
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = s.chars().take(keep).collect();
    if max_chars >= 3 {
        out.push_str("...");
    }
    out
}

pub fn atomic_write(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        ".{}.tmp.{}.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("ctm"),
        std::process::id(),
        seq
    ));
    fs::write(&tmp, content.as_bytes()).map_err(|e| format!("write tmp {}: {}", tmp.display(), e))?;
    if fs::rename(&tmp, path).is_err() {
        // On Windows, renaming over an existing file can fail on some FSes; fallback safely.
        let _ = fs::remove_file(path);
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("rename {} -> {}: {}", tmp.display(), path.display(), e)
        })?;
    }
    Ok(())
}

pub fn append_line(path: &Path, line: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("open append {}: {}", path.display(), e))?;
    writeln!(f, "{}", line).map_err(|e| format!("append {}: {}", path.display(), e))?;
    f.flush().map_err(|e| format!("flush {}: {}", path.display(), e))
}

pub fn headless_command(bin: &str) -> Command {
    let mut c = Command::new(bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

pub fn redact_secrets(input: &str) -> String {
    let mut s = input.to_string();
    for prefix in ["AIza", "ya29.", "fk-", "fksess-", "fkpair-", "tvly-", "sk-"] {
        let mut out = String::with_capacity(s.len());
        let mut rest = s.as_str();
        while let Some(pos) = rest.find(prefix) {
            out.push_str(&rest[..pos]);
            let after = &rest[pos + prefix.len()..];
            let tok_len = after
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                .count();
            if tok_len >= 8 {
                out.push_str("<redacted>");
                rest = &after[tok_len..];
            } else {
                out.push_str(prefix);
                rest = after;
            }
        }
        out.push_str(rest);
        s = out;
    }
    for hdr in ["Bearer "] {
        let low = s.to_ascii_lowercase();
        let hlow = hdr.to_ascii_lowercase();
        let mut out = String::with_capacity(s.len());
        let mut idx = 0usize;
        while let Some(rel) = low[idx..].find(&hlow) {
            let pos = idx + rel;
            out.push_str(&s[idx..pos + hdr.len()]);
            let after = &s[pos + hdr.len()..];
            let tok_len = after
                .bytes()
                .take_while(|b| !b.is_ascii_whitespace() && !matches!(b, b'"' | b'\'' | b',' | b'}'))
                .count();
            if tok_len >= 8 {
                out.push_str("<redacted>");
                idx = pos + hdr.len() + tok_len;
            } else {
                idx = pos + hdr.len();
            }
        }
        out.push_str(&s[idx..]);
        s = out;
    }
    s
}

// ---------------------------------------------------------------------------
// Minimal HTTP/HTTPS client
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct HttpResp {
    pub status: u16,
    pub body: Vec<u8>,
}

pub fn parse_http_url(url: &str) -> Result<(bool, String, u16, String), String> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("unsupported URL scheme: {}", url));
    };
    let (hp, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = if let Some(stripped) = hp.strip_prefix('[') {
        let Some(end) = stripped.find(']') else { return Err("bad IPv6 URL".to_string()) };
        let h = stripped[..end].to_string();
        let p = stripped[end + 1..]
            .strip_prefix(':')
            .and_then(|ps| ps.parse::<u16>().ok())
            .unwrap_or(if https { 443 } else { 80 });
        (h, p)
    } else if let Some((h, ps)) = hp.rsplit_once(':') {
        (h.to_string(), ps.parse::<u16>().map_err(|_| "bad URL port")?)
    } else {
        (hp.to_string(), if https { 443 } else { 80 })
    };
    Ok((https, host, port, path))
}

fn decode_chunked(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(nl) = data.windows(2).position(|w| w == b"\r\n") else { break };
        let line = String::from_utf8_lossy(&data[..nl]);
        let hex = line.split(';').next().unwrap_or("").trim();
        let Ok(sz) = usize::from_str_radix(hex, 16) else { break };
        data = &data[nl + 2..];
        if sz == 0 || data.len() < sz {
            break;
        }
        out.extend_from_slice(&data[..sz]);
        data = &data[sz..];
        if data.starts_with(b"\r\n") {
            data = &data[2..];
        }
    }
    out
}

pub fn http_request(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    timeout_s: u64,
) -> Result<HttpResp, String> {
    let (https, host, port, path) = parse_http_url(url)?;
    if https {
        return https_via_curl(method, url, headers, body, timeout_s);
    }
    let body_slice = body.unwrap_or(&[]);
    let mut req = format!(
        "{} {} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\nUser-Agent: continuum/0.1\r\n",
        method, path, host, port
    );
    let mut has_cl = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-length") {
            has_cl = true;
        }
        req.push_str(&format!("{}: {}\r\n", k, v));
    }
    if !has_cl && (!body_slice.is_empty() || matches!(method, "POST" | "PUT" | "PATCH")) {
        req.push_str(&format!("Content-Length: {}\r\n", body_slice.len()));
    }
    req.push_str("\r\n");

    let addr = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve {}:{}: {}", host, port, e))?
        .next()
        .ok_or_else(|| format!("no address for {}:{}", host, port))?;
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(timeout_s.clamp(2, 15)))
        .map_err(|e| format!("connect {}:{}: {}", host, port, e))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(timeout_s.max(2))));
    let _ = s.set_write_timeout(Some(Duration::from_secs(timeout_s.clamp(2, 60))));
    let _ = s.set_nodelay(true);
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    if !body_slice.is_empty() {
        s.write_all(body_slice).map_err(|e| e.to_string())?;
    }
    let _ = s.flush();

    let mut raw = Vec::new();
    match s.read_to_end(&mut raw) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset && !raw.is_empty() => {}
        Err(e) => return Err(format!("read {}:{}: {}", host, port, e)),
    }
    parse_raw_http(&raw)
}

fn parse_raw_http(raw: &[u8]) -> Result<HttpResp, String> {
    let mut slice = raw;
    while slice.starts_with(b"HTTP/") {
        if let Some(he) = slice.windows(4).position(|w| w == b"\r\n\r\n") {
            let hdr_str = String::from_utf8_lossy(&slice[..he]);
            let status = hdr_str
                .lines()
                .next()
                .unwrap_or("")
                .split_whitespace()
                .nth(1)
                .and_then(|c| c.parse::<u16>().ok())
                .unwrap_or(500);
            if status == 100 || (status == 200 && slice[he + 4..].starts_with(b"HTTP/")) {
                slice = &slice[he + 4..];
                continue;
            }
            let chunked = hdr_str
                .lines()
                .any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked"));
            let b = if chunked { decode_chunked(&slice[he + 4..]) } else { slice[he + 4..].to_vec() };
            return Ok(HttpResp { status, body: b });
        }
        break;
    }
    Err("malformed HTTP response".to_string())
}

fn https_via_curl(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    timeout_s: u64,
) -> Result<HttpResp, String> {
    let curl = if cfg!(windows) { "curl.exe" } else { "curl" };
    let mut cmd = headless_command(curl);
    cmd.args(["-sS", "-i", "--max-time", &timeout_s.max(5).to_string(), "-X", method, "--config", "-"]);
    let mut tmp: Option<PathBuf> = None;
    if let Some(b) = body {
        let p = std::env::temp_dir().join(format!("ctm_req_{}_{}.bin", std::process::id(), TMP_SEQ.fetch_add(1, Ordering::Relaxed)));
        fs::write(&p, b).map_err(|e| e.to_string())?;
        cmd.args(["--data-binary", &format!("@{}", p.display())]);
        tmp = Some(p);
    }
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\r', "");
    let mut cfg = format!("url = \"{}\"\nuser-agent = \"continuum/0.1\"\n", esc(url));
    for (k, v) in headers {
        cfg.push_str(&format!("header = \"{}: {}\"\n", esc(k), esc(v)));
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("curl spawn: {}", e))?;
    if let Some(mut sin) = child.stdin.take() {
        let _ = sin.write_all(cfg.as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| format!("curl wait: {}", e))?;
    if let Some(p) = tmp {
        let _ = fs::remove_file(p);
    }
    if !out.status.success() && out.stdout.is_empty() {
        return Err(format!("HTTPS curl failed: {}", redact_secrets(&String::from_utf8_lossy(&out.stderr))));
    }
    parse_raw_http(&out.stdout)
}

pub fn http_json(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    payload: Option<&Val>,
    timeout_s: u64,
) -> Result<(u16, Val), String> {
    let mut hdrs = headers.to_vec();
    let body_bytes = payload.map(|p| {
        if !hdrs.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
            hdrs.push(("Content-Type".to_string(), "application/json".to_string()));
        }
        p.to_json().into_bytes()
    });
    let resp = http_request(method, url, &hdrs, body_bytes.as_deref(), timeout_s)?;
    let txt = String::from_utf8_lossy(&resp.body);
    let val = if txt.trim().is_empty() {
        Val::Null
    } else {
        parse(&txt).unwrap_or_else(|_| jstr(txt.trim()))
    };
    Ok((resp.status, val))
}
