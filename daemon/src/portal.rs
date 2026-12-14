//! 认证引擎: 探测 → GET 登录页 → POST 表单 → 复核放行。
//!
//! 实测环境: 贺州学院校园网, 门户为 zaxsoft(石斧软件)的 bossWeb 门户
//! (Server: bossWebV1.0.1, AC 侧为 axe_bras/1.0)。
//! 门户地址不写死: 未认证时 AC 302 劫持任意 HTTP, 程序跟着跳转地址走即可换学校不改代码;
//! 只有 SELF_SERVICE_URL(自助后台兜底)与 BASE_FORM_DEFAULTS(表单字段兜底)是默认常量。
//!
//! 门户协议要点(逐字段实机验证):
//! 1. 未认证时 AC 302 劫持任意 HTTP, query 即会话绑定参数, 必须原样带回
//! 2. 登录 = 向同一 URL POST B 组 9 字段 + userId/passwd(表单编码, 值百分号编码)
//! 3. 是否上线只看复核探测的响应头(无 Location = 已放行), 不解析中文
//! 4. 撞槽位绝不自动顶号, 只提示到自助管理后台手动下线

use std::net::Ipv4Addr;
use std::thread;
use std::time::Duration;

use crate::http::HttpClient;

/// 源 IP 探测用的任意公网目标(UDP connect 不实际发包, 仅让内核按路由表选定出口与源地址)
const SOURCE_PROBE_HOST: &str = "8.8.8.8";
/// 自助管理后台(下线指引跳转目标的默认值; 配了门户地址就按 <基地址>/self/ 拼)
pub const SELF_SERVICE_URL: &str = "http://10.255.2.249/self/";
/// 认证成功后记录「门户基地址 + 网关参数」的文件(tmpfs), 供 offline 子命令强制下线用
const GATEWAY_PATH: &str = "/tmp/portalkeeper.gateway";

/// 探测地址 (host, path)
pub const PROBE_URLS: [(&str, &str); 2] = [
    ("www.msftconnecttest.com", "/connecttest.txt"),
    ("connect.rom.miui.com", "/generate_204"),
];

/// 电脑端 UA (占 PC 槽)
pub const UA_PC: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
(KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

/// 手机端真实机型池(占手机槽), 每次认证随机选择, 降低 UA 指纹识别概率
const MOBILE_DEVICES: [&str; 6] = [
    "Pixel 7",
    "Pixel 7 Pro",
    "SM-S911B",
    "SM-S916B",
    "Pixel 8",
    "SM-A546B",
];

pub fn random_mobile_ua() -> String {
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64 ^ d.as_secs() ^ (std::process::id() as u64) << 8)
        .unwrap_or(12345);
    let idx = (seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407)
        % MOBILE_DEVICES.len() as u64) as usize;
    format!(
        "Mozilla/5.0 (Linux; Android 13; {}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Mobile Safari/537.36",
        MOBILE_DEVICES[idx]
    )
}

/// B 组配置字段默认值(优先从登录页动态解析, 缺失时兜底)
const BASE_FORM_DEFAULTS: [(&str, &str); 9] = [
    ("scheme", "http"),
    ("serverIp", "tomcat_server:80"),
    ("hostIp", "http://127.0.0.1:8081/"),
    ("auth_type", "0"),
    ("isBindMac1", "0"),
    ("pageid", "-1"),
    ("templatetype", "1"),
    ("listbindmac", "0"),
    ("recordmac", "0"),
];

/// 槽位冲突关键词(命中 → 绝不自动顶号, 引导自助后台手动下线)
const CONFLICT_KEYWORDS: [&str; 6] = ["已在线", "重复", "超限", "终端", "绑定", "占用"];
/// 凭据错误关键词
const BADPASS_KEYWORDS: [&str; 1] = ["密码错误"];

/// 一条认证线路(单线模式=默认线路; 多线模式=每条物理线一个)
#[derive(Debug, Clone)]
pub struct LineCfg {
    pub name: String,
    /// 手动指定的门户地址(留空 = 只用劫持自动发现);
    /// 可填基地址 http://10.10.0.1 或从浏览器抄来的完整登录页地址
    pub portal_url: String,
    pub trusted_portal: String,
    pub probe_url: String,
    /// 出口网卡名(如 eth1); None=按源 IP/默认路由
    pub device: Option<String>,
    /// 绑定源 IP; None=自动探测
    pub source: Option<Ipv4Addr>,
    pub username: String,
    pub password: String,
    /// pc | mobile
    pub ua: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProbeState {
    Online,
    Captive(String),
    Unreachable(String),
    Inconclusive,
    Mixed,
}

/// Compare the scheme, host, and effective port. Reject ambiguous authorities.
pub fn portal_origin(url: &str) -> Option<String> {
    if url
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace() || b == b'\\')
    {
        return None;
    }
    let (scheme, rest) = url.split_once("://")?;
    let default_port = match scheme {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().ok().filter(|p| *p != 0)?),
        None => (authority, default_port),
    };
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
    {
        return None;
    }
    let host = host.to_ascii_lowercase();
    Some(if port == default_port {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}:{port}")
    })
}

fn join_portal_location(url: &str, location: &str) -> Option<String> {
    let origin = portal_origin(url)?;
    let location = location.trim();
    if location.is_empty() || location.starts_with('#') {
        return None;
    }
    let joined = if location.starts_with("//") {
        format!("{}:{location}", origin.split(':').next()?)
    } else if location.starts_with('/') {
        format!("{origin}{location}")
    } else if location.split('/').next()?.contains(':') {
        location.to_string()
    } else {
        let authority = url.split_once("://")?.1;
        let path_index = authority.find(['/', '?', '#']).unwrap_or(authority.len());
        let path = authority[path_index..].split(['?', '#']).next()?;
        if location.starts_with('?') {
            format!("{origin}{path}{location}")
        } else {
            let directory = path
                .rsplit_once('/')
                .map(|(parent, _)| parent)
                .unwrap_or("");
            format!("{origin}{directory}/{location}")
        }
    };
    portal_origin(&joined).map(|_| joined)
}

fn probe_response_is_online(host: &str, path: &str, status: u16, body: &[u8]) -> bool {
    match (host, path) {
        ("www.msftconnecttest.com", "/connecttest.txt") => {
            status == 200 && String::from_utf8_lossy(body).trim() == "Microsoft Connect Test"
        }
        ("connect.rom.miui.com", "/generate_204") => status == 204 && body.is_empty(),
        _ => status == 200 || status == 204,
    }
}

