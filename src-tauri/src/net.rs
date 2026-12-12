//! 网络层：与上游站点对话。
//!
//! 站点把全部 `/api/**` 调用收敛成按域拆分的加密通道（dx150-edge-v1，
//! 见下方 edge 一节），我们只实现这一个入口，其余接口都是「填 path」。
//!
//! # 代理（用户反馈「浏览器能开、HGhub 打不开」的根因就在这里）
//!
//! 客户端的流量**全部**走本文件的 reqwest，跟 WebView2 无关，所以它既不共享
//! 浏览器的代理设置，也不共享浏览器的证书库：
//!
//! * reqwest 只有开了 `system-proxy` feature 才会读 Windows 系统代理
//!   （`HKCU\...\Internet Settings` 的 `ProxyEnable`/`ProxyServer`/`ProxyOverride`）。
//!   本 crate 用 `default-features = false`，早先漏了这个 feature ⇒ 永远直连，
//!   只有 TUN/虚拟网卡这种网络层接管才「看起来能用」。
//! * 即使开了 `system-proxy`，PAC（`AutoConfigURL`）也不被支持，只认固定代理。
//! * Android 没有注册表可读，系统「Wi-Fi 代理」同样不被 reqwest 采用；
//!   安卓上只有 VPN/TUN 模式（VpnService 抓全流量）才有效。
//!
//! 排查手段：环境变量 `HGHUB_PROXY=http://127.0.0.1:7897` 可强制指定代理，
//! `net_diag` 命令会输出 DNS/HTTP/环境变量快照。

use crate::network_policy;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use once_cell::sync::Lazy;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

/// 默认上游（固定线路 1）。
pub const DEFAULT_BASE: &str = "https://huangguoai.com";

/// 当前上游基址（不带结尾斜杠）。可在设置里切到固定线路 2 或镜像线路，运行时立即生效。
static BASE: Lazy<RwLock<String>> = Lazy::new(|| RwLock::new(DEFAULT_BASE.to_string()));
/// 线路配置落盘位置（应用数据目录/line.json），由 [`bind_base`] 在启动时绑定。
static BASE_FILE: Lazy<RwLock<Option<PathBuf>>> = Lazy::new(|| RwLock::new(None));

/// 当前上游基址。
pub fn base() -> String {
    BASE.read()
        .map(|b| b.clone())
        .unwrap_or_else(|_| DEFAULT_BASE.to_string())
}

/// 线路必须是纯 HTTPS origin，不允许路径、认证、查询串或片段。
pub fn normalize_base(raw: &str) -> Option<String> {
    let parsed = network_policy::parse_target(raw.trim()).ok()?;
    if parsed.scheme() != "https"
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    Some(parsed.origin().ascii_serialization())
}

/// 远端发布页只提供游客镜像，不能扩展账号密码的信任范围。
pub fn trusted_auth_origin(origin: &str) -> bool {
    matches!(origin, "https://huangguoai.com" | "https://huangguoai.ai")
}

/// 启动时读回上次选择的线路（文件不存在 / 内容坏了就保持默认）。
pub fn bind_base(dir: &std::path::Path) {
    network_policy::bind_security(dir);
    let path = dir.join("line.json");
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            if let Some(next) = v
                .get("base")
                .and_then(|x| x.as_str())
                .and_then(normalize_base)
            {
                if let Ok(mut cur) = BASE.write() {
                    *cur = next;
                }
            }
        }
    }
    if let Ok(mut f) = BASE_FILE.write() {
        *f = Some(path);
    }
}

/// 切换线路并落盘，返回规整后的地址。
pub fn set_base(url: &str) -> Result<String, String> {
    let next = normalize_base(url)
        .ok_or_else(|| "线路地址无效（需要纯 HTTPS 站点地址，禁止内网）".to_string())?;
    let previous = base();
    if let Ok(mut cur) = BASE.write() {
        *cur = next.clone();
    }
    if let Some(path) = BASE_FILE.read().ok().and_then(|p| p.clone()) {
        let _ = std::fs::write(path, json!({ "base": next }).to_string());
    }
    if previous != next {
        crate::playback_log::record(
            "line.changed",
            json!({
                "previous_host": url::Url::parse(&previous).ok().and_then(|u| u.host_str().map(str::to_owned)),
                "line_host": url::Url::parse(&next).ok().and_then(|u| u.host_str().map(str::to_owned)),
            }),
        );
    }
    Ok(next)
}

