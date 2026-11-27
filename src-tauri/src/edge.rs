//! 站点业务接口的新传输层：`dx150-edge-v1` 加密信封。
//!
//! # 为什么要重写
//!
//! 站点在 2026-11 中旬把旧的 `POST /api/edge/request`（明文 base64 信封）下线了，
//! 该地址现在固定返回 `503 {"msg":"接口已停用"}`，旧客户端因此**全部**接口报错。
//! 新协议把 `/api/**` 拆成四个通道，并且每个通道都要先握手拿会话密钥：
//!
//! ```text
//! POST /api/{public|dynamic|playback|user}/request
//!   ① hello  : {"v":1,"type":"hello","client_pub":b64url(ECDH P-256 公钥)}
//!              ← {"v":1,"type":"hello","kid","sid","site","server_pub","salt",
//!                 "server_time","expires_at"}
//!   ② call   : {"v":1,"type":"call","kid","sid","seq","ts","ciphertext"}
//!              ← {"v":1,"type":"result","kid","sid","seq","ts","ciphertext"}
//! ```
//!
//! * 密钥：`ECDH(P-256)` 共享秘密 → `HKDF-SHA256(salt=hello.salt, info)`，
//!   `info = "dx150-edge-v1\n{scope}\n{site}\n{kid}\n{sid}\n{req|res}"`，取 32 字节做 AES-256-GCM。
//! * IV：12 字节，最后 4 字节是 `seq` 的大端序；请求与响应用同一个 IV。
//! * AAD：`"{info}\n{req|res}\n{seq}\n{ts}"`。
//! * 明文：`{"request":{"method","path","body"(base64),"content_type"},"authorization"?}`。
//! * 响应解密后是内层 HTTP 结果：`{"status","headers","body"(base64)}`。
//! * 会话上限 16384 次调用；`seq` 必须严格递增，`ts` 用服务端时钟偏移校正。
//!
//! # 通道（scope）怎么选
//!
//! 服务端会校验「路径属于哪个通道」，走错通道回 400 `{"error":"请求无法处理"}`，
//! 所以这里按站点 `encryptedAPIRoutes` 的规则做路径匹配（见 [`scope_for`]）。
//!
//! # 与旧实现的差异
//!
//! 旧实现只有一个信封端点、无状态；这里是**有状态**的：每个 (线路, 通道) 缓存一个会话，
//! 失效或 `seq` 用尽后重新握手，`session_expired` 时自动换一次新会话再重试。

use crate::net;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64U};
use base64::Engine;
use hkdf::Hkdf;
use once_cell::sync::Lazy;
use p256::ecdh::diffie_hellman;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::{PublicKey, SecretKey};
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

/// 握手协议标识，参与 HKDF 的 info 拼接，站点升级协议时会改这个串。
const PROTOCOL: &str = "dx150-edge-v1";
/// 单个会话允许的最大调用次数（站点前端同值）。
const MAX_SEQ: u32 = 16384;

/// 一个已握手的通道会话。只存派生好的密钥，不存私钥。
struct Session {
    kid: String,
    sid: String,
    info: String,
    req_key: [u8; 32],
    res_key: [u8; 32],
    seq: u32,
    /// 本地时钟下的过期时刻（秒），已按服务端 `expires_at` 折算。
    expires_at: i64,
    /// 服务端时间 − 本地时间（秒），用于给 `ts` 对表。
    offset: i64,
}

/// 按 `线路|通道` 缓存会话；换线路自然换 key，不需要额外清理。
static SESSIONS: Lazy<Mutex<HashMap<String, Session>>> = Lazy::new(|| Mutex::new(HashMap::new()));

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn cipher(key: &[u8; 32]) -> Result<Aes256Gcm, String> {
    Aes256Gcm::new_from_slice(key).map_err(|_| "接口密钥长度无效".to_string())
}