pub fn summarize_probes(states: impl IntoIterator<Item = ProbeState>) -> ProbeState {
    let mut online = false;
    let mut captive: Option<String> = None;
    let mut error = None;
    for state in states {
        match state {
            ProbeState::Online => online = true,
            ProbeState::Captive(url) => {
                if captive
                    .as_ref()
                    .is_some_and(|first| portal_origin(first) != portal_origin(&url))
                {
                    return ProbeState::Mixed;
                }
                captive.get_or_insert(url);
            }
            ProbeState::Unreachable(msg) => {
                error.get_or_insert(msg);
            }
            _ => {}
        }
    }
    match (online, captive, error) {
        (true, Some(_), _) => ProbeState::Mixed,
        (true, None, _) => ProbeState::Online,
        (false, Some(url), _) => ProbeState::Captive(url),
        (false, None, Some(msg)) => ProbeState::Unreachable(msg),
        _ => ProbeState::Inconclusive,
    }
}

/// 探测单个地址
fn probe_one(client: &HttpClient, host: &str, path: &str) -> ProbeState {
    match client.request(
        "GET",
        &format!("http://{host}{path}"),
        &[("Accept", "*/*")],
        None,
    ) {
        Ok(resp) => {
            if let Some(loc) = resp
                .header("Location")
                .filter(|_| (300..400).contains(&resp.status))
            {
                // 跨主机/相对路径 => 被劫持; 同主机跳转(如 baidu http→https) => 无结论
                return match captive_target(host, loc) {
                    Some(url) if portal_origin(&url).is_some() => ProbeState::Captive(url),
                    _ => ProbeState::Inconclusive,
                };
            }
            if resp.header("Location").is_none()
                && probe_response_is_online(host, path, resp.status, &resp.body)
            {
                return ProbeState::Online;
            }
            ProbeState::Inconclusive
        }
        Err(e) => ProbeState::Unreachable(e),
    }
}

/// 取 URL 里的主机名(不含 scheme/端口/路径)
pub fn url_host(url: &str) -> &str {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .unwrap_or(url);
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let hostport = &rest[..end];
    match hostport.find(':') {
        Some(i) => &hostport[..i],
        None => hostport,
    }
}

/// 取 URL 的基地址 scheme://host[:port](不含会话参数, 用于写回配置)
pub fn url_base(url: &str) -> String {
    let scheme = if url.starts_with("https://") {
        "https"
    } else {
        "http"
    };
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .unwrap_or(url);
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    format!("{scheme}://{}", &rest[..end])
}

/// 判断 302 Location 是否属于"被门户劫持", 并归一化成可直接请求的绝对地址。
/// 不依赖任何具体学校:
/// - 相对路径 `/xxx` → 劫持, 按请求主机补全
/// - 绝对地址: 主机与请求主机相同 → 正常跳转(如 http→https); 不同 → 劫持
pub fn captive_target(requested_host: &str, loc: &str) -> Option<String> {
    let loc = loc.trim();
    let url = join_portal_location(&format!("http://{requested_host}/"), loc)?;
    if loc.starts_with('/') && !loc.starts_with("//") {
        return Some(url);
    }
    if url_host(&url).eq_ignore_ascii_case(url_host(requested_host)) {
        return None;
    }
    Some(url)
}