pub const UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 手动指定代理（排查 / 公司内网用）：`HGHUB_PROXY=http://127.0.0.1:7897`。
/// 不设时交给 reqwest 的 `system-proxy` 探测（注册表 + 环境变量）。
fn proxy_override() -> Option<String> {
    std::env::var("HGHUB_PROXY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 按**当前**系统代理设置新建一个客户端。
///
/// 注意：reqwest 的 `system-proxy` 只在构建时读一次注册表 / 环境变量。代理软件被关掉后，
/// 旧客户端仍会往 `127.0.0.1:7897` 建隧道，症状是满屏 `tunnel error: failed to create
/// underlying connection`（浏览器却是通的，因为它每次都重读系统代理）。所以这里允许重建。
fn build_client(host: &str, addrs: &[SocketAddr]) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .user_agent(UA)
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .gzip(true)
        .brotli(true)
        .pool_idle_timeout(Duration::from_secs(60));
    if !addrs.is_empty() {
        builder = builder.resolve_to_addrs(host, addrs);
    }
    if let Some(p) = proxy_override() {
        // 错误信息不能含原始代理 URL（其中可能有用户名/密码）。
        let proxy = reqwest::Proxy::all(&p).map_err(|_| "HGHUB_PROXY 配置无效（已隐藏原始值）")?;
        builder = builder.proxy(proxy);
    }
    builder
        .build()
        .map_err(|_| "无法创建 HTTP 客户端".to_string())
}

const CLIENT_TTL: Duration = Duration::from_secs(30);
type ClientCache = HashMap<String, (Instant, Arc<reqwest::Client>)>;
static CLIENTS: Lazy<Mutex<ClientCache>> = Lazy::new(|| Mutex::new(HashMap::new()));

fn cached_client(cache: &ClientCache, key: &str, now: Instant) -> Option<Arc<reqwest::Client>> {
    cache
        .get(key)
        .filter(|(expires, _)| now < *expires)
        .map(|(_, http)| http.clone())
}

/// 缓存按模式、主机和端口隔离；有效期内仅复用已经检查并固定地址的客户端。
/// 到期后重新检查全部 DNS 答案，不使用旧连接绕过新的目标检查。
async fn client_for(raw: &str) -> Result<(url::Url, Arc<reqwest::Client>), String> {
    let strict = network_policy::strict_security();
    let target = network_policy::parse_target_with_mode(raw, strict)?;
    let host = target.host_str().ok_or("目标缺少主机名")?;
    let port = target.port_or_known_default().ok_or("目标端口无效")?;
    let key = format!("{strict}:{host}:{port}");
    {
        let cache = CLIENTS.lock().map_err(|_| "HTTP 客户端锁失败")?;
        if let Some(http) = cached_client(&cache, &key, Instant::now()) {
            return Ok((target, http));
        }
    }
    let addrs = if strict {
        network_policy::resolve_target(&target, strict).await?
    } else {
        Vec::new()
    };
    let http = Arc::new(build_client(host, &addrs)?);
    let now = Instant::now();
    let mut cache = CLIENTS.lock().map_err(|_| "HTTP 客户端锁失败")?;
    // 同时到达的请求可能已完成解析；不延长已有结果的有效期。
    let http = cached_client(&cache, &key, now).unwrap_or(http);
    if !cache.get(&key).is_some_and(|(expires, _)| now < *expires) {
        cache.retain(|_, (expires, _)| now < *expires);
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(key, (now + CLIENT_TTL, http.clone()));
    }
    Ok((target, http))
}

pub fn refresh_client() {
    if let Ok(mut cache) = CLIENTS.lock() {
        cache.clear();
    }
}

/// 不可信 GET 的统一入口；自动重定向被关闭，每一跳重新检查 URL、DNS 并固定解析地址。
pub async fn get(
    raw: &str,
    timeout: Duration,
    accept: Option<&str>,
    referer: Option<&str>,
) -> Result<reqwest::Response, String> {
    tokio::time::timeout(timeout, async {
        let policy_error = |phase: &str, error: String| {
            crate::playback_log::record("network.target_failed", json!({"resource": crate::playback_log::resource_id(raw), "phase": phase, "error_kind": crate::playback_log::error_kind(&error)}));
            error
        };
        let mut next = network_policy::parse_target(raw).map_err(|e| policy_error("parse", e))?;
        for hop in 0..=5 {
            let resolving = Instant::now();
            let (target, http) = client_for(next.as_str()).await.map_err(|e| policy_error("dns_or_client", e))?;
            crate::playback_log::record("network.target_ready", json!({"resource": crate::playback_log::resource_id(raw), "target_resource": crate::playback_log::resource_id(target.as_str()), "dns_or_client_ms": resolving.elapsed().as_millis() as u64, "hop": hop}));
            let mut request = http.get(target.clone()).timeout(timeout);
            if let Some(value) = accept {
                request = request.header("Accept", value);
            }
            if let Some(value) = referer {
                request = request.header("Referer", value);
            }
            let response = request.send().await.map_err(|e| err_text(&e))?;
            if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                return Ok(response);
            }
            if hop == 5 {
                return Err("重定向次数超过限制".into());
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|h| h.to_str().ok())
                .ok_or("重定向缺少有效 Location")?;
            next = network_policy::redirect_target(&target, location).map_err(|e| policy_error("redirect", e))?;
            crate::playback_log::record("network.redirect", json!({"resource": crate::playback_log::resource_id(raw), "from": crate::playback_log::resource_id(target.as_str()), "to": crate::playback_log::resource_id(next.as_str()), "status": response.status().as_u16(), "hop": hop + 1}));
        }
        Err("重定向次数超过限制".into())
    })
    .await
    .map_err(|_| "请求超时".to_string())?
}

/// 只返回代理的协议/主机/端口；解析失败时隐藏整个值，绝不回传认证或查询参数。
pub fn redact_proxy(raw: &str) -> String {
    let parsed = url::Url::parse(raw.trim())
        .ok()
        .filter(|u| u.host_str().is_some());
    match parsed {
        Some(url) => {
            let mut safe = format!("{}://{}", url.scheme(), url.host_str().unwrap());
            if let Some(port) = url.port() {
                safe.push_str(&format!(":{port}"));
            }
            safe
        }
        None => "[已配置，原始值已隐藏]".into(),
    }
}

/// 看起来像代理 / 隧道问题（而不是目标站点本身不可达）。
pub fn is_proxy_error(e: &str) -> bool {
    let e = e.to_ascii_lowercase();
    e.contains("tunnel") || e.contains("proxy")
}

static LAST_HEAL: Lazy<std::sync::Mutex<Option<Instant>>> =
    Lazy::new(|| std::sync::Mutex::new(None));

/// 请求失败后按需重建客户端：代理隧道错误、连接被拒 / 超时都算「网络环境可能变了」。
/// 3 秒内只重建一次，批量探测不会反复重建。
pub fn heal_client(reason: &str) {
    let connectish = reason.contains("Connect")
        || reason.contains("timed out")
        || reason.contains("refused")
        || reason.contains("dns");
    if !is_proxy_error(reason) && !connectish {
        return;
    }
    let mut last = match LAST_HEAL.lock() {
        Ok(l) => l,
        Err(_) => return,
    };
    if let Some(t) = *last {
        if t.elapsed() < Duration::from_secs(3) {
            return;
        }
    }
    *last = Some(Instant::now());
    drop(last);
    refresh_client();
}

/// reqwest 的 `Display` 只有「error sending request for url (...)」，
/// 真正的原因（dns error / connection refused / invalid peer certificate）
/// 藏在 `source()` 链里。展开成一行，界面和 debug.log 才有排查价值。
pub fn err_text(e: &reqwest::Error) -> String {
    let mut out = e.to_string();
    let mut src = std::error::Error::source(e);
    while let Some(s) = src {
        let t = s.to_string();
        if !t.is_empty() && !out.contains(&t) {
            out.push_str(" ← ");
            out.push_str(&t);
        }
        src = s.source();
    }
    out
}