/// 路径 → 通道。规则照抄站点 `encryptedAPIRoutes`：
/// 列表类 GET 在 public，详情/统计/搜索在 dynamic，播放取址在 playback，账号与写操作在 user。
fn scope_for(method: &str, raw_path: &str) -> &'static str {
    let path = raw_path.split('?').next().unwrap_or("");
    let upper = method.to_ascii_uppercase();
    let is_get = upper == "GET" || upper == "HEAD";
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
    let third = segs.get(2).copied().unwrap_or("");
    let last = segs.last().copied().unwrap_or("");

    // 账号：登录 / 注册 / 资料 / 登出，以及「我的」个人中心
    if path.starts_with("/api/account/")
        || path == "/api/ai-wish"
        || path.starts_with("/api/users/me")
    {
        return "user";
    }
    // 登录态相关的状态查询（点赞/收藏/互动状态）
    if path.ends_with("/interaction-state")
        || path.ends_with("/guest-liked")
        || path.ends_with("/comments/liked")
        || path.ends_with("/comments/state")
    {
        return "user";
    }
    // 播放取址：媒体预热、各页 playback，以及旧版 GET /api/videos/:id/play
    if path.starts_with("/api/media/") || path.ends_with("/playback") {
        return "playback";
    }
    if is_get && path.ends_with("/play") {
        return "playback";
    }
    // 写操作（点赞 / 收藏 / 关注 / 发评论）需要登录态
    if !is_get
        && (path.ends_with("/like")
            || path.ends_with("/collect")
            || path.ends_with("/follow")
            || path.ends_with("/comments"))
    {
        return "user";
    }
    // 列表类子资源：留在 public
    if matches!(
        third,
        "category" | "sort" | "tag" | "user" | "long" | "report-reasons" | "related" | "adjacent"
    ) || matches!(last, "related" | "adjacent" | "report-reasons")
    {
        return "public";
    }
    if path == "/api/videos" || path == "/api/posts" || path.starts_with("/api/ranks/") {
        return "public";
    }
    // 详情 / 搜索 / 首页 / 统计 / 用户页等
    "dynamic"
}

/// 取一个可用会话的调用序号与密钥；会话过期或序号用尽时返回 `None`，由调用方重新握手。
async fn take_slot(key: &str) -> Option<(String, String, String, [u8; 32], [u8; 32], i64, u32)> {
    let mut sessions = SESSIONS.lock().await;
    let session = sessions.get_mut(key)?;
    if session.expires_at <= unix_now() + 5 || session.seq >= MAX_SEQ {
        sessions.remove(key);
        return None;
    }
    session.seq += 1;
    Some((
        session.kid.clone(),
        session.sid.clone(),
        session.info.clone(),
        session.req_key,
        session.res_key,
        session.offset,
        session.seq,
    ))
}

async fn invalidate(key: &str) {
    SESSIONS.lock().await.remove(key);
}

/// 握手：生成一次性 P-256 密钥对，取回服务端公钥与盐，派生出收发两个方向的 AES 密钥。
async fn handshake(origin: &str, scope: &str) -> Result<Session, String> {
    let secret = loop {
        let mut raw = [0u8; 32];
        getrandom::getrandom(&mut raw).map_err(|_| "随机数生成失败".to_string())?;
        if let Ok(secret) = SecretKey::from_slice(&raw) {
            break secret;
        }
    };
    let client_pub = secret.public_key().to_encoded_point(false);
    let url = format!("{origin}/api/{scope}/request");
    let hello_body =
        json!({ "v": 1, "type": "hello", "client_pub": B64U.encode(client_pub.as_bytes()) });
    let (status, text) = net::post_json(&url, &format!("{origin}/"), &hello_body).await?;
    if status != 200 {
        return Err(format!("加密握手失败（HTTP {status}）{}", snippet(&text)));
    }
    let hello: Value = serde_json::from_str(&text).map_err(|e| format!("加密握手响应无效: {e}"))?;
    let field = |name: &str| -> Result<String, String> {
        hello
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "加密握手响应缺少字段".to_string())
    };
    let kid = field("kid")?;
    let sid = field("sid")?;
    let site = field("site")?;
    let server_pub_raw = B64U
        .decode(field("server_pub")?)
        .map_err(|_| "加密握手响应无效".to_string())?;
    let salt = B64U
        .decode(field("salt")?)
        .map_err(|_| "加密握手响应无效".to_string())?;
    if salt.len() != 32 {
        return Err("加密握手响应无效".into());
    }
    let server_time = hello
        .get("server_time")
        .and_then(Value::as_i64)
        .ok_or_else(|| "加密握手响应无效".to_string())?;
    let expires_at = hello
        .get("expires_at")
        .and_then(Value::as_i64)
        .ok_or_else(|| "加密握手响应无效".to_string())?;
    if expires_at <= server_time {
        return Err("加密握手响应无效".into());
    }

    let server_pub =
        PublicKey::from_sec1_bytes(&server_pub_raw).map_err(|_| "服务端公钥无效".to_string())?;
    let shared = diffie_hellman(secret.to_nonzero_scalar(), server_pub.as_affine());
    let info = format!("{PROTOCOL}\n{scope}\n{site}\n{kid}\n{sid}");
    let hkdf = Hkdf::<Sha256>::new(Some(&salt), shared.raw_secret_bytes().as_slice());
    let mut req_key = [0u8; 32];
    let mut res_key = [0u8; 32];
    hkdf.expand(format!("{info}\nreq").as_bytes(), &mut req_key)
        .map_err(|_| "密钥派生失败".to_string())?;
    hkdf.expand(format!("{info}\nres").as_bytes(), &mut res_key)
        .map_err(|_| "密钥派生失败".to_string())?;

    let local = unix_now();
    Ok(Session {
        kid,
        sid,
        info,
        req_key,
        res_key,
        seq: 0,
        expires_at: local + (expires_at - server_time),
        offset: server_time - local,
    })
}