/// 该地址是否像门户登录页(含 password 输入框或门户特征词)
pub fn looks_like_portal_page(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    if lower.contains("type=\"password\"") || lower.contains("type='password'") {
        return true;
    }
    [
        "wlanuserip",
        "portal",
        "login.do",
        "self/index",
        "bossweb",
        "石斧",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

/// 解析自定义探测地址: 允许 "http://host/path"、"host/path"、"host"(默认路径 /)。
/// 返回 None 表示留空或不合法, 调用方回退内置地址表。
pub fn parse_probe_url(s: &str) -> Option<(String, String)> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let rest = t.strip_prefix("http://").unwrap_or(t);
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    // 只允许主机名/域名/IPv4[:端口], 防止把奇怪内容拼进请求行
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
    {
        return None;
    }
    Some((host.to_string(), path.to_string()))
}

/// 是否配置了自定义探测地址(逗号分隔多个时至少一个合法);
/// 供启动日志/联通测试的输出展示(不解析具体地址)
pub fn has_custom_probe(s: &str) -> bool {
    s.split(',').any(|t| parse_probe_url(t).is_some())
}

/// 本次探测要用的地址表: 配了自定义地址就只用它(支持逗号分隔多个,
/// 应对单个探测站被 DNS 劫持/抽风的场景), 全部不合法才回退内置地址表
pub fn probe_targets(custom: &str) -> Vec<(String, String)> {
    let list: Vec<(String, String)> = custom.split(',').filter_map(parse_probe_url).collect();
    if list.is_empty() {
        PROBE_URLS
            .iter()
            .map(|(h, p)| (h.to_string(), p.to_string()))
            .collect()
    } else {
        list
    }
}

/// 并发探测地址表, 任一给出结论即返回 (Some(true)=在线 / Some(false)=被劫持 / None=无结论)。
/// custom_probe 为空 = 用内置地址; 非空且合法 = 只用用户配置的地址(可多个, 判断是否联网用)
pub fn connectivity_test(client: &HttpClient, custom_probe: &str) -> (Option<bool>, String) {
    match run_probes(client, custom_probe) {
        ProbeState::Online => (Some(true), "探测通过".into()),
        ProbeState::Captive(loc) => (Some(false), url_base(&loc)),
        ProbeState::Mixed => (None, "探测结果冲突，暂缓认证".into()),
        ProbeState::Unreachable(e) => (None, e),
        ProbeState::Inconclusive => (None, "所有探测地址均无结论（仅 IPv4）".into()),
    }
}

fn run_probes(client: &HttpClient, custom_probe: &str) -> ProbeState {
    summarize_probes(
        check_connectivity(client, custom_probe)
            .into_iter()
            .map(|(_, state)| state),
    )
}

pub fn check_connectivity(client: &HttpClient, custom_probe: &str) -> Vec<(String, ProbeState)> {
    let targets = if custom_probe.trim().is_empty() {
        login_probe_targets()
    } else {
        probe_targets(custom_probe)
    };
    thread::scope(|scope| {
        let tasks: Vec<_> = targets
            .into_iter()
            .map(|(host, path)| {
                let url = format!("{host}{path}");
                (url, scope.spawn(move || probe_one(client, &host, &path)))
            })
            .collect();
        tasks
            .into_iter()
            .map(|(url, task)| (url, task.join().unwrap_or(ProbeState::Inconclusive)))
            .collect()
    })
}

/// 登录流程用的探测地址表: 默认内置 3 个;
/// 环境变量 CAMPUS_AUTH_PROBE 可覆盖(逗号分隔 host[:port]/path), 供测试或自定义
/// (与桌面版同名同格式, 便于用同一套假门户做端到端验证)。
pub fn login_probe_targets() -> Vec<(String, String)> {
    if let Ok(v) = std::env::var("CAMPUS_AUTH_PROBE") {
        let list: Vec<(String, String)> = v
            .split(',')
            .filter_map(|s| {
                let s = s.trim();
                if s.is_empty() {
                    return None;
                }
                match s.find('/') {
                    Some(i) => Some((s[..i].to_string(), s[i..].to_string())),
                    None => Some((s.to_string(), "/".to_string())),
                }
            })
            .collect();
        if !list.is_empty() {
            return list;
        }
    }
    PROBE_URLS
        .iter()
        .map(|(h, p)| (h.to_string(), p.to_string()))
        .collect()
}

/// 探测拿劫持 Location; 已在线返回标记。
/// 没有劫持响应时回退到配置里的门户地址(portal_url), 都没有则返回 None。
/// 校验并归一化手动填写的门户地址: 允许 http://host[/path...] 或裸 host/path
pub fn parse_portal_url(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let with_scheme = if t.starts_with("http://") || t.starts_with("https://") {
        t.to_string()
    } else {
        format!("http://{t}")
    };
    portal_origin(&with_scheme).map(|_| with_scheme)
}

/// 跟随跳转抓取登录页, 返回 (最终 URL, HTML, Cookie)。最多 3 跳。
/// 相对 Location 按当前 URL 补全, 因此不依赖任何写死的门户地址。
fn fetch_login_page(
    client: &HttpClient,
    start_url: &str,
    ua: &str,
    log: &(dyn Fn(&str) + Sync),
    trusted_origin: Option<&str>,
) -> Result<(String, String, String), String> {
    let mut url = start_url.to_string();
    for hop in 0..3 {
        let origin = portal_origin(&url).ok_or("门户地址无效")?;
        if trusted_origin.is_some_and(|trusted| trusted != origin) {
            return Err(format!("门户跳转到了未确认的地址 {origin}"));
        }
        let resp = client.request(
            "GET",
            &url,
            &[
                ("User-Agent", ua),
                (
                    "Accept",
                    "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                ),
                ("Accept-Language", "zh-CN,zh;q=0.9"),
            ],
            None,
        )?;
        if let Some(loc) = resp
            .header("Location")
            .filter(|_| (300..400).contains(&resp.status))
        {
            (log)("门户页面发生跳转");
            let next = join_portal_location(&url, loc).ok_or("门户跳转地址无效")?;
            url = next;
            if hop == 2 {
                return Err("跳转次数过多, 未拿到登录页".into());
            }
            continue;
        }
        if resp.status != 200 {
            return Err(format!("登录页 HTTP {}", resp.status));
        }
        let html = decode_body(&resp.body);
        let cookie = resp
            .header("Set-Cookie")
            .and_then(|c| c.split(';').next())
            .unwrap_or("")
            .trim()
            .to_string();
        return Ok((url, html, cookie));
    }
    Err("未拿到登录页".into())
}

/// 只做"找认证服务器": 探测劫持(或验证手填的门户地址), 返回门户基地址。
/// 用于 `detect-portal` 子命令, 不登录、不改任何状态。
pub fn detect_portal(
    client: &HttpClient,
    portal_url: &str,
    log: &(dyn Fn(&str) + Sync),
) -> Option<String> {
    for (host, path) in login_probe_targets() {
        if let ProbeState::Captive(url) = probe_one(client, &host, &path) {
            (log)(&format!("探测 {host}{path} -> 302 被劫持: {url}"));
            let base = url_base(&url);
            match fetch_login_page(client, &url, UA_PC, log, None) {
                Ok((final_url, html, _)) => (log)(&format!(
                    "  登录页{} (最终地址 {final_url})",
                    if looks_like_portal_page(&html) {
                        "正常"
                    } else {
                        "内容不像门户登录页"
                    }
                )),
                Err(e) => (log)(&format!("  登录页抓取失败: {e}")),
            }
            return Some(base);
        }
    }
    if let Some(p) = parse_portal_url(portal_url) {
        (log)(&format!("无劫持响应, 验证手填的门户地址: {p}"));
        if let Ok((final_url, html, _)) = fetch_login_page(client, &p, UA_PC, log, None) {
            (log)(&format!(
                "  可达, {} (最终地址 {final_url})",
                if looks_like_portal_page(&html) {
                    "像门户登录页"
                } else {
                    "内容不像门户登录页"
                }
            ));
            return Some(url_base(&final_url));
        }
    }
    None
}

/// 新版门户(SPA)登录: POST {base}/portal/webauth/auth (表单编码, 响应 JSON)。
/// Ok(true)=本机已在线(门户把提示放在 redirect 的 errorMsg 里); Ok(false)=已受理待复核;
/// Err(code,msg)=失败
fn login_spa(
    client: &HttpClient,
    line: &LineCfg,
    loc: &str,
    fields: &[(String, String)],
    ua: &str,
    log: &(dyn Fn(&str) + Sync),
) -> Result<bool, (&'static str, String)> {
    let base = portal_origin(loc).ok_or(("untrusted-portal", "门户地址无效".into()))?;
    let auth_url = format!("{base}/portal/webauth/auth");
    let get = |k: &str| -> String {
        fields
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
            .or_else(|| query_param(loc, k))
            .unwrap_or_default()
    };
    let (ip, acip, acname) = (get("wlanuserip"), get("wlanacip"), get("wlanacname"));
    let mut pairs: Vec<(String, String)> = vec![
        ("userId".to_string(), line.username.clone()),
        ("passwd".to_string(), line.password.clone()),
        ("loginMode".to_string(), "password".to_string()),
        ("wlanuserip".to_string(), ip.clone()),
        ("wlanacip".to_string(), acip.clone()),
        ("wlanacname".to_string(), acname.clone()),
    ];
    let distoken = get("distoken");
    if !distoken.is_empty() {
        pairs.push(("distoken".to_string(), distoken));
    }
    let body = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", urlencode(k), urlencode(v)))
        .collect::<Vec<_>>()
        .join("&");
    (log)("提交新版门户认证请求");
    let headers = [
        ("User-Agent", ua),
        ("Accept", "application/json, text/plain, */*"),
        ("Content-Type", "application/x-www-form-urlencoded"),
        ("Referer", loc),
        ("Origin", base.as_str()),
    ];
    let resp = client
        .request("POST", &auth_url, &headers, Some(&body))
        .map_err(|e| ("unreachable", format!("接口请求失败: {e}")))?;
    let text = crate::portal::decode_body(&resp.body);
    (log)(&format!(
        "第 3 步完成: 接口 HTTP {} ({} 字节)",
        resp.status,
        resp.body.len()
    ));
    let v: serde_json::Value = serde_json::from_str(text.trim()).map_err(|e| {
        (
            "fail",
            format!(
                "接口响应不是 JSON({e}): {}",
                text.chars().take(160).collect::<String>()
            ),
        )
    })?;
    if !v["success"].as_bool().unwrap_or(false) {
        let msg = v["message"].as_str().unwrap_or("").to_string();
        (log)(&format!("  门户返回: {msg}"));
        if msg.contains("密码") {
            return Err(("badpass", msg));
        }
        if CONFLICT_KEYWORDS.iter().any(|k| msg.contains(k)) {
            return Err(("conflict", msg));
        }
        return Err(("fail", msg));
    }
    if let Some(r) = v["result"]["redirect"].as_str() {
        if let Some(e) = query_param(r, "errorMsg") {
            (log)(&format!("  门户返回消息: {e}"));
            if e.contains("已在线") {
                (log)("本机已在线, 无需重复认证");
                save_gateway(&line.name, &base, &acip, &acname);
                return Ok(true);
            }
        }
    }
    save_gateway(&line.name, &base, &acip, &acname);
    Ok(false)
}

/// 认证成功后把「门户基地址 + 网关参数」记到 /tmp(tmpfs) 并持久化到 uci,
/// 供 `offline` 子命令在线状态下直接调令牌 API 强制下线(在线时没有劫持响应可取这些参数)。
/// /tmp 文件随重启丢失, uci 记录长期有效 —— 两条通道互补。
fn gateway_path(line: &str) -> String {
    format!("{GATEWAY_PATH}-{line}.json")
}

fn save_gateway(line: &str, base: &str, acip: &str, acname: &str) {
    if acip.is_empty() || acname.is_empty() {
        return;
    }
    let path = gateway_path(line);
    let value = serde_json::json!({"base": base, "acip": acip, "acname": acname}).to_string();
    let tmp = format!("{path}.{}.tmp", std::process::id());
    if std::fs::write(&tmp, &value).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
    // Store each line independently so another line or a LuCI save cannot change its gateway.
    let dir = "/etc/portalkeeper";
    let persistent = format!("{dir}/gateway-{line}.json");
    if std::fs::read_to_string(&persistent).ok().as_deref() == Some(&value) {
        return;
    }
    let tmp = format!("{persistent}.{}.tmp", std::process::id());
    if std::fs::create_dir_all(dir).is_ok() && std::fs::write(&tmp, value).is_ok() {
        let _ = std::fs::rename(&tmp, persistent);
    }
}

fn saved_gateway(line: &LineCfg) -> Option<(String, String, String)> {
    let trusted = parse_portal_url(&line.trusted_portal).and_then(|url| portal_origin(&url))?;
    for path in [
        gateway_path(&line.name),
        format!("/etc/portalkeeper/gateway-{}.json", line.name),
    ] {
        let Some(record) = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        else {
            continue;
        };
        let (Some(base), Some(acip), Some(acname)) = (
            record["base"].as_str(),
            record["acip"].as_str(),
            record["acname"].as_str(),
        ) else {
            continue;
        };
        if portal_origin(base).as_deref() == Some(&trusted)
            && !acip.is_empty()
            && !acname.is_empty()
        {
            return Some((trusted, acip.into(), acname.into()));
        }
    }
    let url = parse_portal_url(&line.portal_url)?;
    if portal_origin(&url).as_deref() != Some(&trusted) {
        return None;
    }
    Some((
        trusted,
        query_param(&url, "wlanacip")?,
        query_param(&url, "wlanacname")?,
    ))
}

/// 读网卡 MAC(/sys/class/net); device 缺省时用默认路由出口
fn read_mac(device: Option<&str>) -> Option<String> {
    let dev = match device {
        Some(d) if !d.is_empty() => d.to_string(),
        _ => default_iface()?,
    };
    let text = std::fs::read_to_string(format!("/sys/class/net/{dev}/address")).ok()?;
    Some(text.trim().to_string())
}

/// 从 /proc/net/route 找默认路由的出口网卡
fn default_iface() -> Option<String> {
    let text = std::fs::read_to_string("/proc/net/route").ok()?;
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() > 1 && cols[1] == "00000000" {
            return Some(cols[0].to_string());
        }
    }
    None
}

/// 强制下线本机(新版门户 v3 令牌 API, 全自动):
/// 拿令牌(在线状态调认证接口也会返回) → 查在线列表找本机行 → forceOffline。
/// 只下线、不清绑定、不顶他人; 旧版门户(表单式)无令牌 API, 请走自助后台。
pub fn force_offline(
    line: &LineCfg,
    log: &(dyn Fn(&str) + Sync),
    timeout: Duration,
) -> Result<String, String> {
    let clean = |message: &str| log(&redact_credentials(message, &line.username, &line.password));
    let log = &clean;
    let Some((base, acip, acname)) = saved_gateway(line) else {
        return Err(
            "没有记录到门户网关参数 —— 需先在校园网内认证一次(守护进程会自动记录); \
             旧版门户(表单式)不支持自动下线, 请打开自助管理后台手动操作"
                .into(),
        );
    };
    (log)(&format!("门户基地址: {base}  网关: {acip} / {acname}"));

    let my_ip = line
        .source
        .map(|i| i.to_string())
        .or_else(|| resolve_source(line.device.as_deref()).map(|i| i.to_string()))
        .ok_or_else(|| "无法确定本机 IP(网卡未就绪?)".to_string())?;
    let my_mac = read_mac(line.device.as_deref())
        .map(|m| m.to_uppercase())
        .ok_or_else(|| "无法读取本机 MAC".to_string())?;
    (log)(&format!("本机: IP={my_ip} MAC={my_mac}"));

    let client = HttpClient::new(line.source, line.device.clone(), timeout);
    let ua = match line.ua.as_str() {
        "mobile" => random_mobile_ua(),
        _ => UA_PC.to_string(),
    };

    // ---- 1. 拿令牌: 认证接口在设备已在线时照样返回 success + 新令牌 ----
    let auth_url = format!("{base}/portal/webauth/auth");
    let body = [
        ("userId", line.username.as_str()),
        ("passwd", line.password.as_str()),
        ("loginMode", "password"),
        ("wlanuserip", my_ip.as_str()),
        ("wlanacip", acip.as_str()),
        ("wlanacname", acname.as_str()),
    ]
    .iter()
    .map(|(k, v)| format!("{}={}", urlencode(k), urlencode(v)))
    .collect::<Vec<_>>()
    .join("&");
    (log)(&format!(
        "第 1 步: POST {auth_url} 拿令牌 (在线时接口只提示已在线并返回令牌)"
    ));
    let resp = client
        .request(
            "POST",
            &auth_url,
            &[
                ("User-Agent", ua.as_str()),
                ("Accept", "application/json, text/plain, */*"),
                ("Content-Type", "application/x-www-form-urlencoded"),
            ],
            Some(&body),
        )
        .map_err(|e| format!("认证接口请求失败: {e}"))?;
    let text = decode_body(&resp.body);
    let v: serde_json::Value =
        serde_json::from_str(text.trim()).map_err(|e| format!("认证接口响应不是 JSON({e})"))?;
    if !v["success"].as_bool().unwrap_or(false) {
        return Err(format!(
            "拿令牌失败: {}",
            v["message"].as_str().unwrap_or("未知错误")
        ));
    }
    let token = v["result"]["token"]
        .as_str()
        .ok_or("响应中没有令牌(result.token)")?
        .to_string();
    (log)(&format!("第 1 步完成: 已拿到令牌(长度 {})", token.len()));

    // ---- 2. 查在线列表, 找本机行(按 MAC 优先, IP 兜底) ----
    let list_url = format!("{base}/api/portal/user/onlineUsers?pageNum=1&pageSize=50");
    let auth_head = format!("Bearer {token}");
    (log)(&format!("第 2 步: GET {list_url}"));
    let resp = client
        .request(
            "GET",
            &list_url,
            &[
                ("User-Agent", ua.as_str()),
                ("Accept", "application/json, text/plain, */*"),
                ("Authorization", auth_head.as_str()),
            ],
            None,
        )
        .map_err(|e| format!("在线列表请求失败: {e}"))?;
    let text = decode_body(&resp.body);
    let v: serde_json::Value =
        serde_json::from_str(text.trim()).map_err(|e| format!("在线列表响应不是 JSON({e})"))?;
    if !v["success"].as_bool().unwrap_or(false) {
        return Err(format!(
            "查在线列表失败: {}",
            v["message"].as_str().unwrap_or("未知错误")
        ));
    }
    let items = v["result"]["items"].as_array().cloned().unwrap_or_default();
    let normalize = |mac: &str| mac.replace([':', '-'], "").to_ascii_uppercase();
    let mac_match = items.iter().find(|row| {
        row["callerId"]
            .as_str()
            .is_some_and(|mac| normalize(mac) == normalize(&my_mac))
    });
    let row = mac_match
        .or_else(|| {
            let mut matches = items.iter().filter(|row| {
                row["accountBindIp"].as_str() == Some(&my_ip)
                    && row["callerId"].as_str().is_none_or(str::is_empty)
            });
            let first = matches.next()?;
            matches.next().is_none().then_some(first)
        })
        .ok_or_else(|| "在线列表里没有可靠匹配的本机会话".to_string())?;
    let row_ip = row["accountBindIp"].as_str().unwrap_or(&my_ip).to_string();
    let row_mac = row["callerId"].as_str().unwrap_or("").to_uppercase();
    (log)(&format!(
        "第 2 步完成: 本机在线行 IP={row_ip} MAC={row_mac} 槽位={} 上线时间={}",
        row["terminalType"].as_str().unwrap_or("?"),
        row["onlineTime"].as_str().unwrap_or("?"),
    ));

    // ---- 3. 强制下线(callerId 用在线行里的原始值转大写, 门户按大写匹配) ----
    let off_url = format!("{base}/api/portal/user/onlineUser/forceOffline");
    let payload = serde_json::json!({"accountBindIp": row_ip, "callerId": row_mac}).to_string();
    (log)(&format!("第 3 步: POST {off_url}"));
    let resp = client
        .request(
            "POST",
            &off_url,
            &[
                ("User-Agent", ua.as_str()),
                ("Accept", "application/json, text/plain, */*"),
                ("Content-Type", "application/json"),
                ("Authorization", auth_head.as_str()),
            ],
            Some(&payload),
        )
        .map_err(|e| format!("下线请求失败: {e}"))?;
    let text = decode_body(&resp.body);
    let v: serde_json::Value =
        serde_json::from_str(text.trim()).map_err(|e| format!("下线响应不是 JSON({e})"))?;
    if v["success"].as_bool().unwrap_or(false) {
        Ok(format!(
            "强制下线成功({})。注意: 若「掉线自动重试」开启, 守护进程会很快自动重新认证",
            v["message"].as_str().unwrap_or("OK")
        ))
    } else {
        Err(format!(
            "下线失败: {}",
            v["message"].as_str().unwrap_or("未知错误")
        ))
    }
}

/// 门户地址白名单校验: 自动认证只向「已确认的门户地址」提交凭据。
/// Ok(信任的门户 origin) = 可以提交; Err(给用户看的提示) = 拒绝, 且不向门户发任何请求。
/// monitor() 用它提前拦截(不空跑认证、不计失败/掉线次数), authenticate() 用它做最终校验;
/// 两处共用同一判定与同一套提示文案, 避免"哪里填、填什么"说不清。
pub fn check_portal_trust(trusted: &str, loc: &str) -> Result<String, String> {
    let configured = parse_portal_url(trusted).and_then(|url| portal_origin(&url));
    let candidate = portal_origin(loc);
    match (configured, candidate) {
        (Some(expected), Some(actual)) if expected == actual => Ok(expected),
        (Some(expected), Some(actual)) => Err(format!(
            "门户地址与已确认值({expected})不一致, 本次劫持跳转到 {actual}: 如学校换了门户, 请在 LuCI「认证设置 → 已确认的门户地址」更新后保存应用"
        )),
        (None, Some(actual)) => Err(format!(
            "尚未确认门户地址: 请在 LuCI「认证设置 → 已确认的门户地址」填写 {actual} 后保存应用(确认前不会提交凭据)"
        )),
        (Some(expected), None) => Err(format!(
            "无法从劫持响应判定门户地址(已确认值 {expected}): 请在 LuCI「认证设置 → 已确认的门户地址」核对后保存应用"
        )),
        (None, None) => Err(
            "无法判定门户地址: 请在 LuCI「认证设置 → 已确认的门户地址」按浏览器里的认证地址填写后保存应用"
                .into(),
        ),
    }
}

/// 完整认证流程. 返回 (成功?, code, detail)
/// code: already / ok / badpass / conflict / unreachable / fail
pub fn authenticate(
    line: &LineCfg,
    log: &(dyn Fn(&str) + Sync),
    timeout: Duration,
) -> (bool, &'static str, String) {
    let client = HttpClient::new(line.source, line.device.clone(), timeout);
    let ua = match line.ua.as_str() {
        "mobile" => random_mobile_ua(),
        _ => UA_PC.to_string(),
    };
    let clean = |message: &str| log(&redact_credentials(message, &line.username, &line.password));
    let log = &clean;
    (log)(&format!("开始认证 · {} · {}", line.name, line.ua));
    let loc = match run_probes(&client, &line.probe_url) {
        ProbeState::Online => return (true, "already", "已在线".into()),
        ProbeState::Mixed => return (false, "probe-conflict", "探测结果冲突，暂缓认证".into()),
        ProbeState::Captive(loc) => Some(loc),
        _ => parse_portal_url(&line.portal_url),
    };
    let Some(loc) = loc else {
        return (
            false,
            "no-portal",
            "未发现门户，请先确认并填写门户地址".into(),
        );
    };
    let origin = match check_portal_trust(&line.trusted_portal, &loc) {
        Ok(origin) => origin,
        Err(message) => return (false, "untrusted-portal", message),
    };
    let (loc, page_text, cookie) = match fetch_login_page(&client, &loc, &ua, log, Some(&origin)) {
        Ok(page) => page,
        Err(e) => {
            return (
                false,
                "unreachable",
                redact_credentials(&e, &line.username, &line.password),
            )
        }
    };
    // 新版门户(SPA: 登录页只是 JS 外壳, 无表单)走接口; 判据 = 页面里有没有 password 输入框
    let inputs = parse_form_inputs(&page_text);
    let (uf_opt, pf_opt) = detect_credential_fields(&inputs);
    if pf_opt.is_none() {
        let fields = parse_form_fields(&page_text);
        match login_spa(&client, line, &loc, &fields, &ua, log) {
            Ok(true) => return (true, "already", "已在线".into()),
            Ok(false) => return recheck(&client, &line.probe_url, log),
            Err((code, msg)) => {
                return (
                    false,
                    code,
                    redact_credentials(&msg, &line.username, &line.password),
                )
            }
        }
    }
    (log)(&format!(
        "第 2 步完成: 会话 Cookie ({})",
        if cookie.is_empty() {
            "无"
        } else {
            cookie.split('=').next().unwrap_or("?")
        }
    ));
    let fields = parse_form_fields(&page_text);
    let get_field = |name: &str| -> Option<String> {
        fields
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    };
    (log)(&format!(
        "  登录页字段: hostIp={} 门户模板={}",
        get_field("hostIp").unwrap_or_default(),
        if page_text.contains("uploads/mobile/") {
            "手机"
        } else if page_text.contains("uploads/pc/") {
            "电脑"
        } else {
            "未知"
        }
    ));

    let (uf, pf) = (uf_opt, pf_opt);
    // ---- 第 3 步: POST 登录(字段名大小写敏感, 以页面原始键名为准) ----
    let mut form_pairs: Vec<(String, String)> = fields.clone();
    for (base_k, dv) in BASE_FORM_DEFAULTS {
        if !form_pairs
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(base_k))
        {
            form_pairs.push((base_k.to_string(), dv.to_string()));
        }
    }
    let tt = if line.ua == "mobile" { "2" } else { "1" };
    if let Some(pair) = form_pairs
        .iter_mut()
        .find(|(k, _)| k.eq_ignore_ascii_case("templatetype"))
    {
        pair.1 = tt.to_string();
    }
    // 账号/密码字段名按登录页推断(老板牌是 userId/passwd, 别家门户可能叫 account/pwd),
    // 推不出来才回退固定名 —— 换学校不用改代码
    let user_field = uf.unwrap_or_else(|| "userId".to_string());
    let pass_field = pf.unwrap_or_else(|| "passwd".to_string());
    (log)(&format!(
        "  表单身份字段: 账号={user_field} 密码={pass_field}"
    ));
    if let Some(pair) = form_pairs.iter_mut().find(|(k, _)| *k == user_field) {
        pair.1 = line.username.clone();
    } else {
        form_pairs.push((user_field.clone(), line.username.clone()));
    }
    if let Some(pair) = form_pairs.iter_mut().find(|(k, _)| *k == pass_field) {
        pair.1 = line.password.clone();
    } else {
        form_pairs.push((pass_field.clone(), line.password.clone()));
    }
    let body = form_pairs
        .iter()
        .map(|(k, v)| format!("{}={}", urlencode(k), urlencode(v)))
        .collect::<Vec<_>>()
        .join("&");
    (log)(&format!("旧版表单已解析（{} 个字段）", form_pairs.len()));

    let headers = [
        ("User-Agent", ua.as_str()),
        (
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        ),
        ("Accept-Language", "zh-CN,zh;q=0.9"),
        ("Content-Type", "application/x-www-form-urlencoded"),
        ("Referer", loc.as_str()),
        ("Cookie", cookie.as_str()),
    ];
    let resp = match client.request("POST", &loc, &headers, Some(&body)) {
        Ok(r) => r,
        Err(e) => {
            (log)(&format!("!! 提交认证请求失败: {e}"));
            return (false, "fail", format!("POST 失败: {e}"));
        }
    };
    (log)(&format!(
        "第 3 步完成: 认证请求已提交 (HTTP {}, {} 字节)",
        resp.status,
        resp.body.len()
    ));

    let resp_text = decode_body(&resp.body);
    let errmsg = extract_err_message(&resp_text);
    if !errmsg.is_empty() {
        (log)(&format!("  门户返回消息: {errmsg}"));
        if BADPASS_KEYWORDS.iter().any(|k| errmsg.contains(k)) {
            return (
                false,
                "badpass",
                redact_credentials(&errmsg, &line.username, &line.password),
            );
        }
        if CONFLICT_KEYWORDS.iter().any(|k| errmsg.contains(k)) {
            (log)("!! 槽位冲突: 请到自助管理后台手动下线(本程序绝不自动顶号)");
            return (
                false,
                "conflict",
                redact_credentials(&errmsg, &line.username, &line.password),
            );
        }
    }

    // ---- 第 4 步: 复核放行(唯一可靠判定) ----
    recheck(&client, &line.probe_url, log)
}