fn dns_summary(addrs: impl IntoIterator<Item = SocketAddr>) -> Value {
    let mut ips: Vec<_> = addrs.into_iter().map(|addr| addr.ip()).collect();
    ips.sort_unstable();
    ips.dedup();
    let has_fake_ip = ips.iter().any(|ip| {
        let v4 = match ip {
            std::net::IpAddr::V4(v4) => Some(*v4),
            std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped(),
        };
        v4.is_some_and(|ip| {
            let [a, b, _, _] = ip.octets();
            a == 198 && (b == 18 || b == 19)
        })
    });
    json!({ "count": ips.len(), "has_fake_ip": has_fake_ip })
}

/// 网络自检：DNS / HTTP / 代理相关环境变量，用于远程定位「打不开」。
pub async fn diagnose() -> Value {
    let cur = base();
    let host = url::Url::parse(&cur)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .unwrap_or_default();

    // fake-ip（198.18.0.0/15）说明 DNS 被 TUN 接管：关掉 TUN 后这个地址根本不可路由。
    let dns = {
        let host = host.clone();
        tokio::task::spawn_blocking(move || {
            use std::net::ToSocketAddrs;
            match (host.as_str(), 443u16).to_socket_addrs() {
                Ok(iter) => dns_summary(iter),
                Err(_) => json!({ "error": "DNS 解析失败" }),
            }
        })
        .await
        .unwrap_or(Value::Null)
    };

    let started = Instant::now();
    let http = match get(&format!("{cur}/"), Duration::from_secs(20), None, None).await {
        Ok(r) => json!({
            "status": r.status().as_u16(),
            "ms": started.elapsed().as_millis() as u64,
        }),
        Err(e) => json!({
            "error": e,
            "ms": started.elapsed().as_millis() as u64,
        }),
    };

    json!({
        "base": cur,
        "host": host,
        "dns": dns,
        "http": http,
        "env": {
            "HTTP_PROXY": std::env::var("HTTP_PROXY").ok().map(|p| redact_proxy(&p)),
            "HTTPS_PROXY": std::env::var("HTTPS_PROXY").ok().map(|p| redact_proxy(&p)),
            "ALL_PROXY": std::env::var("ALL_PROXY").ok().map(|p| redact_proxy(&p)),
            "NO_PROXY": std::env::var("NO_PROXY").ok().map(|_| "[已配置，列表已隐藏]"),
            "HGHUB_PROXY": proxy_override().map(|p| redact_proxy(&p)),
        },
    })
}

fn retryable_error(error: &str) -> bool {
    if error == "401" {
        return false;
    }
    if let Some(status) = error
        .strip_prefix("HTTP ")
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| s.parse::<u16>().ok())
    {
        return matches!(status, 408 | 425 | 429 | 500..=599);
    }
    !matches!(
        crate::playback_log::error_kind(error),
        "https_downgrade_denied"
            | "private_address_denied"
            | "target_policy_denied"
            | "redirect_error"
    )
}

/// 只重试可能恢复的错误；404/权限错误/安全拒绝直接结束，避免无效等待。
/// 站点偶发 TLS 抖动；碰上代理隧道错误就先重建客户端再试
/// （代理软件开关后旧客户端会一直卡在 tunnel error 上）。
async fn with_retry<F, Fut, T>(retry: bool, mut f: F) -> Result<T, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let mut last = String::from("network error");
    let attempts = if retry { 3 } else { 1 };
    for attempt in 0..attempts {
        match f().await {
            Ok(v) => return Ok(v),
            Err(e) => {
                last = e;
                if !retryable_error(&last) {
                    return Err(last);
                }
                heal_client(&last);
                if attempt + 1 < attempts {
                    tokio::time::sleep(Duration::from_millis(350 * (attempt as u64 + 1))).await;
                }
            }
        }
    }
    Err(last)
}

// 只记录固定的操作类型，不写搜索词、账号、内容 ID 或查询参数。
fn edge_operation(path: &str) -> &'static str {
    let path = path.split('?').next().unwrap_or("");
    if path.starts_with("/api/videos/category/") {
        "category"
    } else if path.starts_with("/api/videos/") && (path.ends_with("/play") || path.ends_with("/playback")) {
        "play"
    } else if path == "/api/videos" {
        "feed"
    } else if path.starts_with("/api/videos/") {
        "video"
    } else if path == "/api/posts" {
        "posts"
    } else if path.starts_with("/api/posts/") {
        "post"
    } else if path.starts_with("/api/ranks/") {
        "rank"
    } else if path == "/api/search" {
        "search"
    } else if path.starts_with("/api/account/") {
        "account"
    } else {
        "other"
    }
}

/* ───────────────────────── dx150-edge-v1 加密通道 ─────────────────────────
 *
 * 上游 2026-12-11 停用旧信封 POST /api/edge/request（503「接口已停用」），
 * 业务接口改为按域拆分的加密通道（站点 edge-api-crypto.js 同款协议）：
 *
 *   scope 端点：/api/{public|dynamic|playback|user}/request
 *   hello：POST {v:1,type:"hello",client_pub:b64url(P-256 未压缩公钥)}
 *          → {v:1,type:"hello",kid,sid,site,server_pub,salt,server_time,expires_at}
 *   密钥：ECDH 共享秘密 → HKDF-SHA256(salt, info="dx150-edge-v1\n{scope}\n{site}\n{kid}\n{sid}\n{req|res}")
 *          派生两把 AES-256-GCM 密钥
 *   call：明文 {request:{method,path,body:b64,content_type}, authorization?}
 *          nonce = 8 字节 0 + seq(u32 BE)，AAD = "{info}\nreq\n{seq}\n{ts}"
 *          POST {v:1,type:"call",kid,sid,seq,ts,ciphertext:b64url}
 *          → {v:1,type:"result",kid,sid,seq,ts,ciphertext}，以 res 密钥解密
 *          内层 {status,headers,body:b64}，body 仍是旧的 {status:1,data,msg} 结构
 *   会话 600 秒、seq 上限 16384；过期返回 {error:"session_expired"} 需重握。
 *   public 域不带 authorization（与站点 stripPublicIdentity 一致）。
 */

const EDGE_PROTOCOL: &str = "dx150-edge-v1";
const EDGE_MAX_SEQ: u32 = 16384;

