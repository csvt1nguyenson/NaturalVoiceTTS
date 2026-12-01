mod backend;

use tauri::Manager;

// Thông báo Windows có nút Open/Close, chỉ gửi khi người dùng đang không ở cửa sổ app.
#[tauri::command]
fn notify_user(app: tauri::AppHandle, title: String, body: String) -> Result<(), String> {
    let Some(win) = app.get_webview_window("main") else { return Ok(()) };
    if win.is_focused().unwrap_or(false) {
        return Ok(());
    }
    #[cfg(windows)]
    {
        use tauri_winrt_notification::{Scenario, Toast};
        // AUMID = identifier, bộ cài NSIS gắn sẵn vào shortcut.
        Toast::new(&app.config().identifier)
            .title(&title)
            .text1(&body)
            .scenario(Scenario::Reminder) // giữ trên màn hình tới khi bấm
            .add_button("Open", "open")
            .add_button("Close", "close")
            .on_activated(move |action| {
                // None = bấm vào thân thông báo. Close chỉ tắt thông báo.
                if action.as_deref() != Some("close") {
                    let _ = win.show();
                    let _ = win.unminimize();
                    let _ = win.set_focus();
                }
                Ok(())
            })
            .show()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .invoke_handler(tauri::generate_handler![backend::api, notify_user])
        .setup(|app| {
            let backend = backend::Backend::new(app.handle());
            app.manage(backend);
            // Mở cửa sổ theo ~85% màn hình chính và căn giữa, để hợp với mọi độ phân giải.
            if let Some(win) = app.get_webview_window("main") {
                if let Ok(Some(monitor)) = win.current_monitor() {
                    let size = monitor.size();
                    let scale = monitor.scale_factor();
                    let w = ((size.width as f64 / scale) * 0.85).clamp(1100.0, 2200.0);
                    let h = ((size.height as f64 / scale) * 0.85).clamp(720.0, 1400.0);
                    let _ = win.set_size(tauri::LogicalSize::new(w, h));
                    let _ = win.center();
                }
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running NaturalVoice Desktop");
}
