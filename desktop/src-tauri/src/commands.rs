use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use futures_util::StreamExt;
use reqwest::header::{COOKIE, CONTENT_TYPE, ORIGIN, REFERER};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, State, WebviewWindow};
use crate::media_cache::{
    cache_remote_media_impl, CacheRemoteMediaRequest, LocalMediaResolved, MediaIndexState,
};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;
use url::Url;
use uuid::Uuid;
use zip::ZipArchive;

const ALLOWED_HOSTS: &[&str] = &["canvas.dapacai.com", "video.dapacai.com"];
const PROGRESS_EVENT: &str = "desktop-export-progress";
const BRIDGE_VERSION: u32 = 2;
const MAX_BATCH_CONCURRENCY: usize = 4;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopInfo {
    pub version: String,
    pub bridge_version: u32,
    pub platform: String,
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportProgressEvent {
    pub task_id: String,
    pub kind: String,
    pub stage: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub current_file: Option<String>,
    pub completed_files: usize,
    pub total_files: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JianyingImportRequest {
    pub task_id: String,
    pub project_id: String,
    pub episode_id: String,
    pub draft_root: String,
    pub captions: bool,
    pub revision: String,
    pub allow_incomplete: bool,
    pub allow_stale: bool,
    #[serde(default)]
    pub base_url: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JianyingImportResult {
    pub draft_path: String,
    pub draft_name: String,
    pub file_count: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetPackageRequest {
    pub task_id: String,
    pub project_id: String,
    pub episode_ids: Vec<String>,
    pub media: bool,
    pub prompts: bool,
    pub target_dir: String,
    #[serde(default)]
    pub base_url: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetPackageResult {
    pub target_path: String,
    pub folder_name: String,
    pub file_count: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct BatchDownloadItem {
    pub url: String,
    pub file_name: String,
    #[serde(default)]
    pub sub_dir: Option<String>,
    #[serde(default)]
    pub resource_id: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchDownloadRequest {
    pub task_id: String,
    pub target_dir: String,
    pub items: Vec<BatchDownloadItem>,
    #[serde(default)]
    pub concurrency: Option<usize>,
    #[serde(default)]
    pub silent: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchDownloadFailure {
    pub file_name: String,
    pub url: String,
    pub error: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchDownloadResult {
    pub target_dir: String,
    pub succeeded: usize,
    pub failed: usize,
    pub total_bytes: u64,
    pub failures: Vec<BatchDownloadFailure>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveSingleFileRequest {
    pub url: String,
    pub file_name: String,
    #[serde(default)]
    pub default_dir: Option<String>,
    #[serde(default)]
    pub resource_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveBytesFileRequest {
    pub base64_data: String,
    pub file_name: String,
    #[serde(default)]
    pub default_dir: Option<String>,
}

#[tauri::command]
pub fn desktop_info() -> DesktopInfo {
    DesktopInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        bridge_version: BRIDGE_VERSION,
        platform: std::env::consts::OS.to_string(),
        capabilities: vec![
            "detect_jianying_draft_root".into(),
            "default_auto_save_dir".into(),
            "pick_directory".into(),
            "open_path".into(),
            "reveal_in_folder".into(),
            "save_single_file".into(),
            "save_bytes_file".into(),
            "import_jianying_draft".into(),
            "import_asset_package".into(),
            "batch_download_files".into(),
            "resolve_local_media".into(),
            "cache_remote_media".into(),
            "local_media_protocol".into(),
        ],
    }
}

#[tauri::command]
pub fn resolve_local_media(
    media_index: State<'_, Arc<MediaIndexState>>,
    resource_id: String,
) -> Result<Option<LocalMediaResolved>, String> {
    Ok(media_index.lookup_resolved(&resource_id))
}

#[tauri::command]
pub async fn cache_remote_media(
    window: WebviewWindow,
    media_index: State<'_, Arc<MediaIndexState>>,
    req: CacheRemoteMediaRequest,
) -> Result<Option<LocalMediaResolved>, String> {
    cache_remote_media_impl(&window, media_index.inner(), req).await
}

#[cfg(any(target_os = "macos", test))]
fn macos_auto_save_candidates(home: &Path) -> Vec<PathBuf> {
    vec![
        home.join("Movies").join("大趴菜"),
        home.join("Library")
            .join("Application Support")
            .join("com.dapacai.studio.desktop")
            .join("videos"),
    ]
}

#[cfg(any(target_os = "macos", test))]
fn macos_jianying_draft_candidates(home: &Path) -> Vec<PathBuf> {
    vec![
        home.join("Movies/JianyingPro/User Data/Projects/com.lveditor.draft"),
        home.join(
            "Library/Containers/com.lemon.lvpro/Data/Movies/JianyingPro/User Data/Projects/com.lveditor.draft",
        ),
        home.join("Movies/CapCut/User Data/Projects/com.lveditor.draft"),
        home.join(
            "Library/Containers/com.lemon.lvoverseas/Data/Movies/CapCut/User Data/Projects/com.lveditor.draft",
        ),
    ]
}

#[tauri::command]
pub fn default_auto_save_dir() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            let home_path = PathBuf::from(home);
            for candidate in macos_auto_save_candidates(&home_path) {
                if candidate.is_dir() || std::fs::create_dir_all(&candidate).is_ok() {
                    return Some(candidate.to_string_lossy().to_string());
                }
            }
        }
        return None;
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(exe_path) = std::env::current_exe() {
            if let Some(install_dir) = exe_path.parent() {
                let videos = install_dir.join("videos");
                if videos.is_dir() || std::fs::create_dir_all(&videos).is_ok() {
                    return Some(videos.to_string_lossy().to_string());
                }
            }
        }
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            let fallback = PathBuf::from(local_app_data).join("大趴菜").join("videos");
            let _ = std::fs::create_dir_all(&fallback);
            return Some(fallback.to_string_lossy().to_string());
        }
        return None;
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Ok(home) = std::env::var("HOME") {
            let fallback = PathBuf::from(home).join("Videos").join("dapacai");
            if fallback.is_dir() || std::fs::create_dir_all(&fallback).is_ok() {
                return Some(fallback.to_string_lossy().to_string());
            }
        }
        None
    }
}

#[tauri::command]
pub fn detect_jianying_draft_root() -> Option<String> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    #[cfg(target_os = "macos")]
    if let Ok(home) = std::env::var("HOME") {
        candidates.extend(macos_jianying_draft_candidates(&PathBuf::from(home)));
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            let base = PathBuf::from(local_app_data);
            candidates.push(base.join("JianyingPro/User Data/Projects/com.lveditor.draft"));
            candidates.push(base.join("CapCut/User Data/Projects/com.lveditor.draft"));
        }

        for drive in ["D:\\", "E:\\", "C:\\"] {
            let base = PathBuf::from(drive);
            candidates.push(base.join("JianyingPro Drafts"));
            candidates.push(base.join("JianyingPro/User Data/Projects/com.lveditor.draft"));
        }
    }

    candidates
        .into_iter()
        .find(|p| p.is_dir())
        .map(|p| p.to_string_lossy().to_string())
}

#[tauri::command]
pub async fn pick_directory(
    app: AppHandle,
    title: Option<String>,
    default_path: Option<String>,
) -> Result<Option<String>, String> {
    let mut dialog = app.dialog().file();
    if let Some(t) = title {
        dialog = dialog.set_title(t);
    }
    if let Some(path) = default_path {
        let p = PathBuf::from(&path);
        if p.is_dir() {
            dialog = dialog.set_directory(p);
        }
    }

    let (tx, rx) = tokio::sync::oneshot::channel();
    dialog.pick_folder(move |folder| {
        let resolved = folder.map(|f| {
            f.into_path()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|raw| raw.to_string())
        });
        let _ = tx.send(resolved);
    });

    rx.await
        .map_err(|_| "选择目录对话框已取消或异常关闭".to_string())
}

#[tauri::command]
pub fn open_path(app: AppHandle, path: String) -> Result<(), String> {
    let target = PathBuf::from(path.trim());
    if !target.exists() {
        return Err("目标路径不存在".to_string());
    }
    if !target.is_dir() {
        return Err("仅支持打开本地文件夹".to_string());
    }
    app.opener()
        .open_path(target.to_string_lossy().to_string(), None::<&str>)
        .map_err(|e| format!("打开文件夹失败: {e}"))
}

#[tauri::command]
pub fn reveal_in_folder(app: AppHandle, path: String) -> Result<(), String> {
    let target = PathBuf::from(path.trim());
    if !target.exists() {
        return Err("目标文件不存在".to_string());
    }
    if target.is_dir() {
        return app
            .opener()
            .open_path(target.to_string_lossy().to_string(), None::<&str>)
            .map_err(|e| format!("打开文件夹失败: {e}"));
    }
    app.opener()
        .reveal_item_in_dir(&target)
        .map_err(|e| format!("定位文件失败: {e}"))
}

async fn prompt_save_file_path(
    app: &AppHandle,
    file_name: &str,
    default_dir: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    let safe_name = sanitize_file_name(file_name);
    let mut dialog = app
        .dialog()
        .file()
        .set_title("另存为")
        .set_file_name(&safe_name);

    if let Some(ext) = Path::new(&safe_name)
        .extension()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
    {
        dialog = dialog.add_filter(format!("{} 文件", ext.to_uppercase()), &[ext]);
    }

    if let Some(dir) = default_dir.filter(|d| !d.trim().is_empty()) {
        let p = PathBuf::from(dir.trim());
        if p.is_dir() {
            dialog = dialog.set_directory(p);
        } else if std::fs::create_dir_all(&p).is_ok() {
            dialog = dialog.set_directory(p);
        }
    } else if let Some(auto_dir) = default_auto_save_dir() {
        let p = PathBuf::from(&auto_dir);
        if p.is_dir() || std::fs::create_dir_all(&p).is_ok() {
            dialog = dialog.set_directory(p);
        }
    }

    let (tx, rx) = tokio::sync::oneshot::channel();
    dialog.save_file(move |picked| {
        let _ = tx.send(picked.and_then(|f| f.into_path().ok()));
    });

    rx.await
        .map_err(|_| "保存文件对话框已取消或异常关闭".to_string())
}

#[tauri::command]
pub async fn save_single_file(
    app: AppHandle,
    window: WebviewWindow,
    media_index: State<'_, Arc<MediaIndexState>>,
    req: SaveSingleFileRequest,
) -> Result<Option<String>, String> {
    let parsed_url = Url::parse(req.url.trim()).map_err(|e| format!("无效的下载链接: {e}"))?;
    if parsed_url.scheme() != "https" && parsed_url.scheme() != "http" {
        return Err("仅支持 HTTP/HTTPS 下载链接".to_string());
    }

    let Some(final_path) =
        prompt_save_file_path(&app, &req.file_name, req.default_dir.as_deref()).await?
    else {
        return Ok(None);
    };

    if let Some(parent) = final_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目标目录失败: {e}"))?;
    }

    let part_path = final_path.with_extension(format!(
        "{}.part",
        final_path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("bin")
    ));

    let client = build_http_client()?;
    let allowed_cookies = collect_allowed_origin_cookies(&window);
    let host = parsed_url.host_str().unwrap_or("");
    let cookie_for_host = allowed_cookies
        .iter()
        .find(|(h, _)| h == host)
        .map(|(_, c)| c.as_str());

    let mut last_error = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(500 * attempt as u64)).await;
        }
        let mut request = client.get(parsed_url.clone());
        if let Some(c) = cookie_for_host {
            if !c.is_empty() {
                request = request.header(COOKIE, c);
            }
        }
        match request.send().await {
            Ok(resp) if resp.status().is_success() => {
                let mut file = tokio::fs::File::create(&part_path)
                    .await
                    .map_err(|e| format!("创建临时文件失败: {e}"))?;
                let mut stream = resp.bytes_stream();
                let mut ok = true;
                while let Some(chunk) = stream.next().await {
                    match chunk {
                        Ok(data) => {
                            if let Err(e) = file.write_all(&data).await {
                                last_error = format!("写入文件失败: {e}");
                                ok = false;
                                break;
                            }
                        }
                        Err(e) => {
                            last_error = format!("读取下载流失败: {e}");
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    let _ = file.flush().await;
                    drop(file);
                    if final_path.exists() {
                        let _ = std::fs::remove_file(&final_path);
                    }
                    std::fs::rename(&part_path, &final_path)
                        .map_err(|e| format!("保存目标文件失败: {e}"))?;
                    if let Some(rid) = req.resource_id.as_deref() {
                        let _ = media_index.register(rid, &final_path, None);
                    }
                    return Ok(Some(final_path.to_string_lossy().to_string()));
                }
            }
            Ok(resp) => {
                last_error = format!("服务器返回 HTTP {}", resp.status());
            }
            Err(e) => {
                last_error = format!("网络请求失败: {e}");
            }
        }
    }

    let _ = tokio::fs::remove_file(&part_path).await;
    Err(last_error)
}

#[tauri::command]
pub async fn save_bytes_file(
    app: AppHandle,
    req: SaveBytesFileRequest,
) -> Result<Option<String>, String> {
    let Some(final_path) =
        prompt_save_file_path(&app, &req.file_name, req.default_dir.as_deref()).await?
    else {
        return Ok(None);
    };

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(req.base64_data.trim())
        .map_err(|e| format!("解码文件数据失败: {e}"))?;

    if let Some(parent) = final_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目标目录失败: {e}"))?;
    }

    tokio::fs::write(&final_path, &bytes)
        .await
        .map_err(|e| format!("写入本地文件失败: {e}"))?;

    Ok(Some(final_path.to_string_lossy().to_string()))
}

