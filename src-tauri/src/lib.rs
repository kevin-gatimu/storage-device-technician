pub mod storage;

use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use storage::{
    PlatformCapabilities, StorageDevice,
    benchmark::{BenchmarkConfig, BenchmarkProgressEvent, BenchmarkReport, run_benchmark},
    bootable::{
        BootableProgressEvent, BootableWindowsReport, BootableWindowsRequest, WindowsImageInfo,
        inspect_windows_image as inspect_windows_image_info, run_create_bootable_windows_disk,
        validate_bootable_request,
    },
    format::{FormatRequest, OperationResult, format_device, validate_format_request},
    health::{DeviceHealthReport, inspect_device_health as inspect_storage_device_health},
    imaging::{
        ImageProgressEvent, ImageReport,
        files::{FileBackupProgressEvent, FileBackupReport, run_folder_backup, run_folder_restore},
        path_is_on_device_mounts, run_backup, run_restore,
    },
    partition::{
        PartitionScheme, PartitionTableInfo, initialize_device_partition_table,
        inspect_block_device,
    },
    recovery::{
        RecoverableFile, RecoveryExtractReport, RecoveryProgressEvent, RecoveryScanReport,
        extract_carved_files, scan_block_device,
    },
    verify::{OsBlockDevice, VerifyMode, VerifyProgressEvent, VerifyReport, run_verify},
    wipe::{WipeMode, WipeProgressEvent, WipeReport, run_restore_soft_clean, run_wipe},
};

struct VerifyCancelState(Arc<AtomicBool>);
struct BenchmarkCancelState(Arc<AtomicBool>);
struct ImageCancelState(Arc<AtomicBool>);
struct RecoveryCancelState(Arc<AtomicBool>);
struct WipeCancelState(Arc<AtomicBool>);
struct BootableCancelState(Arc<AtomicBool>);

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

#[tauri::command]
async fn start_disk_backup(
    device: StorageDevice,
    output_path: String,
    verify_checksum: bool,
    on_event: tauri::ipc::Channel<ImageProgressEvent>,
    state: tauri::State<'_, ImageCancelState>,
) -> Result<ImageReport, String> {
    if output_path.trim().is_empty() {
        return Err("Backup output path cannot be empty".to_string());
    }
    if path_is_on_device_mounts(&output_path, &device.mount_points) {
        return Err(format!(
            "Refusing backup: output path '{output_path}' is located on source device '{}'",
            device.id
        ));
    }

    state.0.store(false, Ordering::SeqCst);
    let cancel = Arc::clone(&state.0);

    tauri::async_runtime::spawn_blocking(move || {
        let mut block_dev = OsBlockDevice::open_read_only(&device)?;
        run_backup(
            &device,
            &mut block_dev,
            Path::new(&output_path),
            verify_checksum,
            &cancel,
            |evt| {
                if let Err(err) = on_event.send(evt) {
                    eprintln!("Backup progress channel closed: {err}");
                }
            },
        )
    })
    .await
    .map_err(|err| format!("Backup worker task failed: {err}"))?
}

#[tauri::command]
async fn start_disk_restore(
    device: StorageDevice,
    input_path: String,
    expected_sha256: Option<String>,
    on_event: tauri::ipc::Channel<ImageProgressEvent>,
    state: tauri::State<'_, ImageCancelState>,
) -> Result<ImageReport, String> {
    storage::assert_destructive_allowed(&device)?;
    state.0.store(false, Ordering::SeqCst);
    let cancel = Arc::clone(&state.0);

    tauri::async_runtime::spawn_blocking(move || {
        let mut block_dev = OsBlockDevice::open(&device)?;
        run_restore(
            &device,
            &mut block_dev,
            Path::new(&input_path),
            expected_sha256.as_deref(),
            &cancel,
            |evt| {
                if let Err(err) = on_event.send(evt) {
                    eprintln!("Restore progress channel closed: {err}");
                }
            },
        )
    })
    .await
    .map_err(|err| format!("Restore worker task failed: {err}"))?
}

#[tauri::command]
fn cancel_image_operation(state: tauri::State<'_, ImageCancelState>) -> bool {
    state.0.store(true, Ordering::SeqCst);
    true
}