/// 复核放行: 等 3 秒再探测, 200/204 无重定向 = 已上线
pub fn redact_credentials(message: &str, username: &str, password: &str) -> String {
    let mut text = message.to_string();
    for value in [password, username]
        .into_iter()
        .filter(|value| !value.is_empty())
    {
        text = text
            .replace(&urlencode(value), "[已隐藏]")
            .replace(value, "[已隐藏]");
    }
    text
}

fn recheck(
    client: &HttpClient,
    probe_url: &str,
    log: &(dyn Fn(&str) + Sync),
) -> (bool, &'static str, String) {
    for attempt in 1..=2 {
        (log)(&format!(
            "第 4 步: 等待 3 秒后复核放行 (第 {attempt}/2 次)..."
        ));
        thread::sleep(Duration::from_secs(3));
        match run_probes(client, probe_url) {
            ProbeState::Online => {
                (log)("复核: 200/204 无重定向 -> 已放行");
                (log)("=== 认证成功, 已上线! ===");
                return (true, "ok", String::new());
            }
            _ => (log)(&format!("复核第 {attempt} 次: 仍未放行, 继续等待...")),
        }
    }
    (log)("=== 认证失败: 复核仍未放行 ===");
    (false, "fail", "复核未放行".into())
}

/// 探测某出口的源 IP: UDP connect 技巧(不发包), 配合 SO_BINDTODEVICE 可取任意网卡的地址
pub fn resolve_source(device: Option<&str>) -> Option<Ipv4Addr> {
    use socket2::SockAddr;
    let sock = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )
    .ok()?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Some(d) = device {
        sock.bind_device(Some(d.as_bytes())).ok()?;
    }
    let sa: std::net::SocketAddr = format!("{SOURCE_PROBE_HOST}:80").parse().ok()?;
    sock.connect(&SockAddr::from(sa)).ok()?;
    let local = sock.local_addr().ok()?.as_socket()?;
    match local.ip() {
        std::net::IpAddr::V4(ip) if !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

/// body 解码: UTF-8 优先, 失败回退 GBK
pub fn decode_body(body: &[u8]) -> String {
    let (t, _, had_err) = encoding_rs::UTF_8.decode(body);
    if !had_err {
        return t.into_owned();
    }
    let (t2, _, _) = encoding_rs::GBK.decode(body);
    t2.into_owned()
}

/// 百分号编码(空格 → %20)
pub fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 从登录页提取所有未 disabled 的 <input> 的 name -> value
/// 属性名匹配用小写副本, 属性值必须从原始文本切片(保留大小写, 门户 getParameter 大小写敏感)
pub fn parse_form_fields(html: &str) -> Vec<(String, String)> {
    let mut fields = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut i = 0usize;
    while let Some(pos) = lower[i..].find("<input") {
        let tag_start = i + pos;
        let tag_end = match lower[tag_start..].find('>') {
            Some(p) => tag_start + p,
            None => break,
        };
        let tag_raw = &html[tag_start..tag_end.min(html.len())];
        let tag_low = &lower[tag_start..tag_end.min(lower.len())];
        i = tag_end + 1;
        let attrs = split_attrs(tag_raw, tag_low);
        if attrs.iter().any(|(k, _)| *k == "disabled") {
            continue;
        }
        let mut name = None;
        let mut value = None;
        for (k, v) in &attrs {
            match *k {
                "name" => name = Some(v.to_string()),
                "value" => value = Some(v.to_string()),
                _ => {}
            }
        }
        if let Some(n) = name {
            let raw = value.unwrap_or_default();
            let decoded = raw
                .replace("&amp;", "&")
                .replace("&quot;", "\"")
                .replace("&#39;", "'");
            fields.push((n, decoded));
        }
    }
    fields
}

fn split_attrs<'a>(tag_raw: &'a str, tag_lower: &'a str) -> Vec<(&'a str, &'a str)> {
    let mut out = Vec::new();
    let b = tag_lower.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        while i < b.len() && (b[i] as char).is_whitespace() {
            i += 1;
        }
        let start = i;
        while i < b.len() && b[i] != b'=' && !(b[i] as char).is_whitespace() {
            i += 1;
        }
        if i >= b.len() || b[i] != b'=' {
            if i > start {
                out.push((&tag_lower[start..i], ""));
            }
            continue;
        }
        let key = &tag_lower[start..i];
        i += 1;
        let vstart;
        if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
            let quote = b[i];
            i += 1;
            vstart = i;
            while i < b.len() && b[i] != quote {
                i += 1;
            }
        } else {
            vstart = i;
            while i < b.len() && !(b[i] as char).is_whitespace() {
                i += 1;
            }
        }
        let val_end = i.min(tag_raw.len());
        let val = &tag_raw[vstart.min(tag_raw.len())..val_end];
        i += 1;
        out.push((key, val));
    }
    out
}

