pub mod storage;

use storage::{PlatformCapabilities, StorageDevice};

#[tauri::command]
fn get_platform_capabilities() -> PlatformCapabilities {
    storage::platform_capabilities()
}

#[tauri::command]
fn list_storage_devices() -> Result<Vec<StorageDevice>, String> {
    storage::discovery::discover_devices()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            get_platform_capabilities,
            list_storage_devices
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
