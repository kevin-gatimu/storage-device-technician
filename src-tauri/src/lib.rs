pub mod storage;

use std::path::Path;

use tauri::{Emitter, Manager};

use storage::{
    PlatformCapabilities, StorageDevice,
    benchmark::{BenchmarkConfig, BenchmarkProgressEvent, BenchmarkReport, run_benchmark},
    bootable::{
        BootableProgressEvent, BootableWindowsReport, BootableWindowsRequest, WindowsImageInfo,
        inspect_windows_image as inspect_windows_image_info, run_create_bootable_windows_disk,
        validate_bootable_request,
    },
    format::{
        FormatProgressEvent, FormatRequest, OperationResult, format_device, validate_format_request,
    },
    health::{DeviceHealthReport, inspect_device_health as inspect_storage_device_health},
    identity::{lock_drive_owners, revalidate_device, revalidate_pair},
    imaging::{
        ImageProgressEvent, ImageReport,
        files::{
            FileBackupProgressEvent, FileBackupReport, folder_job_key, run_folder_backup,
            run_folder_restore,
        },
        path_is_on_device_mounts, run_backup, run_restore,
    },
    jobs::{JobLease, JobManager, JobSummary},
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
            validate_convert_request, validate_drive_letter, validate_merge_request,
            validate_quick_partition, validate_resize_request,
        },
    },
    recovery::{
        RecoverableFile, RecoveryExtractReport, RecoveryProgressEvent, RecoveryScanReport,
        extract_carved_files,
        repair::{FileRepairReport, repair_corrupted_file as run_repair_corrupted_file},
        scan_block_device,
        undelete::scan_deleted_names,
        wizard::{
            FilePreview, LostPartitionCandidate, RecycleBinItem, preview_block_file,
            restore_recycle_bin_items as run_restore_recycle_bin_items,
            scan_lost_partitions_block_device, scan_recycle_bin as run_scan_recycle_bin,
        },
    },
    report::save_report as write_report_file,
    verify::{OsBlockDevice, VerifyMode, VerifyProgressEvent, VerifyReport, run_verify},
    wipe::{WipeMode, WipeProgressEvent, WipeReport, run_restore_soft_clean, run_wipe},
};

/// Runs `work` on a blocking thread, holding `lease` until it finishes.
async fn run_blocking<T: Send + 'static>(
    task: &str,
    lease: Option<JobLease>,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(move || {
        // Long jobs must not be cut off by the computer going to sleep.
        let _awake = lease.is_some().then(storage::system::KeepAwake::new);
        let _lease = lease;
        work()
    })
    .await
    .map_err(|err| format!("{task} task failed: {err}"))?
}

/// Like [`run_blocking`], but first rediscovers `device` and hands `work` only the fresh record.
async fn run_on_device<T: Send + 'static>(
    task: &str,
    lease: Option<JobLease>,
    device: StorageDevice,
    work: impl FnOnce(StorageDevice) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    run_blocking(task, lease, move || work(revalidate_device(&device)?)).await
}

/// Refuses an output file or folder that lives on the disk being read or wiped.
fn ensure_off_device(path: &str, device: &StorageDevice, operation: &str) -> Result<(), String> {
    if path_is_on_device_mounts(path, &device.mount_points) {
        return Err(format!(
            "Refusing {operation}: path '{path}' is located on device '{}'",
            device.id
        ));
    }
    Ok(())
}

fn ensure_soft_clean_backup(
    mode: WipeMode,
    backup_path: Option<&str>,
    device: &StorageDevice,
) -> Result<(), String> {
    if mode == WipeMode::SoftClean {
        let trimmed = backup_path.unwrap_or("").trim();
        if trimmed.is_empty() {
            return Err("Soft-clean requires a backup file path".to_string());
        }
        ensure_off_device(trimmed, device, "soft-clean")?;
    }
    Ok(())
}

