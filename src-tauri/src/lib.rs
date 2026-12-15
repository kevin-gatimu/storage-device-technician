pub mod storage;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use storage::{
    PlatformCapabilities, StorageDevice,
    verify::{OsBlockDevice, VerifyMode, VerifyProgressEvent, VerifyReport, run_verify},
};

struct VerifyCancelState(Arc<AtomicBool>);

#[tauri::command]
fn get_platform_capabilities() -> PlatformCapabilities {
    storage::platform_capabilities()
}

#[tauri::command]
fn list_storage_devices() -> Result<Vec<StorageDevice>, String> {
    storage::discovery::discover_devices()
}

#[tauri::command]
async fn start_verify_device(
    device: StorageDevice,
    mode: VerifyMode,
    on_event: tauri::ipc::Channel<VerifyProgressEvent>,
    state: tauri::State<'_, VerifyCancelState>,
) -> Result<VerifyReport, String> {
    storage::assert_destructive_allowed(&device)?;
    state.0.store(false, Ordering::SeqCst);
    let cancel = Arc::clone(&state.0);

    tauri::async_runtime::spawn_blocking(move || {
        let mut block_dev = OsBlockDevice::open(&device)?;
        run_verify(&device, &mut block_dev, mode, &cancel, |evt| {
            if let Err(err) = on_event.send(evt) {
                eprintln!("Verify progress channel closed: {err}");
            }
        })
    })
    .await
    .map_err(|err| format!("Verify worker task failed: {err}"))?
}

#[tauri::command]
fn cancel_verify_operation(state: tauri::State<'_, VerifyCancelState>) -> bool {
    state.0.store(true, Ordering::SeqCst);
    true
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .manage(VerifyCancelState(Arc::new(AtomicBool::new(false))))
        .invoke_handler(tauri::generate_handler![
            get_platform_capabilities,
            list_storage_devices,
            start_verify_device,
            cancel_verify_operation
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