/// scope 路由表（抄自站点首页 __cloudfrontCompat.encryptedAPIRoutes，2026-12-12）。
/// `:id/:cid/:ep` 只匹配纯数字段，其余 `:x` 匹配任意非空段。
const EDGE_ROUTES: &[(&str, &str, &str)] = &[
    // dynamic
    ("dynamic", "POST", "/api/edge/image"),
    ("dynamic", "GET", "/api/home"),
    ("dynamic", "POST", "/api/media/covers"),
    ("dynamic", "GET", "/api/posts/:id"),
    ("dynamic", "GET", "/api/posts/:id/comments"),
    ("dynamic", "POST", "/api/posts/:id/share"),
    ("dynamic", "GET", "/api/search"),
    ("dynamic", "GET", "/api/site/address-poster"),
    ("dynamic", "POST", "/api/site/click"),
    ("dynamic", "GET", "/api/site/entries"),
    ("dynamic", "GET", "/api/site/go-home"),
    ("dynamic", "POST", "/api/site/home-slots"),
    ("dynamic", "POST", "/api/stats/click"),
    ("dynamic", "POST", "/api/stats/origin"),
    ("dynamic", "GET", "/api/users/:id"),
    ("dynamic", "GET", "/api/videos/:id"),
    ("dynamic", "GET", "/api/videos/:id/comments"),
    ("dynamic", "GET", "/api/videos/:id/comments/:cid/replies"),
    ("dynamic", "GET", "/api/videos/:id/next"),
    ("dynamic", "POST", "/api/videos/:id/play"),
    ("dynamic", "POST", "/api/videos/:id/episode-stats"),
    ("dynamic", "POST", "/api/videos/:id/visit"),
    ("dynamic", "POST", "/api/videos/recommend"),
    ("dynamic", "POST", "/api/videos/recommend/ref/:ref"),
    ("dynamic", "GET", "/api/whoami"),
    // playback
    ("playback", "POST", "/api/media/playback/previews"),
    ("playback", "POST", "/api/media/prerolls/:id/playback"),
    ("playback", "POST", "/api/posts/:id/playback"),
    ("playback", "POST", "/api/videos/:id/episodes/:ep/playback"),
    ("playback", "GET", "/api/videos/:id/play"),
    ("playback", "POST", "/api/videos/:id/playback"),
    // public
    ("public", "GET", "/api/feed/post/today"),
    ("public", "GET", "/api/feed/recommend"),
    ("public", "GET", "/api/feed/today"),
    ("public", "GET", "/api/home/latest"),
    ("public", "GET", "/api/home/recommends"),
    ("public", "GET", "/api/posts"),
    ("public", "GET", "/api/posts/:id/adjacent"),
    ("public", "GET", "/api/posts/:id/related"),
    ("public", "GET", "/api/posts/category/:route"),
    ("public", "GET", "/api/posts/tag/:tag"),
    ("public", "GET", "/api/posts/user/:id"),
    ("public", "GET", "/api/ranks/:type"),
    ("public", "GET", "/api/search/hot"),
    ("public", "GET", "/api/search/suggest"),
    ("public", "GET", "/api/search/tags/hot"),
    ("public", "GET", "/api/site/categories/post"),
    ("public", "GET", "/api/site/categories/video"),
    ("public", "GET", "/api/site/config"),
    ("public", "GET", "/api/site/links"),
    ("public", "GET", "/api/site/menus"),
    ("public", "GET", "/api/site/meta"),
    ("public", "GET", "/api/site/pages"),
    ("public", "GET", "/api/site/pages/:slug"),
    ("public", "GET", "/api/site/sorts/video"),
    ("public", "GET", "/api/site/transit"),
    ("public", "GET", "/api/site/watermark"),
    ("public", "GET", "/api/tags"),
    ("public", "GET", "/api/topics"),
    ("public", "GET", "/api/topics/:slug"),
    ("public", "GET", "/api/users/:id/stats"),
    ("public", "GET", "/api/videos"),
    ("public", "GET", "/api/videos/:id/related"),
    ("public", "GET", "/api/videos/category/:route"),
    ("public", "GET", "/api/videos/long"),
    ("public", "GET", "/api/videos/report-reasons"),
    ("public", "GET", "/api/videos/sort/:route"),
    ("public", "GET", "/api/videos/tag/:tag"),
    ("public", "GET", "/api/videos/user/:id"),
    // user
    ("user", "POST", "/api/account/loginByPassword"),
    ("user", "POST", "/api/account/logout"),
    ("user", "GET", "/api/account/me"),
    ("user", "POST", "/api/account/password"),
    ("user", "PATCH", "/api/account/profile"),
    ("user", "POST", "/api/account/registerByPassword"),
    ("user", "POST", "/api/ai-wish"),
    ("user", "DELETE", "/api/posts/:id/collect"),
    ("user", "POST", "/api/posts/:id/collect"),
    ("user", "POST", "/api/posts/:id/comments"),
    ("user", "POST", "/api/posts/:id/comments/:cid/guest-like"),
    ("user", "DELETE", "/api/posts/:id/comments/:cid/like"),
    ("user", "POST", "/api/posts/:id/comments/:cid/like"),
    ("user", "GET", "/api/posts/:id/comments/liked"),
    ("user", "POST", "/api/posts/:id/guest-comments"),
    ("user", "POST", "/api/posts/:id/guest-like"),
    ("user", "GET", "/api/posts/:id/guest-liked"),
    ("user", "DELETE", "/api/posts/:id/like"),
    ("user", "POST", "/api/posts/:id/like"),
    ("user", "POST", "/api/posts/:id/visit"),
    ("user", "DELETE", "/api/users/:id/follow"),
    ("user", "POST", "/api/users/:id/follow"),
    ("user", "GET", "/api/users/me/collects"),
    ("user", "POST", "/api/users/me/collects/delete"),
    ("user", "GET", "/api/users/me/comments"),
    ("user", "GET", "/api/users/me/follows"),
    ("user", "GET", "/api/users/me/history"),
    ("user", "POST", "/api/users/me/history"),
    ("user", "POST", "/api/users/me/history/delete"),
    ("user", "POST", "/api/users/me/history/sync"),
    ("user", "GET", "/api/users/me/likes"),
    ("user", "POST", "/api/users/me/likes/delete"),
    ("user", "POST", "/api/users/me/likes/sync"),
    ("user", "GET", "/api/users/me/messages"),
    ("user", "DELETE", "/api/users/me/messages/:id"),
    ("user", "POST", "/api/users/me/messages/:id/read"),
    ("user", "POST", "/api/users/me/messages/batch-delete"),
    ("user", "POST", "/api/users/me/messages/read-all"),
    ("user", "GET", "/api/users/me/messages/unread-count"),
    ("user", "DELETE", "/api/videos/:id/collect"),
    ("user", "POST", "/api/videos/:id/collect"),
    ("user", "POST", "/api/videos/:id/comments"),
    ("user", "POST", "/api/videos/:id/comments/:cid/guest-like"),
    ("user", "DELETE", "/api/videos/:id/comments/:cid/like"),
    ("user", "POST", "/api/videos/:id/comments/:cid/like"),
    ("user", "GET", "/api/videos/:id/comments/liked"),
    ("user", "GET", "/api/videos/:id/comments/state"),
    ("user", "POST", "/api/videos/:id/feedback"),
    ("user", "POST", "/api/videos/:id/guest-comments"),
    ("user", "POST", "/api/videos/:id/guest-like"),
    ("user", "GET", "/api/videos/:id/guest-liked"),
    ("user", "GET", "/api/videos/:id/interaction-state"),
    ("user", "DELETE", "/api/videos/:id/like"),
    ("user", "POST", "/api/videos/:id/like"),
    ("user", "GET", "/api/videos/:id/rating"),
    ("user", "POST", "/api/videos/:id/rating"),
    ("user", "POST", "/api/videos/:id/report"),
    ("user", "GET", "/api/videos/following"),
];