fn snippet(text: &str) -> String {
    let clean = text.replace(['\n', '\r'], " ");
    let head: String = clean.chars().take(120).collect();
    if head.is_empty() {
        String::new()
    } else {
        format!(": {head}")
    }
}

/// 一次加密调用：组包 → 加密 → POST → 校验 → 解密 → 返回内层业务 JSON。
#[allow(clippy::too_many_arguments)]
async fn exchange(
    origin: &str,
    scope: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
    token: Option<&str>,
) -> Result<Value, String> {
    let key = format!("{origin}|{scope}");
    let (kid, sid, info, req_key, res_key, offset, seq) = take_slot(&key)
        .await
        .ok_or_else(|| "session_expired".to_string())?;

    let (encoded, ctype) = match body {
        Some(value) => (
            B64.encode(serde_json::to_vec(value).map_err(|e| e.to_string())?),
            "application/json",
        ),
        None => (String::new(), ""),
    };
    let mut packet = json!({
        "request": { "method": method, "path": path, "body": encoded, "content_type": ctype }
    });
    if let Some(t) = token.map(str::trim).filter(|t| !t.is_empty()) {
        packet["authorization"] = json!(format!("Bearer {t}"));
    }

    let ts = unix_now() + offset;
    let mut iv = [0u8; 12];
    iv[8..].copy_from_slice(&seq.to_be_bytes());
    let req_aad = format!("{info}\nreq\n{seq}\n{ts}");
    let ciphertext = cipher(&req_key)?
        .encrypt(
            Nonce::from_slice(&iv),
            Payload {
                msg: packet.to_string().as_bytes(),
                aad: req_aad.as_bytes(),
            },
        )
        .map_err(|_| "请求加密失败".to_string())?;

    let outer = json!({
        "v": 1, "type": "call", "kid": kid, "sid": sid, "seq": seq, "ts": ts,
        "ciphertext": B64U.encode(ciphertext),
    });
    let url = format!("{origin}/api/{scope}/request");
    let (status, text) = net::post_json(&url, &format!("{origin}/"), &outer).await?;
    if status != 200 {
        if text.contains("session_expired") {
            return Err("session_expired".into());
        }
        if text.contains("接口已停用") {
            return Err("该线路接口已停用，请切换到其他线路".into());
        }
        return Err(format!("HTTP {status}{}", snippet(&text)));
    }
    let result: Value = serde_json::from_str(&text).map_err(|e| format!("加密响应无效: {e}"))?;
    let same = |name: &str, expect: &str| result.get(name).and_then(Value::as_str) == Some(expect);
    if result.get("v").and_then(Value::as_i64) != Some(1)
        || result.get("type").and_then(Value::as_str) != Some("result")
        || !same("sid", &sid)
        || !same("kid", &kid)
        || result.get("seq").and_then(Value::as_i64) != Some(seq as i64)
        || result.get("ts").and_then(Value::as_i64) != Some(ts)
    {
        return Err("加密接口响应不匹配".into());
    }
    let payload = B64U
        .decode(
            result
                .get("ciphertext")
                .and_then(Value::as_str)
                .unwrap_or(""),
        )
        .map_err(|_| "加密响应编码无效".to_string())?;
    let res_aad = format!("{info}\nres\n{seq}\n{ts}");
    let plaintext = cipher(&res_key)?
        .decrypt(
            Nonce::from_slice(&iv),
            Payload {
                msg: &payload,
                aad: res_aad.as_bytes(),
            },
        )
        .map_err(|_| "响应解密失败".to_string())?;
    let inner: Value =
        serde_json::from_slice(&plaintext).map_err(|e| format!("接口响应格式无效: {e}"))?;

    let status = inner.get("status").and_then(Value::as_u64).unwrap_or(0) as u16;
    let raw = B64
        .decode(inner.get("body").and_then(Value::as_str).unwrap_or(""))
        .unwrap_or_default();
    if status == 401 || status == 403 {
        return Err("401".into());
    }
    if !(200..300).contains(&status) {
        let text = String::from_utf8_lossy(&raw);
        return Err(format!("HTTP {status}{}", snippet(&text)));
    }
    if raw.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&raw).map_err(|e| {
        let text = String::from_utf8_lossy(&raw);
        format!("{e}{}", snippet(&text))
    })
}