#[tauri::command]
pub async fn import_jianying_draft(
    app: AppHandle,
    window: WebviewWindow,
    req: JianyingImportRequest,
) -> Result<JianyingImportResult, String> {
    let origin = resolve_allowed_origin(&window, req.base_url.as_deref())?;
    let draft_root = validate_absolute_dir(&req.draft_root, "剪映草稿目录")?;
    std::fs::create_dir_all(&draft_root)
        .map_err(|e| format!("无法创建剪映草稿目录: {e}"))?;

    let cookie_header = collect_cookie_header(&window, &origin)?;
    let url = format!(
        "{}/api/dramas/{}/episodes/{}/jianying-draft",
        origin.as_str().trim_end_matches('/'),
        encode_segment(&req.project_id),
        encode_segment(&req.episode_id),
    );

    let form_fields = vec![
        ("draftRoot", req.draft_root.trim().to_string()),
        ("captions", if req.captions { "1" } else { "0" }.to_string()),
        ("revision", req.revision),
        (
            "allowIncomplete",
            if req.allow_incomplete { "1" } else { "0" }.to_string(),
        ),
        (
            "allowStale",
            if req.allow_stale { "1" } else { "0" }.to_string(),
        ),
    ];

    let (temp_zip, staging_dir, file_count, total_bytes, top_folder) = download_and_extract_zip(
        &app,
        &req.task_id,
        "jianying",
        &url,
        &origin,
        &cookie_header,
        &form_fields,
        &draft_root,
    )
    .await?;

    let _ = tokio::fs::remove_file(&temp_zip).await;

    let draft_name = top_folder.unwrap_or_else(|| format!("dapacai-draft-{}", &Uuid::new_v4().to_string()[..8]));
    let source_dir = {
        let candidate = staging_dir.join(&draft_name);
        if candidate.is_dir() {
            candidate
        } else {
            staging_dir.clone()
        }
    };
    let final_dir = unique_dir_path(&draft_root, &draft_name);

    if let Err(err) = std::fs::rename(&source_dir, &final_dir) {
        let _ = std::fs::remove_dir_all(&staging_dir);
        return Err(format!("写入最终草稿目录失败: {err}"));
    }
    if source_dir != staging_dir {
        let _ = std::fs::remove_dir_all(&staging_dir);
    }

    let final_path = final_dir.to_string_lossy().to_string();
    let final_name = final_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or(draft_name);

    emit_progress(
        &app,
        ExportProgressEvent {
            task_id: req.task_id,
            kind: "jianying".into(),
            stage: "done".into(),
            downloaded_bytes: total_bytes,
            total_bytes: Some(total_bytes),
            current_file: Some(final_name.clone()),
            completed_files: file_count,
            total_files: file_count,
        },
    );

    let _ = app
        .notification()
        .builder()
        .title("剪映草稿已写入")
        .body(format!("「{final_name}」已保存到本机剪映草稿目录"))
        .show();

    Ok(JianyingImportResult {
        draft_path: final_path,
        draft_name: final_name,
        file_count,
        total_bytes,
    })
}