fn edge_scope(method: &str, path: &str) -> &'static str {
    let (pathname, query) = match path.split_once('?') {
        Some((p, q)) => (p, q),
        None => (path, ""),
    };
    let method = if method.eq_ignore_ascii_case("HEAD") {
        "GET"
    } else {
        method
    };
    let segments: Vec<&str> = pathname.split('/').collect();
    // 与站点一致：静态段多的路由优先（dynamic 段少者先匹配）
    let mut best: Option<(&'static str, usize)> = None;
    for (scope, m, pattern) in EDGE_ROUTES {
        if !m.eq_ignore_ascii_case(method) {
            continue;
        }
        let pat: Vec<&str> = pattern.split('/').collect();
        if pat.len() != segments.len() {
            continue;
        }
        let mut dynamic = 0usize;
        let mut ok = true;
        for (p, s) in pat.iter().zip(segments.iter()) {
            if let Some(name) = p.strip_prefix(':') {
                dynamic += 1;
                let valid = if matches!(name, "id" | "cid" | "ep") {
                    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
                } else {
                    !s.is_empty()
                };
                if !valid {
                    ok = false;
                    break;
                }
            } else if p != s {
                ok = false;
                break;
            }
        }
        if ok && best.is_none_or(|(_, d)| dynamic < d) {
            best = Some((scope, dynamic));
        }
    }
    let scope = best.map(|(s, _)| s).unwrap_or("dynamic");
    // public 列表带随机排序时站点改走 dynamic（结果不可缓存）
    if scope == "public"
        && query.split('&').any(|kv| {
            kv.strip_prefix("sort=")
                .is_some_and(|v| v.eq_ignore_ascii_case("random") || v.eq_ignore_ascii_case("rand"))
        })
    {
        return "dynamic";
    }
    scope
}

struct EdgeSession {
    info: String,
    kid: String,
    sid: String,
    req_key: [u8; 32],
    res_key: [u8; 32],
    clock_offset: i64,
    expires_at: i64,
    sequence: std::sync::atomic::AtomicU32,
}

static EDGE_SESSIONS: Lazy<Mutex<HashMap<String, Arc<EdgeSession>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn b64url_encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn b64url_decode(text: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text)
        .map_err(|_| "加密响应编码无效".to_string())
}

/// 向 scope 端点 POST JSON（不跟随重定向；线路重定向视为该线路不可用）。
async fn edge_post(origin: &str, scope: &str, body: &Value) -> Result<(u16, String), String> {
    let url = format!("{origin}/api/{scope}/request");
    let (target, client) = client_for(&url).await?;
    let resp = client
        .post(target)
        .header("Accept", "application/json")
        .header("Referer", format!("{origin}/"))
        .json(body)
        .send()
        .await
        .map_err(|e| err_text(&e))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.map_err(|e| err_text(&e))?;
    Ok((status, text))
}

async fn edge_open_session(origin: &str, scope: &str) -> Result<Arc<EdgeSession>, String> {
    use p256::elliptic_curve::sec1::ToEncodedPoint;
    // 临时 P-256 密钥对（标量由系统随机源填充，非法标量概率可忽略，仍循环重试）
    let secret = loop {
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).map_err(|_| "系统随机源不可用".to_string())?;
        if let Ok(k) = p256::SecretKey::from_slice(&raw) {
            break k;
        }
    };
    let client_pub = secret.public_key().to_encoded_point(false);
    let (status, text) = edge_post(
        origin,
        scope,
        &json!({ "v": 1, "type": "hello", "client_pub": b64url_encode(client_pub.as_bytes()) }),
    )
    .await?;
    if status != 200 {
        return Err(format!(
            "HTTP {status}: {}",
            text.chars().take(160).collect::<String>()
        ));
    }
    let hello: Value = serde_json::from_str(&text)
        .map_err(|e| format!("加密握手响应无效: {e}"))?;
    let field = |name: &str| -> Result<&str, String> {
        hello
            .get(name)
            .and_then(|v| v.as_str())
            .ok_or_else(|| "加密握手响应无效".to_string())
    };
    if hello.get("v").and_then(|v| v.as_i64()) != Some(1)
        || hello.get("type").and_then(|v| v.as_str()) != Some("hello")
    {
        return Err("加密握手响应无效".into());
    }
    let kid = field("kid")?.to_string();
    let sid = field("sid")?.to_string();
    let site = field("site")?.to_string();
    let server_time = hello
        .get("server_time")
        .and_then(|v| v.as_i64())
        .ok_or("加密握手响应无效")?;
    let expires_at = hello
        .get("expires_at")
        .and_then(|v| v.as_i64())
        .ok_or("加密握手响应无效")?;
    if expires_at <= server_time || expires_at - server_time > 600 {
        return Err("加密握手响应无效".into());
    }
    let server_pub = p256::PublicKey::from_sec1_bytes(&b64url_decode(field("server_pub")?)?)
        .map_err(|_| "加密握手响应无效".to_string())?;
    let salt = b64url_decode(field("salt")?)?;
    if salt.len() != 32 {
        return Err("加密握手响应无效".into());
    }
    let shared = p256::ecdh::diffie_hellman(secret.to_nonzero_scalar(), server_pub.as_affine());
    let info = format!("{EDGE_PROTOCOL}\n{scope}\n{site}\n{kid}\n{sid}");
    let derive = |direction: &str| -> Result<[u8; 32], String> {
        let hkdf = hkdf::Hkdf::<sha2::Sha256>::new(
            Some(&salt),
            shared.raw_secret_bytes().as_slice(),
        );
        let mut key = [0u8; 32];
        hkdf.expand(format!("{info}\n{direction}").as_bytes(), &mut key)
            .map_err(|_| "密钥派生失败".to_string())?;
        Ok(key)
    };
    let local = unix_now();
    Ok(Arc::new(EdgeSession {
        req_key: derive("req")?,
        res_key: derive("res")?,
        info,
        kid,
        sid,
        clock_offset: server_time - local,
        expires_at: local + (expires_at - server_time),
        sequence: std::sync::atomic::AtomicU32::new(0),
    }))
}

