//! 视频下载：HLS 清单解析 + AES-128 分片解密 + 合并落盘。
//!
//! 播放链路是 HLS（可能带 EXT-X-KEY AES-128 加密、EXT-X-MAP 初始化段）。
//! 下载时在 Rust 层复用 net::fetch_bytes（同播放代理的请求头/线路），
//! 逐段拉取、解密后顺序写入文件：fMP4 分片合并为 .mp4，TS 分片合并为 .ts
//! （两者均为标准容器，安卓/桌面播放器可直接播）。非 HLS 直链（mp4 等）整文件下载。
//! 进度经 `download-progress` 事件推给前端。

use crate::net::fetch_bytes;
use aes::cipher::{BlockDecrypt, KeyInit};
use aes::Aes128;
use serde::Serialize;
use std::io::Write;
use std::path::PathBuf;
use tauri::{AppHandle, Emitter, Manager};

#[derive(Serialize, Clone)]
struct Progress {
    done: usize,
    total: usize,
    bytes: u64,
}

#[derive(Serialize)]
pub struct DownloadResult {
    pub path: String,
    pub bytes: u64,
}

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

#[tauri::command]
pub async fn download_video(app: AppHandle, url: String, title: String) -> Result<DownloadResult, String> {
    let dir = save_dir(&app);
    let base_name = sanitize(&title);
    let is_hls = url.split('?').next().unwrap_or("").to_ascii_lowercase().ends_with(".m3u8");

    if !is_hls {
        // 直链（mp4 等）：整文件下载
        let (_, bytes) = fetch_bytes(&url).await?;
        let ext = url
            .split('?')
            .next()
            .and_then(|p| p.rsplit('.').next())
            .filter(|e| e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or("mp4")
            .to_ascii_lowercase();
        let path = unique_path(&dir, &base_name, &ext);
        std::fs::write(&path, &bytes).map_err(|e| format!("写入失败：{e}"))?;
        let _ = app.emit("download-progress", Progress { done: 1, total: 1, bytes: bytes.len() as u64 });
        return Ok(DownloadResult { path: path.to_string_lossy().to_string(), bytes: bytes.len() as u64 });
    }

    let pl = load_media_playlist(&url).await?;
    let ext = if pl.is_fmp4 { "mp4" } else { "ts" };
    let path = unique_path(&dir, &base_name, ext);
    let part_path = path.with_extension(format!("{ext}.part"));
    let mut file = std::fs::File::create(&part_path).map_err(|e| format!("创建文件失败：{e}"))?;
    let total = pl.segments.len() + usize::from(pl.init.is_some());
    let mut done = 0usize;
    let mut written: u64 = 0;
    let mut key_cache: std::collections::HashMap<String, Vec<u8>> = std::collections::HashMap::new();

    let result: Result<(), String> = async {
        if let Some(init_url) = &pl.init {
            let (_, bytes) = fetch_bytes(init_url).await?;
            file.write_all(&bytes).map_err(|e| e.to_string())?;
            written += bytes.len() as u64;
            done += 1;
            let _ = app.emit("download-progress", Progress { done, total, bytes: written });
        }
        // 预取全部解密 Key（通常只有一把），并发拉分片时不再串行等 Key。
        for seg in &pl.segments {
            if let Some((key_url, _)) = &seg.key {
                if !key_cache.contains_key(key_url) {
                    let (_, k) = fetch_bytes(key_url).await?;
                    if k.len() != 16 {
                        return Err("解密 Key 长度异常".into());
                    }
                    key_cache.insert(key_url.clone(), k);
                }
            }
        }
        // 多分片并发拉取（16 路），按序写入：单连接速度被 CDN 限速时并发能叠满带宽。
        // 每批 spawn 后按序 await + 落盘，内存占用以一批分片为限；解密 IV 仍按各段 seq。
        const CONCURRENCY: usize = 16;
        for chunk in pl.segments.chunks(CONCURRENCY) {
            let mut handles = Vec::with_capacity(chunk.len());
            for seg in chunk {
                let url = seg.url.clone();
                let key = seg
                    .key
                    .as_ref()
                    .map(|(key_url, iv)| (key_cache.get(key_url).cloned().unwrap_or_default(), *iv, seg.seq));
                handles.push(tokio::spawn(async move {
                    let (_, raw) = fetch_bytes(&url).await?;
                    match key {
                        Some((key, iv, seq)) => {
                            let iv = iv.unwrap_or_else(|| {
                                let mut v = [0u8; 16];
                                v[8..].copy_from_slice(&seq.to_be_bytes());
                                v
                            });
                            aes_cbc_decrypt_key(&raw, &key, &iv).ok_or_else(|| "分片解密失败".to_string())
                        }
                        None => Ok(raw),
                    }
                }));
            }
            for handle in handles {
                let data = handle.await.map_err(|e| format!("下载任务异常：{e}"))??;
                file.write_all(&data).map_err(|e| e.to_string())?;
                written += data.len() as u64;
                done += 1;
                let _ = app.emit("download-progress", Progress { done, total, bytes: written });
            }
        }
        file.flush().map_err(|e| e.to_string())?;
        Ok(())
    }
    .await;

    drop(file);
    match result {
        Ok(()) => {
            std::fs::rename(&part_path, &path).map_err(|e| format!("改名失败：{e}"))?;
            Ok(DownloadResult { path: path.to_string_lossy().to_string(), bytes: written })
        }
        Err(e) => {
            let _ = std::fs::remove_file(&part_path);
            Err(e)
        }
    }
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
