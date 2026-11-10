//! 离线缓存：把 HLS 拉成本地分片 + 本地播放列表，播放时走 `hg` 协议的 `/dl` 路由。
//!
//! 为什么放 Rust 侧：分片与 `EXT-X-KEY` 都要经过 [`crate::net::fetch_bytes`]（线路切换、
//! 系统代理、UA/Referer 规则都封在里面）。前端直接 fetch 会绕开这些，还会被 CORS 拦住。
//!
//! 落盘结构（默认 `<程序所在目录>/downloads`，可在设置里改到任意可写目录）：
//! ```text
//! <video_id>/ep<集>/index.m3u8      本地播放列表（相对路径分片，AES 已在下载时解开）
//! <video_id>/ep<集>/seg-00000.ts    明文分片；fMP4 源为 init.mp4 + seg-00000.m4s
//! <video_id>/ep<集>/meta.json       标题 / 封面 / 体积 / 完成时间（列表页扫描用）
//! ```
//!
//! 目录选择顺序（见 [`bind`]）：用户指定（`<app_data_dir>/downloads.json`）→ 程序所在目录
//! 下的 `downloads`（便携 / 可写时）→ `app_data_dir/downloads`。选程序目录是为了让免安装版
//! 把视频留在自己的盘上，而不是塞进系统盘的用户目录。
//!
//! 下载时就解密（而不是保留密文 + key），好处有两个：key 地址带时效签名、过期就废；
//! 导出 MP4 时分片已是明文，不需要再碰 AES（见文末「导出为单个视频文件」）。
//!
//! 导出结果落在 `<下载根目录>/exports/`：有 ffmpeg 时用 `-c copy` 把本地播放列表
//! 无损重封装成标准 MP4；没有 ffmpeg（如 Android、开发环境）时退化为无损拼接——
//! fMP4 源拼出来仍是合法 MP4，TS 源得到的则是单个 MPEG-TS 文件。

use crate::media::LOCAL_ORIGIN;
use crate::net::fetch_bytes;
use aes::cipher::{BlockDecrypt, KeyInit};
use aes::Aes128;
use once_cell::sync::Lazy;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

static ROOT: Lazy<Mutex<Option<PathBuf>>> = Lazy::new(|| Mutex::new(None));
/// 用户自定义目录的落盘位置（`app_data_dir/downloads.json`），由 [`bind`] 绑定。
static CONFIG_FILE: Lazy<Mutex<Option<PathBuf>>> = Lazy::new(|| Mutex::new(None));
/// 默认目录（程序所在目录下的 `downloads`，不可写时退回 `app_data_dir/downloads`）。
static DEFAULT_ROOT: Lazy<Mutex<Option<PathBuf>>> = Lazy::new(|| Mutex::new(None));
static TASKS: Lazy<Mutex<Vec<Task>>> = Lazy::new(|| Mutex::new(Vec::new()));
static CANCELS: Lazy<Mutex<HashMap<String, Arc<AtomicBool>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// 同时真正在跑的分片下载路数。
///
/// 「全部下载」会一次排几十集，不设闸门就会把带宽和上游打满（反而更慢、
/// 还容易被风控）。这里限制同时 2 集，其余在队列里等。
const MAX_ACTIVE: usize = 2;
static ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct ActiveGuard;

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 排队等一个并发位；等待期间被取消则返回 None。
async fn acquire(cancel: &Arc<AtomicBool>) -> Option<ActiveGuard> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let got = ACTIVE
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                if n < MAX_ACTIVE {
                    Some(n + 1)
                } else {
                    None
                }
            })
            .is_ok();
        if got {
            return Some(ActiveGuard);
        }
        tokio::time::sleep(std::time::Duration::from_millis(350)).await;
    }
}

/// 单集在下载队列里的状态。`key` 是 `"<video_id>:<ep>"`，前后端都用它寻址。
#[derive(Clone, Serialize)]
pub struct Task {
    pub key: String,
    pub video_id: i64,
    pub ep: u32,
    pub title: String,
    pub cover: String,
    pub status: String,
    pub done_segs: usize,
    pub total_segs: usize,
    pub bytes: u64,
    pub error: String,
    pub at: i64,
}