/// 从响应页提取隐藏域 errMessage 的 value
pub fn extract_err_message(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut search = 0usize;
    while let Some(p) = lower[search..].find("<input") {
        let tag_start = search + p;
        let tag_end = match lower[tag_start..].find('>') {
            Some(e) => tag_start + e,
            None => break,
        };
        let tag_lower = &lower[tag_start..=tag_end];
        let tag_raw = &html[tag_start..=tag_end];
        search = tag_end + 1;
        if tag_lower.contains("id=\"errmessage\"") || tag_lower.contains("id='errmessage'") {
            if let Some(vpos) = tag_lower.find("value=") {
                let rest = &tag_raw[vpos + 6..];
                let bytes = rest.as_bytes();
                if !bytes.is_empty() && (bytes[0] == b'"' || bytes[0] == b'\'') {
                    let q = bytes[0];
                    if let Some(end) = rest[1..].find(q as char) {
                        return rest[1..1 + end]
                            .replace("&amp;", "&")
                            .replace("&quot;", "\"");
                    }
                }
            }
            return String::new();
        }
    }
    String::new()
}

/// 按文档顺序解析登录页 <input>, 返回 (name, type, value)。
/// 各家门户账号/密码字段名不同, 需要按 type=password 和可见文本输入的先后顺序推断。
pub fn parse_form_inputs(html: &str) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut i = 0usize;
    while let Some(pos) = lower[i..].find("<input") {
        let tag_start = i + pos;
        let tag_end = match lower[tag_start..].find('>') {
            Some(p) => tag_start + p,
            None => break,
        };
        let tag_raw = &html[tag_start..tag_end.min(html.len())];
        let tag_low = &lower[tag_start..tag_end.min(lower.len())];
        i = tag_end + 1;
        let attrs = split_attrs(tag_raw, tag_low);
        if attrs.iter().any(|(k, _)| *k == "disabled") {
            continue;
        }
        let mut name = None;
        let mut value = String::new();
        let mut typ = "text".to_string();
        for (k, v) in &attrs {
            match *k {
                "name" => name = Some(v.to_string()),
                "value" => {
                    value = v
                        .replace("&amp;", "&")
                        .replace("&quot;", "\"")
                        .replace("&#39;", "'")
                }
                "type" => typ = v.to_ascii_lowercase(),
                _ => {}
            }
        }
        if let Some(n) = name {
            if !n.is_empty() {
                out.push((n, typ, value));
            }
        }
    }
    out
}

