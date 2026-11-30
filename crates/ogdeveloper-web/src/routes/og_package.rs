use std::path::{Path as StdPath, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, SystemTime};

use axum::body::Body;
use axum::extract::{Multipart, Path, State};
use axum::http::{header, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::response::Response;
use axum::Json;
use futures::stream::Stream;
use futures::StreamExt;
use ogdeveloper_core::database_export::{ExportProgress, ExportStatus};
use ogdeveloper_core::og_package::{
    self, OgPackageExportRequest, OgPackageImportPhase, OgPackageImportProgress, OgPackageImportRequest,
    OgPackageInspectRequest,
};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;

use crate::error::AppError;
use crate::state::WebState;

pub const MAX_OG_PACKAGE_UPLOAD_BYTES: usize = 512 * 1024 * 1024;
const PROGRESS_CHANNEL_TTL: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartOgPackageExportRequest {
    pub request: OgPackageExportRequest,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelOgPackageExportRequest {
    pub export_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectOgPackageWrapper {
    pub request: OgPackageInspectRequest,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartOgPackageImportWrapper {
    pub request: OgPackageImportRequest,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelOgPackageImportRequest {
    pub import_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseOgPackageUploadRequest {
    pub file_path: String,
}

fn export_channel_key(export_id: &str) -> String {
    format!("ogpkg-export:{export_id}")
}

fn import_channel_key(import_id: &str) -> String {
    format!("ogpkg-import:{import_id}")
}

fn sanitize_export_filename(name: &str) -> String {
    let replaced = name.replace(['\\', '/', ':', '*', '?', '"', '<', '>', '|'], "_");
    let sanitized = replaced.trim();
    if sanitized.is_empty() {
        "database".to_string()
    } else {
        sanitized.to_string()
    }
}

fn schedule_channel_cleanup(state: Arc<WebState>, key: String) {
    tokio::spawn(async move {
        tokio::time::sleep(PROGRESS_CHANNEL_TTL).await;
        state.table_import_channels.write().await.remove(&key);
    });
}

fn ogpkg_upload_dir(data_dir: &StdPath) -> PathBuf {
    data_dir.join("tmp").join("ogpkg_import")
}

fn safe_uploaded_ogpkg_path(tmp_dir: &StdPath, file_name: &str, upload_id: &str) -> Result<PathBuf, AppError> {
    let base_name = file_name.rsplit(['/', '\\']).find(|part| !part.is_empty()).unwrap_or("package.ogpkg").trim();
    if base_name.is_empty() || base_name == "." || base_name == ".." {
        return Err(AppError::from("Invalid package file name".to_string()));
    }
    Ok(tmp_dir.join(format!("{upload_id}-{base_name}")))
}

fn validated_uploaded_ogpkg_path(data_dir: &StdPath, file_path: &str) -> Result<PathBuf, AppError> {
    let path = PathBuf::from(file_path);
    if !path.is_absolute() {
        return Err(AppError::from("Package file path must be absolute".to_string()));
    }
    let tmp_dir = ogpkg_upload_dir(data_dir).canonicalize().map_err(|e| AppError::from(e.to_string()))?;
    let canonical_path =
        path.canonicalize().map_err(|e| AppError::from(format!("Uploaded package is no longer available: {e}")))?;
    if !canonical_path.starts_with(&tmp_dir) {
        return Err(AppError::from("Package source must be inside the uploaded import directory".to_string()));
    }
    Ok(canonical_path)
}

fn cleanup_expired_uploads(tmp_dir: &StdPath, max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(tmp_dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if now.duration_since(modified).map(|age| age > max_age).unwrap_or(false) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

pub async fn start_og_package_export(
    State(state): State<Arc<WebState>>,
    Json(body): Json<StartOgPackageExportRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let mut req = body.request;
    let export_id = req.export_id.clone();

    let tmp_dir = state.data_dir.join("tmp");
    std::fs::create_dir_all(&tmp_dir).map_err(|e| AppError::from(e.to_string()))?;
    let tmp_file = tmp_dir.join(format!("ogpkg_export_{export_id}.ogpkg"));
    let tmp_file_path = tmp_file.to_string_lossy().to_string();
    req.file_path = tmp_file_path.clone();

    let download_filename = format!("{}.ogpkg", sanitize_export_filename(&req.database));
    state.export_files.write().await.insert(export_id.clone(), (tmp_file_path, download_filename));

    let initial = ExportProgress {
        export_id: export_id.clone(),
        current_object: String::new(),
        object_index: 0,
        total_objects: 0,
        rows_exported: 0,
        total_rows: None,
        status: ExportStatus::Running,
        error: None,
        preparing: true,
    };
    let initial_json = serde_json::to_string(&initial).map_err(|e| AppError::from(e.to_string()))?;
    let (tx, _) = tokio::sync::watch::channel(initial_json);
    let channel_key = export_channel_key(&export_id);
    state.table_import_channels.write().await.insert(channel_key.clone(), tx.clone());

    let app = state.app.clone();
    let state_clone = state.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancelled_progress = cancelled.clone();

    tokio::spawn(async move {
        let result = og_package::export_og_package_core(&app, &req, |progress| {
            if matches!(progress.status, ExportStatus::Cancelled) {
                cancelled_progress.store(true, Ordering::SeqCst);
            }
            if let Ok(json) = serde_json::to_string(&progress) {
                tx.send_replace(json);
            }
        })
        .await;

        let client_session_id = og_package::og_package_export_client_session_id(&req.export_id);
        let _ = app.close_client_session_pool(&req.connection_id, Some(&req.database), &client_session_id).await;

        let is_cancelled =
            cancelled.load(Ordering::SeqCst) || result.as_ref().err().map(|e| e.contains("cancelled")).unwrap_or(false);

        match (&result, is_cancelled) {
            (_, true) => {
                let _ = tokio::fs::remove_file(&req.file_path).await;
                state_clone.export_files.write().await.remove(&req.export_id);
            }
            (Err(e), false) => {
                let _ = tokio::fs::remove_file(&req.file_path).await;
                state_clone.export_files.write().await.remove(&req.export_id);
                let progress = ExportProgress {
                    export_id: req.export_id.clone(),
                    current_object: String::new(),
                    object_index: 0,
                    total_objects: 0,
                    rows_exported: 0,
                    total_rows: None,
                    status: ExportStatus::Error,
                    error: Some(e.clone()),
                    preparing: false,
                };
                if let Ok(json) = serde_json::to_string(&progress) {
                    tx.send_replace(json);
                }
            }
            (Ok(()), false) => {}
        }

        og_package::clear_og_package_export_cancelled(&req.export_id).await;
        schedule_channel_cleanup(state_clone, channel_key);
    });

    Ok(Json(serde_json::json!({ "exportId": export_id })))
}

pub async fn og_package_export_progress(
    State(state): State<Arc<WebState>>,
    Path(export_id): Path<String>,
) -> Result<Sse<impl Stream<Item = Result<Event, std::convert::Infallible>>>, AppError> {
    let key = export_channel_key(&export_id);
    let channels = state.table_import_channels.read().await;
    let tx = channels.get(&key).ok_or_else(|| AppError::from("Export not found".to_string()))?;
    let rx = tx.subscribe();
    drop(channels);
    Ok(crate::sse::sse_from_watch(rx))
}

pub async fn cancel_og_package_export(
    State(_state): State<Arc<WebState>>,
    Json(req): Json<CancelOgPackageExportRequest>,
) -> Json<serde_json::Value> {
    og_package::set_og_package_export_cancelled(&req.export_id).await;
    Json(serde_json::json!({ "cancelled": true }))
}

pub async fn og_package_export_download(
    State(state): State<Arc<WebState>>,
    Path(export_id): Path<String>,
) -> Result<Response, AppError> {
    let (file_path, download_filename) = state
        .export_files
        .write()
        .await
        .remove(&export_id)
        .ok_or_else(|| AppError::from("Export file not found".to_string()))?;

    let data = tokio::fs::read(&file_path).await.map_err(|e| AppError::from(e.to_string()))?;
    let _ = tokio::fs::remove_file(&file_path).await;

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{download_filename}\""))
        .body(Body::from(data))
        .map_err(|e| AppError::from(e.to_string()))
}

pub async fn upload_og_package(
    State(state): State<Arc<WebState>>,
    mut multipart: Multipart,
) -> Result<Json<serde_json::Value>, AppError> {
    let tmp_dir = ogpkg_upload_dir(&state.data_dir);
    std::fs::create_dir_all(&tmp_dir).map_err(|e| AppError::from(e.to_string()))?;
    cleanup_expired_uploads(&tmp_dir, Duration::from_secs(24 * 60 * 60));

    while let Some(mut field) = multipart.next_field().await.map_err(|e| AppError::from(e.to_string()))? {
        if field.name() != Some("file") {
            continue;
        }
        let file_name = field.file_name().unwrap_or("package.ogpkg").to_string();
        let upload_id = uuid::Uuid::new_v4().to_string();
        let file_path = safe_uploaded_ogpkg_path(&tmp_dir, &file_name, &upload_id)?;

        let mut file = tokio::fs::File::create(&file_path).await.map_err(|e| AppError::from(e.to_string()))?;
        let mut uploaded_bytes = 0usize;
        let write_result = async {
            while let Some(chunk) = field.next().await {
                let chunk = chunk.map_err(|e| AppError::from(e.to_string()))?;
                uploaded_bytes = uploaded_bytes.saturating_add(chunk.len());
                if uploaded_bytes > MAX_OG_PACKAGE_UPLOAD_BYTES {
                    return Err(AppError::from(format!(
                        "File too large: {uploaded_bytes} bytes received (max {MAX_OG_PACKAGE_UPLOAD_BYTES} bytes)"
                    )));
                }
                file.write_all(&chunk).await.map_err(|e| AppError::from(e.to_string()))?;
            }
            file.flush().await.map_err(|e| AppError::from(e.to_string()))
        }
        .await;
        drop(file);

        if let Err(err) = write_result {
            let _ = tokio::fs::remove_file(&file_path).await;
            return Err(err);
        }

        let canonical = file_path.canonicalize().unwrap_or(file_path);
        return Ok(Json(serde_json::json!({
            "filePath": canonical.to_string_lossy().to_string(),
        })));
    }

    Err(AppError::from("No file uploaded".to_string()))
}

pub async fn release_og_package_upload(
    State(state): State<Arc<WebState>>,
    Json(req): Json<ReleaseOgPackageUploadRequest>,
) -> Json<serde_json::Value> {
    let released = match validated_uploaded_ogpkg_path(&state.data_dir, &req.file_path) {
        Ok(file_path) => tokio::fs::remove_file(file_path).await.is_ok(),
        Err(_) => false,
    };
    Json(serde_json::json!({ "released": released }))
}

pub async fn inspect_og_package(
    State(state): State<Arc<WebState>>,
    Json(body): Json<InspectOgPackageWrapper>,
) -> Result<Json<serde_json::Value>, AppError> {
    let mut req = body.request;
    let file_path = validated_uploaded_ogpkg_path(&state.data_dir, &req.file_path)?;
    req.file_path = file_path.to_string_lossy().to_string();
    let result = og_package::inspect_og_package_core(&state.app, &req).await.map_err(AppError::from)?;
    serde_json::to_value(result).map(Json).map_err(|e| AppError::from(e.to_string()))
}

pub async fn start_og_package_import(
    State(state): State<Arc<WebState>>,
    Json(body): Json<StartOgPackageImportWrapper>,
) -> Result<Json<serde_json::Value>, AppError> {
    let mut req = body.request;
    let file_path = validated_uploaded_ogpkg_path(&state.data_dir, &req.file_path)?;
    req.file_path = file_path.to_string_lossy().to_string();

    if let Some(name) = ogdeveloper_core::query::connection_readonly_name(&state.app, &req.connection_id).await {
        return Err(AppError::from(format!(
            "Read-only mode: connection '{}' has read-only protection enabled. Import blocked.",
            name
        )));
    }

    let import_id = req.import_id.clone();
    let initial = OgPackageImportProgress {
        import_id: import_id.clone(),
        phase: OgPackageImportPhase::Preparing,
        current_table: String::new(),
        table_index: 0,
        total_tables: req.tables.len(),
        rows_imported: 0,
        total_rows: 0,
        error: None,
        table_results: Vec::new(),
    };
    let initial_json = serde_json::to_string(&initial).map_err(|e| AppError::from(e.to_string()))?;
    let (tx, _) = tokio::sync::watch::channel(initial_json);
    let channel_key = import_channel_key(&import_id);
    state.table_import_channels.write().await.insert(channel_key.clone(), tx.clone());

    let app = state.app.clone();
    let state_clone = state.clone();

    tokio::spawn(async move {
        let result = og_package::import_og_package_core(&app, &req, |progress| {
            if let Ok(json) = serde_json::to_string(&progress) {
                tx.send_replace(json);
            }
        })
        .await;

        let client_session_id = og_package::og_package_import_client_session_id(&req.import_id);
        let _ = app.close_client_session_pool(&req.connection_id, Some(&req.database), &client_session_id).await;

        if let Err(e) = result {
            let progress = OgPackageImportProgress {
                import_id: req.import_id.clone(),
                phase: OgPackageImportPhase::Error,
                current_table: String::new(),
                table_index: 0,
                total_tables: 0,
                rows_imported: 0,
                total_rows: 0,
                error: Some(e),
                table_results: Vec::new(),
            };
            if let Ok(json) = serde_json::to_string(&progress) {
                tx.send_replace(json);
            }
        }

        og_package::clear_og_package_import_cancelled(&req.import_id).await;
        schedule_channel_cleanup(state_clone, channel_key);
    });

    Ok(Json(serde_json::json!({ "importId": import_id })))
}

pub async fn og_package_import_progress(
    State(state): State<Arc<WebState>>,
    Path(import_id): Path<String>,
) -> Result<Sse<impl Stream<Item = Result<Event, std::convert::Infallible>>>, AppError> {
    let key = import_channel_key(&import_id);
    let channels = state.table_import_channels.read().await;
    let tx = channels.get(&key).ok_or_else(|| AppError::from("Import not found".to_string()))?;
    let rx = tx.subscribe();
    drop(channels);
    Ok(crate::sse::sse_from_watch(rx))
}

pub async fn cancel_og_package_import(
    State(_state): State<Arc<WebState>>,
    Json(req): Json<CancelOgPackageImportRequest>,
) -> Json<serde_json::Value> {
    og_package::set_og_package_import_cancelled(&req.import_id).await;
    Json(serde_json::json!({ "cancelled": true }))
}