/// 列表返回项：已完成的来自磁盘扫描，进行中的来自内存任务。
#[derive(Clone, Serialize)]
pub struct Entry {
    pub video_id: i64,
    pub ep: u32,
    pub title: String,
    pub cover: String,
    pub bytes: u64,
    pub segs: usize,
    pub at: i64,
    pub status: String,
    pub progress: f64,
    pub error: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Meta {
    video_id: i64,
    ep: u32,
    title: String,
    #[serde(default)]
    cover: String,
    bytes: u64,
    segs: usize,
    at: i64,
}

struct Seg {
    uri: String,
    dur: f64,
    /// m3u8 里的媒体序号，AES-128 未显式给 IV 时用它当 IV。
    seq: usize,
}

struct Key {
    uri: String,
    iv: Option<[u8; 16]>,
}

struct Media {
    segments: Vec<Seg>,
    init: Option<String>,
    key: Option<Key>,
    unsupported: Option<String>,
    version: u32,
}

/* ───────────────────────── 目录 ───────────────────────── */

/// 目录是否可用：能建出来、且能真的写进文件。
///
/// 只判断 `is_dir()` 不够——免安装版被放在 `Program Files` 下时目录存在但普通权限写不进去，
/// 那样每集都会在下到第一个分片时才失败，体验很差。这里用一次探针写入提前判掉。
fn ensure_writable(path: &Path) -> bool {
    if std::fs::create_dir_all(path).is_err() {
        return false;
    }
    let probe = path.join(".hghub-write-test");
    match std::fs::write(&probe, b"1") {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 默认下载目录：程序所在目录下的 `downloads`；写不进去（如装在 Program Files，
/// 或移动端 exe 位于只读的 app 包内）才退回应用数据目录。
///
/// 这里刻意不用 `#[cfg(desktop)]` 分支：能不能写本身就是跨平台一致的判据，
/// 靠探针写入判断比按平台猜更可靠（Android 上 `current_exe()` 指向 lib 目录，自然写成失败）。
fn default_root(app_data: &Path) -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let beside = parent.join("downloads");
            if ensure_writable(&beside) {
                return beside;
            }
        }
    }
    let fallback = app_data.join("downloads");
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

pub fn bind(dir: &Path) {
    let cfg = dir.join("downloads.json");
    let default = default_root(dir);

    // 用户指定的目录优先；但盘符没挂上/变成只读时不能让整个下载功能瘫痪，退回默认目录。
    let mut chosen = default.clone();
    if let Ok(text) = std::fs::read_to_string(&cfg) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(custom) = v.get("dir").and_then(|x| x.as_str()) {
                let p = PathBuf::from(custom.trim());
                if p.is_absolute() && ensure_writable(&p) {
                    chosen = p;
                }
            }
        }
    }
    let _ = std::fs::create_dir_all(&chosen);

    if let Ok(mut g) = ROOT.lock() {
        *g = Some(chosen);
    }
    if let Ok(mut g) = CONFIG_FILE.lock() {
        *g = Some(cfg);
    }
    if let Ok(mut g) = DEFAULT_ROOT.lock() {
        *g = Some(default);
    }
}

pub fn root() -> Option<PathBuf> {
    ROOT.lock().ok().and_then(|g| g.clone())
}

fn default_dir() -> Option<PathBuf> {
    DEFAULT_ROOT.lock().ok().and_then(|g| g.clone())
}

fn dir_info() -> DirInfo {
    let path = root().unwrap_or_default();
    let default = default_dir().unwrap_or_default();
    DirInfo {
        path: path.display().to_string(),
        default_path: default.display().to_string(),
        custom: !path.as_os_str().is_empty() && path != default,
        writable: !path.as_os_str().is_empty() && ensure_writable(&path),
    }
}

/// 当前下载目录，供设置页展示。
#[derive(Clone, Serialize)]
pub struct DirInfo {
    pub path: String,
    pub default_path: String,
    /// 是否用户手动指定（false 表示跟随程序目录）
    pub custom: bool,
    pub writable: bool,
}

#[tauri::command]
pub fn download_dir() -> DirInfo {
    dir_info()
}

/// 改下载目录：必须是绝对路径且真的能写。已有的离线文件不会自动搬走。
#[tauri::command]
pub fn download_set_dir(dir: String) -> Result<DirInfo, String> {
    let raw = dir.trim().trim_matches('"');
    if raw.is_empty() {
        return Err("目录不能为空".into());
    }
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err("请填绝对路径，例如 D:\\HGhub下载".into());
    }
    if path.is_file() {
        return Err("这个路径是个文件，请选目录".into());
    }
    if !ensure_writable(&path) {
        return Err(format!("目录不可写：{}", path.display()));
    }
    if let Ok(mut g) = ROOT.lock() {
        *g = Some(path.clone());
    }
    if let Some(cfg) = CONFIG_FILE.lock().ok().and_then(|g| g.clone()) {
        let _ = std::fs::write(
            cfg,
            serde_json::json!({ "dir": path.display().to_string() }).to_string(),
        );
    }
    Ok(dir_info())
}