/// 从表单输入推断 (账号字段名, 密码字段名):
/// - 密码: 第一个 type=password 的输入
/// - 账号: 密码框之前最近的一个可见文本输入; 找不到再按名称特征(user/account/login/name/id)找
pub fn detect_credential_fields(
    inputs: &[(String, String, String)],
) -> (Option<String>, Option<String>) {
    let visible_text = |t: &str| {
        !matches!(
            t,
            "hidden" | "submit" | "button" | "reset" | "image" | "checkbox" | "radio" | "file"
        )
    };
    let pass_idx = inputs.iter().position(|(_, t, _)| t == "password");
    let pass = pass_idx.map(|i| inputs[i].0.clone());
    let user = match pass_idx {
        Some(pi) => inputs[..pi]
            .iter()
            .rev()
            .find(|(_, t, _)| visible_text(t))
            .map(|(n, _, _)| n.clone()),
        None => None,
    };
    let user = user.or_else(|| {
        inputs
            .iter()
            .filter(|(_, t, _)| visible_text(t))
            .find(|(n, _, _)| {
                let n = n.to_ascii_lowercase();
                ["user", "account", "login", "name", "id"]
                    .iter()
                    .any(|k| n.contains(k))
            })
            .map(|(n, _, _)| n.clone())
    });
    (user, pass)
}

