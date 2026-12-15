pub mod storage;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use storage::{
    PlatformCapabilities, StorageDevice,
    benchmark::{BenchmarkConfig, BenchmarkProgressEvent, BenchmarkReport, run_benchmark},
    format::{FormatRequest, OperationResult, format_device, validate_format_request},
    partition::{
        PartitionScheme, PartitionTableInfo, initialize_device_partition_table,
        inspect_block_device,
    },
    verify::{OsBlockDevice, VerifyMode, VerifyProgressEvent, VerifyReport, run_verify},
};

struct VerifyCancelState(Arc<AtomicBool>);
struct BenchmarkCancelState(Arc<AtomicBool>);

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

#[tauri::command]
async fn start_speed_benchmark(
    device: StorageDevice,
    config: BenchmarkConfig,
    on_event: tauri::ipc::Channel<BenchmarkProgressEvent>,
    state: tauri::State<'_, BenchmarkCancelState>,
) -> Result<BenchmarkReport, String> {
    if config.include_writes {
        storage::assert_destructive_allowed(&device)?;
    }
    state.0.store(false, Ordering::SeqCst);
    let cancel = Arc::clone(&state.0);

    tauri::async_runtime::spawn_blocking(move || {
        let mut block_dev = if config.include_writes {
            OsBlockDevice::open(&device)?
        } else {
            OsBlockDevice::open_read_only(&device)?
        };
        run_benchmark(&device, &mut block_dev, config, &cancel, |evt| {
            if let Err(err) = on_event.send(evt) {
                eprintln!("Benchmark progress channel closed: {err}");
            }
        })
    })
    .await
    .map_err(|err| format!("Benchmark worker task failed: {err}"))?
}

#[tauri::command]
fn cancel_benchmark_operation(state: tauri::State<'_, BenchmarkCancelState>) -> bool {
    state.0.store(true, Ordering::SeqCst);
    true
}

#[tauri::command]
async fn inspect_partition_table(device: StorageDevice) -> Result<PartitionTableInfo, String> {
    let device_id = device.id.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut block_dev = OsBlockDevice::open_read_only(&device)?;
        inspect_block_device(&device_id, &mut block_dev)
    })
    .await
    .map_err(|err| format!("Partition inspection task failed: {err}"))?
}

#[tauri::command]
async fn initialize_partition_table(
    device: StorageDevice,
    scheme: PartitionScheme,
) -> Result<OperationResult, String> {
    storage::assert_destructive_allowed(&device)?;
    if scheme == PartitionScheme::Raw {
        return Err(
            "Cannot initialize a partition table as 'raw'; choose 'gpt' or 'mbr'".to_string(),
        );
    }

    tauri::async_runtime::spawn_blocking(move || initialize_device_partition_table(&device, scheme))
        .await
        .map_err(|err| format!("Partition initialization task failed: {err}"))?
}

#[tauri::command]
async fn format_storage_device(
    device: StorageDevice,
    request: FormatRequest,
) -> Result<OperationResult, String> {
    storage::assert_destructive_allowed(&device)?;
    validate_format_request(&device, &request)?;

    tauri::async_runtime::spawn_blocking(move || format_device(&device, &request))
        .await
        .map_err(|err| format!("Format worker task failed: {err}"))?
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .manage(VerifyCancelState(Arc::new(AtomicBool::new(false))))
        .manage(BenchmarkCancelState(Arc::new(AtomicBool::new(false))))
        .invoke_handler(tauri::generate_handler![
            get_platform_capabilities,
            list_storage_devices,
            start_verify_device,
            cancel_verify_operation,
            start_speed_benchmark,
            cancel_benchmark_operation,
            inspect_partition_table,
            initialize_partition_table,
            format_storage_device
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