/// 恢复成默认目录（程序所在目录下的 `downloads`）。
#[tauri::command]
pub fn download_reset_dir() -> Result<DirInfo, String> {
    let default = default_dir().ok_or_else(|| "下载目录尚未初始化".to_string())?;
    let _ = ensure_writable(&default);
    if let Ok(mut g) = ROOT.lock() {
        *g = Some(default);
    }
    // 直接删配置文件，下次启动走默认推导（含“程序目录不可写就退回应用数据目录”的判断）
    if let Some(cfg) = CONFIG_FILE.lock().ok().and_then(|g| g.clone()) {
        let _ = std::fs::remove_file(cfg);
    }
    Ok(dir_info())
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn ep_dir(video_id: i64, ep: u32) -> Option<PathBuf> {
    root().map(|r| r.join(video_id.to_string()).join(format!("ep{ep}")))
}

/* ───────────────────────── 任务状态 ───────────────────────── */

fn update(key: &str, f: impl FnOnce(&mut Task)) {
    if let Ok(mut tasks) = TASKS.lock() {
        if let Some(task) = tasks.iter_mut().find(|t| t.key == key) {
            f(task);
        }
    }
}

fn set_status(key: &str, status: &str) {
    update(key, |t| t.status = status.to_string());
}

/* ───────────────────────── 命令 ───────────────────────── */

/// 开始下载一集。`url` 是 `api_play` 拿到的 m3u8 地址。
#[tauri::command]
pub async fn download_start(
    video_id: i64,
    ep: u32,
    title: String,
    cover: String,
    url: String,
) -> Result<String, String> {
    if url.trim().is_empty() {
        return Err("没有可下载的播放地址".into());
    }
    if ep_dir(video_id, ep).is_none() {
        return Err("下载目录尚未就绪".into());
    }
    let key = format!("{video_id}:{ep}");
    {
        let mut tasks = TASKS.lock().map_err(|_| "任务表已损坏".to_string())?;
        if let Some(existing) = tasks.iter_mut().find(|t| t.key == key) {
            if existing.status == "running" || existing.status == "queued" {
                return Ok(key);
            }
            existing.status = "queued".into();
            existing.done_segs = 0;
            existing.total_segs = 0;
            existing.bytes = 0;
            existing.error.clear();
        } else {
            tasks.push(Task {
                key: key.clone(),
                video_id,
                ep,
                title,
                cover,
                status: "queued".into(),
                done_segs: 0,
                total_segs: 0,
                bytes: 0,
                error: String::new(),
                at: now(),
            });
        }
    }

    let cancel = Arc::new(AtomicBool::new(false));
    if let Ok(mut m) = CANCELS.lock() {
        m.insert(key.clone(), cancel.clone());
    }
    let task_key = key.clone();
    tauri::async_runtime::spawn(async move {
        run(task_key, video_id, ep, url, cancel).await;
    });
    Ok(key)
}

async fn run(key: String, video_id: i64, ep: u32, url: String, cancel: Arc<AtomicBool>) {
    /* 等并发位（等待期间也是 "queued"，界面上就是排队中） */
    let Some(_guard) = acquire(&cancel).await else {
        set_status(&key, "canceled");
        if let Ok(mut m) = CANCELS.lock() {
            m.remove(&key);
        }
        return;
    };
    set_status(&key, "running");
    let result = do_run(&key, video_id, ep, &url, &cancel).await;
    match result {
        Ok(()) => {
            set_status(&key, "done");
            update(&key, |t| {
                t.progress_done();
            });
        }
        Err(e) => {
            if cancel.load(Ordering::Relaxed) {
                set_status(&key, "canceled");
            } else {
                update(&key, |t| {
                    t.status = "error".into();
                    t.error = e;
                });
            }
        }
    }
    if let Ok(mut m) = CANCELS.lock() {
        m.remove(&key);
    }
}

impl Task {
    fn progress_done(&mut self) {
        if self.total_segs > 0 {
            self.done_segs = self.total_segs;
        }
    }
}

async fn do_run(
    key: &str,
    video_id: i64,
    ep: u32,
    url: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    let dir = ep_dir(video_id, ep).ok_or_else(|| "下载目录尚未就绪".to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建目录失败：{e}"))?;

    let media = plan(url).await?;
    if let Some(why) = &media.unsupported {
        return Err(why.clone());
    }
    if media.segments.is_empty() {
        return Err("播放列表里没有分片".into());
    }
    let total = media.segments.len();
    update(key, |t| t.total_segs = total);

    /* key：AES-128 时先取到字节，后面每片都用它解 */
    let key_bytes = match &media.key {
        Some(k) => Some(fetch_bytes(&k.uri).await.map(|(_, b)| b)?),
        None => None,
    };

    /* fMP4 的 init 段必须先落盘，否则播放器解不出 moov */
    if let Some(init) = &media.init {
        let (_, bytes) = fetch_bytes(init).await?;
        std::fs::write(dir.join("init.mp4"), &bytes).map_err(|e| format!("写入 init 失败：{e}"))?;
    }

    let ext = if media.init.is_some() { "m4s" } else { "ts" };
    let mut written: u64 = 0;
    let mut names: Vec<String> = Vec::with_capacity(total);

    for (i, seg) in media.segments.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消".into());
        }
        let (_, mut bytes) = fetch_bytes(&seg.uri).await?;
        if let (Some(k), Some(kb)) = (&media.key, &key_bytes) {
            let seq_iv = {
                let mut iv = [0u8; 16];
                iv[8..].copy_from_slice(&(seg.seq as u64).to_be_bytes());
                iv
            };
            let iv = k.iv.unwrap_or(seq_iv);
            bytes = aes128_cbc_decrypt(kb, &iv, &bytes)?;
        }
        let name = format!("seg-{i:05}.{ext}");
        std::fs::write(dir.join(&name), &bytes).map_err(|e| format!("写入分片失败：{e}"))?;
        written += bytes.len() as u64;
        names.push(name);
        update(key, |t| {
            t.done_segs = i + 1;
            t.bytes = written;
        });
    }

    /* 本地播放列表：分片名保持相对路径，/dl 路由会在返回时补成绝对地址 */
    let mut m3u8 = String::with_capacity(64 + total * 48);
    m3u8.push_str("#EXTM3U\n");
    /* fMP4 的 init 段要求 playlist version ≥ 6；TS 分片 3 就够 */
    let version = if media.init.is_some() {
        media.version.max(6)
    } else {
        media.version.max(3)
    };
    m3u8.push_str(&format!("#EXT-X-VERSION:{version}\n"));
    let max_dur = media
        .segments
        .iter()
        .map(|s| s.dur)
        .fold(0.0_f64, f64::max)
        .max(1.0)
        .ceil() as u32;
    m3u8.push_str(&format!("#EXT-X-TARGETDURATION:{max_dur}\n"));
    m3u8.push_str("#EXT-X-MEDIA-SEQUENCE:0\n");
    m3u8.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
    if media.init.is_some() {
        m3u8.push_str("#EXT-X-MAP:URI=\"init.mp4\"\n");
    }
    for (i, seg) in media.segments.iter().enumerate() {
        m3u8.push_str(&format!("#EXTINF:{:.3},\n{}\n", seg.dur, names[i]));
    }
    m3u8.push_str("#EXT-X-ENDLIST\n");
    std::fs::write(dir.join("index.m3u8"), m3u8.as_bytes())
        .map_err(|e| format!("写入播放列表失败：{e}"))?;

    let title = TASKS
        .lock()
        .ok()
        .and_then(|t| t.iter().find(|x| x.key == key).map(|x| x.title.clone()))
        .unwrap_or_default();
    let cover = TASKS
        .lock()
        .ok()
        .and_then(|t| t.iter().find(|x| x.key == key).map(|x| x.cover.clone()))
        .unwrap_or_default();
    let meta = Meta {
        video_id,
        ep,
        title,
        cover,
        bytes: written,
        segs: total,
        at: now(),
    };
    if let Ok(text) = serde_json::to_string(&meta) {
        let _ = std::fs::write(dir.join("meta.json"), text);
    }
    Ok(())
}

