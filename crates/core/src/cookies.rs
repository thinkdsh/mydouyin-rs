//! 抖音 Cookie 模型与导入解析：支持 Cookie-Editor JSON、请求头/Cookie 头与 Copy as cURL。
//!
//! 解析规则参考 Go 实现 `dy_paste_session_1091.go`，并补齐 `.tiktok.com` 误标域名修正：
//! 仅保留抖音域（含子域），空域名/`douyin.com`/`.douyin.com`/`*.tiktok.com` 归一为 `.douyin.com`；
//! 其它域名条目丢弃。导入结果必须包含非空 `sessionid`。

use serde::{Deserialize, Serialize};

fn default_path() -> String {
    "/".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default = "default_path")]
    pub path: String,
    #[serde(default)]
    pub expires: i64,
    #[serde(default)]
    pub secure: bool,
    #[serde(default, rename = "httpOnly", alias = "http_only")]
    pub http_only: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CookieImportError {
    Empty,
    InvalidJson,
    NoCookies,
    MissingSessionid,
    ParseFailed(String),
}

impl std::fmt::Display for CookieImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CookieImportError::Empty => write!(f, "请先粘贴抖音 Cookie 内容"),
            CookieImportError::InvalidJson => write!(f, "JSON Cookie 格式无效，请检查后重新粘贴"),
            CookieImportError::NoCookies => {
                write!(
                    f,
                    "未能解析出有效的抖音 Cookie，请粘贴浏览器 Cookie 请求头或 JSON 数组"
                )
            }
            CookieImportError::MissingSessionid => {
                write!(
                    f,
                    "Cookie 中缺少 sessionid，请复制已登录抖音网页版的完整 Cookie"
                )
            }
            CookieImportError::ParseFailed(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for CookieImportError {}

pub fn logged_in(cookies: &[Cookie]) -> bool {
    sessionid(cookies).is_some()
}

pub fn sessionid(cookies: &[Cookie]) -> Option<String> {
    cookies
        .iter()
        .find(|c| c.name == "sessionid" && !c.value.trim().is_empty())
        .map(|c| c.value.clone())
}

/// 组装 `Cookie` 请求头：同名 Cookie（例如来自 `.douyin.com` 与 `www.douyin.com`
/// 两个子域）按名字去重，保留首个非空值（无值保留首个），跳过空名/含控制字符的值，
/// 与 [`sessionid`] 的选择保持一致。保持首次出现顺序。
pub fn cookie_header(cookies: &[Cookie]) -> String {
    use std::collections::HashMap;
    let mut order: Vec<&str> = Vec::new();
    let mut chosen: HashMap<&str, &str> = HashMap::new();
    for c in cookies {
        if c.name.trim().is_empty() || !valid_cookie_value(&c.value) {
            continue;
        }
        match chosen.get_mut(c.name.as_str()) {
            Some(value) => {
                if value.trim().is_empty() && !c.value.trim().is_empty() {
                    *value = c.value.as_str();
                }
            }
            None => {
                chosen.insert(c.name.as_str(), c.value.as_str());
                order.push(c.name.as_str());
            }
        }
    }
    order
        .into_iter()
        .filter_map(|name| chosen.get(name).map(|v| format!("{name}={v}")))
        .collect::<Vec<_>>()
        .join("; ")
}

pub fn parse_import(raw: &str) -> Result<Vec<Cookie>, CookieImportError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(CookieImportError::Empty);
    }
    let cookies = if s.starts_with('[') || s.starts_with('{') {
        parse_json_cookies(s)?
    } else {
        let header = extract_header_cookie(s);
        parse_header_cookies(&header)
    };
    if cookies.is_empty() {
        return Err(CookieImportError::NoCookies);
    }
    if !logged_in(&cookies) {
        return Err(CookieImportError::MissingSessionid);
    }
    Ok(cookies)
}

pub(crate) fn valid_cookie_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    name.bytes()
        .all(|b| !(b <= 0x20 || b >= 0x7f || b == b';' || b == b'=' || b == b','))
}