async fn edge_session(origin: &str, scope: &str) -> Result<Arc<EdgeSession>, String> {
    let key = format!("{origin}|{scope}");
    {
        let cache = EDGE_SESSIONS.lock().map_err(|_| "会话锁失败")?;
        if let Some(s) = cache.get(&key) {
            if s.expires_at > unix_now() + 5
                && s.sequence.load(std::sync::atomic::Ordering::Relaxed) < EDGE_MAX_SEQ
            {
                return Ok(s.clone());
            }
        }
    }
    let session = edge_open_session(origin, scope).await?;
    let mut cache = EDGE_SESSIONS.lock().map_err(|_| "会话锁失败")?;
    if cache.len() >= 64 {
        cache.clear();
    }
    cache.insert(key, session.clone());
    Ok(session)
}

fn edge_evict_session(origin: &str, scope: &str, sid: &str) {
    if let Ok(mut cache) = EDGE_SESSIONS.lock() {
        let key = format!("{origin}|{scope}");
        if cache.get(&key).is_some_and(|s| s.sid == sid) {
            cache.remove(&key);
        }
    }
}

/// 一次加密调用：返回内层 (HTTP 状态, body 字节)。
async fn edge_call_once(
    origin: &str,
    scope: &str,
    packet: &Value,
    token: Option<&str>,
) -> Result<(u16, Vec<u8>), String> {
    use aes_gcm::aead::{Aead, Payload};
    use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
    // session_expired 时重握一次
    for round in 0..2 {
        let session = edge_session(origin, scope).await?;
        let seq = session
            .sequence
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        if seq > EDGE_MAX_SEQ {
            edge_evict_session(origin, scope, &session.sid);
            if round == 0 {
                continue;
            }
            return Err("加密会话已到期".into());
        }
        let ts = unix_now() + session.clock_offset;
        let mut nonce = [0u8; 12];
        nonce[8..].copy_from_slice(&seq.to_be_bytes());
        let mut wrap = json!({ "request": packet });
        if scope != "public" {
            if let Some(t) = token.filter(|t| !t.is_empty()) {
                wrap["authorization"] = json!(format!("Bearer {t}"));
            }
        }
        let plaintext = serde_json::to_vec(&wrap).map_err(|e| e.to_string())?;
        let cipher = Aes256Gcm::new_from_slice(&session.req_key)
            .map_err(|_| "密钥无效".to_string())?;
        let aad = format!("{}\nreq\n{seq}\n{ts}", session.info);
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &plaintext,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| "请求加密失败".to_string())?;
        let (status, text) = edge_post(
            origin,
            scope,
            &json!({
                "v": 1, "type": "call", "kid": session.kid, "sid": session.sid,
                "seq": seq, "ts": ts, "ciphertext": b64url_encode(&ciphertext),
            }),
        )
        .await?;
        if status != 200 {
            let failure: Option<Value> = serde_json::from_str(&text).ok();
            if failure
                .as_ref()
                .and_then(|v| v.get("error"))
                .and_then(|v| v.as_str())
                == Some("session_expired")
                && round == 0
            {
                edge_evict_session(origin, scope, &session.sid);
                continue;
            }
            return Err(format!(
                "HTTP {status}: {}",
                text.chars().take(160).collect::<String>()
            ));
        }
        let result: Value = serde_json::from_str(&text)
            .map_err(|e| format!("加密接口响应无效: {e}"))?;
        if result.get("v").and_then(|v| v.as_i64()) != Some(1)
            || result.get("type").and_then(|v| v.as_str()) != Some("result")
            || result.get("sid").and_then(|v| v.as_str()) != Some(session.sid.as_str())
            || result.get("kid").and_then(|v| v.as_str()) != Some(session.kid.as_str())
            || result.get("seq").and_then(|v| v.as_u64()) != Some(seq as u64)
            || result.get("ts").and_then(|v| v.as_i64()) != Some(ts)
        {
            return Err("加密接口响应不匹配".into());
        }
        let encrypted = b64url_decode(
            result
                .get("ciphertext")
                .and_then(|v| v.as_str())
                .ok_or("加密接口响应无效")?,
        )?;
        let cipher = Aes256Gcm::new_from_slice(&session.res_key)
            .map_err(|_| "密钥无效".to_string())?;
        let aad = format!("{}\nres\n{seq}\n{ts}", session.info);
        let plain = cipher
            .decrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &encrypted,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| "响应解密失败".to_string())?;
        let inner: Value =
            serde_json::from_slice(&plain).map_err(|_| "加密接口响应格式无效".to_string())?;
        let inner_status = inner
            .get("status")
            .and_then(|v| v.as_u64())
            .filter(|s| (200..=599).contains(s))
            .ok_or("加密接口响应格式无效")? as u16;
        let body = match inner.get("body").and_then(|v| v.as_str()) {
            Some(text) if !text.is_empty() => B64
                .decode(text)
                .map_err(|_| "加密接口响应格式无效".to_string())?,
            _ => Vec::new(),
        };
        return Ok((inner_status, body));
    }
    Err("加密会话已到期".into())
}