/// 业务请求入口：按通道取会话，`session_expired` 时换新会话重试一次。
pub async fn call(
    origin: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
    token: Option<&str>,
) -> Result<Value, String> {
    let scope = scope_for(method, path);
    let key = format!("{origin}|{scope}");
    for attempt in 0..2 {
        let expired = SESSIONS.lock().await.get(&key).is_none();
        if expired {
            let session = handshake(origin, scope).await?;
            SESSIONS.lock().await.insert(key.clone(), session);
        }
        match exchange(origin, scope, method, path, body, token).await {
            Ok(value) => return Ok(value),
            Err(error) if error == "session_expired" && attempt == 0 => {
                invalidate(&key).await;
            }
            Err(error) => return Err(error),
        }
    }
    Err("接口会话已失效，请重试".into())
}

#[cfg(test)]
mod tests {
    use super::scope_for;

    #[test]
    fn list_endpoints_stay_public() {
        assert_eq!(scope_for("GET", "/api/videos?page=1&size=20"), "public");
        assert_eq!(scope_for("GET", "/api/videos/category/1?page=2"), "public");
        assert_eq!(scope_for("GET", "/api/videos/12/related"), "public");
        assert_eq!(scope_for("GET", "/api/posts?page=1"), "public");
        assert_eq!(scope_for("GET", "/api/ranks/1"), "public");
    }

    #[test]
    fn detail_and_search_use_dynamic() {
        assert_eq!(scope_for("GET", "/api/videos/12"), "dynamic");
        assert_eq!(scope_for("GET", "/api/videos/12/comments?ep=1"), "dynamic");
        assert_eq!(scope_for("GET", "/api/search?q=a"), "dynamic");
        assert_eq!(scope_for("GET", "/api/posts/9"), "dynamic");
        assert_eq!(scope_for("POST", "/api/videos/12/visit"), "dynamic");
    }

    #[test]
    fn playback_routes_use_playback() {
        assert_eq!(
            scope_for("POST", "/api/videos/12/episodes/1/playback"),
            "playback"
        );
        assert_eq!(scope_for("GET", "/api/videos/12/play?ep=1"), "playback");
        assert_eq!(scope_for("POST", "/api/videos/12/playback"), "playback");
        assert_eq!(scope_for("POST", "/api/posts/3/playback"), "playback");
    }

    #[test]
    fn account_and_writes_use_user() {
        assert_eq!(scope_for("POST", "/api/account/loginByPassword"), "user");
        assert_eq!(scope_for("GET", "/api/account/me"), "user");
        assert_eq!(scope_for("POST", "/api/videos/12/like?ep=1"), "user");
        assert_eq!(scope_for("POST", "/api/videos/12/collect"), "user");
        assert_eq!(scope_for("DELETE", "/api/posts/9/like"), "user");
        assert_eq!(scope_for("POST", "/api/posts/9/comments"), "user");
    }
}