#[tauri::command]
pub async fn import_asset_package(
    app: AppHandle,
    window: WebviewWindow,
    req: AssetPackageRequest,
) -> Result<AssetPackageResult, String> {
    let origin = resolve_allowed_origin(&window, req.base_url.as_deref())?;
    let target_dir = validate_absolute_dir(&req.target_dir, "目标保存目录")?;
    std::fs::create_dir_all(&target_dir)
        .map_err(|e| format!("无法创建目标保存目录: {e}"))?;

    let cookie_header = collect_cookie_header(&window, &origin)?;
    let url = format!(
        "{}/api/dramas/{}/asset-package",
        origin.as_str().trim_end_matches('/'),
        encode_segment(&req.project_id),
    );

    let mut form_fields: Vec<(&str, String)> = req
        .episode_ids
        .into_iter()
        .map(|id| ("episodeId", id))
        .collect();
    form_fields.push(("media", if req.media { "1" } else { "0" }.to_string()));
    form_fields.push(("prompts", if req.prompts { "1" } else { "0" }.to_string()));

    let (temp_zip, staging_dir, file_count, total_bytes, top_folder) = download_and_extract_zip(
        &app,
        &req.task_id,
        "asset-package",
        &url,
        &origin,
        &cookie_header,
        &form_fields,
        &target_dir,
    )
    .await?;

    let _ = tokio::fs::remove_file(&temp_zip).await;

    let folder_name = top_folder.unwrap_or_else(|| format!("dapacai-assets-{}", &Uuid::new_v4().to_string()[..8]));
    let source_dir = {
        let candidate = staging_dir.join(&folder_name);
        if candidate.is_dir() {
            candidate
        } else {
            staging_dir.clone()
        }
    };
    let final_dir = unique_dir_path(&target_dir, &folder_name);

    if let Err(err) = std::fs::rename(&source_dir, &final_dir) {
        let _ = std::fs::remove_dir_all(&staging_dir);
        return Err(format!("写入目标资产目录失败: {err}"));
    }
    if source_dir != staging_dir {
        let _ = std::fs::remove_dir_all(&staging_dir);
    }

    let final_path = final_dir.to_string_lossy().to_string();
    let final_name = final_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or(folder_name);

    emit_progress(
        &app,
        ExportProgressEvent {
            task_id: req.task_id,
            kind: "asset-package".into(),
            stage: "done".into(),
            downloaded_bytes: total_bytes,
            total_bytes: Some(total_bytes),
            current_file: Some(final_name.clone()),
            completed_files: file_count,
            total_files: file_count,
        },
    );

    let _ = app
        .notification()
        .builder()
        .title("资产包已下载并解压")
        .body(format!("共 {file_count} 个文件，已保存到「{final_name}」"))
        .show();

    Ok(AssetPackageResult {
        target_path: final_path,
        folder_name: final_name,
        file_count,
        total_bytes,
    })
}