/// Cookie 值不允许包含 CR/LF 及其它控制字符（防止请求头注入）。
pub(crate) fn valid_cookie_value(value: &str) -> bool {
    !value.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn normalize_domain(raw: &str) -> Option<String> {
    let d = raw.trim().to_ascii_lowercase();
    if d.is_empty() || d == "douyin.com" || d == ".douyin.com" {
        return Some(".douyin.com".into());
    }
    let no_dot = d.trim_start_matches('.');
    if no_dot == "douyin.com" {
        return Some(".douyin.com".into());
    }
    if no_dot == "tiktok.com" || no_dot.ends_with(".tiktok.com") {
        return Some(".douyin.com".into());
    }
    if no_dot.ends_with(".douyin.com") {
        return Some(d);
    }
    None
}

#[derive(Debug, Deserialize)]
struct JsonCookie {
    #[serde(default)]
    name: String,
    #[serde(default)]
    value: String,
    #[serde(default)]
    domain: String,
    #[serde(default)]
    path: String,
    #[serde(default, rename = "expirationDate")]
    expiration_date: Option<f64>,
    #[serde(default)]
    expires: Option<f64>,
    #[serde(default)]
    secure: Option<bool>,
    #[serde(default, rename = "httpOnly", alias = "http_only")]
    http_only: Option<bool>,
}

fn parse_json_cookies(s: &str) -> Result<Vec<Cookie>, CookieImportError> {
    let value: serde_json::Value =
        serde_json::from_str(s).map_err(|_| CookieImportError::InvalidJson)?;
    let items: Vec<JsonCookie> = if value.is_array() {
        serde_json::from_value(value).map_err(|_| CookieImportError::InvalidJson)?
    } else if value.is_object() {
        let Some(cookies_val) = value.get("cookies") else {
            return Err(CookieImportError::InvalidJson);
        };
        if !cookies_val.is_array() {
            return Err(CookieImportError::InvalidJson);
        }
        serde_json::from_value(cookies_val.clone()).map_err(|_| CookieImportError::InvalidJson)?
    } else {
        return Err(CookieImportError::InvalidJson);
    };
    Ok(normalize_json_cookies(items))
}

fn normalize_json_cookies(items: Vec<JsonCookie>) -> Vec<Cookie> {
    let mut out: Vec<Cookie> = Vec::new();
    for it in items {
        let name = it.name.trim().to_string();
        if !valid_cookie_name(&name) {
            continue;
        }
        let value = it.value.trim().to_string();
        if !valid_cookie_value(&value) {
            continue;
        }
        let Some(domain) = normalize_domain(&it.domain) else {
            continue;
        };
        let path = {
            let p = it.path.trim();
            if p.is_empty() {
                "/".to_string()
            } else {
                p.to_string()
            }
        };
        let expires = it
            .expiration_date
            .filter(|v| *v > 0.0)
            .map(|v| v as i64)
            .or_else(|| it.expires.filter(|v| *v > 0.0).map(|v| v as i64))
            .unwrap_or(0);
        let cookie = Cookie {
            name,
            value,
            domain,
            path,
            expires,
            secure: it.secure.unwrap_or(false),
            http_only: it.http_only.unwrap_or(false),
        };
        let key_matches = |c: &Cookie| {
            c.name == cookie.name
                && c.domain.eq_ignore_ascii_case(&cookie.domain)
                && c.path == cookie.path
        };
        if let Some(idx) = out.iter().position(key_matches) {
            out[idx] = cookie;
        } else {
            out.push(cookie);
        }
    }
    out
}

fn strip_cookie_prefix(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"cookie:") {
        s.get(7..)
    } else {
        None
    }
}

