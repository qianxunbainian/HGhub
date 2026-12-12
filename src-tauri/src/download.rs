//! 视频下载：HLS 清单解析 + AES-128 分片解密 + 合并落盘。
//!
//! 播放链路是 HLS（可能带 EXT-X-KEY AES-128 加密、EXT-X-MAP 初始化段）。
//! 下载时在 Rust 层复用 net::fetch_bytes（同播放代理的请求头/线路），
//! 逐段拉取、解密后顺序写入文件：fMP4 分片合并为 .mp4，TS 分片合并为 .ts
//! （两者均为标准容器，安卓/桌面播放器可直接播）。非 HLS 直链（mp4 等）整文件下载。
//! 任务队列/断点续传见文件下半部下载中心。

use crate::net::fetch_bytes;
use aes::cipher::{BlockDecrypt, KeyInit};
use aes::Aes128;
use serde::Serialize;
use std::io::Write;
use std::path::PathBuf;
use tauri::{AppHandle, Emitter, Manager};

fn absolutize(base: &str, target: &str) -> String {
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

/// 取属性列表里某个键的值（支持引号值）。
fn attr(line: &str, key: &str) -> Option<String> {
    let rest = line.split_once(':')?.1;
    let mut quoted = false;
    let mut start = 0;
    let mut parts = Vec::new();
    for (i, ch) in rest.char_indices() {
        if ch == '"' {
            quoted = !quoted;
        }
        if ch == ',' && !quoted {
            parts.push(&rest[start..i]);
            start = i + 1;
        }
    }
    parts.push(&rest[start..]);
    for p in parts {
        if let Some((k, v)) = p.split_once('=') {
            if k.trim().eq_ignore_ascii_case(key) {
                return Some(v.trim().trim_matches('"').to_string());
            }
        }
    }
    None
}

fn parse_iv(s: &str) -> Option<[u8; 16]> {
    let hex = s.trim().trim_start_matches("0x").trim_start_matches("0X");
    if hex.len() != 32 {
        return None;
    }
    let mut iv = [0u8; 16];
    for i in 0..16 {
        iv[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(iv)
}

fn aes_cbc_decrypt_key(data: &[u8], key: &[u8], iv: &[u8; 16]) -> Option<Vec<u8>> {
    if data.is_empty() || data.len() % 16 != 0 || key.len() != 16 {
        return None;
    }
    let cipher = Aes128::new_from_slice(key).ok()?;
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
    // 去 PKCS7 填充
    let pad = *out.last().unwrap_or(&0) as usize;
    if pad > 0 && pad <= 16 && out.len() >= pad && out[out.len() - pad..].iter().all(|b| *b as usize == pad) {
        out.truncate(out.len() - pad);
    }
    Some(out)
}

struct Segment {
    url: String,
    key: Option<(String, Option<[u8; 16]>)>, // key url + 显式 IV
    seq: u64,
}

struct Playlist {
    init: Option<String>,
    segments: Vec<Segment>,
    is_fmp4: bool,
}

/// 解析媒体清单；若是主清单（多码率），选最高码率子清单递归。
async fn load_media_playlist(url: &str) -> Result<Playlist, String> {
    let (_, bytes) = fetch_bytes(url).await?;
    let text = String::from_utf8_lossy(&bytes).trim_start_matches('\u{feff}').to_string();
    if !text.starts_with("#EXTM3U") {
        return Err("响应不是 HLS 播放列表".into());
    }
    // 主清单：#EXT-X-STREAM-INF 后跟子清单地址
    let mut best: Option<(u64, String)> = None;
    let lines: Vec<&str> = text.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        if line.starts_with("#EXT-X-STREAM-INF") {
            let bw: u64 = attr(line, "BANDWIDTH").and_then(|v| v.parse().ok()).unwrap_or(0);
            if let Some(next) = lines[i + 1..].iter().find(|l| !l.trim().is_empty() && !l.starts_with('#')) {
                let u = absolutize(url, next.trim());
                if best.as_ref().is_none_or(|(b, _)| bw >= *b) {
                    best = Some((bw, u));
                }
            }
        }
    }
    if let Some((_, sub)) = best {
        return Box::pin(load_media_playlist(&sub)).await;
    }

    let mut init = None;
    let mut segments = Vec::new();
    let mut cur_key: Option<(String, Option<[u8; 16]>)> = None;
    let mut seq: u64 = 0;
    let mut is_fmp4 = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with("#EXT-X-MEDIA-SEQUENCE") {
            seq = line.split(':').nth(1).and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        } else if line.starts_with("#EXT-X-MAP") {
            if let Some(uri) = attr(line, "URI") {
                init = Some(absolutize(url, &uri));
                is_fmp4 = true;
            }
        } else if line.starts_with("#EXT-X-KEY") {
            let method = attr(line, "METHOD").unwrap_or_default();
            if method.eq_ignore_ascii_case("NONE") {
                cur_key = None;
            } else if method.eq_ignore_ascii_case("AES-128") {
                let uri = attr(line, "URI").ok_or("加密清单缺 KEY URI")?;
                let iv = attr(line, "IV").and_then(|v| parse_iv(&v));
                cur_key = Some((absolutize(url, &uri), iv));
            } else {
                return Err(format!("不支持的加密方式 {method}"));
            }
        } else if !line.is_empty() && !line.starts_with('#') {
            let u = absolutize(url, line);
            let p = u.split('?').next().unwrap_or("").to_ascii_lowercase();
            if p.ends_with(".m4s") || p.ends_with(".mp4") {
                is_fmp4 = true;
            }
            segments.push(Segment { url: u, key: cur_key.clone(), seq });
            seq += 1;
        }
    }
    if segments.is_empty() {
        return Err("播放列表里没有分片".into());
    }
    Ok(Playlist { init, segments, is_fmp4 })
}

fn sanitize(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if "/\\:*?\"<>|\n\r\t".contains(c) { '_' } else { c })
        .collect();
    let s = s.trim().trim_matches('.').to_string();
    if s.is_empty() { "video".to_string() } else { s.chars().take(80).collect() }
}