#[tauri::command]
pub async fn batch_download_files(
    app: AppHandle,
    window: WebviewWindow,
    media_index: State<'_, Arc<MediaIndexState>>,
    req: BatchDownloadRequest,
) -> Result<BatchDownloadResult, String> {
    let target_dir = validate_absolute_dir(&req.target_dir, "下载目录")?;
    std::fs::create_dir_all(&target_dir)
        .map_err(|e| format!("无法创建下载目录: {e}"))?;

    let total_files = req.items.len();
    if total_files == 0 {
        return Ok(BatchDownloadResult {
            target_dir: target_dir.to_string_lossy().to_string(),
            succeeded: 0,
            failed: 0,
            total_bytes: 0,
            failures: Vec::new(),
        });
    }

    let concurrency = req
        .concurrency
        .unwrap_or(3)
        .clamp(1, MAX_BATCH_CONCURRENCY);
    let semaphore = Arc::new(Semaphore::new(concurrency));
    let client = build_http_client()?;
    let cookie_map = collect_allowed_origin_cookies(&window);

    let mut handles = Vec::with_capacity(total_files);
    for item in req.items {
        let permit = semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| "下载队列已中断".to_string())?;
        let client = client.clone();
        let target_dir = target_dir.clone();
        let cookies = cookie_map.clone();
        let media_index = media_index.inner().clone();
        handles.push(tokio::spawn(async move {
            let _permit = permit;
            let outcome = download_single_file(&client, &target_dir, &item, &cookies).await;
            if let Ok((_, _, ref saved_path)) = outcome {
                if let Some(rid) = item.resource_id.as_deref() {
                    let _ = media_index.register(rid, saved_path, item.mime_type.as_deref());
                }
            }
            outcome.map(|(name, bytes, _)| (name, bytes))
        }));
    }

    let mut succeeded = 0usize;
    let mut total_bytes = 0u64;
    let mut failures = Vec::new();
    let mut completed = 0usize;

    for handle in handles {
        completed += 1;
        match handle.await {
            Ok(Ok((name, bytes))) => {
                succeeded += 1;
                total_bytes += bytes;
                emit_progress(
                    &app,
                    ExportProgressEvent {
                        task_id: req.task_id.clone(),
                        kind: "batch".into(),
                        stage: "downloading".into(),
                        downloaded_bytes: total_bytes,
                        total_bytes: None,
                        current_file: Some(name),
                        completed_files: completed,
                        total_files,
                    },
                );
            }
            Ok(Err(failure)) => {
                failures.push(failure);
                emit_progress(
                    &app,
                    ExportProgressEvent {
                        task_id: req.task_id.clone(),
                        kind: "batch".into(),
                        stage: "downloading".into(),
                        downloaded_bytes: total_bytes,
                        total_bytes: None,
                        current_file: None,
                        completed_files: completed,
                        total_files,
                    },
                );
            }
            Err(join_err) => {
                failures.push(BatchDownloadFailure {
                    file_name: "未知文件".into(),
                    url: String::new(),
                    error: format!("下载任务异常退出: {join_err}"),
                });
            }
        }
    }

    emit_progress(
        &app,
        ExportProgressEvent {
            task_id: req.task_id,
            kind: "batch".into(),
            stage: "done".into(),
            downloaded_bytes: total_bytes,
            total_bytes: Some(total_bytes),
            current_file: None,
            completed_files: total_files,
            total_files,
        },
    );

    let failed = failures.len();
    if !req.silent {
        let _ = app
            .notification()
            .builder()
            .title("批量下载完成")
            .body(format!("成功 {succeeded} 个，失败 {failed} 个"))
            .show();
    }

    Ok(BatchDownloadResult {
        target_dir: target_dir.to_string_lossy().to_string(),
        succeeded,
        failed,
        total_bytes,
        failures,
    })
}

