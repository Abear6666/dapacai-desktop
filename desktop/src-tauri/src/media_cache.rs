use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use reqwest::header::{CONTENT_TYPE, COOKIE};
use serde::{Deserialize, Serialize};
use tauri::http::{header, Method, Request, Response, StatusCode};
use tauri::{UriSchemeResponder, WebviewWindow};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, Notify};
use url::Url;

use crate::commands::{
    build_http_client, collect_allowed_origin_cookies, default_auto_save_dir, encode_segment,
    sanitize_file_name, validate_absolute_dir,
};

pub const MEDIA_PROTOCOL_SCHEME: &str = "dapacai-media";
const INDEX_VERSION: u32 = 1;
const MAX_OPEN_RANGE_CHUNK_BYTES: u64 = 4 * 1024 * 1024;
const MAX_BOUNDED_RANGE_CHUNK_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaIndexEntry {
    pub path: String,
    pub mime_type: String,
    pub size: u64,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MediaIndexFile {
    version: u32,
    entries: HashMap<String, MediaIndexEntry>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalMediaResolved {
    pub url: String,
    pub file_path: String,
    pub mime_type: String,
    pub size: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheRemoteMediaRequest {
    pub resource_id: String,
    pub url: String,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub target_dir: Option<String>,
}

pub struct MediaIndexState {
    entries: RwLock<HashMap<String, MediaIndexEntry>>,
    index_path: PathBuf,
    in_flight: Mutex<HashMap<String, Arc<Notify>>>,
}

impl MediaIndexState {
    pub fn load_or_init() -> Arc<Self> {
        let base_dir = default_auto_save_dir()
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("dapacai-videos"));
        let index_dir = base_dir.join(".index");
        let _ = std::fs::create_dir_all(&index_dir);
        let index_path = index_dir.join("resource-map.json");
        Self::load_from_path(index_path)
    }

    pub fn load_from_path(index_path: PathBuf) -> Arc<Self> {
        let entries = std::fs::read_to_string(&index_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<MediaIndexFile>(&raw).ok())
            .map(|parsed| parsed.entries)
            .unwrap_or_default();

        Arc::new(Self {
            entries: RwLock::new(entries),
            index_path,
            in_flight: Mutex::new(HashMap::new()),
        })
    }

    pub fn lookup(&self, raw_resource_id: &str) -> Option<(PathBuf, MediaIndexEntry)> {
        let resource_id = normalize_resource_id(raw_resource_id)?;
        let candidate = {
            let guard = self.entries.read().ok()?;
            guard.get(&resource_id).cloned()
        }?;

        let path = PathBuf::from(&candidate.path);
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() && meta.len() > 0 => {
                let mut resolved = candidate;
                resolved.size = meta.len();
                Some((path, resolved))
            }
            _ => {
                if let Ok(mut guard) = self.entries.write() {
                    if guard.remove(&resource_id).is_some() {
                        let snapshot = guard.clone();
                        let _ = persist_index_snapshot(&self.index_path, snapshot);
                    }
                }
                None
            }
        }
    }

    pub fn lookup_resolved(&self, raw_resource_id: &str) -> Option<LocalMediaResolved> {
        let resource_id = normalize_resource_id(raw_resource_id)?;
        let (path, entry) = self.lookup(&resource_id)?;
        Some(LocalMediaResolved {
            url: build_protocol_url(&resource_id),
            file_path: path.to_string_lossy().to_string(),
            mime_type: entry.mime_type,
            size: entry.size,
        })
    }

    pub fn register(&self, raw_resource_id: &str, path: &Path, mime_type: Option<&str>) -> Option<LocalMediaResolved> {
        let resource_id = normalize_resource_id(raw_resource_id)?;
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() || meta.len() == 0 {
            return None;
        }

        let resolved_mime = infer_media_mime(path, mime_type);
        let updated_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let entry = MediaIndexEntry {
            path: path.to_string_lossy().to_string(),
            mime_type: resolved_mime.clone(),
            size: meta.len(),
            updated_at,
        };

        if let Ok(mut guard) = self.entries.write() {
            guard.insert(resource_id.clone(), entry.clone());
            let snapshot = guard.clone();
            let _ = persist_index_snapshot(&self.index_path, snapshot);
        }

        Some(LocalMediaResolved {
            url: build_protocol_url(&resource_id),
            file_path: entry.path,
            mime_type: resolved_mime,
            size: entry.size,
        })
    }
}

pub fn normalize_resource_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed.strip_prefix("resource:").unwrap_or(trimmed).trim();
    if stripped.is_empty() || stripped.len() > 200 {
        return None;
    }
    Some(stripped.to_string())
}