/// 保存目录：安卓优先公共 Download/HGhub（文件管理器可见），写不进去回退应用目录；
/// 桌面用系统下载目录。最终以实际落盘路径为准返回前端。
fn save_dir(app: &AppHandle) -> PathBuf {
    #[cfg(target_os = "android")]
    {
        let pub_dir = PathBuf::from("/storage/emulated/0/Download/HGhub");
        if std::fs::create_dir_all(&pub_dir).is_ok() {
            // 探活可写性（分区存储下可能建目录成功但写文件失败）
            let probe = pub_dir.join(".write_probe");
            if std::fs::write(&probe, b"ok").is_ok() {
                let _ = std::fs::remove_file(&probe);
                return pub_dir;
            }
        }
    }
    if let Ok(d) = app.path().download_dir() {
        let dir = d.join("HGhub");
        if std::fs::create_dir_all(&dir).is_ok() {
            return dir;
        }
    }
    let dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("downloads");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

// ── 下载中心：任务队列 + 分片级断点续传 + 持久化 ──────────────────
//
// 每个任务的分片解密后逐个落盘到 app_data/download-parts/<id>/seg_XXXXX，
// 任务状态（已完成分片列表等）持久化到 app_data/downloads.json。
// 暂停 = 停拉新分片（已落盘分片保留）；继续 = 只拉剩余分片；
// App 重启后未完成任务显示为已暂停，可继续。全部完成后按序合并到保存目录。
// 同时下载上限 2 个任务，其余排队。

use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use tauri_plugin_opener::OpenerExt;

const MAX_TASKS: usize = 2;
const SEG_CONCURRENCY: usize = 16;

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Queued,
    Downloading,
    Paused,
    Completed,
    Failed,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct DownloadTask {
    pub id: String,
    pub title: String,
    pub url: String,
    pub status: TaskStatus,
    pub total_segments: usize,
    pub done_segments: Vec<usize>,
    pub bytes_done: u64,
    pub path: String,
    pub error: String,
    pub created_at: u64,
    #[serde(default)]
    pub speed: u64, // bytes/s，运行时计算，不保证持久化准确
}

struct Inner {
    app: Option<AppHandle>,
    data_dir: PathBuf,
    tasks: Vec<DownloadTask>,
    running: HashSet<String>,
    pause_flags: HashSet<String>,
    cancel_flags: HashSet<String>,
    speed_track: HashMap<String, (u64, std::time::Instant)>,
    seq: u64,
}

fn inner() -> &'static Mutex<Inner> {
    static INNER: OnceLock<Mutex<Inner>> = OnceLock::new();
    INNER.get_or_init(|| {
        Mutex::new(Inner {
            app: None,
            data_dir: PathBuf::from("."),
            tasks: Vec::new(),
            running: HashSet::new(),
            pause_flags: HashSet::new(),
            cancel_flags: HashSet::new(),
            speed_track: HashMap::new(),
            seq: 0,
        })
    })
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn persist(g: &Inner) {
    let file = g.data_dir.join("downloads.json");
    if let Ok(text) = serde_json::to_string(&g.tasks) {
        let tmp = g.data_dir.join("downloads.json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &file);
        }
    }
}

fn emit_tasks(g: &Inner) {
    if let Some(app) = &g.app {
        let _ = app.emit("download-tasks", g.tasks.clone());
    }
}

fn parts_dir(g: &Inner, id: &str) -> PathBuf {
    g.data_dir.join("download-parts").join(id)
}

/// 启动时调用：恢复任务列表，未完成的一律显示已暂停（可继续）。
pub fn init(app: &AppHandle) {
    let dir = app.path().app_data_dir().unwrap_or_else(|_| PathBuf::from("."));
    let _ = std::fs::create_dir_all(&dir);
    let mut g = inner().lock().unwrap();
    g.app = Some(app.clone());
    g.data_dir = dir.clone();
    if let Ok(text) = std::fs::read_to_string(dir.join("downloads.json")) {
        if let Ok(mut tasks) = serde_json::from_str::<Vec<DownloadTask>>(&text) {
            for t in &mut tasks {
                if matches!(t.status, TaskStatus::Downloading | TaskStatus::Queued) {
                    t.status = TaskStatus::Paused;
                }
                t.speed = 0;
                // 已完成但文件被外部删掉的，标记失败可重下
                if t.status == TaskStatus::Completed && !PathBuf::from(&t.path).exists() {
                    t.status = TaskStatus::Failed;
                    t.error = "文件已被删除".into();
                }
            }
            g.tasks = tasks;
        }
    }
    persist(&g);
}

fn schedule() {
    loop {
        let (app, next_id) = {
            let mut g = inner().lock().unwrap();
            if g.running.len() >= MAX_TASKS {
                return;
            }
            let Some(task) = g.tasks.iter().find(|t| t.status == TaskStatus::Queued) else {
                return;
            };
            let id = task.id.clone();
            g.running.insert(id.clone());
            g.pause_flags.remove(&id);
            if let Some(t) = g.tasks.iter_mut().find(|t| t.id == id) {
                t.status = TaskStatus::Downloading;
                t.error.clear();
            }
            persist(&g);
            emit_tasks(&g);
            (g.app.clone(), id)
        };
        let Some(app) = app else { return };
        tauri::async_runtime::spawn(async move {
            run_task(&app, &next_id).await;
            {
                let mut g = inner().lock().unwrap();
                g.running.remove(&next_id);
                g.speed_track.remove(&next_id);
                if let Some(t) = g.tasks.iter_mut().find(|t| t.id == next_id) {
                    t.speed = 0;
                }
                persist(&g);
                emit_tasks(&g);
            }
            schedule();
        });
    }
}

fn update_task<F: FnOnce(&mut DownloadTask)>(id: &str, f: F) {
    let mut g = inner().lock().unwrap();
    if let Some(t) = g.tasks.iter_mut().find(|t| t.id == id) {
        f(t);
        // 速度：按 bytes_done 增量估算
        let (bytes, status) = (t.bytes_done, t.status.clone());
        if status == TaskStatus::Downloading {
            let now = std::time::Instant::now();
            if let Some((prev_bytes, prev_at)) = g.speed_track.get(id).copied() {
                let dt = now.duration_since(prev_at).as_secs_f64();
                if dt >= 0.5 {
                    let speed = ((bytes.saturating_sub(prev_bytes)) as f64 / dt) as u64;
                    if let Some(t) = g.tasks.iter_mut().find(|t| t.id == id) {
                        t.speed = speed;
                    }
                    g.speed_track.insert(id.to_string(), (bytes, now));
                }
            } else {
                g.speed_track.insert(id.to_string(), (bytes, now));
            }
        }
        persist(&g);
        emit_tasks(&g);
    }
}

fn flag_set(id: &str, pause: bool) -> bool {
    let g = inner().lock().unwrap();
    if pause {
        g.pause_flags.contains(id)
    } else {
        g.cancel_flags.contains(id)
    }
}

async fn run_task(app: &AppHandle, id: &str) {
    let task = {
        let g = inner().lock().unwrap();
        match g.tasks.iter().find(|t| t.id == id) {
            Some(t) => t.clone(),
            None => return,
        }
    };
    match run_task_inner(app, &task).await {
        Ok(()) => {}
        Err(e) => {
            if flag_set(id, false) {
                // 已取消删除：清分片，不回写任务
                let dir = { parts_dir(&inner().lock().unwrap(), id) };
                let _ = std::fs::remove_dir_all(dir);
                inner().lock().unwrap().cancel_flags.remove(id);
            } else if e == "__paused__" {
                update_task(id, |t| t.status = TaskStatus::Paused);
            } else {
                update_task(id, |t| {
                    t.status = TaskStatus::Failed;
                    t.error = e;
                });
            }
        }
    }
}

async fn run_task_inner(app: &AppHandle, task: &DownloadTask) -> Result<(), String> {
    let id = &task.id;
    let pdir = { parts_dir(&inner().lock().unwrap(), id) };
    std::fs::create_dir_all(&pdir).map_err(|e| format!("创建分片目录失败：{e}"))?;
    let is_hls = task.url.split('?').next().unwrap_or("").to_ascii_lowercase().ends_with(".m3u8");

    // 分片清单：HLS 解析播放列表；直链视为单个分片
    struct SegJob {
        index: usize, // 0 = init 段（若有），其余与 segments 对应偏移
        url: String,
        key: Option<(String, Option<[u8; 16]>, u64)>,
    }
    let (jobs, ext): (Vec<SegJob>, String) = if is_hls {
        let pl = load_media_playlist(&task.url).await?;
        let ext = if pl.is_fmp4 { "mp4" } else { "ts" }.to_string();
        let mut jobs = Vec::new();
        let mut idx = 0;
        if let Some(init_url) = &pl.init {
            jobs.push(SegJob { index: idx, url: init_url.clone(), key: None });
            idx += 1;
        }
        for seg in &pl.segments {
            jobs.push(SegJob {
                index: idx,
                url: seg.url.clone(),
                key: seg.key.as_ref().map(|(u, iv)| (u.clone(), *iv, seg.seq)),
            });
            idx += 1;
        }
        (jobs, ext)
    } else {
        let ext = task
            .url
            .split('?')
            .next()
            .and_then(|p| p.rsplit('.').next())
            .filter(|e| e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or("mp4")
            .to_ascii_lowercase();
        (vec![SegJob { index: 0, url: task.url.clone(), key: None }], ext)
    };

    // 分片总数变了（源站换了清单）→ 已下分片作废重来
    let reset = task.total_segments != 0 && task.total_segments != jobs.len();
    if reset {
        let _ = std::fs::remove_dir_all(&pdir);
        std::fs::create_dir_all(&pdir).map_err(|e| e.to_string())?;
    }
    // 以磁盘上实际存在的分片文件为准校准已完成列表
    let mut done: HashSet<usize> = HashSet::new();
    let mut bytes_done: u64 = 0;
    if !reset {
        for job in &jobs {
            let f = pdir.join(format!("seg_{:05}", job.index));
            if let Ok(m) = std::fs::metadata(&f) {
                if m.len() > 0 {
                    done.insert(job.index);
                    bytes_done += m.len();
                }
            }
        }
    }
    update_task(id, |t| {
        t.total_segments = jobs.len();
        t.done_segments = done.iter().copied().collect();
        t.done_segments.sort_unstable();
        t.bytes_done = bytes_done;
    });

    // 预取解密 Key
    let mut key_cache: HashMap<String, Vec<u8>> = HashMap::new();
    for job in &jobs {
        if let Some((key_url, _, _)) = &job.key {
            if !key_cache.contains_key(key_url) {
                let (_, k) = fetch_bytes(key_url).await?;
                if k.len() != 16 {
                    return Err("解密 Key 长度异常".into());
                }
                key_cache.insert(key_url.clone(), k);
            }
        }
    }

    let pending: Vec<&SegJob> = jobs.iter().filter(|j| !done.contains(&j.index)).collect();
    for chunk in pending.chunks(SEG_CONCURRENCY) {
        if flag_set(id, false) {
            return Err("__cancelled__".into());
        }
        if flag_set(id, true) {
            return Err("__paused__".into());
        }
        let mut handles = Vec::with_capacity(chunk.len());
        for job in chunk {
            let url = job.url.clone();
            let index = job.index;
            let key = job
                .key
                .as_ref()
                .map(|(key_url, iv, seq)| (key_cache.get(key_url).cloned().unwrap_or_default(), *iv, *seq));
            let seg_path = pdir.join(format!("seg_{index:05}"));
            handles.push(tokio::spawn(async move {
                let (_, raw) = fetch_bytes(&url).await?;
                let data = match key {
                    Some((key, iv, seq)) => {
                        let iv = iv.unwrap_or_else(|| {
                            let mut v = [0u8; 16];
                            v[8..].copy_from_slice(&seq.to_be_bytes());
                            v
                        });
                        aes_cbc_decrypt_key(&raw, &key, &iv).ok_or_else(|| "分片解密失败".to_string())?
                    }
                    None => raw,
                };
                let tmp = seg_path.with_extension("tmp");
                std::fs::write(&tmp, &data).map_err(|e| format!("写入分片失败：{e}"))?;
                std::fs::rename(&tmp, &seg_path).map_err(|e| e.to_string())?;
                Ok::<(usize, u64), String>((index, data.len() as u64))
            }));
        }
        let mut handles = handles.into_iter().peekable();
        while let Some(handle) = handles.next() {
            if flag_set(id, true) || flag_set(id, false) {
                // 暂停/取消：中止本批在途分片，已落盘的保留续传
                handle.abort();
                for h in handles { h.abort(); }
                return Err(if flag_set(id, false) { "__cancelled__" } else { "__paused__" }.into());
            }
            let (index, len) = handle.await.map_err(|e| format!("下载任务异常：{e}"))??;
            bytes_done += len;
            let bd = bytes_done;
            update_task(id, |t| {
                if !t.done_segments.contains(&index) {
                    t.done_segments.push(index);
                    t.done_segments.sort_unstable();
                }
                t.bytes_done = bd;
            });
        }
    }

    // 合并落盘
    let dir = save_dir(app);
    let path = if !task.path.is_empty() && !PathBuf::from(&task.path).exists() {
        PathBuf::from(&task.path)
    } else {
        unique_path(&dir, &sanitize(&task.title), &ext)
    };
    let part_path = path.with_extension(format!("{ext}.part"));
    {
        let mut file = std::fs::File::create(&part_path).map_err(|e| format!("创建文件失败：{e}"))?;
        for job in &jobs {
            let data = std::fs::read(pdir.join(format!("seg_{:05}", job.index)))
                .map_err(|e| format!("读取分片失败：{e}"))?;
            file.write_all(&data).map_err(|e| e.to_string())?;
        }
        file.flush().map_err(|e| e.to_string())?;
    }
    std::fs::rename(&part_path, &path).map_err(|e| format!("改名失败：{e}"))?;
    let _ = std::fs::remove_dir_all(&pdir);
    let final_path = path.to_string_lossy().to_string();
    update_task(id, |t| {
        t.status = TaskStatus::Completed;
        t.path = final_path;
        t.bytes_done = bytes_done;
        t.error.clear();
    });
    Ok(())
}

#[tauri::command]
pub fn download_enqueue(app: AppHandle, url: String, title: String) -> Result<DownloadTask, String> {
    // 确保管理器已绑定（正常启动时 init 已调用）
    {
        let g = inner().lock().unwrap();
        if g.app.is_none() {
            drop(g);
            init(&app);
        }
    }
    let task = {
        let mut g = inner().lock().unwrap();
        // 同标题同地址的未完成任务不重复入队
        if let Some(t) = g.tasks.iter().find(|t| {
            t.url == url && t.title == title && !matches!(t.status, TaskStatus::Completed | TaskStatus::Failed)
        }) {
            return Ok(t.clone());
        }
        g.seq += 1;
        let task = DownloadTask {
            id: format!("{}-{}", now_secs(), g.seq),
            title,
            url,
            status: TaskStatus::Queued,
            total_segments: 0,
            done_segments: Vec::new(),
            bytes_done: 0,
            path: String::new(),
            error: String::new(),
            created_at: now_secs(),
            speed: 0,
        };
        g.tasks.insert(0, task.clone());
        persist(&g);
        emit_tasks(&g);
        task
    };
    schedule();
    Ok(task)
}

#[tauri::command]
pub fn download_list(app: AppHandle) -> Vec<DownloadTask> {
    {
        let g = inner().lock().unwrap();
        if g.app.is_none() {
            drop(g);
            init(&app);
        }
    }
    inner().lock().unwrap().tasks.clone()
}

#[tauri::command]
pub fn download_pause(id: String) -> Result<(), String> {
    let mut g = inner().lock().unwrap();
    let status = g
        .tasks
        .iter()
        .find(|t| t.id == id)
        .map(|t| t.status.clone())
        .ok_or("任务不存在")?;
    match status {
        TaskStatus::Downloading => {
            g.pause_flags.insert(id);
        }
        TaskStatus::Queued => {
            if let Some(t) = g.tasks.iter_mut().find(|t| t.id == id) {
                t.status = TaskStatus::Paused;
            }
            persist(&g);
            emit_tasks(&g);
        }
        _ => {}
    }
    Ok(())
}

#[tauri::command]
pub fn download_resume(id: String) -> Result<(), String> {
    {
        let mut g = inner().lock().unwrap();
        g.pause_flags.remove(&id);
        let t = g.tasks.iter_mut().find(|t| t.id == id).ok_or("任务不存在")?;
        if matches!(t.status, TaskStatus::Paused | TaskStatus::Failed) {
            t.status = TaskStatus::Queued;
            t.error.clear();
        }
        persist(&g);
        emit_tasks(&g);
    }
    schedule();
    Ok(())
}

#[tauri::command]
pub fn download_delete(id: String) -> Result<(), String> {
    let (pdir, file_path) = {
        let mut g = inner().lock().unwrap();
        let pos = g.tasks.iter().position(|t| t.id == id).ok_or("任务不存在")?;
        let task = g.tasks.remove(pos);
        if g.running.contains(&id) {
            g.cancel_flags.insert(id.clone());
        }
        g.pause_flags.remove(&id);
        persist(&g);
        emit_tasks(&g);
        (parts_dir(&g, &id), task.path)
    };
    let _ = std::fs::remove_dir_all(&pdir);
    if !file_path.is_empty() {
        let _ = std::fs::remove_file(&file_path);
    }
    schedule();
    Ok(())
}

#[tauri::command]
pub fn download_open(app: AppHandle, id: String) -> Result<(), String> {
    let path = {
        let g = inner().lock().unwrap();
        g.tasks.iter().find(|t| t.id == id).map(|t| t.path.clone()).ok_or("任务不存在")?
    };
    if path.is_empty() || !PathBuf::from(&path).exists() {
        return Err("文件不存在".into());
    }
    app.opener().open_path(path.clone(), None::<&str>).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn download_reveal(app: AppHandle, id: String) -> Result<(), String> {
    let path = {
        let g = inner().lock().unwrap();
        g.tasks.iter().find(|t| t.id == id).map(|t| t.path.clone()).ok_or("任务不存在")?
    };
    if path.is_empty() || !PathBuf::from(&path).exists() {
        return Err("文件不存在".into());
    }
    app.opener().reveal_item_in_dir(&path).map_err(|e| e.to_string())
}

fn unique_path(dir: &PathBuf, base: &str, ext: &str) -> PathBuf {
    let mut p = dir.join(format!("{base}.{ext}"));
    let mut n = 1;
    while p.exists() {
        n += 1;
        p = dir.join(format!("{base} ({n}).{ext}"));
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attr_and_iv_parse() {
        let line = "#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin?a=1,b=2\",IV=0x0000000000000000000000000000000a";
        assert_eq!(attr(line, "METHOD").unwrap(), "AES-128");
        assert_eq!(attr(line, "URI").unwrap(), "key.bin?a=1,b=2");
        assert_eq!(parse_iv(&attr(line, "IV").unwrap()).unwrap()[15], 10);
    }

    #[test]
    fn sanitize_name() {
        assert_eq!(sanitize("a/b:c*d"), "a_b_c_d");
        assert_eq!(sanitize("  "), "video");
    }
}