#[allow(clippy::too_many_arguments)]
async fn download_and_extract_zip(
    app: &AppHandle,
    task_id: &str,
    kind: &str,
    url: &str,
    origin: &Url,
    cookie_header: &str,
    form_fields: &[(&str, String)],
    parent_dir: &Path,
) -> Result<(PathBuf, PathBuf, usize, u64, Option<String>), String> {
    let client = build_http_client()?;
    let origin_str = origin.as_str().trim_end_matches('/');

    let mut request = client
        .post(url)
        .header(ORIGIN, origin_str)
        .header(REFERER, format!("{origin_str}/"))
        .form(form_fields);
    if !cookie_header.is_empty() {
        request = request.header(COOKIE, cookie_header);
    }

    let response = request
        .send()
        .await
        .map_err(|e| format!("连接服务器失败: {e}"))?;

    let status = response.status();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();

    if content_type.contains("application/json") || !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&body) {
            if let Some(msg) = json.get("msg").and_then(|v| v.as_str()) {
                return Err(msg.to_string());
            }
        }
        return Err(format!("导出请求失败（HTTP {status}）"));
    }

    let total_bytes = response.content_length();
    let run_id = Uuid::new_v4().to_string();
    let temp_zip = parent_dir.join(format!(".dapacai-tmp-{run_id}.zip"));
    let staging_dir = parent_dir.join(format!(".dapacai-staging-{run_id}"));

    let mut out = tokio::fs::File::create(&temp_zip)
        .await
        .map_err(|e| format!("无法创建临时下载文件: {e}"))?;

    let mut downloaded = 0u64;
    let mut last_emit = Instant::now();
    let mut stream = response.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(bytes) => bytes,
            Err(e) => {
                let _ = tokio::fs::remove_file(&temp_zip).await;
                return Err(format!("下载中断: {e}"));
            }
        };
        if let Err(e) = out.write_all(&chunk).await {
            let _ = tokio::fs::remove_file(&temp_zip).await;
            return Err(format!("写入临时文件失败: {e}"));
        }
        downloaded += chunk.len() as u64;
        if last_emit.elapsed() >= Duration::from_millis(120) {
            last_emit = Instant::now();
            emit_progress(
                app,
                ExportProgressEvent {
                    task_id: task_id.to_string(),
                    kind: kind.to_string(),
                    stage: "downloading".into(),
                    downloaded_bytes: downloaded,
                    total_bytes,
                    current_file: None,
                    completed_files: 0,
                    total_files: 0,
                },
            );
        }
    }

    if let Err(e) = out.flush().await {
        let _ = tokio::fs::remove_file(&temp_zip).await;
        return Err(format!("刷新临时文件失败: {e}"));
    }
    drop(out);

    emit_progress(
        app,
        ExportProgressEvent {
            task_id: task_id.to_string(),
            kind: kind.to_string(),
            stage: "extracting".into(),
            downloaded_bytes: downloaded,
            total_bytes: total_bytes.or(Some(downloaded)),
            current_file: None,
            completed_files: 0,
            total_files: 0,
        },
    );

    let zip_path_clone = temp_zip.clone();
    let staging_clone = staging_dir.clone();
    let extract_result = tokio::task::spawn_blocking(move || extract_zip_safe(&zip_path_clone, &staging_clone))
        .await
        .map_err(|e| format!("解压线程异常: {e}"))?;

    match extract_result {
        Ok((file_count, top_folder)) => Ok((temp_zip, staging_dir, file_count, downloaded, top_folder)),
        Err(err) => {
            let _ = tokio::fs::remove_file(&temp_zip).await;
            let _ = std::fs::remove_dir_all(&staging_dir);
            Err(err)
        }
    }
}