/// 业务请求：走 dx150-edge-v1 加密通道（旧 /api/edge/request 已停用）。
pub async fn edge(
    origin: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
    token: Option<&str>,
) -> Result<Value, String> {
    let cur = normalize_base(origin).ok_or("业务请求必须使用安全 HTTPS 线路")?;
    if network_policy::strict_security()
        && (token.is_some()
            || matches!(
                path,
                "/api/account/loginByPassword" | "/api/account/registerByPassword"
            ))
        && !trusted_auth_origin(&cur)
    {
        return Err("镜像线路仅供游客浏览；登录/注册请切换到固定线路".into());
    }
    let (encoded, ctype) = match &body {
        Some(v) => (
            B64.encode(serde_json::to_vec(v).map_err(|e| e.to_string())?),
            "application/json",
        ),
        None => (String::new(), ""),
    };
    let packet = json!({
        "method": method,
        "path": path,
        "body": encoded,
        "content_type": ctype,
    });
    let scope = edge_scope(method, path);
    let token = token.map(|s| s.to_string());

    static NEXT_EDGE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let request = NEXT_EDGE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let line_host = url::Url::parse(&cur)
        .unwrap()
        .host_str()
        .unwrap()
        .to_string();
    let operation = edge_operation(path);
    let mut attempt = 0;
    // 取播放地址的 POST 没有副作用，和 GET 一样允许重试
    let can_retry = (method.eq_ignore_ascii_case("GET") && body.is_none())
        || (method.eq_ignore_ascii_case("POST") && operation == "play");
    let value = with_retry(can_retry, || {
        attempt += 1;
        let attempt = attempt;
        let packet = packet.clone();
        let token = token.clone();
        let cur = cur.clone();
        let line_host = line_host.clone();
        async move {
            let started = Instant::now();
            crate::playback_log::record("api.begin", json!({"request": request, "attempt": attempt, "operation": operation, "method": method, "line_host": line_host, "scope": scope}));
            let result = async {
                let (status, bytes) =
                    edge_call_once(&cur, scope, &packet, token.as_deref()).await?;
                if status == 401 || status == 403 {
                    return Err("401".to_string());
                }
                let text = String::from_utf8_lossy(&bytes).into_owned();
                if !(200..300).contains(&status) {
                    // 业务错误（如 410「内容已下线」）直接透传 msg，
                    // 别包装成 HTTP 错误误导前端去自动检测线路。
                    if let Ok(v) = serde_json::from_str::<Value>(&text) {
                        if let Some(msg) = v
                            .get("msg")
                            .and_then(|m| m.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            return Err(msg.to_string());
                        }
                    }
                    return Err(format!(
                        "HTTP {status}: {}",
                        text.chars().take(160).collect::<String>()
                    ));
                }
                if text.trim().is_empty() {
                    return Ok(Value::Null);
                }
                serde_json::from_str::<Value>(&text)
                    .map_err(|e| format!("{e}: {}", text.chars().take(160).collect::<String>()))
            }
            .await;
            crate::playback_log::record("api.end", json!({
                "request": request, "attempt": attempt, "operation": operation, "method": method,
                "line_host": line_host, "scope": scope,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "business_status": result.as_ref().ok().and_then(|v: &Value| v.get("status")).and_then(Value::as_i64),
                "error_kind": result.as_ref().err().map(|e: &String| crate::playback_log::error_kind(e)),
                "retryable": can_retry && result.as_ref().err().is_some_and(|e| retryable_error(e)),
            }));
            result
        }
    })
    .await?;

    if value.is_null() {
        return Ok(Value::Null);
    }

    if value.get("status").and_then(|v| v.as_i64()) == Some(1) {
        Ok(value.get("data").cloned().unwrap_or(Value::Null))
    } else {
        Err(value
            .get("msg")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("接口返回失败")
            .to_string())
    }
}