/* ───────────────────────── m3u8 解析 ───────────────────────── */

fn enc(s: &str) -> String {
    utf8_percent_encode(s, NON_ALPHANUMERIC).to_string()
}

fn resolve(base: &str, target: &str) -> String {
    if target.starts_with("http://") || target.starts_with("https://") {
        return target.to_string();
    }
    if let Ok(b) = url::Url::parse(base) {
        if let Ok(j) = b.join(target) {
            return j.to_string();
        }
    }
    target.to_string()
}

/// 引号内的逗号不算分隔符（`NAME="a,b"` 这种）。
fn attributes(line: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some((_, rest)) = line.split_once(':') else {
        return map;
    };
    let mut quoted = false;
    let mut start = 0usize;
    let mut push = |part: &str| {
        if let Some((k, v)) = part.split_once('=') {
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|x| x.strip_suffix('"'))
                .unwrap_or(v);
            map.insert(k.trim().to_ascii_uppercase(), v.to_string());
        }
    };
    for (i, ch) in rest.char_indices() {
        match ch {
            '"' => quoted = !quoted,
            ',' if !quoted => {
                push(&rest[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    push(&rest[start..]);
    map
}

fn parse_iv(text: &str) -> Option<[u8; 16]> {
    let hex = text
        .trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X");
    if hex.len() != 32 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn parse_media(base: &str, text: &str) -> Media {
    let mut media = Media {
        segments: Vec::new(),
        init: None,
        key: None,
        unsupported: None,
        version: 3,
    };
    let mut dur = 0.0_f64;
    let mut seq = 0usize;
    let mut method = String::from("NONE");

    for raw in text.trim_start_matches('\u{feff}').lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            seq = rest.trim().parse::<usize>().unwrap_or(0);
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-VERSION:") {
            media.version = rest.trim().parse::<u32>().unwrap_or(3);
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            dur = rest
                .split(',')
                .next()
                .unwrap_or("")
                .trim()
                .parse::<f64>()
                .unwrap_or(0.0);
            continue;
        }
        if line.starts_with("#EXT-X-KEY:") {
            let attrs = attributes(line);
            let m = attrs
                .get("METHOD")
                .cloned()
                .unwrap_or_else(|| "NONE".into());
            if m.eq_ignore_ascii_case("NONE") {
                method = m;
                media.key = None;
            } else if m.eq_ignore_ascii_case("AES-128") {
                method = m;
                if let Some(uri) = attrs.get("URI") {
                    media.key = Some(Key {
                        uri: resolve(base, uri),
                        iv: attrs.get("IV").and_then(|v| parse_iv(v)),
                    });
                }
            } else {
                /* SAMPLE-AES / SAMPLE-AES-CTR 是对样本加密，不能整片 CBC 解，明确拒绝而不是产出坏文件 */
                media.unsupported = Some(format!("该片源使用 {m} 加密，暂不支持离线缓存"));
                method = m;
            }
            continue;
        }
        if line.starts_with("#EXT-X-MAP:") {
            let attrs = attributes(line);
            if let Some(uri) = attrs.get("URI") {
                media.init = Some(resolve(base, uri));
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if method != "NONE" && media.key.is_none() && media.unsupported.is_none() {
            media.unsupported = Some("播放列表缺少解密密钥".into());
        }
        let seq_no = seq + media.segments.len();
        media.segments.push(Seg {
            uri: resolve(base, line),
            dur: if dur > 0.0 { dur } else { 1.0 },
            seq: seq_no,
        });
        dur = 0.0;
    }
    media
}

/// 主列表里挑码率最高的一路，返回它的 URI（相对或绝对）。
fn pick_variant(text: &str) -> Option<String> {
    let mut best: Option<(u64, String)> = None;
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if !line.starts_with("#EXT-X-STREAM-INF:") {
            continue;
        }
        let attrs = attributes(line);
        let bw = attrs
            .get("BANDWIDTH")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        let uri = lines
            .by_ref()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'));
        if let Some(uri) = uri {
            if best.as_ref().is_none_or(|(b, _)| bw >= *b) {
                best = Some((bw, uri.to_string()));
            }
        }
    }
    best.map(|(_, uri)| uri)
}

async fn fetch_text(url: &str) -> Result<String, String> {
    let (_, bytes) = fetch_bytes(url).await?;
    String::from_utf8(bytes).map_err(|_| "播放列表不是 UTF-8 文本".to_string())
}

async fn plan(url: &str) -> Result<Media, String> {
    let text = fetch_text(url).await?;
    if !text.trim_start_matches('\u{feff}').starts_with("#EXTM3U") {
        return Err("响应不是 HLS 播放列表".into());
    }
    if text.contains("#EXT-X-STREAM-INF:") {
        let variant = pick_variant(&text).ok_or_else(|| "主列表里没有可选码率".to_string())?;
        let variant_url = resolve(url, &variant);
        let inner = fetch_text(&variant_url).await?;
        if inner.contains("#EXT-X-STREAM-INF:") {
            return Err("多层嵌套的主列表，暂不支持".into());
        }
        return Ok(parse_media(&variant_url, &inner));
    }
    Ok(parse_media(url, &text))
}

/* ───────────────────────── AES-128-CBC ───────────────────────── */

fn aes128_cbc_decrypt(key: &[u8], iv: &[u8; 16], data: &[u8]) -> Result<Vec<u8>, String> {
    if data.is_empty() || data.len() % 16 != 0 {
        return Err("分片长度不是 16 的整数倍，无法解密".into());
    }
    let cipher = Aes128::new_from_slice(key).map_err(|_| "密钥长度不是 16 字节".to_string())?;
    let mut prev = *iv;
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks(16) {
        let mut ct = [0u8; 16];
        ct.copy_from_slice(chunk);
        let mut block = ct;
        cipher.decrypt_block((&mut block).into());
        for i in 0..16 {
            out.push(block[i] ^ prev[i]);
        }
        prev = ct;
    }
    /* PKCS#7 去填充；不规范的空填充保持原样，免得把有效数据截断 */
    if let Some(&pad) = out.last() {
        let p = pad as usize;
        if p > 0
            && p <= 16
            && out.len() >= p
            && out[out.len() - p..].iter().all(|b| *b as usize == p)
        {
            out.truncate(out.len() - p);
        }
    }
    Ok(out)
}

/* ───────────────────────── 查询 / 删除 ───────────────────────── */

fn scan() -> Vec<Entry> {
    let mut out = Vec::new();
    let Some(root) = root() else {
        return out;
    };
    let Ok(vids) = std::fs::read_dir(&root) else {
        return out;
    };
    for v in vids.flatten() {
        let Ok(vid) = v.file_name().to_string_lossy().parse::<i64>() else {
            continue;
        };
        let Ok(eps) = std::fs::read_dir(v.path()) else {
            continue;
        };
        for e in eps.flatten() {
            if !e.path().is_dir() {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(e.path().join("meta.json")) else {
                continue;
            };
            let Ok(meta) = serde_json::from_str::<Meta>(&text) else {
                continue;
            };
            out.push(Entry {
                video_id: vid,
                ep: meta.ep,
                title: meta.title,
                cover: meta.cover,
                bytes: meta.bytes,
                segs: meta.segs,
                at: meta.at,
                status: "done".into(),
                progress: 1.0,
                error: String::new(),
            });
        }
    }
    out.sort_by(|a, b| b.at.cmp(&a.at).then(b.ep.cmp(&a.ep)));
    out
}

/// 全部下载项：磁盘上已完成的 + 内存里进行中/失败的（同 key 以磁盘为准）。
#[tauri::command]
pub fn download_list() -> Vec<Entry> {
    let mut items = scan();
    if let Ok(tasks) = TASKS.lock() {
        for t in tasks.iter() {
            if t.status == "done" {
                continue;
            }
            if items
                .iter()
                .any(|i| i.video_id == t.video_id && i.ep == t.ep)
            {
                continue;
            }
            items.push(Entry {
                video_id: t.video_id,
                ep: t.ep,
                title: t.title.clone(),
                cover: t.cover.clone(),
                bytes: t.bytes,
                segs: t.total_segs,
                at: t.at,
                status: t.status.clone(),
                progress: if t.total_segs > 0 {
                    t.done_segs as f64 / t.total_segs as f64
                } else {
                    0.0
                },
                error: t.error.clone(),
            });
        }
    }
    items
}

#[tauri::command]
pub fn download_cancel(key: String) {
    if let Ok(m) = CANCELS.lock() {
        if let Some(flag) = m.get(&key) {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

#[tauri::command]
pub fn download_delete(video_id: i64, ep: u32) -> Result<(), String> {
    let key = format!("{video_id}:{ep}");
    if let Ok(m) = CANCELS.lock() {
        if let Some(flag) = m.get(&key) {
            flag.store(true, Ordering::Relaxed);
        }
    }
    if let Some(dir) = ep_dir(video_id, ep) {
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|e| format!("删除失败：{e}"))?;
        }
    }
    if let Ok(mut tasks) = TASKS.lock() {
        tasks.retain(|t| t.key != key);
    }
    Ok(())
}

/// 已下载就用本地播放列表，否则返回 `None` 让前端走在线播放。
#[tauri::command]
pub fn download_local_url(video_id: i64, ep: u32) -> Option<String> {
    let dir = ep_dir(video_id, ep)?;
    if !dir.join("index.m3u8").exists() {
        return None;
    }
    let rel = format!("{video_id}/ep{ep}/index.m3u8");
    Some(format!("{LOCAL_ORIGIN}/dl?u={}", enc(&rel)))
}

/* ─────────────────── 导出为单个视频文件 ─────────────────── */

/// `via = "ffmpeg"` 表示做了容器重封装（标准 MP4）；`via = "concat"` 表示只是
/// 把已解密分片顺序拼接（fMP4 源仍是 MP4，TS 源是 `.ts`）。
#[derive(Serialize)]
pub struct ExportInfo {
    pub path: String,
    pub name: String,
    pub bytes: u64,
    pub ext: String,
    pub via: String,
}

/// 标题里可能有 `/ : * ?` 之类不能当 Windows 文件名的字符。
fn safe_filename(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || ch.is_control() {
            out.push('_');
        } else {
            out.push(ch);
        }
        if out.chars().count() >= 60 {
            break;
        }
    }
    let t = out.trim().trim_end_matches('.').to_string();
    if t.is_empty() {
        "视频".into()
    } else {
        t
    }
}

/// 从本地播放列表里取分片顺序。只认文件名，不接受路径，避免被人改写成任意文件。
fn local_segments(dir: &Path) -> Result<(Vec<PathBuf>, bool, Option<PathBuf>), String> {
    let text = std::fs::read_to_string(dir.join("index.m3u8"))
        .map_err(|e| format!("读取本地播放列表失败：{e}"))?;
    let mut segs = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let name = Path::new(line)
            .file_name()
            .and_then(|x| x.to_str())
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            continue;
        }
        let p = dir.join(&name);
        if p.is_file() {
            segs.push(p);
        }
    }
    if segs.is_empty() {
        return Err("本地没有可合并的分片".into());
    }
    let fmp4 = text.contains("#EXT-X-MAP:");
    let init = if fmp4 {
        let p = dir.join("init.mp4");
        if p.is_file() {
            Some(p)
        } else {
            None
        }
    } else {
        None
    };
    Ok((segs, fmp4, init))
}

/// 无损拼接：不解码、不重编码，纯粹按播放顺序把字节接起来。
fn concat_segments(out: &Path, segs: &[PathBuf], init: Option<&PathBuf>) -> Result<u64, String> {
    use std::io::copy;
    let mut dst = std::fs::File::create(out).map_err(|e| format!("创建输出文件失败：{e}"))?;
    let mut total = 0u64;
    let mut parts: Vec<&PathBuf> = Vec::with_capacity(segs.len() + 1);
    if let Some(p) = init {
        parts.push(p);
    }
    for s in segs {
        parts.push(s);
    }
    for p in parts {
        let mut src = std::fs::File::open(p).map_err(|e| format!("读取分片失败：{e}"))?;
        total += copy(&mut src, &mut dst).map_err(|e| format!("写入失败：{e}"))?;
    }
    drop(dst);
    Ok(total)
}

/// 找 ffmpeg：优先安装包内置（Tauri 把 bundle.resources 放到 exe 同级或其子目录），
/// 其次系统 PATH。刻意不依赖 Tauri 的 resource resolver，路径布局变了也能找到。
fn ffmpeg_exe() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let direct = dir.join(name);
            if direct.is_file() {
                return Some(direct);
            }
            if let Ok(rd) = std::fs::read_dir(dir) {
                for entry in rd.flatten() {
                    if entry.path().is_dir() {
                        let p = entry.path().join(name);
                        if p.is_file() {
                            return Some(p);
                        }
                    }
                }
            }
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let p = dir.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// `-c copy` 只换容器不重新编码，几十秒的一集通常一两秒就完事。
fn run_ffmpeg(ffmpeg: &Path, playlist: &Path, out: &Path) -> Result<(), String> {
    let build = |with_bsf: bool| {
        let mut c = std::process::Command::new(ffmpeg);
        c.args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-protocol_whitelist",
            "file,crypto,data",
            "-allowed_extensions",
            "ALL",
            "-i",
        ]);
        c.arg(playlist);
        c.args([
            "-map",
            "0:v:0?",
            "-map",
            "0:a:0?",
            "-c",
            "copy",
            "-movflags",
            "+faststart",
        ]);
        // 老版本把 ADTS(AAC in TS) 塞进 MP4 需要这个 bitstream filter，
        // 新版已自动处理；先试带，失败再试不带。
        if with_bsf {
            c.args(["-bsf:a", "aac_adtstoasc"]);
        }
        c.arg(out);
        c.stdout(std::process::Stdio::null());
        c.stderr(std::process::Stdio::piped());
        c
    };
    let mut last = String::new();
    for with_bsf in [true, false] {
        match build(with_bsf).output() {
            Ok(o)
                if o.status.success()
                    && std::fs::metadata(out).map(|m| m.len() > 0).unwrap_or(false) =>
            {
                return Ok(());
            }
            Ok(o) => {
                last = String::from_utf8_lossy(&o.stderr)
                    .chars()
                    .take(300)
                    .collect();
                let _ = std::fs::remove_file(out);
            }
            Err(e) => return Err(format!("启动 ffmpeg 失败：{e}")),
        }
    }
    Err(format!("ffmpeg 重封装失败：{last}"))
}

fn do_export(video_id: i64, ep: u32) -> Result<ExportInfo, String> {
    let dir = ep_dir(video_id, ep).ok_or_else(|| "下载目录尚未就绪".to_string())?;
    let playlist = dir.join("index.m3u8");
    if !playlist.is_file() {
        return Err("这一集还没下载完成".into());
    }
    let (segs, fmp4, init) = local_segments(&dir)?;

    let title = std::fs::read_to_string(dir.join("meta.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Meta>(&t).ok())
        .map(|m| m.title)
        .unwrap_or_default();
    let stem = format!("{}_第{ep}集", safe_filename(&title));

    let exports = root()
        .ok_or_else(|| "下载目录尚未就绪".to_string())?
        .join("exports");
    std::fs::create_dir_all(&exports).map_err(|e| format!("创建导出目录失败：{e}"))?;

    if let Some(ffmpeg) = ffmpeg_exe() {
        let out = exports.join(format!("{stem}.mp4"));
        match run_ffmpeg(&ffmpeg, &playlist, &out) {
            Ok(()) => {
                let bytes = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
                return Ok(ExportInfo {
                    path: out.to_string_lossy().into_owned(),
                    name: format!("{stem}.mp4"),
                    bytes,
                    ext: "mp4".into(),
                    via: "ffmpeg".into(),
                });
            }
            Err(e) => {
                eprintln!("[export] {e}，改用无损拼接");
                let _ = std::fs::remove_file(&out);
            }
        }
    }

    // 没有 ffmpeg：fMP4 的 init.mp4 + moof/mdat 顺序拼接本身就是合法 MP4；
    // TS 源按顺序串联也是合法的 MPEG-TS，只是不能叫 .mp4。
    let ext = if fmp4 { "mp4" } else { "ts" };
    let out = exports.join(format!("{stem}.{ext}"));
    let bytes = concat_segments(&out, &segs, init.as_ref())?;
    Ok(ExportInfo {
        path: out.to_string_lossy().into_owned(),
        name: format!("{stem}.{ext}"),
        bytes,
        ext: ext.into(),
        via: "concat".into(),
    })
}

#[tauri::command]
pub async fn download_export(video_id: i64, ep: u32) -> Result<ExportInfo, String> {
    tauri::async_runtime::spawn_blocking(move || do_export(video_id, ep))
        .await
        .map_err(|e| format!("导出任务异常：{e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_reads_local_playlist_in_order_and_concats() {
        let dir = std::env::temp_dir().join("hghub_export_concat_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("seg-00000.ts"), b"aaaa").unwrap();
        std::fs::write(dir.join("seg-00001.ts"), b"bbbb").unwrap();
        std::fs::write(
            dir.join("index.m3u8"),
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n\
             #EXTINF:4.000,\nseg-00000.ts\n#EXTINF:4.000,\nseg-00001.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();

        let (segs, fmp4, init) = local_segments(&dir).unwrap();
        assert_eq!(segs.len(), 2);
        assert!(!fmp4, "TS 源不该被当成 fMP4");
        assert!(init.is_none());
        assert!(segs[0].ends_with("seg-00000.ts"), "必须按播放顺序");

        let out = dir.join("joined.ts");
        let n = concat_segments(&out, &segs, init.as_ref()).unwrap();
        assert_eq!(n, 8);
        assert_eq!(std::fs::read(&out).unwrap(), b"aaaabbbb".to_vec());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_recognizes_fmp4_and_sanitizes_filename() {
        let dir = std::env::temp_dir().join("hghub_export_fmp4_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("init.mp4"), b"INIT").unwrap();
        std::fs::write(dir.join("seg-00000.m4s"), b"MOOF").unwrap();
        std::fs::write(
            dir.join("index.m3u8"),
            "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-MAP:URI=\"init.mp4\"\n\
             #EXTINF:4.000,\nseg-00000.m4s\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let (segs, fmp4, init) = local_segments(&dir).unwrap();
        assert_eq!(segs.len(), 1);
        assert!(fmp4);
        assert!(init.is_some());
        let out = dir.join("joined.mp4");
        assert_eq!(concat_segments(&out, &segs, init.as_ref()).unwrap(), 8);
        assert_eq!(std::fs::read(&out).unwrap(), b"INITMOOF".to_vec());
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(safe_filename("a/b:c?d"), "a_b_c_d");
        assert_eq!(safe_filename(""), "视频");
    }

    #[test]
    fn parses_key_map_and_segments() {
        let text = "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-MEDIA-SEQUENCE:5\n\
                    #EXT-X-KEY:METHOD=AES-128,URI=\"k.bin?auth_key=1\",IV=0x0123456789abcdef0123456789abcdef\n\
                    #EXT-X-MAP:URI=\"init.mp4\"\n\
                    #EXTINF:4.000,\nseg-1.m4s\n#EXTINF:4.000,\nseg-2.m4s\n#EXT-X-ENDLIST\n";
        let media = parse_media("https://cdn.example/a/b/list.m3u8", text);
        assert_eq!(media.segments.len(), 2);
        assert_eq!(media.segments[0].uri, "https://cdn.example/a/b/seg-1.m4s");
        assert_eq!(media.segments[0].seq, 5);
        assert_eq!(media.segments[1].seq, 6);
        assert_eq!(
            media.init.as_deref(),
            Some("https://cdn.example/a/b/init.mp4")
        );
        let key = media.key.as_ref().expect("key");
        assert!(key.uri.ends_with("k.bin?auth_key=1"));
        assert_eq!(key.iv.expect("iv")[0], 0x01);
        assert!(media.unsupported.is_none());
    }

    #[test]
    fn ensure_writable_rejects_a_file_path() {
        let dir = std::env::temp_dir().join("hghub-writable-probe-test");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ensure_writable(&dir), "空目录应可写");
        // 探针文件不该留下
        assert!(!dir.join(".hghub-write-test").exists());

        // 指向一个已存在的文件时，create_dir_all 会失败
        let file = dir.join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        assert!(!ensure_writable(&file));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sample_aes_is_rejected_instead_of_written_broken() {
        let text = "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\"\n#EXTINF:4,\na.ts\n";
        let media = parse_media("https://cdn.example/l.m3u8", text);
        assert!(media.unsupported.is_some());
    }

    #[test]
    fn attributes_keep_quoted_commas() {
        let got = attributes("#EXT-X-KEY:METHOD=AES-128,URI=\"a,b.bin\",IV=0x00");
        assert_eq!(got.get("URI").map(String::as_str), Some("a,b.bin"));
        assert_eq!(got.get("METHOD").map(String::as_str), Some("AES-128"));
    }

    #[test]
    fn decrypt_roundtrip() {
        use aes::cipher::BlockEncrypt;
        let key = b"0123456789abcdef";
        let iv = [0u8; 16];
        let plain = b"\x47\x40\x00\x10hello-segment-payload".to_vec();
        let mut buf = plain.clone();
        let pad = 16 - plain.len() % 16;
        buf.extend(std::iter::repeat_n(pad as u8, pad));

        let cipher = Aes128::new_from_slice(key).unwrap();
        let mut prev = iv;
        let mut encrypted = Vec::with_capacity(buf.len());
        for chunk in buf.chunks(16) {
            let mut block = [0u8; 16];
            block.copy_from_slice(chunk);
            for i in 0..16 {
                block[i] ^= prev[i];
            }
            let mut out_block = block;
            cipher.encrypt_block((&mut out_block).into());
            encrypted.extend_from_slice(&out_block);
            prev = out_block;
        }
        assert_eq!(aes128_cbc_decrypt(key, &iv, &encrypted).unwrap(), plain);
    }

    #[test]
    fn variants_pick_highest_bandwidth() {
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nlo.m3u8\n\
                    #EXT-X-STREAM-INF:BANDWIDTH=2400000\nhi.m3u8\n";
        let picked = pick_variant(text).expect("variant");
        assert_eq!(picked, "hi.m3u8");
    }
}
