use std::sync::Arc;
use tauri::{AppHandle, Emitter, State};

use crate::commands::connection::AppState;

pub use ogdeveloper_core::database_export::{ExportProgress, ExportStatus};
pub use ogdeveloper_core::og_package::{
    OgPackageExportRequest, OgPackageImportPhase, OgPackageImportProgress, OgPackageImportRequest,
    OgPackageInspectRequest, OgPackageInspectResult,
};

fn emit_export_progress(app: &AppHandle, progress: ExportProgress) {
    let _ = app.emit("og-package-export-progress", progress);
}

fn emit_import_progress(app: &AppHandle, progress: OgPackageImportProgress) {
    let _ = app.emit("og-package-import-progress", progress);
}

#[tauri::command]
pub async fn export_og_package(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    request: OgPackageExportRequest,
) -> Result<(), String> {
    let state = state.inner().clone();
    let export_id = request.export_id.clone();

    tokio::spawn(async move {
        let result = ogdeveloper_core::og_package::export_og_package_core(&state, &request, |progress| {
            emit_export_progress(&app, progress);
        })
        .await;

        let client_session_id = ogdeveloper_core::og_package::og_package_export_client_session_id(&export_id);
        let _ =
            state.close_client_session_pool(&request.connection_id, Some(&request.database), &client_session_id).await;

        if let Err(e) = result {
            emit_export_progress(
                &app,
                ExportProgress {
                    export_id: export_id.clone(),
                    current_object: String::new(),
                    object_index: 0,
                    total_objects: 0,
                    rows_exported: 0,
                    total_rows: None,
                    status: ExportStatus::Error,
                    error: Some(e),
                    preparing: false,
                },
            );
        }

        ogdeveloper_core::og_package::clear_og_package_export_cancelled(&export_id).await;
    });

    Ok(())
}

#[tauri::command]
pub async fn cancel_og_package_export(export_id: String) -> Result<(), String> {
    ogdeveloper_core::og_package::set_og_package_export_cancelled(&export_id).await;
    Ok(())
}

#[tauri::command]
pub async fn inspect_og_package(
    state: State<'_, Arc<AppState>>,
    request: OgPackageInspectRequest,
) -> Result<OgPackageInspectResult, String> {
    ogdeveloper_core::og_package::inspect_og_package_core(&state, &request).await
}

#[tauri::command]
pub async fn import_og_package(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    request: OgPackageImportRequest,
) -> Result<(), String> {
    if let Some(name) = ogdeveloper_core::query::connection_readonly_name(&state, &request.connection_id).await {
        return Err(format!("Read-only mode: connection '{}' has read-only protection enabled. Import blocked.", name));
    }

    let state = state.inner().clone();
    let import_id = request.import_id.clone();

    tokio::spawn(async move {
        let result = ogdeveloper_core::og_package::import_og_package_core(&state, &request, |progress| {
            emit_import_progress(&app, progress);
        })
        .await;

        let client_session_id = ogdeveloper_core::og_package::og_package_import_client_session_id(&import_id);
        let _ =
            state.close_client_session_pool(&request.connection_id, Some(&request.database), &client_session_id).await;

        if let Err(e) = result {
            emit_import_progress(
                &app,
                OgPackageImportProgress {
                    import_id: import_id.clone(),
                    phase: OgPackageImportPhase::Error,
                    current_table: String::new(),
                    table_index: 0,
                    total_tables: 0,
                    rows_imported: 0,
                    total_rows: 0,
                    error: Some(e),
                    table_results: Vec::new(),
                },
            );
        }

        ogdeveloper_core::og_package::clear_og_package_import_cancelled(&import_id).await;
    });

    Ok(())
}

#[tauri::command]
pub async fn cancel_og_package_import(import_id: String) -> Result<(), String> {
    ogdeveloper_core::og_package::set_og_package_import_cancelled(&import_id).await;
    Ok(())
}