#[tauri::command]
async fn start_folder_backup(
    source_dir: String,
    destination_dir: String,
    verify_checksums: bool,
    on_event: tauri::ipc::Channel<FileBackupProgressEvent>,
    state: tauri::State<'_, ImageCancelState>,
) -> Result<FileBackupReport, String> {
    if source_dir.trim().is_empty() {
        return Err("Source folder path cannot be empty".to_string());
    }
    if destination_dir.trim().is_empty() {
        return Err("Destination folder path cannot be empty".to_string());
    }

    state.0.store(false, Ordering::SeqCst);
    let cancel = Arc::clone(&state.0);

    tauri::async_runtime::spawn_blocking(move || {
        run_folder_backup(
            Path::new(&source_dir),
            Path::new(&destination_dir),
            verify_checksums,
            &cancel,
            |evt| {
                if let Err(err) = on_event.send(evt) {
                    eprintln!("Folder backup progress channel closed: {err}");
                }
            },
        )
    })
    .await
    .map_err(|err| format!("Folder backup worker task failed: {err}"))?
}

#[tauri::command]
async fn start_folder_restore(
    backup_dir: String,
    target_dir: String,
    overwrite_existing: bool,
    verify_checksums: bool,
    on_event: tauri::ipc::Channel<FileBackupProgressEvent>,
    state: tauri::State<'_, ImageCancelState>,
) -> Result<FileBackupReport, String> {
    if backup_dir.trim().is_empty() {
        return Err("Backup folder path cannot be empty".to_string());
    }
    if target_dir.trim().is_empty() {
        return Err("Target folder path cannot be empty".to_string());
    }

    state.0.store(false, Ordering::SeqCst);
    let cancel = Arc::clone(&state.0);

    tauri::async_runtime::spawn_blocking(move || {
        run_folder_restore(
            Path::new(&backup_dir),
            Path::new(&target_dir),
            overwrite_existing,
            verify_checksums,
            &cancel,
            |evt| {
                if let Err(err) = on_event.send(evt) {
                    eprintln!("Folder restore progress channel closed: {err}");
                }
            },
        )
    })
    .await
    .map_err(|err| format!("Folder restore worker task failed: {err}"))?
}

#[tauri::command]
async fn start_wipe_device(
    device: StorageDevice,
    mode: WipeMode,
    backup_path: Option<String>,
    on_event: tauri::ipc::Channel<WipeProgressEvent>,
    state: tauri::State<'_, WipeCancelState>,
) -> Result<WipeReport, String> {
    storage::assert_destructive_allowed(&device)?;
    if mode == WipeMode::SoftClean {
        let trimmed = backup_path.as_deref().unwrap_or("").trim();
        if trimmed.is_empty() {
            return Err("Soft-clean requires a backup file path".to_string());
        }
        if path_is_on_device_mounts(trimmed, &device.mount_points) {
            return Err(format!(
                "Refusing soft-clean: backup path '{trimmed}' is located on target device '{}'",
                device.id
            ));
        }
    }

    state.0.store(false, Ordering::SeqCst);
    let cancel = Arc::clone(&state.0);

    tauri::async_runtime::spawn_blocking(move || {
        let mut block_dev = OsBlockDevice::open(&device)?;
        run_wipe(
            &device,
            &mut block_dev,
            mode,
            backup_path.as_deref().map(Path::new),
            &cancel,
            |evt| {
                if let Err(err) = on_event.send(evt) {
                    eprintln!("Wipe progress channel closed: {err}");
                }
            },
        )
    })
    .await
    .map_err(|err| format!("Wipe worker task failed: {err}"))?
}

#[tauri::command]
async fn restore_soft_clean(
    device: StorageDevice,
    backup_path: String,
) -> Result<WipeReport, String> {
    storage::assert_destructive_allowed(&device)?;

    tauri::async_runtime::spawn_blocking(move || {
        let mut block_dev = OsBlockDevice::open(&device)?;
        run_restore_soft_clean(&device, &mut block_dev, Path::new(&backup_path))
    })
    .await
    .map_err(|err| format!("Soft-clean restore task failed: {err}"))?
}

#[tauri::command]
fn cancel_wipe_operation(state: tauri::State<'_, WipeCancelState>) -> bool {
    state.0.store(true, Ordering::SeqCst);
    true
}

