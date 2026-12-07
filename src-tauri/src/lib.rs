mod split;

use split::{FileInfo, SplitRequest, SplitResult};
use std::sync::Mutex;
use tauri::ipc::Channel;

#[tauri::command]
async fn inspect_file(path: String) -> Result<FileInfo, String> {
    tauri::async_runtime::spawn_blocking(move || split::inspect(&path))
        .await
        .map_err(|error| format!("统计任务失败：{error}"))?
}

#[tauri::command]
async fn split_file(request: SplitRequest, progress: Channel<u64>) -> Result<SplitResult, String> {
    static SPLIT_LOCK: Mutex<()> = Mutex::new(());
    tauri::async_runtime::spawn_blocking(move || {
        let _lock = SPLIT_LOCK.try_lock().map_err(|_| "已有分割任务正在运行")?;
        split::run(request, |rows| {
            let _ = progress.send(rows);
        })
    })
    .await
    .map_err(|error| format!("分割任务失败：{error}"))?
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            #[cfg(desktop)]
            configure_tray(app)?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![inspect_file, split_file])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(desktop)]
fn configure_tray(app: &tauri::App) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem};
    use tauri::{Manager, WebviewWindowBuilder};

    if let Some(tray) = app.tray_by_id("split-assistant") {
        let open = MenuItem::with_id(app, "tray-open", "显示窗口", true, None::<&str>)?;
        tray.set_menu(Some(Menu::with_items(app, &[&open])?))?;
        tray.on_menu_event(|app, event| {
            if event.id().as_ref() == "tray-open" {
                let window = app.get_webview_window("main").or_else(|| {
                    let config = app
                        .config()
                        .app
                        .windows
                        .iter()
                        .find(|window| window.label == "main")?;
                    WebviewWindowBuilder::from_config(app, config)
                        .ok()?
                        .build()
                        .ok()
                });
                if let Some(window) = window {
                    let _ = window.unminimize();
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            }
        });
    }
    Ok(())
}