pub fn build_protocol_url(resource_id: &str) -> String {
    let encoded = encode_segment(resource_id);
    if cfg!(any(target_os = "windows", target_os = "android")) {
        format!("https://{MEDIA_PROTOCOL_SCHEME}.localhost/media/{encoded}")
    } else {
        format!("{MEDIA_PROTOCOL_SCHEME}://localhost/media/{encoded}")
    }
}

fn persist_index_snapshot(index_path: &Path, entries: HashMap<String, MediaIndexEntry>) -> Result<(), String> {
    if let Some(parent) = index_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let payload = MediaIndexFile {
        version: INDEX_VERSION,
        entries,
    };
    let serialized = serde_json::to_vec_pretty(&payload).map_err(|e| e.to_string())?;
    let tmp_path = index_path.with_extension("json.tmp");
    std::fs::write(&tmp_path, serialized).map_err(|e| e.to_string())?;
    if index_path.exists() {
        let _ = std::fs::remove_file(index_path);
    }
    std::fs::rename(&tmp_path, index_path).map_err(|e| e.to_string())
}

pub fn infer_media_mime(path: &Path, explicit: Option<&str>) -> String {
    if let Some(raw) = explicit {
        let clean = raw.split(';').next().unwrap_or("").trim().to_lowercase();
        if clean.starts_with("video/") || clean.starts_with("image/") || clean.starts_with("audio/") {
            return clean;
        }
    }
    match path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "mp4" | "m4v" => "video/mp4".into(),
        "webm" => "video/webm".into(),
        "mov" => "video/quicktime".into(),
        "png" => "image/png".into(),
        "jpg" | "jpeg" => "image/jpeg".into(),
        "webp" => "image/webp".into(),
        "gif" => "image/gif".into(),
        "mp3" => "audio/mpeg".into(),
        "wav" => "audio/wav".into(),
        "m4a" => "audio/mp4".into(),
        _ => "video/mp4".into(),
    }
}

fn ext_for_mime(mime: Option<&str>, url_path: &str) -> &'static str {
    if let Some(raw) = mime {
        let clean = raw.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
        match clean.as_str() {
            "video/mp4" => return "mp4",
            "video/webm" => return "webm",
            "video/quicktime" => return "mov",
            "image/png" => return "png",
            "image/jpeg" => return "jpg",
            "image/webp" => return "webp",
            "audio/mpeg" => return "mp3",
            "audio/wav" => return "wav",
            _ => {}
        }
    }
    let lower = url_path.to_ascii_lowercase();
    for ext in ["webm", "mov", "png", "jpg", "jpeg", "webp", "mp3", "wav", "mp4"] {
        if lower.ends_with(&format!(".{ext}")) {
            return if ext == "jpeg" { "jpg" } else { ext };
        }
    }
    "mp4"
}

pub async fn cache_remote_media_impl(
    window: &WebviewWindow,
    state: &Arc<MediaIndexState>,
    req: CacheRemoteMediaRequest,
) -> Result<Option<LocalMediaResolved>, String> {
    let Some(resource_id) = normalize_resource_id(&req.resource_id) else {
        return Ok(None);
    };

    if let Some(existing) = state.lookup_resolved(&resource_id) {
        return Ok(Some(existing));
    }

    let parsed_url = Url::parse(req.url.trim()).map_err(|e| format!("无效的媒体缓存地址: {e}"))?;
    if parsed_url.scheme() != "https" && parsed_url.scheme() != "http" {
        return Err("仅支持 HTTP/HTTPS 媒体缓存地址".to_string());
    }

    let (notify, is_leader) = {
        let mut guard = state.in_flight.lock().await;
        if let Some(existing) = guard.get(&resource_id) {
            (existing.clone(), false)
        } else {
            let created = Arc::new(Notify::new());
            guard.insert(resource_id.clone(), created.clone());
            (created, true)
        }
    };

    if !is_leader {
        notify.notified().await;
        return Ok(state.lookup_resolved(&resource_id));
    }

    let result = download_into_local_cache(window, state, &resource_id, &parsed_url, &req).await;

    {
        let mut guard = state.in_flight.lock().await;
        guard.remove(&resource_id);
    }
    notify.notify_waiters();

    result
}