/// 取 URL query 中某个参数(百分号解码), 相对路径形式 `?a=1&b=2` 也可
pub fn query_param(url: &str, key: &str) -> Option<String> {
    let q = url.split_once('?')?.1;
    for kv in q.split('&') {
        let (k, v) = match kv.split_once('=') {
            Some(x) => x,
            None => (kv, ""),
        };
        if k == key {
            return Some(percent_decode(v));
        }
    }
    None
}

/// 百分号解码(+ 视作空格), 非法序列按原样保留
pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        if b[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(b[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portal_origin_pins_scheme_host_and_port() {
        assert_eq!(
            portal_origin("http://Campus.Example:80/portal").as_deref(),
            Some("http://campus.example")
        );
        assert_ne!(
            portal_origin("https://campus.example"),
            portal_origin("http://campus.example")
        );
        assert_ne!(
            portal_origin("http://campus.example:8080"),
            portal_origin("http://campus.example")
        );
        assert!(portal_origin("http://campus.example@other.example").is_none());
    }

    #[test]
    fn portal_trust_requires_confirmation_and_names_the_ui_field() {
        // 未确认: 拒绝, 提示里必须给出要填的值和界面位置(这次线上事故的教训)
        let err = check_portal_trust("", "http://10.255.2.249").unwrap_err();
        assert!(err.contains("已确认的门户地址"), "{err}");
        assert!(err.contains("http://10.255.2.249"), "{err}");

        // 一致(含不带 scheme 的填写): 放行并返回信任的 origin
        assert_eq!(
            check_portal_trust("10.255.2.249", "http://10.255.2.249/portal/center").unwrap(),
            "http://10.255.2.249"
        );
        assert_eq!(
            check_portal_trust("http://10.255.2.249", "http://10.255.2.249:80/login").unwrap(),
            "http://10.255.2.249"
        );

        // 不一致(学校换了门户): 拒绝, 提示里带已确认值与实际跳转值
        let err = check_portal_trust("http://10.10.0.1", "http://10.255.2.249/portal").unwrap_err();
        assert!(err.contains("不一致"), "{err}");
        assert!(err.contains("http://10.10.0.1"), "{err}");
        assert!(err.contains("http://10.255.2.249"), "{err}");
    }

    #[test]
    fn conflicting_probe_results_are_inconclusive_in_either_order() {
        let redirected = || ProbeState::Captive("http://campus.example/portal".into());
        assert!(matches!(
            summarize_probes([ProbeState::Online, redirected()]),
            ProbeState::Mixed
        ));
        assert!(matches!(
            summarize_probes([redirected(), ProbeState::Online]),
            ProbeState::Mixed
        ));
        assert!(!probe_response_is_online(
            "www.msftconnecttest.com",
            "/connecttest.txt",
            200,
            b"<html>portal</html>"
        ));
        assert!(probe_response_is_online(
            "www.msftconnecttest.com",
            "/connecttest.txt",
            200,
            b"Microsoft Connect Test"
        ));
    }

    #[test]
    fn same_host_redirect_is_not_captive() {
        assert_eq!(
            captive_target("www.baidu.com", "https://www.baidu.com/"),
            None
        );
        assert_eq!(
            captive_target("www.baidu.com", "http://www.baidu.com/index.html"),
            None
        );
    }

    #[test]
    fn other_school_portal_is_captive() {
        assert_eq!(
            captive_target(
                "www.msftconnecttest.com",
                "http://10.10.0.1/portal/login?wlanuserip=1.2.3.4"
            )
            .as_deref(),
            Some("http://10.10.0.1/portal/login?wlanuserip=1.2.3.4")
        );
        assert!(captive_target("connect.rom.miui.com", "http://10.0.0.9:8080/portal").is_some());
        assert!(captive_target("a.example.com", "http://auth.school.edu.cn/wifi/login").is_some());
    }

    #[test]
    fn relative_location_resolved_against_requested_host() {
        assert_eq!(
            captive_target("www.msftconnecttest.com", "/portal/login?mac=aabbccddeeff").as_deref(),
            Some("http://www.msftconnecttest.com/portal/login?mac=aabbccddeeff")
        );
    }

    #[test]
    fn url_helpers() {
        assert_eq!(
            url_host("http://10.10.0.1:8080/portal/login?x=1"),
            "10.10.0.1"
        );
        assert_eq!(
            url_base("http://10.10.0.1:8080/portal/login?x=1"),
            "http://10.10.0.1:8080"
        );
        assert_eq!(url_base("http://10.10.0.1/x?y=1"), "http://10.10.0.1");
    }

    #[test]
    fn portal_url_parsing() {
        assert_eq!(parse_portal_url("  "), None);
        assert_eq!(
            parse_portal_url("http://10.10.0.1"),
            Some("http://10.10.0.1".into())
        );
        assert_eq!(
            parse_portal_url("10.10.0.1/portal/login?wlanuserip=1.2.3.4").as_deref(),
            Some("http://10.10.0.1/portal/login?wlanuserip=1.2.3.4")
        );
        assert_eq!(parse_portal_url("http:// bad url/"), None);
    }

    #[test]
    fn credential_field_detection() {
        // 老板牌: userId/passwd
        let h1 = r#"<input type="hidden" name="wlanuserip" value="1.2.3.4"><input type="text" name="userId"><input type="password" name="passwd">"#;
        assert_eq!(
            detect_credential_fields(&parse_form_inputs(h1)),
            (Some("userId".into()), Some("passwd".into()))
        );
        // 别家: account/pwd, 且账号框在密码框之前
        let h2 = r#"<input name="nasid" type="hidden"><input name="account" type="text"><input name="pwd" type="password">"#;
        assert_eq!(
            detect_credential_fields(&parse_form_inputs(h2)),
            (Some("account".into()), Some("pwd".into()))
        );
        // 没有 password 框时只按名称特征兜底
        let h3 = r#"<input name="username" type="text">"#;
        assert_eq!(
            detect_credential_fields(&parse_form_inputs(h3)),
            (Some("username".into()), None)
        );
    }

    #[test]
    fn portal_page_detection() {
        assert!(looks_like_portal_page(
            r#"<input type="password" name="pwd">"#
        ));
        assert!(looks_like_portal_page("wlanuserip=1.2.3.4"));
        assert!(!looks_like_portal_page("<html><body>hello</body></html>"));
    }

    #[test]
    fn probe_targets_custom() {
        // 留空/全部非法回退内置表
        assert_eq!(probe_targets("").len(), PROBE_URLS.len());
        assert_eq!(probe_targets("http:// bad url/").len(), PROBE_URLS.len());
        // 单个地址: 填了就用它
        let t = probe_targets("10.0.0.1/portal");
        assert_eq!(t.len(), 1);
        assert_eq!(t[0], ("10.0.0.1".to_string(), "/portal".to_string()));
        // 多个地址(逗号分隔): 全部采用; 非法项跳过, 只要还有一个合法就不回退内置
        let m = probe_targets("10.0.0.1/portal, connect.rom.miui.com/generate_204, http:// bad/");
        assert_eq!(m.len(), 2);
        assert_eq!(m[0], ("10.0.0.1".to_string(), "/portal".to_string()));
        assert_eq!(
            m[1],
            (
                "connect.rom.miui.com".to_string(),
                "/generate_204".to_string()
            )
        );
        // has_custom_probe: 有任一合法自定义地址即为 true
        assert!(has_custom_probe("a.com,b.com"));
        assert!(!has_custom_probe(""));
        assert!(!has_custom_probe("http:// bad/"));
    }
}