fn extract_zip_safe(zip_path: &Path, dest_dir: &Path) -> Result<(usize, Option<String>), String> {
    std::fs::create_dir_all(dest_dir).map_err(|e| format!("无法创建解压目录: {e}"))?;
    let file = File::open(zip_path).map_err(|e| format!("无法打开压缩包: {e}"))?;
    let mut archive = ZipArchive::new(file).map_err(|e| format!("压缩包损坏或格式无效: {e}"))?;

    let mut file_count = 0usize;
    let mut top_dirs: HashSet<String> = HashSet::new();

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("读取压缩包条目失败: {e}"))?;

        let enclosed = match entry.enclosed_name() {
            Some(p) => p.to_path_buf(),
            None => return Err("检测到不安全的压缩包路径（已拦截）".to_string()),
        };

        if let Some(Component::Normal(first)) = enclosed.components().next() {
            top_dirs.insert(first.to_string_lossy().to_string());
        }

        let out_path = dest_dir.join(&enclosed);
        if entry.is_dir() {
            std::fs::create_dir_all(&out_path)
                .map_err(|e| format!("创建目录失败: {e}"))?;
        } else {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("创建父目录失败: {e}"))?;
            }
            let mut out_file =
                File::create(&out_path).map_err(|e| format!("创建文件失败: {e}"))?;
            io::copy(&mut entry, &mut out_file)
                .map_err(|e| format!("写入解压文件失败: {e}"))?;
            file_count += 1;
        }
    }

    let top_folder = if top_dirs.len() == 1 {
        top_dirs.into_iter().next()
    } else {
        None
    };

    Ok((file_count, top_folder))
}

