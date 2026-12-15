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
    jobs::{JobManager, JobSummary},
    partition::{
        PartitionScheme, PartitionTableInfo, enrich_partition_table_with_os,
        initialize_device_partition_table, inspect_block_device,
        ops::{
            BitLockerAction, ConvertAction, CreatePartitionRequest, PartitionMetadataRequest,
            QuickPartitionRequest, check_partition_filesystem as run_check_partition_filesystem,
            convert_partition_or_disk as run_convert_partition_or_disk,
            create_partition as run_create_partition, delete_partition as run_delete_partition,
            manage_bitlocker as run_manage_bitlocker, merge_partitions as run_merge_partitions,
            quick_partition_disk as run_quick_partition_disk,
            resize_partition as run_resize_partition, run_clone_block_device,
            update_partition_metadata as run_update_partition_metadata, validate_clone_request,
            validate_merge_request, validate_quick_partition, validate_resize_request,
        },
    },
    recovery::{
        RecoverableFile, RecoveryExtractReport, RecoveryProgressEvent, RecoveryScanReport,
        extract_carved_files,
        repair::{FileRepairReport, repair_corrupted_file as run_repair_corrupted_file},
        scan_block_device,
        wizard::{
            FilePreview, LostPartitionCandidate, RecycleBinItem, preview_block_file,
            restore_recycle_bin_items as run_restore_recycle_bin_items,
            scan_lost_partitions_block_device, scan_recycle_bin as run_scan_recycle_bin,
        },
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
fn list_active_jobs(jobs: tauri::State<'_, JobManager>) -> Vec<JobSummary> {
    jobs.list_active_jobs()
}

#[tauri::command]
fn cancel_job(job_id: String, jobs: tauri::State<'_, JobManager>) -> bool {
    jobs.cancel_job(&job_id)
}

#[tauri::command]
async fn start_verify_device(
    device: StorageDevice,
    mode: VerifyMode,
    on_event: tauri::ipc::Channel<VerifyProgressEvent>,
    jobs: tauri::State<'_, JobManager>,
) -> Result<VerifyReport, String> {
    storage::assert_destructive_allowed(&device)?;
    let lease = jobs.start_job("verify", &device.id, &device.name, "Verify Capacity", true)?;
    let cancel = lease.cancel_token();

    tauri::async_runtime::spawn_blocking(move || {
        let _lease = lease;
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
fn cancel_verify_operation(
    state: tauri::State<'_, VerifyCancelState>,
    jobs: tauri::State<'_, JobManager>,
) -> bool {
    state.0.store(true, Ordering::SeqCst);
    jobs.cancel_tool_jobs("verify");
    true
}

#[tauri::command]
async fn start_speed_benchmark(
    device: StorageDevice,
    config: BenchmarkConfig,
    on_event: tauri::ipc::Channel<BenchmarkProgressEvent>,
    jobs: tauri::State<'_, JobManager>,
) -> Result<BenchmarkReport, String> {
    if config.include_writes {
        storage::assert_destructive_allowed(&device)?;
    }
    let label = if config.include_writes {
        "Read/Write Speed Benchmark"
    } else {
        "Read Speed Benchmark"
    };
    let lease = jobs.start_job(
        "benchmark",
        &device.id,
        &device.name,
        label,
        config.include_writes,
    )?;
    let cancel = lease.cancel_token();

    tauri::async_runtime::spawn_blocking(move || {
        let _lease = lease;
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
fn cancel_benchmark_operation(
    state: tauri::State<'_, BenchmarkCancelState>,
    jobs: tauri::State<'_, JobManager>,
) -> bool {
    state.0.store(true, Ordering::SeqCst);
    jobs.cancel_tool_jobs("benchmark");
    true
}

#[tauri::command]
async fn inspect_partition_table(device: StorageDevice) -> Result<PartitionTableInfo, String> {
    let device_id = device.id.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut block_dev = OsBlockDevice::open_read_only(&device)?;
        let mut info = inspect_block_device(&device_id, &mut block_dev)?;
        enrich_partition_table_with_os(&device, &mut info);
        Ok(info)
    })
    .await
    .map_err(|err| format!("Partition inspection task failed: {err}"))?
}

#[tauri::command]
async fn create_partition(
    device: StorageDevice,
    request: CreatePartitionRequest,
    jobs: tauri::State<'_, JobManager>,
) -> Result<OperationResult, String> {
    storage::assert_destructive_allowed(&device)?;
    let lease = jobs.start_job(
        "partition",
        &device.id,
        &device.name,
        "Create Partition",
        true,
    )?;
    tauri::async_runtime::spawn_blocking(move || {
        let _lease = lease;
        run_create_partition(&device, &request)
    })
    .await
    .map_err(|err| format!("Create partition task failed: {err}"))?
}

#[tauri::command]
async fn delete_partition(
    device: StorageDevice,
    partition_index: u32,
    jobs: tauri::State<'_, JobManager>,
) -> Result<OperationResult, String> {
    storage::assert_destructive_allowed(&device)?;
    let lease = jobs.start_job(
        "partition",
        &device.id,
        &device.name,
        "Delete Partition",
        true,
    )?;
    tauri::async_runtime::spawn_blocking(move || {
        let _lease = lease;
        run_delete_partition(&device, partition_index)
    })
    .await
    .map_err(|err| format!("Delete partition task failed: {err}"))?
}

#[tauri::command]
async fn resize_partition(
    device: StorageDevice,
    partition_index: u32,
    new_size_bytes: u64,
    jobs: tauri::State<'_, JobManager>,
) -> Result<OperationResult, String> {
    validate_resize_request(&device, partition_index, new_size_bytes)?;
    let lease = jobs.start_job(
        "partition",
        &device.id,
        &device.name,
        "Resize Partition",
        true,
    )?;
    tauri::async_runtime::spawn_blocking(move || {
        let _lease = lease;
        run_resize_partition(&device, partition_index, new_size_bytes)
    })
    .await
    .map_err(|err| format!("Resize partition task failed: {err}"))?
}

#[tauri::command]
async fn merge_partitions(
    device: StorageDevice,
    primary_index: u32,
    secondary_index: u32,
    jobs: tauri::State<'_, JobManager>,
) -> Result<OperationResult, String> {
    validate_merge_request(&device, primary_index, secondary_index)?;
    let lease = jobs.start_job(
        "partition",
        &device.id,
        &device.name,
        "Merge Partitions",
        true,
    )?;
    tauri::async_runtime::spawn_blocking(move || {
        let _lease = lease;
        run_merge_partitions(&device, primary_index, secondary_index)
    })
    .await
    .map_err(|err| format!("Merge partitions task failed: {err}"))?
}

#[tauri::command]
async fn quick_partition_disk(
    device: StorageDevice,
    request: QuickPartitionRequest,
    jobs: tauri::State<'_, JobManager>,
) -> Result<OperationResult, String> {
    validate_quick_partition(&device, &request)?;
    let lease = jobs.start_job(
        "partition",
        &device.id,
        &device.name,
        "Quick Partition Disk",
        true,
    )?;
    tauri::async_runtime::spawn_blocking(move || {
        let _lease = lease;
        run_quick_partition_disk(&device, &request)
    })
    .await
    .map_err(|err| format!("Quick partition task failed: {err}"))?
}

#[tauri::command]
async fn update_partition_metadata(
    device: StorageDevice,
    request: PartitionMetadataRequest,
) -> Result<OperationResult, String> {
    tauri::async_runtime::spawn_blocking(move || run_update_partition_metadata(&device, &request))
        .await
        .map_err(|err| format!("Update partition metadata task failed: {err}"))?
}

#[tauri::command]
async fn check_partition_filesystem(
    device: StorageDevice,
    partition_index: u32,
    repair: bool,
) -> Result<OperationResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        run_check_partition_filesystem(&device, partition_index, repair)
    })
    .await
    .map_err(|err| format!("Check partition filesystem task failed: {err}"))?
}

#[tauri::command]
async fn convert_partition_or_disk(
    device: StorageDevice,
    action: ConvertAction,
    drive_letter: Option<String>,
) -> Result<OperationResult, String> {
    if matches!(action, ConvertAction::ToGpt | ConvertAction::ToMbr) {
        storage::assert_destructive_allowed(&device)?;
    }
    tauri::async_runtime::spawn_blocking(move || {
        run_convert_partition_or_disk(&device, action, drive_letter)
    })
    .await
    .map_err(|err| format!("Convert partition/disk task failed: {err}"))?
}

#[tauri::command]
async fn manage_bitlocker(
    drive_letter: String,
    action: BitLockerAction,
) -> Result<OperationResult, String> {
    tauri::async_runtime::spawn_blocking(move || run_manage_bitlocker(&drive_letter, action))
        .await
        .map_err(|err| format!("BitLocker task failed: {err}"))?
}

#[tauri::command]
async fn clone_disk_or_partition(
    source: StorageDevice,
    target: StorageDevice,
    on_event: tauri::ipc::Channel<ImageProgressEvent>,
    jobs: tauri::State<'_, JobManager>,
) -> Result<OperationResult, String> {
    validate_clone_request(&source, &target)?;
    let lease = jobs.start_job("partition", &target.id, &target.name, "Clone Disk", true)?;
    let cancel = lease.cancel_token();

    tauri::async_runtime::spawn_blocking(move || {
        let _lease = lease;
        let mut src = OsBlockDevice::open_read_only(&source)?;
        let mut dst = OsBlockDevice::open(&target)?;
        run_clone_block_device(&source, &target, &mut src, &mut dst, &cancel, |evt| {
            if let Err(err) = on_event.send(evt) {
                eprintln!("Clone progress channel closed: {err}");
            }
        })
    })
    .await
    .map_err(|err| format!("Clone worker task failed: {err}"))?
}

#[tauri::command]
async fn initialize_partition_table(
    device: StorageDevice,
    scheme: PartitionScheme,
    jobs: tauri::State<'_, JobManager>,
) -> Result<OperationResult, String> {
    storage::assert_destructive_allowed(&device)?;
    if scheme == PartitionScheme::Raw {
        return Err(
            "Cannot initialize a partition table as 'raw'; choose 'gpt' or 'mbr'".to_string(),
        );
    }

    let lease = jobs.start_job(
        "partition",
        &device.id,
        &device.name,
        "Initialize Partition Table",
        true,
    )?;
    tauri::async_runtime::spawn_blocking(move || {
        let _lease = lease;
        initialize_device_partition_table(&device, scheme)
    })
    .await
    .map_err(|err| format!("Partition initialization task failed: {err}"))?
}

#[tauri::command]
async fn format_storage_device(
    device: StorageDevice,
    request: FormatRequest,
    jobs: tauri::State<'_, JobManager>,
) -> Result<OperationResult, String> {
    storage::assert_destructive_allowed(&device)?;
    validate_format_request(&device, &request)?;
    let lease = jobs.start_job("format", &device.id, &device.name, "Format Volume", true)?;

    tauri::async_runtime::spawn_blocking(move || {
        let _lease = lease;
        format_device(&device, &request)
    })
    .await
    .map_err(|err| format!("Format worker task failed: {err}"))?
}

#[tauri::command]
async fn start_disk_backup(
    device: StorageDevice,
    output_path: String,
    verify_checksum: bool,
    on_event: tauri::ipc::Channel<ImageProgressEvent>,
    jobs: tauri::State<'_, JobManager>,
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

    let lease = jobs.start_job(
        "backup",
        &device.id,
        &device.name,
        "Disk Image Backup",
        false,
    )?;
    let cancel = lease.cancel_token();

    tauri::async_runtime::spawn_blocking(move || {
        let _lease = lease;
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
    jobs: tauri::State<'_, JobManager>,
) -> Result<ImageReport, String> {
    storage::assert_destructive_allowed(&device)?;
    let lease = jobs.start_job(
        "backup",
        &device.id,
        &device.name,
        "Disk Image Restore",
        true,
    )?;
    let cancel = lease.cancel_token();

    tauri::async_runtime::spawn_blocking(move || {
        let _lease = lease;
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
fn cancel_image_operation(
    state: tauri::State<'_, ImageCancelState>,
    jobs: tauri::State<'_, JobManager>,
) -> bool {
    state.0.store(true, Ordering::SeqCst);
    jobs.cancel_tool_jobs("backup");
    jobs.cancel_tool_jobs("partition");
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
    jobs: tauri::State<'_, JobManager>,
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

    let lease = jobs.start_job("wipe", &device.id, &device.name, "Wipe Device", true)?;
    let cancel = lease.cancel_token();

    tauri::async_runtime::spawn_blocking(move || {
        let _lease = lease;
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
    jobs: tauri::State<'_, JobManager>,
) -> Result<WipeReport, String> {
    storage::assert_destructive_allowed(&device)?;
    let lease = jobs.start_job("wipe", &device.id, &device.name, "Restore Soft-Clean", true)?;

    tauri::async_runtime::spawn_blocking(move || {
        let _lease = lease;
        let mut block_dev = OsBlockDevice::open(&device)?;
        run_restore_soft_clean(&device, &mut block_dev, Path::new(&backup_path))
    })
    .await
    .map_err(|err| format!("Soft-clean restore task failed: {err}"))?
}

#[tauri::command]
fn cancel_wipe_operation(
    state: tauri::State<'_, WipeCancelState>,
    jobs: tauri::State<'_, JobManager>,
) -> bool {
    state.0.store(true, Ordering::SeqCst);
    jobs.cancel_tool_jobs("wipe");
    true
}

#[tauri::command]
async fn scan_deleted_files(
    device: StorageDevice,
    file_types: Vec<String>,
    max_results: u32,
    on_event: tauri::ipc::Channel<RecoveryProgressEvent>,
    jobs: tauri::State<'_, JobManager>,
) -> Result<RecoveryScanReport, String> {
    let lease = jobs.start_job(
        "recovery",
        &device.id,
        &device.name,
        "Scan Deleted Files",
        false,
    )?;
    let cancel = lease.cancel_token();

    tauri::async_runtime::spawn_blocking(move || {
        let _lease = lease;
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
fn cancel_recovery_operation(
    state: tauri::State<'_, RecoveryCancelState>,
    jobs: tauri::State<'_, JobManager>,
) -> bool {
    state.0.store(true, Ordering::SeqCst);
    jobs.cancel_tool_jobs("recovery");
    true
}

#[tauri::command]
async fn scan_recycle_bin(drive_or_path: Option<String>) -> Result<Vec<RecycleBinItem>, String> {
    tauri::async_runtime::spawn_blocking(move || run_scan_recycle_bin(drive_or_path.as_deref()))
        .await
        .map_err(|err| format!("Recycle Bin scan task failed: {err}"))?
}

#[tauri::command]
async fn restore_recycle_bin_items(
    items: Vec<RecycleBinItem>,
    output_dir: String,
) -> Result<RecoveryExtractReport, String> {
    let trimmed = output_dir.trim();
    if trimmed.is_empty() {
        return Err("Restore output directory cannot be empty".to_string());
    }
    let out_dir = output_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        run_restore_recycle_bin_items(&items, Path::new(&out_dir))
    })
    .await
    .map_err(|err| format!("Recycle Bin restore task failed: {err}"))?
}

#[tauri::command]
async fn scan_lost_partitions(
    device: StorageDevice,
    on_event: tauri::ipc::Channel<RecoveryProgressEvent>,
    jobs: tauri::State<'_, JobManager>,
) -> Result<Vec<LostPartitionCandidate>, String> {
    let lease = jobs.start_job(
        "recovery",
        &device.id,
        &device.name,
        "Scan Lost Partitions",
        false,
    )?;
    let cancel = lease.cancel_token();

    tauri::async_runtime::spawn_blocking(move || {
        let _lease = lease;
        let mut block_dev = OsBlockDevice::open_read_only(&device)?;
        scan_lost_partitions_block_device(&device, &mut block_dev, &cancel, |evt| {
            if let Err(err) = on_event.send(evt) {
                eprintln!("Lost partition scan progress channel closed: {err}");
            }
        })
    })
    .await
    .map_err(|err| format!("Lost partition scan worker task failed: {err}"))?
}

#[tauri::command]
async fn preview_carved_file(
    device: StorageDevice,
    item: RecoverableFile,
) -> Result<FilePreview, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut block_dev = OsBlockDevice::open_read_only(&device)?;
        preview_block_file(&mut block_dev, &item)
    })
    .await
    .map_err(|err| format!("File preview task failed: {err}"))?
}

#[tauri::command]
async fn repair_corrupted_file(
    input_path: String,
    output_path: String,
) -> Result<FileRepairReport, String> {
    if input_path.trim().is_empty() {
        return Err("Input file path cannot be empty".to_string());
    }
    if output_path.trim().is_empty() {
        return Err("Output file path cannot be empty".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || {
        run_repair_corrupted_file(Path::new(&input_path), Path::new(&output_path))
    })
    .await
    .map_err(|err| format!("File repair task failed: {err}"))?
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
    jobs: tauri::State<'_, JobManager>,
) -> Result<BootableWindowsReport, String> {
    storage::assert_destructive_allowed(&device)?;
    validate_bootable_request(&device, &request)?;
    let lease = jobs.start_job(
        "bootable",
        &device.id,
        &device.name,
        "Create Bootable Windows USB",
        true,
    )?;
    let cancel = lease.cancel_token();

    tauri::async_runtime::spawn_blocking(move || {
        let _lease = lease;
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
fn cancel_bootable_operation(
    state: tauri::State<'_, BootableCancelState>,
    jobs: tauri::State<'_, JobManager>,
) -> bool {
    state.0.store(true, Ordering::SeqCst);
    jobs.cancel_tool_jobs("bootable");
    true
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init());
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_updater::Builder::new().build());

    builder
        .manage(JobManager::new())
        .manage(VerifyCancelState(Arc::new(AtomicBool::new(false))))
        .manage(BenchmarkCancelState(Arc::new(AtomicBool::new(false))))
        .manage(ImageCancelState(Arc::new(AtomicBool::new(false))))
        .manage(RecoveryCancelState(Arc::new(AtomicBool::new(false))))
        .manage(WipeCancelState(Arc::new(AtomicBool::new(false))))
        .manage(BootableCancelState(Arc::new(AtomicBool::new(false))))
        .invoke_handler(tauri::generate_handler![
            get_platform_capabilities,
            list_storage_devices,
            list_active_jobs,
            cancel_job,
            start_verify_device,
            cancel_verify_operation,
            start_speed_benchmark,
            cancel_benchmark_operation,
            inspect_partition_table,
            initialize_partition_table,
            create_partition,
            delete_partition,
            resize_partition,
            merge_partitions,
            quick_partition_disk,
            update_partition_metadata,
            check_partition_filesystem,
            convert_partition_or_disk,
            manage_bitlocker,
            clone_disk_or_partition,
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
            scan_recycle_bin,
            restore_recycle_bin_items,
            scan_lost_partitions,
            preview_carved_file,
            repair_corrupted_file,
            inspect_device_health,
            inspect_windows_image,
            create_bootable_windows_disk,
            cancel_bootable_operation
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