/// 拉原始字节（图片 / m3u8 / 分片）。
pub async fn fetch_bytes(url: &str) -> Result<(Option<String>, Vec<u8>), String> {
    static NEXT_REQUEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let request = NEXT_REQUEST.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let resource = crate::playback_log::resource_id(url);
    let mut attempt = 0;
    let url = url.to_string();
    let referer = format!("{}/", base());
    with_retry(true, || {
        attempt += 1;
        let attempt = attempt;
        let resource = resource.clone();
        let url = url.clone();
        let referer = referer.clone();
        async move {
            let started = Instant::now();
            crate::playback_log::record("network.begin", json!({"request": request, "resource": resource, "attempt": attempt}));
            let mut status = None;
            let mut headers_ms = None;
            let result = async {
                let resp = get(&url, Duration::from_secs(20), None, Some(&referer)).await?;
                status = Some(resp.status().as_u16());
                headers_ms = Some(started.elapsed().as_millis() as u64);
                if !resp.status().is_success() {
                    return Err(format!("HTTP {}", resp.status()));
                }
                let ctype = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
                let bytes = resp.bytes().await.map_err(|e| err_text(&e))?.to_vec();
                Ok((ctype, bytes))
            }.await;
            crate::playback_log::record("network.end", json!({"request": request, "resource": resource, "attempt": attempt, "status": status, "headers_ms": headers_ms, "elapsed_ms": started.elapsed().as_millis() as u64, "bytes": result.as_ref().ok().map(|(_, bytes)| bytes.len()), "error_kind": result.as_ref().err().map(|e: &String| crate::playback_log::error_kind(e))}));
            result
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn terminal_errors_do_not_retry_but_transient_failures_can_recover() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for error in [
            "HTTP 404 Not Found: <html>nginx</html>",
            "HTTP 403 Forbidden",
            "401",
            "禁止访问内网",
            "重定向次数超过限制",
        ] {
            let calls = AtomicUsize::new(0);
            assert!(with_retry(true, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Err::<(), _>(error.to_string())
            })
            .await
            .is_err());
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{error}");
        }
        for error in ["HTTP 503 Service Unavailable", "请求超时"] {
            let calls = AtomicUsize::new(0);
            let value = with_retry(true, || {
                let attempt = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if attempt == 0 {
                        Err(error.to_string())
                    } else {
                        Ok(42)
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(value, 42);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        }
    }

    #[test]
    fn api_operation_labels_exclude_user_input() {
        for (path, expected) in [
            ("/api/videos?page=1&size=10", "feed"),
            ("/api/videos/category/private?x=secret", "category"),
            ("/api/videos/42/play?ep=1", "play"),
            ("/api/videos/42/episodes/1/playback", "play"),
            ("/api/search?q=private-search", "search"),
            ("/api/account/loginByPassword", "account"),
            ("/unknown/private", "other"),
        ] {
            assert_eq!(edge_operation(path), expected);
        }
    }

    #[tokio::test]
    async fn non_idempotent_operations_are_attempted_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for (retry, expected) in [(false, 1), (true, 3)] {
            let calls = AtomicUsize::new(0);
            let result = with_retry(retry, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Err::<(), _>("rejected".to_string())
            })
            .await;
            assert!(result.is_err());
            assert_eq!(calls.load(Ordering::SeqCst), expected);
        }
    }

    #[test]
    fn dns_diagnostics_only_expose_counts_and_fake_ip_presence() {
        let addrs: Vec<SocketAddr> = ["10.0.0.1:443", "198.18.0.2:443", "[::ffff:198.18.0.3]:443"]
            .into_iter()
            .map(|raw| raw.parse().unwrap())
            .collect();
        let summary = dns_summary(addrs);
        assert_eq!(summary, json!({"count": 3, "has_fake_ip": true}));
        assert!(!summary.to_string().contains("10.0.0.1"));
        assert!(!summary.to_string().contains("198.18"));
        assert_eq!(
            dns_summary(Vec::<SocketAddr>::new()),
            json!({"count":0,"has_fake_ip":false})
        );
    }

    #[test]
    fn pinned_clients_expire_without_extending_the_dns_ttl() {
        let now = Instant::now();
        let client = Arc::new(reqwest::Client::new());
        let mut cache = ClientCache::new();
        cache.insert(
            "true:example.com:443".into(),
            (now + CLIENT_TTL, client.clone()),
        );
        assert!(Arc::ptr_eq(
            &cached_client(
                &cache,
                "true:example.com:443",
                now + Duration::from_secs(29)
            )
            .unwrap(),
            &client
        ));
        assert!(cached_client(&cache, "true:example.com:443", now + CLIENT_TTL).is_none());
        assert!(cached_client(&cache, "false:example.com:443", now).is_none());
        assert!(cached_client(&cache, "true:example.com:8443", now).is_none());
    }

    #[test]
    fn edge_scope_routing_matches_site_table() {
        for (method, path, expected) in [
            ("GET", "/api/videos?page=1&size=10", "public"),
            ("GET", "/api/videos/category/1?page=1", "public"),
            ("GET", "/api/posts?page=1", "public"),
            ("GET", "/api/ranks/hot", "public"),
            ("GET", "/api/videos?sort=random", "dynamic"),
            ("GET", "/api/videos/12", "dynamic"),
            ("GET", "/api/search?q=x", "dynamic"),
            ("GET", "/api/posts/9/comments?page=1", "dynamic"),
            ("POST", "/api/videos/12/episodes/1/playback", "playback"),
            ("GET", "/api/videos/12/play?ep=1", "playback"),
            ("POST", "/api/account/loginByPassword", "user"),
            ("GET", "/api/account/me", "user"),
            ("POST", "/api/videos/12/collect", "user"),
            ("DELETE", "/api/videos/12/like?ep=1", "user"),
            ("POST", "/api/users/7/follow", "user"),
        ] {
            assert_eq!(edge_scope(method, path), expected, "{method} {path}");
        }
    }

    #[test]
    fn proxy_credentials_and_query_are_redacted() {
        assert_eq!(
            redact_proxy("http://alice:p%40ss@127.0.0.1:7897/path?token=secret#hidden"),
            "http://127.0.0.1:7897"
        );
        assert_eq!(
            redact_proxy("socks5://alice:secret@[::1]:1080"),
            "socks5://[::1]:1080"
        );
        for raw in ["alice:secret@127.0.0.1:7897", "not a url secret", ""] {
            assert_eq!(redact_proxy(raw), "[已配置，原始值已隐藏]");
        }
    }

    #[test]
    fn base_requires_https_origin_and_auth_trust_is_static() {
        assert_eq!(
            normalize_base("https://HUANGGUOAI.COM:443/"),
            Some(DEFAULT_BASE.into())
        );
        for raw in [
            "http://huangguoai.com",
            "https://user:pass@huangguoai.com",
            "https://huangguoai.com/path",
            "https://huangguoai.com/?secret=1",
            "https://huangguoai.com/#fragment",
            "https://192.168.1.1",
        ] {
            assert_eq!(normalize_base(raw), None, "{raw}");
        }
        assert!(trusted_auth_origin(DEFAULT_BASE));
        assert!(trusted_auth_origin("https://huangguoai.ai"));
        assert!(!trusted_auth_origin("https://mirror.example"));
        assert!(!trusted_auth_origin("https://huangguoai.com.evil.example"));
    }

    #[tokio::test]
    async fn untrusted_origins_reject_credentials_before_network() {
        for (path, body, token) in [
            (
                "/api/account/loginByPassword",
                Some(json!({"password":"secret"})),
                None,
            ),
            (
                "/api/account/registerByPassword",
                Some(json!({"password":"secret"})),
                None,
            ),
            ("/api/videos", None, Some("secret-token")),
        ] {
            let err = edge("https://mirror.invalid", "POST", path, body, token)
                .await
                .unwrap_err();
            assert!(err.contains("镜像线路仅供游客浏览"));
        }
    }

    #[tokio::test]
    async fn private_get_is_rejected_before_network() {
        let err = get(
            "http://127.0.0.1:1/private",
            Duration::from_secs(1),
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(err.contains("禁止访问"));
    }

    /// 手动跑：`cargo test --lib -- --ignored net::tests::diag -- --nocapture`
    /// 关掉 TUN、只留系统代理时跑一遍，能直接看出客户端有没有走代理。
    #[tokio::test]
    #[ignore = "联网测试：请求上游做网络自检，手动用 --ignored 运行"]
    async fn diag() {
        println!(
            "{}",
            serde_json::to_string_pretty(&diagnose().await).expect("json")
        );
    }
}