fn looks_like_http_header_line(line: &str) -> bool {
    const METHODS: [&str; 7] = [
        "GET ", "POST ", "PUT ", "HEAD ", "OPTIONS ", "DELETE ", "PATCH ",
    ];
    if METHODS.iter().any(|m| line.starts_with(m)) {
        return true;
    }
    let Some(colon) = line.find(':') else {
        return false;
    };
    if colon == 0 {
        return false;
    }
    if let Some(eq) = line.find('=') {
        if eq < colon {
            return false;
        }
    }
    line[..colon]
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn extract_header_cookie(s: &str) -> String {
    let low = s.to_ascii_lowercase();
    if low.starts_with("curl ")
        || low.starts_with("curl.exe ")
        || low.starts_with("fetch(")
        || low.starts_with("await fetch(")
    {
        let curl = extract_curl_cookie(s);
        if !curl.is_empty() {
            return curl;
        }
    }
    if s.contains('\n') || s.contains('\r') {
        let mut found: Vec<String> = Vec::new();
        let mut in_cookie = false;
        for line in s.lines() {
            let l = line.trim();
            if l.is_empty() {
                in_cookie = false;
                continue;
            }
            if let Some(rest) = strip_cookie_prefix(l) {
                in_cookie = true;
                let v = rest.trim();
                if !v.is_empty() {
                    found.push(v.to_string());
                }
                continue;
            }
            if in_cookie {
                if looks_like_http_header_line(l) {
                    in_cookie = false;
                    continue;
                }
                found.push(l.to_string());
            }
        }
        if !found.is_empty() {
            return found.join("; ");
        }
    }
    let mut flat = s.replace("\r\n", " ");
    flat = flat.replace(['\n', '\r'], " ");
    flat = flat.trim().to_string();
    if let Some(rest) = strip_cookie_prefix(&flat) {
        flat = rest.trim().to_string();
    }
    if flat.len() >= 2
        && ((flat.starts_with('"') && flat.ends_with('"'))
            || (flat.starts_with('\'') && flat.ends_with('\'')))
    {
        flat = flat[1..flat.len() - 1].trim().to_string();
    }
    flat
}

fn parse_header_cookies(header: &str) -> Vec<Cookie> {
    let mut out: Vec<Cookie> = Vec::new();
    for seg in header.split(';') {
        let seg = seg.trim();
        let Some((name, val)) = seg.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let val = val.trim();
        if !valid_cookie_name(name) || !valid_cookie_value(val) {
            continue;
        }
        let cookie = Cookie {
            name: name.to_string(),
            value: val.to_string(),
            domain: ".douyin.com".into(),
            path: "/".into(),
            expires: 0,
            secure: false,
            http_only: false,
        };
        if let Some(idx) = out.iter().position(|c| c.name == cookie.name) {
            out[idx] = cookie;
        } else {
            out.push(cookie);
        }
    }
    out
}

fn extract_curl_cookie(raw: &str) -> String {
    let trimmed = raw.trim();
    let low = trimmed.to_ascii_lowercase();
    let is_cmd = raw.contains("^\"")
        || raw.contains("^\r\n")
        || raw.contains("^\n")
        || low.starts_with("curl.exe ");
    let mut flat = if is_cmd {
        unescape_windows_cmd_curl(trimmed)
    } else {
        trimmed.to_string()
    };
    flat = flat.replace("\\\r\n", " ").replace("\\\n", " ");

    let tokens = tokenize_shell(&flat);
    let mut parts: Vec<String> = Vec::new();
    let mut pending: Option<bool> = None; // Some(true)=cookie 值, Some(false)=header 行
    for tok in &tokens {
        if let Some(is_cookie) = pending.take() {
            push_curl_arg(&mut parts, tok, is_cookie);
            continue;
        }
        if tok.eq_ignore_ascii_case("-b") || tok.eq_ignore_ascii_case("--cookie") {
            pending = Some(true);
            continue;
        }
        if tok.eq_ignore_ascii_case("-H") || tok.eq_ignore_ascii_case("--header") {
            pending = Some(false);
            continue;
        }
        if let Some(v) = strip_flag_eq(tok, &["-b", "--cookie"]) {
            push_curl_arg(&mut parts, v, true);
            continue;
        }
        if let Some(v) = strip_flag_eq(tok, &["-H", "--header"]) {
            push_curl_arg(&mut parts, v, false);
        }
    }
    if !parts.is_empty() {
        return parts.join("; ");
    }
    for line in flat.lines() {
        let l = line.trim();
        let lower = l.to_ascii_lowercase();
        if let Some(idx) = lower.find("cookie:") {
            let val = l[idx + 7..].trim();
            let val = val.trim_end_matches(['\\', '"', '\'', '^', ' ']);
            let val = val.trim_start_matches(['"', '\'', ' ']);
            if !val.is_empty() {
                return val.to_string();
            }
        }
    }
    String::new()
}

fn push_curl_arg(parts: &mut Vec<String>, arg: &str, is_cookie: bool) {
    let v = arg.trim();
    if v.is_empty() {
        return;
    }
    if is_cookie {
        parts.push(v.to_string());
    } else if let Some(rest) = strip_cookie_prefix(v) {
        let cv = rest.trim();
        if !cv.is_empty() {
            parts.push(cv.to_string());
        }
    }
}

fn strip_flag_eq<'a>(token: &'a str, flags: &[&str]) -> Option<&'a str> {
    for flag in flags {
        if token.len() > flag.len()
            && token.as_bytes()[..flag.len()].eq_ignore_ascii_case(flag.as_bytes())
            && token.as_bytes()[flag.len()] == b'='
        {
            return token.get(flag.len() + 1..);
        }
    }
    None
}