#[tauri::command]
async fn scan_deleted_files(
    device: StorageDevice,
    file_types: Vec<String>,
    max_results: u32,
    on_event: tauri::ipc::Channel<RecoveryProgressEvent>,
    state: tauri::State<'_, RecoveryCancelState>,
) -> Result<RecoveryScanReport, String> {
    state.0.store(false, Ordering::SeqCst);
    let cancel = Arc::clone(&state.0);

    tauri::async_runtime::spawn_blocking(move || {
        let mut block_dev = OsBlockDevice::open_read_only(&device)?;
        scan_block_device(
            &device,
            &mut block_dev,
            &file_types,
            max_results,
            &cancel,
            |evt| {
                if let Err(err) = on_event.send(evt) {
                    eprintln!("Recovery scan progress channel closed: {err}");
                }
            },
        )
    })
    .await
    .map_err(|err| format!("Recovery scan worker task failed: {err}"))?
}

#[tauri::command]
async fn recover_carved_files(
    device: StorageDevice,
    items: Vec<RecoverableFile>,
    output_dir: String,
) -> Result<RecoveryExtractReport, String> {
    let trimmed = output_dir.trim();
    if trimmed.is_empty() {
        return Err("Recovery output directory cannot be empty".to_string());
    }
    if path_is_on_device_mounts(trimmed, &device.mount_points) {
        return Err(format!(
            "Refusing recovery extraction: output directory '{trimmed}' is located on source device '{}'",
            device.id
        ));
    }

    let out_dir = output_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut block_dev = OsBlockDevice::open_read_only(&device)?;
        extract_carved_files(&device, &mut block_dev, &items, Path::new(&out_dir))
    })
    .await
    .map_err(|err| format!("Recovery extraction task failed: {err}"))?
}

#[tauri::command]
fn cancel_recovery_operation(state: tauri::State<'_, RecoveryCancelState>) -> bool {
    state.0.store(true, Ordering::SeqCst);
    true
}

#[tauri::command]
async fn inspect_device_health(device: StorageDevice) -> Result<DeviceHealthReport, String> {
    tauri::async_runtime::spawn_blocking(move || inspect_storage_device_health(&device))
        .await
        .map_err(|err| format!("Device health inspection task failed: {err}"))?
}

#[tauri::command]
async fn inspect_windows_image(image_path: String) -> Result<WindowsImageInfo, String> {
    tauri::async_runtime::spawn_blocking(move || inspect_windows_image_info(&image_path))
        .await
        .map_err(|err| format!("Windows image inspection task failed: {err}"))?
}

#[tauri::command]
async fn create_bootable_windows_disk(
    device: StorageDevice,
    request: BootableWindowsRequest,
    on_event: tauri::ipc::Channel<BootableProgressEvent>,
    state: tauri::State<'_, BootableCancelState>,
) -> Result<BootableWindowsReport, String> {
    storage::assert_destructive_allowed(&device)?;
    validate_bootable_request(&device, &request)?;
    state.0.store(false, Ordering::SeqCst);
    let cancel = Arc::clone(&state.0);

    tauri::async_runtime::spawn_blocking(move || {
        run_create_bootable_windows_disk(&device, &request, &cancel, |evt| {
            if let Err(err) = on_event.send(evt) {
                eprintln!("Bootable progress channel closed: {err}");
            }
        })
    })
    .await
    .map_err(|err| format!("Bootable Windows disk worker task failed: {err}"))?
}

#[tauri::command]
fn cancel_bootable_operation(state: tauri::State<'_, BootableCancelState>) -> bool {
    state.0.store(true, Ordering::SeqCst);
    true
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .manage(VerifyCancelState(Arc::new(AtomicBool::new(false))))
        .manage(BenchmarkCancelState(Arc::new(AtomicBool::new(false))))
        .manage(ImageCancelState(Arc::new(AtomicBool::new(false))))
        .manage(RecoveryCancelState(Arc::new(AtomicBool::new(false))))
        .manage(WipeCancelState(Arc::new(AtomicBool::new(false))))
        .manage(BootableCancelState(Arc::new(AtomicBool::new(false))))
        .invoke_handler(tauri::generate_handler![
            get_platform_capabilities,
            list_storage_devices,
            start_verify_device,
            cancel_verify_operation,
            start_speed_benchmark,
            cancel_benchmark_operation,
            inspect_partition_table,
            initialize_partition_table,
            format_storage_device,
            start_disk_backup,
            start_disk_restore,
            start_folder_backup,
            start_folder_restore,
            cancel_image_operation,
            start_wipe_device,
            restore_soft_clean,
            cancel_wipe_operation,
            scan_deleted_files,
            recover_carved_files,
            cancel_recovery_operation,
            inspect_device_health,
            inspect_windows_image,
            create_bootable_windows_disk,
            cancel_bootable_operation
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