async fn download_single_file(
    client: &reqwest::Client,
    target_dir: &Path,
    item: &BatchDownloadItem,
    allowed_cookies: &[(String, String)],
) -> Result<(String, u64, PathBuf), BatchDownloadFailure> {
    let parsed_url = Url::parse(&item.url).map_err(|e| BatchDownloadFailure {
        file_name: item.file_name.clone(),
        url: item.url.clone(),
        error: format!("无效的下载链接: {e}"),
    })?;

    if parsed_url.scheme() != "https" && parsed_url.scheme() != "http" {
        return Err(BatchDownloadFailure {
            file_name: item.file_name.clone(),
            url: item.url.clone(),
            error: "仅支持 HTTP/HTTPS 下载链接".into(),
        });
    }

    let safe_name = sanitize_file_name(&item.file_name);
    let mut dir = target_dir.to_path_buf();
    if let Some(sub) = &item.sub_dir {
        for part in sub.split(['/', '\\']) {
            let trimmed = part.trim();
            if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
                continue;
            }
            dir.push(sanitize_file_name(trimmed));
        }
    }
    std::fs::create_dir_all(&dir).map_err(|e| BatchDownloadFailure {
        file_name: safe_name.clone(),
        url: item.url.clone(),
        error: format!("无法创建子目录: {e}"),
    })?;

    let final_path = unique_file_path(&dir, &safe_name);
    let part_path = final_path.with_extension(format!(
        "{}.part",
        final_path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("bin")
    ));

    let host = parsed_url.host_str().unwrap_or("");
    let cookie_for_host = allowed_cookies
        .iter()
        .find(|(h, _)| h == host)
        .map(|(_, c)| c.as_str());

    let mut last_error = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(600 * attempt as u64)).await;
        }
        let mut req = client.get(parsed_url.clone());
        if let Some(c) = cookie_for_host {
            if !c.is_empty() {
                req = req.header(COOKIE, c);
            }
        }
        match req.send().await {
            Ok(resp) if resp.status().is_success() => {
                let mut file = match tokio::fs::File::create(&part_path).await {
                    Ok(f) => f,
                    Err(e) => {
                        last_error = format!("创建临时文件失败: {e}");
                        continue;
                    }
                };
                let mut bytes_written = 0u64;
                let mut stream = resp.bytes_stream();
                let mut ok = true;
                while let Some(chunk) = stream.next().await {
                    match chunk {
                        Ok(data) => {
                            if let Err(e) = file.write_all(&data).await {
                                last_error = format!("写入文件失败: {e}");
                                ok = false;
                                break;
                            }
                            bytes_written += data.len() as u64;
                        }
                        Err(e) => {
                            last_error = format!("读取响应流失败: {e}");
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    let _ = file.flush().await;
                    drop(file);
                    if let Err(e) = std::fs::rename(&part_path, &final_path) {
                        last_error = format!("重命名文件失败: {e}");
                        continue;
                    }
                    let final_name = final_path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or(safe_name);
                    return Ok((final_name, bytes_written, final_path));
                }
            }
            Ok(resp) => {
                last_error = format!("HTTP {}", resp.status());
            }
            Err(e) => {
                last_error = format!("网络错误: {e}");
            }
        }
    }

    let _ = tokio::fs::remove_file(&part_path).await;
    Err(BatchDownloadFailure {
        file_name: safe_name,
        url: item.url.clone(),
        error: last_error,
    })
}

pub(crate) fn build_http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(3600))
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))
}

fn resolve_allowed_origin(window: &WebviewWindow, explicit: Option<&str>) -> Result<Url, String> {
    let raw = if let Some(value) = explicit.filter(|v| !v.trim().is_empty()) {
        Url::parse(value.trim()).map_err(|e| format!("无效的服务地址: {e}"))?
    } else {
        window
            .url()
            .map_err(|e| format!("无法获取当前窗口地址: {e}"))?
    };

    let host = raw.host_str().unwrap_or("");
    if raw.scheme() != "https" || !ALLOWED_HOSTS.contains(&host) {
        return Err(format!("拒绝向未授权的域名发送请求: {host}"));
    }

    let origin = format!("{}://{}", raw.scheme(), host);
    Url::parse(&origin).map_err(|e| format!("解析域名失败: {e}"))
}

fn collect_cookie_header(window: &WebviewWindow, origin: &Url) -> Result<String, String> {
    let cookies = window
        .cookies_for_url(origin.clone())
        .map_err(|e| format!("读取当前登录会话失败: {e}"))?;
    let pairs: Vec<String> = cookies
        .into_iter()
        .map(|c| format!("{}={}", c.name(), c.value()))
        .collect();
    Ok(pairs.join("; "))
}