async fn download_into_local_cache(
    window: &WebviewWindow,
    state: &Arc<MediaIndexState>,
    resource_id: &str,
    parsed_url: &Url,
    req: &CacheRemoteMediaRequest,
) -> Result<Option<LocalMediaResolved>, String> {
    let base_dir = if let Some(dir) = req.target_dir.as_deref().filter(|d| !d.trim().is_empty()) {
        validate_absolute_dir(dir, "本地媒体目录")?
    } else if let Some(default_dir) = default_auto_save_dir() {
        PathBuf::from(default_dir)
    } else {
        return Ok(None);
    };

    let cache_dir = base_dir.join(".cache");
    std::fs::create_dir_all(&cache_dir).map_err(|e| format!("创建本地媒体缓存目录失败: {e}"))?;

    let client = build_http_client()?;
    let allowed_cookies = collect_allowed_origin_cookies(window);
    let host = parsed_url.host_str().unwrap_or("");
    let cookie_for_host = allowed_cookies
        .iter()
        .find(|(h, _)| h == host)
        .map(|(_, c)| c.as_str());

    let safe_stem = sanitize_file_name(resource_id);
    let part_path = cache_dir.join(format!("{safe_stem}.{}.part", std::process::id()));

    let mut last_error = String::new();
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let mut request = client.get(parsed_url.clone());
        if let Some(cookie) = cookie_for_host {
            if !cookie.is_empty() {
                request = request.header(COOKIE, cookie);
            }
        }
        match request.send().await {
            Ok(resp) if resp.status().is_success() => {
                let response_mime = resp
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
                if response_mime
                    .as_deref()
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .contains("application/json")
                {
                    return Err("上游返回了 JSON 而非媒体二进制流".to_string());
                }

                let ext = ext_for_mime(
                    response_mime.as_deref().or(req.mime_type.as_deref()),
                    parsed_url.path(),
                );
                let final_path = cache_dir.join(format!("{safe_stem}.{ext}"));

                let mut file = tokio::fs::File::create(&part_path)
                    .await
                    .map_err(|e| format!("创建缓存临时文件失败: {e}"))?;
                let mut stream = resp.bytes_stream();
                let mut written = 0u64;
                let mut ok = true;
                while let Some(chunk) = stream.next().await {
                    match chunk {
                        Ok(bytes) => {
                            if let Err(e) = file.write_all(&bytes).await {
                                last_error = format!("写入缓存文件失败: {e}");
                                ok = false;
                                break;
                            }
                            written += bytes.len() as u64;
                        }
                        Err(e) => {
                            last_error = format!("读取媒体流失败: {e}");
                            ok = false;
                            break;
                        }
                    }
                }
                if ok && written > 0 {
                    let _ = file.flush().await;
                    drop(file);
                    if final_path.exists() {
                        let _ = std::fs::remove_file(&final_path);
                    }
                    std::fs::rename(&part_path, &final_path)
                        .map_err(|e| format!("落地缓存文件失败: {e}"))?;
                    let effective_mime = response_mime.as_deref().or(req.mime_type.as_deref());
                    return Ok(state.register(resource_id, &final_path, effective_mime));
                }
            }
            Ok(resp) => {
                last_error = format!("HTTP {}", resp.status());
            }
            Err(e) => {
                last_error = format!("网络请求失败: {e}");
            }
        }
    }

    let _ = tokio::fs::remove_file(&part_path).await;
    Err(last_error)
}

#[derive(Debug, PartialEq, Eq)]
enum ParsedByteRange {
    Bounded { start: u64, end: u64, open_ended: bool },
    Invalid,
}

fn parse_byte_range(header_value: &str, total_len: u64) -> ParsedByteRange {
    if total_len == 0 {
        return ParsedByteRange::Invalid;
    }
    let trimmed = header_value.trim();
    let Some(spec) = trimmed.strip_prefix("bytes=") else {
        return ParsedByteRange::Invalid;
    };
    let first_range = spec.split(',').next().unwrap_or("").trim();
    let Some((start_str, end_str)) = first_range.split_once('-') else {
        return ParsedByteRange::Invalid;
    };
    let start_str = start_str.trim();
    let end_str = end_str.trim();

    if start_str.is_empty() {
        let Ok(suffix_len) = end_str.parse::<u64>() else {
            return ParsedByteRange::Invalid;
        };
        if suffix_len == 0 {
            return ParsedByteRange::Invalid;
        }
        let start = total_len.saturating_sub(suffix_len);
        return ParsedByteRange::Bounded {
            start,
            end: total_len - 1,
            open_ended: false,
        };
    }

    let Ok(start) = start_str.parse::<u64>() else {
        return ParsedByteRange::Invalid;
    };
    if start >= total_len {
        return ParsedByteRange::Invalid;
    }

    if end_str.is_empty() {
        return ParsedByteRange::Bounded {
            start,
            end: total_len - 1,
            open_ended: true,
        };
    }

    let Ok(end) = end_str.parse::<u64>() else {
        return ParsedByteRange::Invalid;
    };
    if end < start {
        return ParsedByteRange::Invalid;
    }

    ParsedByteRange::Bounded {
        start,
        end: end.min(total_len - 1),
        open_ended: false,
    }
}