#[tauri::command]
async fn get_platform_capabilities() -> Result<PlatformCapabilities, String> {
    run_blocking("Platform check", None, || {
        Ok(storage::platform_capabilities())
    })
    .await
}

#[tauri::command]
async fn list_storage_devices() -> Result<Vec<StorageDevice>, String> {
    run_blocking(
        "Device discovery",
        None,
        storage::discovery::discover_devices,
    )
    .await
}

#[tauri::command]
async fn get_device_change_token() -> Result<String, String> {
    run_blocking(
        "Device change detection",
        None,
        storage::discovery::token::device_change_token,
    )
    .await
}

#[tauri::command]
async fn save_report(path: String, contents: String) -> Result<(), String> {
    run_blocking("Report save", None, move || {
        write_report_file(&path, &contents)
    })
    .await
}

#[tauri::command]
fn list_active_jobs(jobs: tauri::State<'_, JobManager>) -> Vec<JobSummary> {
    jobs.list_active_jobs()
}

#[tauri::command]
fn cancel_job(job_id: String, jobs: tauri::State<'_, JobManager>) -> bool {
    jobs.cancel_job(&job_id)
}

/// Closes the app even though jobs are running. The user has confirmed this in the window.
#[tauri::command]
fn quit_app(app: tauri::AppHandle) {
    app.exit(0);
}

#[tauri::command]
async fn eject_device(
    device: StorageDevice,
    jobs: tauri::State<'_, JobManager>,
) -> Result<(), String> {
    storage::system::validate_eject(&device)?;
    if jobs
        .list_active_jobs()
        .iter()
        .any(|job| job.device_id == device.id)
    {
        return Err("A task is still using this disk. Wait for it or cancel it first.".to_string());
    }
    let lease = jobs.start_job("eject", &device.id, &device.name, "Eject", true)?;
    run_on_device("Eject", Some(lease), device, |device| {
        storage::system::eject_device(&device)
    })
    .await
}

#[tauri::command]
async fn start_verify_device(
    device: StorageDevice,
    mode: VerifyMode,
    job_id: String,
    on_event: tauri::ipc::Channel<VerifyProgressEvent>,
    jobs: tauri::State<'_, JobManager>,
) -> Result<VerifyReport, String> {
    storage::assert_destructive_allowed(&device)?;
    let lease = jobs.start_job_with_id(
        &job_id,
        "verify",
        &device.id,
        &device.name,
        "Verify Capacity",
        true,
    )?;
    let cancel = lease.cancel_token();

    run_on_device("Verify worker", Some(lease), device, move |device| {
        storage::assert_destructive_allowed(&device)?;
        let mut block_dev = OsBlockDevice::open(&device)?;
        run_verify(&device, &mut block_dev, mode, &cancel, |evt| {
            if let Err(err) = on_event.send(evt) {
                eprintln!("Verify progress channel closed: {err}");
            }
        })
    })
    .await
}