fn tokenize_shell(s: &str) -> Vec<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let (val, next) = read_shell_arg(bytes, i);
        if next <= i {
            i += 1;
        } else {
            i = next;
        }
        out.push(val);
    }
    out
}

/// 读取一个 shell 参数：支持 POSIX 单引号、ANSI-C `$'...'`、双引号反斜杠转义、
/// 相邻片段拼接（`'note='\''hi'`）与反斜杠转义的非引号字符。
fn read_shell_arg(bytes: &[u8], start: usize) -> (String, usize) {
    let mut i = start;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    let mut out: Vec<u8> = Vec::new();
    let mut matched = false;
    while i < bytes.len() && !matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
            matched = true;
            i += 2;
            while i < bytes.len() {
                let ch = bytes[i];
                i += 1;
                if ch == b'\\' && i < bytes.len() {
                    let esc = bytes[i];
                    i += 1;
                    match esc {
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        other => out.push(other),
                    }
                    continue;
                }
                if ch == b'\'' {
                    break;
                }
                out.push(ch);
            }
            continue;
        }
        if bytes[i] == b'\'' {
            matched = true;
            i += 1;
            while i < bytes.len() && bytes[i] != b'\'' {
                out.push(bytes[i]);
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'\'' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'"' {
            matched = true;
            i += 1;
            while i < bytes.len() {
                let ch = bytes[i];
                i += 1;
                if ch == b'\\' && i < bytes.len() {
                    let esc = bytes[i];
                    i += 1;
                    if matches!(esc, b'"' | b'\\' | b'$' | b'`') {
                        out.push(esc);
                    } else {
                        out.push(b'\\');
                        out.push(esc);
                    }
                    continue;
                }
                if ch == b'"' {
                    break;
                }
                out.push(ch);
            }
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            matched = true;
            out.push(bytes[i + 1]);
            i += 2;
            continue;
        }
        if matched {
            break;
        }
        while i < bytes.len()
            && !matches!(
                bytes[i],
                b' ' | b'\t' | b'\r' | b'\n' | b'\'' | b'"' | b'\\'
            )
        {
            out.push(bytes[i]);
            i += 1;
        }
        matched = true;
    }
    (String::from_utf8_lossy(&out).into_owned(), i)
}