pub(crate) fn collect_allowed_origin_cookies(window: &WebviewWindow) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for host in ALLOWED_HOSTS {
        if let Ok(url) = Url::parse(&format!("https://{host}")) {
            if let Ok(header) = collect_cookie_header(window, &url) {
                if !header.is_empty() {
                    out.push(((*host).to_string(), header));
                }
            }
        }
    }
    out
}

pub(crate) fn validate_absolute_dir(raw: &str, label: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("请填写{label}"));
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(format!("{label}必须是绝对路径"));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("{label}不能包含 .. 路径"));
    }
    Ok(path)
}

pub(crate) fn encode_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub(crate) fn sanitize_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| match ch {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        format!("file-{}", &Uuid::new_v4().to_string()[..8])
    } else {
        trimmed.to_string()
    }
}

fn unique_dir_path(parent: &Path, name: &str) -> PathBuf {
    let candidate = parent.join(name);
    if !candidate.exists() {
        return candidate;
    }
    for idx in 1..1000 {
        let next = parent.join(format!("{name}-{idx}"));
        if !next.exists() {
            return next;
        }
    }
    parent.join(format!("{name}-{}", &Uuid::new_v4().to_string()[..6]))
}

fn unique_file_path(parent: &Path, name: &str) -> PathBuf {
    let candidate = parent.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let path = Path::new(name);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = path.extension().and_then(|s| s.to_str());
    for idx in 1..1000 {
        let next_name = match ext {
            Some(e) if !e.is_empty() => format!("{stem} ({idx}).{e}"),
            _ => format!("{stem} ({idx})"),
        };
        let next = parent.join(next_name);
        if !next.exists() {
            return next;
        }
    }
    parent.join(format!("{}-{}", &Uuid::new_v4().to_string()[..6], name))
}

fn emit_progress(app: &AppHandle, event: ExportProgressEvent) {
    let _ = app.emit(PROGRESS_EVENT, event);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn sanitizes_windows_illegal_characters() {
        assert_eq!(sanitize_file_name("第01集:开场*测试?.mp4"), "第01集_开场_测试_.mp4");
        assert!(sanitize_file_name("...").starts_with("file-"));
    }

    #[test]
    fn encodes_url_path_segments() {
        assert_eq!(encode_segment("proj_123-abc"), "proj_123-abc");
        assert_eq!(encode_segment("a/b c"), "a%2Fb%20c");
    }

    #[test]
    fn rejects_relative_or_parent_traversal_dirs() {
        assert!(validate_absolute_dir("", "目录").is_err());
        assert!(validate_absolute_dir("relative/path", "目录").is_err());
        #[cfg(target_os = "windows")]
        {
            assert!(validate_absolute_dir("C:\\Users\\..\\Admin", "目录").is_err());
            assert!(validate_absolute_dir("C:\\Users\\Demo\\Drafts", "目录").is_ok());
        }
        #[cfg(not(target_os = "windows"))]
        {
            assert!(validate_absolute_dir("/Users/../Admin", "目录").is_err());
            assert!(validate_absolute_dir("/Users/demo/Movies/JianyingPro", "目录").is_ok());
        }
    }

    #[test]
    fn resolves_macos_default_dirs_and_jianying_candidates() {
        let fake_home = Path::new("/Users/tester");
        let auto_dirs = macos_auto_save_candidates(fake_home);
        assert_eq!(auto_dirs[0], fake_home.join("Movies").join("大趴菜"));
        assert!(auto_dirs[1]
            .to_string_lossy()
            .contains("Application Support"));

        let draft_dirs = macos_jianying_draft_candidates(fake_home);
        assert_eq!(draft_dirs.len(), 4);
        assert!(draft_dirs[0]
            .to_string_lossy()
            .contains("JianyingPro/User Data/Projects/com.lveditor.draft"));
        assert!(draft_dirs[1]
            .to_string_lossy()
            .contains("Library/Containers/com.lemon.lvpro"));
    }

    #[test]
    fn extracts_valid_zip_and_detects_single_top_folder() {
        let base = std::env::temp_dir().join(format!("dapacai-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let zip_path = base.join("sample.zip");
        {
            let file = File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            writer.start_file("短剧第01集/draft_content.json", options).unwrap();
            writer.write_all(b"{}").unwrap();
            writer.start_file("短剧第01集/materials/01.mp4", options).unwrap();
            writer.write_all(b"video").unwrap();
            writer.finish().unwrap();
        }
        let dest = base.join("out");
        let (count, top) = extract_zip_safe(&zip_path, &dest).unwrap();
        assert_eq!(count, 2);
        assert_eq!(top.as_deref(), Some("短剧第01集"));
        assert!(dest.join("短剧第01集/draft_content.json").is_file());
        let _ = std::fs::remove_dir_all(&base);
    }
}