#[tauri::command]
async fn start_speed_benchmark(
    device: StorageDevice,
    config: BenchmarkConfig,
    job_id: String,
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
    let lease = jobs.start_job_with_id(
        &job_id,
        "benchmark",
        &device.id,
        &device.name,
        label,
        config.include_writes,
    )?;
    let cancel = lease.cancel_token();

    run_on_device("Benchmark worker", Some(lease), device, move |device| {
        if config.include_writes {
            storage::assert_destructive_allowed(&device)?;
        }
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
}

#[tauri::command]
async fn inspect_partition_table(device: StorageDevice) -> Result<PartitionTableInfo, String> {
    run_on_device("Partition inspection", None, device, |device| {
        let mut block_dev = OsBlockDevice::open_read_only(&device)?;
        let mut info = inspect_block_device(&device.id, &mut block_dev)?;
        enrich_partition_table_with_os(&device, &mut info);
        Ok(info)
    })
    .await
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
    run_on_device("Create partition", Some(lease), device, move |device| {
        storage::assert_destructive_allowed(&device)?;
        run_create_partition(&device, &request)
    })
    .await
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
    run_on_device("Delete partition", Some(lease), device, move |device| {
        storage::assert_destructive_allowed(&device)?;
        run_delete_partition(&device, partition_index)
    })
    .await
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
    run_on_device("Resize partition", Some(lease), device, move |device| {
        validate_resize_request(&device, partition_index, new_size_bytes)?;
        run_resize_partition(&device, partition_index, new_size_bytes)
    })
    .await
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
    run_on_device("Merge partitions", Some(lease), device, move |device| {
        validate_merge_request(&device, primary_index, secondary_index)?;
        run_merge_partitions(&device, primary_index, secondary_index)
    })
    .await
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
    run_on_device("Quick partition", Some(lease), device, move |device| {
        validate_quick_partition(&device, &request)?;
        run_quick_partition_disk(&device, &request)
    })
    .await
}

#[tauri::command]
async fn update_partition_metadata(
    device: StorageDevice,
    request: PartitionMetadataRequest,
    jobs: tauri::State<'_, JobManager>,
) -> Result<OperationResult, String> {
    let lease = jobs.start_job(
        "partition",
        &device.id,
        &device.name,
        "Update Partition Metadata",
        true,
    )?;
    run_on_device(
        "Update partition metadata",
        Some(lease),
        device,
        move |device| run_update_partition_metadata(&device, &request),
    )
    .await
}

#[tauri::command]
async fn check_partition_filesystem(
    device: StorageDevice,
    partition_index: u32,
    repair: bool,
    jobs: tauri::State<'_, JobManager>,
) -> Result<OperationResult, String> {
    let lease = jobs.start_job(
        "partition",
        &device.id,
        &device.name,
        "Check Filesystem",
        true,
    )?;
    run_on_device(
        "Check partition filesystem",
        Some(lease),
        device,
        move |device| run_check_partition_filesystem(&device, partition_index, repair),
    )
    .await
}

#[tauri::command]
async fn convert_partition_or_disk(
    device: StorageDevice,
    action: ConvertAction,
    drive_letter: Option<String>,
    jobs: tauri::State<'_, JobManager>,
) -> Result<OperationResult, String> {
    storage::assert_destructive_allowed(&device)?;
    let lease = jobs.start_job(
        "partition",
        &device.id,
        &device.name,
        "Convert Partition/Disk",
        true,
    )?;
    run_on_device(
        "Convert partition/disk",
        Some(lease),
        device,
        move |device| {
            validate_convert_request(&device, action, drive_letter.as_deref())?;
            run_convert_partition_or_disk(&device, action, drive_letter)
        },
    )
    .await
}

#[tauri::command]
async fn manage_bitlocker(
    drive_letter: String,
    action: BitLockerAction,
    jobs: tauri::State<'_, JobManager>,
) -> Result<OperationResult, String> {
    let jobs = jobs.inner().clone();
    run_blocking("BitLocker", None, move || {
        let _leases = match action {
            BitLockerAction::Status => Vec::new(),
            BitLockerAction::Disable => lock_drive_owners(
                &jobs,
                validate_drive_letter(&drive_letter)?,
                "Disable BitLocker",
                storage::discovery::discover_devices,
            )?,
        };
        run_manage_bitlocker(&drive_letter, action)
    })
    .await
}

#[tauri::command]
async fn clone_disk_or_partition(
    source: StorageDevice,
    target: StorageDevice,
    job_id: String,
    on_event: tauri::ipc::Channel<ImageProgressEvent>,
    jobs: tauri::State<'_, JobManager>,
) -> Result<OperationResult, String> {
    validate_clone_request(&source, &target)?;
    let lease = jobs.start_job_with_id(
        &job_id,
        "partition",
        &target.id,
        &target.name,
        "Clone Disk",
        true,
    )?;
    let cancel = lease.cancel_token();

    run_blocking("Clone worker", Some(lease), move || {
        let (source, target) = revalidate_pair(&source, &target)?;
        validate_clone_request(&source, &target)?;
        let mut src = OsBlockDevice::open_read_only(&source)?;
        let mut dst = OsBlockDevice::open(&target)?;
        run_clone_block_device(&source, &target, &mut src, &mut dst, &cancel, |evt| {
            if let Err(err) = on_event.send(evt) {
                eprintln!("Clone progress channel closed: {err}");
            }
        })
    })
    .await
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
    run_on_device(
        "Partition initialization",
        Some(lease),
        device,
        move |device| {
            storage::assert_destructive_allowed(&device)?;
            initialize_device_partition_table(&device, scheme)
        },
    )
    .await
}

#[tauri::command]
async fn format_storage_device(
    device: StorageDevice,
    request: FormatRequest,
    on_event: tauri::ipc::Channel<FormatProgressEvent>,
    jobs: tauri::State<'_, JobManager>,
) -> Result<OperationResult, String> {
    storage::assert_destructive_allowed(&device)?;
    validate_format_request(&device, &request)?;
    let lease = jobs.start_job("format", &device.id, &device.name, "Format Volume", true)?;

    run_on_device("Format worker", Some(lease), device, move |device| {
        storage::assert_destructive_allowed(&device)?;
        validate_format_request(&device, &request)?;
        format_device(&device, &request, &mut |evt| {
            if let Err(err) = on_event.send(evt) {
                eprintln!("Format progress channel closed: {err}");
            }
        })
    })
    .await
}

#[tauri::command]
async fn start_disk_backup(
    device: StorageDevice,
    output_path: String,
    verify_checksum: bool,
    job_id: String,
    on_event: tauri::ipc::Channel<ImageProgressEvent>,
    jobs: tauri::State<'_, JobManager>,
) -> Result<ImageReport, String> {
    if output_path.trim().is_empty() {
        return Err("Backup output path cannot be empty".to_string());
    }
    ensure_off_device(&output_path, &device, "backup")?;

    let lease = jobs.start_job_with_id(
        &job_id,
        "backup",
        &device.id,
        &device.name,
        "Disk Image Backup",
        false,
    )?;
    let cancel = lease.cancel_token();

    run_on_device("Backup worker", Some(lease), device, move |device| {
        ensure_off_device(&output_path, &device, "backup")?;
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
}

#[tauri::command]
async fn start_disk_restore(
    device: StorageDevice,
    input_path: String,
    expected_sha256: Option<String>,
    job_id: String,
    on_event: tauri::ipc::Channel<ImageProgressEvent>,
    jobs: tauri::State<'_, JobManager>,
) -> Result<ImageReport, String> {
    storage::assert_destructive_allowed(&device)?;
    let lease = jobs.start_job_with_id(
        &job_id,
        "backup",
        &device.id,
        &device.name,
        "Disk Image Restore",
        true,
    )?;
    let cancel = lease.cancel_token();

    run_on_device("Restore worker", Some(lease), device, move |device| {
        storage::assert_destructive_allowed(&device)?;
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
}

#[tauri::command]
async fn start_folder_backup(
    source_dir: String,
    destination_dir: String,
    verify_checksums: bool,
    job_id: String,
    on_event: tauri::ipc::Channel<FileBackupProgressEvent>,
    jobs: tauri::State<'_, JobManager>,
) -> Result<FileBackupReport, String> {
    if source_dir.trim().is_empty() {
        return Err("Source folder path cannot be empty".to_string());
    }
    if destination_dir.trim().is_empty() {
        return Err("Destination folder path cannot be empty".to_string());
    }

    let lease = jobs.start_job_with_id(
        &job_id,
        "folder-backup",
        &folder_job_key(Path::new(&destination_dir))?,
        &destination_dir,
        "Folder Backup",
        true,
    )?;
    let cancel = lease.cancel_token();

    run_blocking("Folder backup worker", Some(lease), move || {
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
}

#[tauri::command]
async fn start_folder_restore(
    backup_dir: String,
    target_dir: String,
    overwrite_existing: bool,
    verify_checksums: bool,
    job_id: String,
    on_event: tauri::ipc::Channel<FileBackupProgressEvent>,
    jobs: tauri::State<'_, JobManager>,
) -> Result<FileBackupReport, String> {
    if backup_dir.trim().is_empty() {
        return Err("Backup folder path cannot be empty".to_string());
    }
    if target_dir.trim().is_empty() {
        return Err("Target folder path cannot be empty".to_string());
    }

    let lease = jobs.start_job_with_id(
        &job_id,
        "folder-restore",
        &folder_job_key(Path::new(&target_dir))?,
        &target_dir,
        "Folder Restore",
        true,
    )?;
    let cancel = lease.cancel_token();

    run_blocking("Folder restore worker", Some(lease), move || {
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
}

#[tauri::command]
async fn start_wipe_device(
    device: StorageDevice,
    mode: WipeMode,
    backup_path: Option<String>,
    job_id: String,
    on_event: tauri::ipc::Channel<WipeProgressEvent>,
    jobs: tauri::State<'_, JobManager>,
) -> Result<WipeReport, String> {
    storage::assert_destructive_allowed(&device)?;
    ensure_soft_clean_backup(mode, backup_path.as_deref(), &device)?;

    let lease = jobs.start_job_with_id(
        &job_id,
        "wipe",
        &device.id,
        &device.name,
        "Wipe Device",
        true,
    )?;
    let cancel = lease.cancel_token();

    run_on_device("Wipe worker", Some(lease), device, move |device| {
        storage::assert_destructive_allowed(&device)?;
        ensure_soft_clean_backup(mode, backup_path.as_deref(), &device)?;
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
}

#[tauri::command]
async fn restore_soft_clean(
    device: StorageDevice,
    backup_path: String,
    jobs: tauri::State<'_, JobManager>,
) -> Result<WipeReport, String> {
    storage::assert_destructive_allowed(&device)?;
    let lease = jobs.start_job("wipe", &device.id, &device.name, "Restore Soft-Clean", true)?;

    run_on_device("Soft-clean restore", Some(lease), device, move |device| {
        storage::assert_destructive_allowed(&device)?;
        let mut block_dev = OsBlockDevice::open(&device)?;
        run_restore_soft_clean(&device, &mut block_dev, Path::new(&backup_path))
    })
    .await
}

#[tauri::command]
async fn scan_deleted_files(
    device: StorageDevice,
    by_name: bool,
    file_types: Vec<String>,
    max_results: u32,
    job_id: String,
    on_event: tauri::ipc::Channel<RecoveryProgressEvent>,
    jobs: tauri::State<'_, JobManager>,
) -> Result<RecoveryScanReport, String> {
    let lease = jobs.start_job_with_id(
        &job_id,
        "recovery",
        &device.id,
        &device.name,
        "Scan Deleted Files",
        false,
    )?;
    let cancel = lease.cancel_token();

    run_on_device("Recovery scan worker", Some(lease), device, move |device| {
        let mut block_dev = OsBlockDevice::open_read_only(&device)?;
        let send = |evt| {
            if let Err(err) = on_event.send(evt) {
                eprintln!("Recovery scan progress channel closed: {err}");
            }
        };
        if by_name {
            scan_deleted_names(&device, &mut block_dev, max_results, &cancel, send)
        } else {
            scan_block_device(
                &device,
                &mut block_dev,
                &file_types,
                max_results,
                &cancel,
                send,
            )
        }
    })
    .await
}

#[tauri::command]
async fn recover_carved_files(
    device: StorageDevice,
    items: Vec<RecoverableFile>,
    output_dir: String,
    job_id: String,
    on_event: tauri::ipc::Channel<RecoveryProgressEvent>,
    jobs: tauri::State<'_, JobManager>,
) -> Result<RecoveryExtractReport, String> {
    if output_dir.trim().is_empty() {
        return Err("Recovery output directory cannot be empty".to_string());
    }
    ensure_off_device(output_dir.trim(), &device, "recovery extraction")?;

    let lease = jobs.start_job_with_id(
        &job_id,
        "recovery",
        &device.id,
        &device.name,
        "Recover Files",
        false,
    )?;
    let cancel = lease.cancel_token();

    run_on_device("Recovery extraction", Some(lease), device, move |device| {
        ensure_off_device(output_dir.trim(), &device, "recovery extraction")?;
        let mut block_dev = OsBlockDevice::open_read_only(&device)?;
        extract_carved_files(
            &device,
            &mut block_dev,
            &items,
            Path::new(&output_dir),
            &cancel,
            |evt| {
                if let Err(err) = on_event.send(evt) {
                    eprintln!("Recovery progress channel closed: {err}");
                }
            },
        )
    })
    .await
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
    job_id: String,
    on_event: tauri::ipc::Channel<RecoveryProgressEvent>,
    jobs: tauri::State<'_, JobManager>,
) -> Result<Vec<LostPartitionCandidate>, String> {
    let lease = jobs.start_job_with_id(
        &job_id,
        "recovery",
        &device.id,
        &device.name,
        "Scan Lost Partitions",
        false,
    )?;
    let cancel = lease.cancel_token();

    run_on_device(
        "Lost partition scan worker",
        Some(lease),
        device,
        move |device| {
            let mut block_dev = OsBlockDevice::open_read_only(&device)?;
            scan_lost_partitions_block_device(&device, &mut block_dev, &cancel, |evt| {
                if let Err(err) = on_event.send(evt) {
                    eprintln!("Lost partition scan progress channel closed: {err}");
                }
            })
        },
    )
    .await
}

#[tauri::command]
async fn preview_carved_file(
    device: StorageDevice,
    item: RecoverableFile,
) -> Result<FilePreview, String> {
    run_on_device("File preview", None, device, move |device| {
        let mut block_dev = OsBlockDevice::open_read_only(&device)?;
        preview_block_file(&mut block_dev, &item)
    })
    .await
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
    run_on_device("Device health inspection", None, device, |device| {
        inspect_storage_device_health(&device)
    })
    .await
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
    job_id: String,
    on_event: tauri::ipc::Channel<BootableProgressEvent>,
    jobs: tauri::State<'_, JobManager>,
) -> Result<BootableWindowsReport, String> {
    storage::assert_destructive_allowed(&device)?;
    validate_bootable_request(&device, &request)?;
    let lease = jobs.start_job_with_id(
        &job_id,
        "bootable",
        &device.id,
        &device.name,
        "Create Bootable Windows USB",
        true,
    )?;
    let cancel = lease.cancel_token();

    run_on_device(
        "Bootable Windows disk worker",
        Some(lease),
        device,
        move |device| {
            storage::assert_destructive_allowed(&device)?;
            validate_bootable_request(&device, &request)?;
            run_create_bootable_windows_disk(&device, &request, &cancel, |evt| {
                if let Err(err) = on_event.send(evt) {
                    eprintln!("Bootable progress channel closed: {err}");
                }
            })
        },
    )
    .await
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_process::init());
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_updater::Builder::new().build());

    builder
        .manage(JobManager::new())
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event
                && !window.state::<JobManager>().list_active_jobs().is_empty()
                && window.emit("close-blocked", ()).is_ok()
            {
                api.prevent_close();
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_platform_capabilities,
            list_storage_devices,
            get_device_change_token,
            save_report,
            list_active_jobs,
            cancel_job,
            quit_app,
            eject_device,
            start_verify_device,
            start_speed_benchmark,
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
            start_wipe_device,
            restore_soft_clean,
            scan_deleted_files,
            recover_carved_files,
            scan_recycle_bin,
            restore_recycle_bin_items,
            scan_lost_partitions,
            preview_carved_file,
            repair_corrupted_file,
            inspect_device_health,
            inspect_windows_image,
            create_bootable_windows_disk
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