/// 还原 Windows cmd Copy as cURL 的 `^` 行续行与转义字符，保留 `^\\^"` 为 `\"` 供引号扫描识别。
fn unescape_windows_cmd_curl(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'^' {
            let mut j = i + 1;
            while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                j += 1;
            }
            if j + 1 < bytes.len() && bytes[j] == b'\r' && bytes[j + 1] == b'\n' {
                out.push(b' ');
                i = j + 2;
                continue;
            }
            if j < bytes.len() && bytes[j] == b'\n' {
                out.push(b' ');
                i = j + 1;
                continue;
            }
            if i + 3 < bytes.len()
                && bytes[i + 1] == b'\\'
                && bytes[i + 2] == b'^'
                && bytes[i + 3] == b'"'
            {
                out.extend_from_slice(b"\\\"");
                i += 4;
                continue;
            }
            if i + 1 < bytes.len()
                && matches!(
                    bytes[i + 1],
                    b'"' | b'%'
                        | b'!'
                        | b'&'
                        | b';'
                        | b'='
                        | b'|'
                        | b'<'
                        | b'>'
                        | b'('
                        | b')'
                        | b'^'
                )
            {
                out.push(bytes[i + 1]);
                i += 2;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(cs: &[Cookie]) -> Vec<&str> {
        cs.iter().map(|c| c.name.as_str()).collect()
    }

    #[test]
    fn json_array_normalizes_domains_filters_and_dedupes() {
        let raw = r#"[
            {"name":"sessionid","value":"sess","domain":".tiktok.com","path":"/","httpOnly":true},
            {"name":"ttwid","value":"tt","domain":"www.tiktok.com"},
            {"name":"other","value":"x","domain":".example.com"},
            {"name":"sid","value":"one","domain":"douyin.com","path":"/a","expirationDate":1700000000.9},
            {"name":"sid","value":"two","domain":".douyin.com","path":"/a","expires":1700000001},
            {"name":"msToken","value":"m","domain":"","path":""},
            {"name":"bad name","value":"x","domain":".douyin.com"},
            {"name":"","value":"x","domain":".douyin.com"}
        ]"#;
        let cs = parse_import(raw).unwrap();
        assert_eq!(names(&cs), vec!["sessionid", "ttwid", "sid", "msToken"]);
        assert_eq!(cs[0].domain, ".douyin.com");
        assert!(cs[0].http_only);
        assert_eq!(cs[1].domain, ".douyin.com");
        // 同 (name, domain, path) 后者覆盖前者，且 expirationDate/expires 取正整数秒。
        assert_eq!(cs[2].value, "two");
        assert_eq!(cs[2].path, "/a");
        assert_eq!(cs[2].expires, 1_700_000_001);
        assert_eq!(cs[3].domain, ".douyin.com");
        assert_eq!(cs[3].path, "/");
    }

    #[test]
    fn json_rejects_control_chars_in_values() {
        // 含 CR/LF 的 sessionid 被丢弃，只剩其它 Cookie → 缺 sessionid。
        let raw = r#"[{"name":"sessionid","value":"x\r\nInjected: 1","domain":".douyin.com"},{"name":"ttwid","value":"tt","domain":".douyin.com"}]"#;
        assert_eq!(parse_import(raw), Err(CookieImportError::MissingSessionid));

        // 其它 Cookie 值含控制字符被过滤，不影响合法条目。
        let raw = r#"{"cookies":[
            {"name":"sessionid","value":"sess","domain":".douyin.com"},
            {"name":"bad","value":"x\r\nInjected: 1","domain":".douyin.com"},
            {"name":"ctrl","value":"a\u0000b","domain":".douyin.com"},
            {"name":"ttwid","value":"tt","domain":".douyin.com"}
        ]}"#;
        let cs = parse_import(raw).unwrap();
        assert_eq!(names(&cs), vec!["sessionid", "ttwid"]);
        assert_eq!(cookie_header(&cs), "sessionid=sess; ttwid=tt");
    }

    #[test]
    fn json_wrapper_and_empty_cases() {
        let raw = r#"{"cookies":[{"name":"sessionid","value":"s","domain":".douyin.com"}]}"#;
        let cs = parse_import(raw).unwrap();
        assert_eq!(names(&cs), vec!["sessionid"]);

        assert_eq!(parse_import("[]"), Err(CookieImportError::NoCookies));
        assert_eq!(
            parse_import(r#"{"cookies":[]}"#),
            Err(CookieImportError::NoCookies)
        );
        assert_eq!(parse_import("{}"), Err(CookieImportError::InvalidJson));
        assert_eq!(
            parse_import("[not json"),
            Err(CookieImportError::InvalidJson)
        );
        assert_eq!(parse_import("   "), Err(CookieImportError::Empty));
    }

    #[test]
    fn raw_cookie_header_single_and_multiline() {
        let cs = parse_import("Cookie: sessionid=s1; ttwid=t1; sessionid=s2").unwrap();
        assert_eq!(names(&cs), vec!["sessionid", "ttwid"]);
        assert_eq!(cs[0].value, "s2");
        assert_eq!(cs[0].domain, ".douyin.com");
        assert_eq!(cs[0].path, "/");

        // 多行（续行直到其它 header 行停止）。
        let multi = "GET / HTTP/2\r\n\
                     accept: text/html\r\n\
                     Cookie: sessionid=sess1;\r\n\
                     ttwid=tt1\r\n\
                     origin: https://www.douyin.com\r\n";
        let cs = parse_import(multi).unwrap();
        assert_eq!(names(&cs), vec!["sessionid", "ttwid"]);
        assert_eq!(cs[0].value, "sess1");
        assert_eq!(cs[1].value, "tt1");

        // 缺少 sessionid。
        assert_eq!(
            parse_import("ttwid=t1; msToken=m"),
            Err(CookieImportError::MissingSessionid)
        );
        assert_eq!(
            parse_import("not-a-cookie"),
            Err(CookieImportError::NoCookies)
        );
    }

    #[test]
    fn bash_curl_header_cookie() {
        let raw = "curl 'https://www.douyin.com/aweme/v1/web/feed/' \\\n  -H 'cookie: sessionid=curl_sess; ttwid=curl_tw' \\\n  -H 'origin: https://www.douyin.com'";
        let cs = parse_import(raw).unwrap();
        assert_eq!(names(&cs), vec!["sessionid", "ttwid"]);
        assert_eq!(cs[0].value, "curl_sess");
    }

    #[test]
    fn bash_curl_cookie_flag_and_escaped_quotes() {
        let raw = "curl 'https://www.douyin.com/' \\\n  -b $'sessionid=ansi_sess; ttwid=abc'";
        let cs = parse_import(raw).unwrap();
        assert_eq!(names(&cs), vec!["sessionid", "ttwid"]);
        assert_eq!(cs[0].value, "ansi_sess");

        let raw =
            "curl 'https://www.douyin.com/' -H 'cookie: note='\\''hi'\\''; sessionid=quote_sess'";
        let cs = parse_import(raw).unwrap();
        assert_eq!(cs[0].name, "note");
        assert_eq!(cs[0].value, "'hi'");
        assert_eq!(cs[1].name, "sessionid");
        assert_eq!(cs[1].value, "quote_sess");
    }

    #[test]
    fn windows_cmd_curl_with_caret_escapes() {
        let raw = "curl ^\"https://www.douyin.com/aweme/v1/web/feed/^\" ^\r\n\
                   \x20 -H ^\"accept: application/json^\" ^\r\n\
                   \x20 -b ^\"sessionid=cmd_sess; unread=^%7B^%22ub^%22^%3A^%22694^%22^%7D; foo=^\\^\"bar^\\^\"; ttwid=cmd_tw^\" ^\r\n\
                   \x20 -H ^\"origin: https://www.douyin.com^\"";
        let cs = parse_import(raw).unwrap();
        assert_eq!(names(&cs), vec!["sessionid", "unread", "foo", "ttwid"]);
        assert_eq!(cs[0].value, "cmd_sess");
        assert_eq!(cs[1].value, "%7B%22ub%22%3A%22694%22%7D");
        assert_eq!(cs[2].value, "\"bar\"");
        assert_eq!(cs[3].value, "cmd_tw");
        assert_eq!(
            cookie_header(&cs),
            "sessionid=cmd_sess; unread=%7B%22ub%22%3A%22694%22%7D; foo=\"bar\"; ttwid=cmd_tw"
        );
    }

    #[test]
    fn header_parser_rejects_all_control_chars() {
        let header = "sessionid=sess; ctla=a\u{0001}b; ctlb=x\u{007f}y; ttwid=tt";
        let cs = parse_import(header).unwrap();
        assert_eq!(names(&cs), vec!["sessionid", "ttwid"]);
        assert_eq!(cs[0].value, "sess");
        assert_eq!(cs[1].value, "tt");
    }

    #[test]
    fn cookie_header_dedupes_by_name_across_subdomains() {
        let cs = vec![
            Cookie {
                name: "sessionid".into(),
                value: "".into(),
                domain: "www.douyin.com".into(),
                path: "/".into(),
                expires: 0,
                secure: true,
                http_only: true,
            },
            Cookie {
                name: "sessionid".into(),
                value: "sess".into(),
                domain: ".douyin.com".into(),
                path: "/".into(),
                expires: 0,
                secure: false,
                http_only: true,
            },
            Cookie {
                name: "sessionid".into(),
                value: "other".into(),
                domain: "www.douyin.com".into(),
                path: "/".into(),
                expires: 0,
                secure: false,
                http_only: true,
            },
            Cookie {
                name: "ttwid".into(),
                value: "tt".into(),
                domain: ".douyin.com".into(),
                path: "/".into(),
                expires: 0,
                secure: false,
                http_only: false,
            },
        ];
        // 首个 sessionid 为空值时采用后续非空值；之后的重复值忽略；保持首次出现顺序。
        assert_eq!(cookie_header(&cs), "sessionid=sess; ttwid=tt");
        assert_eq!(sessionid(&cs).as_deref(), Some("sess"));
    }

    #[test]
    fn cookie_header_joins_pairs_without_attributes() {
        let cs = vec![
            Cookie {
                name: "a".into(),
                value: "1".into(),
                domain: ".douyin.com".into(),
                path: "/".into(),
                expires: 0,
                secure: true,
                http_only: true,
            },
            Cookie {
                name: "sessionid".into(),
                value: "v".into(),
                domain: ".douyin.com".into(),
                path: "/".into(),
                expires: 0,
                secure: false,
                http_only: false,
            },
        ];
        assert_eq!(cookie_header(&cs), "a=1; sessionid=v");
        assert!(logged_in(&cs));
        assert_eq!(sessionid(&cs).as_deref(), Some("v"));
    }
}