fn decode_percent(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' && idx + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (from_hex(bytes[idx + 1]), from_hex(bytes[idx + 2])) {
                out.push((hi << 4) | lo);
                idx += 3;
                continue;
            }
        }
        out.push(bytes[idx]);
        idx += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn from_hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn base_cors_response(status: StatusCode) -> tauri::http::response::Builder {
    Response::builder()
        .status(status)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::ACCESS_CONTROL_ALLOW_METHODS, "GET, HEAD, OPTIONS")
        .header(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            "Range, Content-Type, Accept, Origin",
        )
        .header(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            "Content-Length, Content-Range, Accept-Ranges, Content-Type",
        )
        .header(header::ACCEPT_RANGES, "bytes")
}

pub fn handle_media_protocol_request(
    state: Arc<MediaIndexState>,
    request: Request<Vec<u8>>,
    responder: UriSchemeResponder,
) {
    tauri::async_runtime::spawn_blocking(move || {
        let response = serve_media_request(&state, &request);
        responder.respond(response);
    });
}

fn serve_media_request(state: &MediaIndexState, request: &Request<Vec<u8>>) -> Response<Vec<u8>> {
    let method = request.method();
    if method == Method::OPTIONS {
        return base_cors_response(StatusCode::NO_CONTENT)
            .header(header::ACCESS_CONTROL_MAX_AGE, "86400")
            .body(Vec::new())
            .unwrap_or_else(|_| Response::new(Vec::new()));
    }

    if method != Method::GET && method != Method::HEAD {
        return base_cors_response(StatusCode::METHOD_NOT_ALLOWED)
            .body(Vec::new())
            .unwrap_or_else(|_| Response::new(Vec::new()));
    }

    let raw_path = request.uri().path().trim_start_matches('/');
    let encoded_id = raw_path.strip_prefix("media/").unwrap_or(raw_path);
    let decoded_id = decode_percent(encoded_id);

    let Some((file_path, entry)) = state.lookup(&decoded_id) else {
        return base_cors_response(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(b"local media not found".to_vec())
            .unwrap_or_else(|_| Response::new(Vec::new()));
    };

    let Ok(mut file) = File::open(&file_path) else {
        return base_cors_response(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(b"local media unreadable".to_vec())
            .unwrap_or_else(|_| Response::new(Vec::new()));
    };

    let Ok(meta) = file.metadata() else {
        return base_cors_response(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Vec::new())
            .unwrap_or_else(|_| Response::new(Vec::new()));
    };
    let total_len = meta.len();

    if let Some(range_val) = request
        .headers()
        .get(header::RANGE)
        .and_then(|h| h.to_str().ok())
    {
        match parse_byte_range(range_val, total_len) {
            ParsedByteRange::Invalid => {
                return base_cors_response(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{total_len}"))
                    .body(Vec::new())
                    .unwrap_or_else(|_| Response::new(Vec::new()));
            }
            ParsedByteRange::Bounded {
                start,
                end,
                open_ended,
            } => {
                let max_chunk = if open_ended {
                    MAX_OPEN_RANGE_CHUNK_BYTES
                } else {
                    MAX_BOUNDED_RANGE_CHUNK_BYTES
                };
                let capped_end = end.min(start.saturating_add(max_chunk - 1)).min(total_len - 1);
                let chunk_len = capped_end - start + 1;

                let mut body = Vec::new();
                if method == Method::GET {
                    if file.seek(SeekFrom::Start(start)).is_err() {
                        return base_cors_response(StatusCode::INTERNAL_SERVER_ERROR)
                            .body(Vec::new())
                            .unwrap_or_else(|_| Response::new(Vec::new()));
                    }
                    body.resize(chunk_len as usize, 0);
                    if file.read_exact(&mut body).is_err() {
                        return base_cors_response(StatusCode::INTERNAL_SERVER_ERROR)
                            .body(Vec::new())
                            .unwrap_or_else(|_| Response::new(Vec::new()));
                    }
                }

                return base_cors_response(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_TYPE, entry.mime_type)
                    .header(header::CONTENT_LENGTH, chunk_len.to_string())
                    .header(
                        header::CONTENT_RANGE,
                        format!("bytes {start}-{capped_end}/{total_len}"),
                    )
                    .header(header::CACHE_CONTROL, "private, max-age=3600")
                    .body(body)
                    .unwrap_or_else(|_| Response::new(Vec::new()));
            }
        }
    }

    let mut body = Vec::new();
    if method == Method::GET && file.read_to_end(&mut body).is_err() {
        return base_cors_response(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Vec::new())
            .unwrap_or_else(|_| Response::new(Vec::new()));
    }

    base_cors_response(StatusCode::OK)
        .header(header::CONTENT_TYPE, entry.mime_type)
        .header(header::CONTENT_LENGTH, total_len.to_string())
        .header(header::CACHE_CONTROL, "private, max-age=3600")
        .body(body)
        .unwrap_or_else(|_| Response::new(Vec::new()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn normalizes_resource_ids() {
        assert_eq!(
            normalize_resource_id("resource:res_123"),
            Some("res_123".to_string())
        );
        assert_eq!(normalize_resource_id("  abc-99 "), Some("abc-99".to_string()));
        assert_eq!(normalize_resource_id("resource:   "), None);
        assert_eq!(normalize_resource_id(""), None);
    }

    #[test]
    fn parses_http_byte_ranges() {
        assert_eq!(
            parse_byte_range("bytes=0-1023", 5000),
            ParsedByteRange::Bounded {
                start: 0,
                end: 1023,
                open_ended: false
            }
        );
        assert_eq!(
            parse_byte_range("bytes=100-", 5000),
            ParsedByteRange::Bounded {
                start: 100,
                end: 4999,
                open_ended: true
            }
        );
        assert_eq!(
            parse_byte_range("bytes=-500", 5000),
            ParsedByteRange::Bounded {
                start: 4500,
                end: 4999,
                open_ended: false
            }
        );
        assert_eq!(parse_byte_range("bytes=5000-5100", 5000), ParsedByteRange::Invalid);
        assert_eq!(parse_byte_range("bytes=200-100", 5000), ParsedByteRange::Invalid);
    }

    #[test]
    fn indexes_serves_range_and_prunes_deleted_files() {
        let base = std::env::temp_dir().join(format!("dapacai-media-idx-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let index_path = base.join("resource-map.json");
        let video_path = base.join("clip.mp4");
        std::fs::write(&video_path, b"0123456789ABCDEF").unwrap();

        let state = MediaIndexState::load_from_path(index_path.clone());
        let resolved = state
            .register("resource:vid_001", &video_path, Some("video/mp4"))
            .expect("should register file");
        assert!(resolved.url.contains("dapacai-media"));
        assert_eq!(resolved.size, 16);

        // Reload from disk to verify JSON persistence.
        let reloaded = MediaIndexState::load_from_path(index_path);
        assert!(reloaded.lookup_resolved("vid_001").is_some());

        // Verify HTTP 206 Partial Content response.
        let req = Request::builder()
            .method(Method::GET)
            .uri("https://dapacai-media.localhost/media/vid_001")
            .header(header::RANGE, "bytes=4-9")
            .body(Vec::new())
            .unwrap();
        let resp = serve_media_request(&reloaded, &req);
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.body().as_slice(), b"456789");
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok()),
            Some("bytes 4-9/16")
        );

        // Verify OPTIONS preflight succeeds with 204.
        let options_req = Request::builder()
            .method(Method::OPTIONS)
            .uri("https://dapacai-media.localhost/media/vid_001")
            .body(Vec::new())
            .unwrap();
        assert_eq!(
            serve_media_request(&reloaded, &options_req).status(),
            StatusCode::NO_CONTENT
        );

        // Deleting local file automatically prunes stale entry.
        std::fs::remove_file(&video_path).unwrap();
        assert!(reloaded.lookup_resolved("vid_001").is_none());

        let _ = std::fs::remove_dir_all(&base);
    }
}
