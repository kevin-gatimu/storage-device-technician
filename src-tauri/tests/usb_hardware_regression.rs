//! Real-hardware end-to-end regression suite for an attached removable USB drive.
//!
//! Safety:
//! - Strictly refuses to touch any system/boot disk or non-USB disk.
//! - Marked `#[ignore]` so normal `cargo test` runs never touch physical hardware.
//!
//! Run in an **Administrator** terminal:
//! ```powershell
//! $env:SDT_TEST_USB = "SanDisk"  # part of the test drive's name; everything on it is erased
//! cargo test --manifest-path src-tauri/Cargo.toml --test usb_hardware_regression -- --ignored --nocapture
//! ```

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::{SystemTime, UNIX_EPOCH};

use storage_device_technician_lib::storage::{
    StorageDevice,
    benchmark::{BenchmarkConfig, run_benchmark},
    discovery::discover_devices,
    format::{FilesystemType, FormatRequest, format_device},
    health::inspect_device_health,
    imaging::files::{run_folder_backup, run_folder_restore},
    partition::{PartitionScheme, inspect_block_device},
    recovery::{repair::repair_corrupted_file, scan_block_device},
    verify::{OsBlockDevice, VerifyMode, run_verify},
    wipe::{WipeMode, run_restore_soft_clean, run_wipe},
    wsl::detect_wsl_capabilities,
};

fn find_safe_removable_usb() -> StorageDevice {
    let devices = discover_devices().expect("discover_devices failed");
    assert!(
        devices.iter().any(|d| d.is_system_disk),
        "Expected at least one system disk to be detected and protected"
    );

    // The drive must be named explicitly, so the suite never erases whichever USB disk is found first.
    let wanted = std::env::var("SDT_TEST_USB")
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    assert!(
        !wanted.is_empty(),
        "Set SDT_TEST_USB to part of the test drive's name, e.g. SDT_TEST_USB=SanDisk"
    );
    let mut matches: Vec<StorageDevice> = devices
        .into_iter()
        .filter(|d| {
            !d.is_system_disk
                && d.removable
                && d.bus_type.eq_ignore_ascii_case("USB")
                && d.name.to_lowercase().contains(&wanted)
        })
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "Expected exactly one removable USB drive matching SDT_TEST_USB='{wanted}'"
    );
    matches.remove(0)
}

fn unique_temp_dir(label: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let dir = std::env::temp_dir().join(format!("sdt_hw_{label}_{ts}"));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Non-destructive live check (works without Administrator elevation).
#[test]
#[ignore = "requires a connected removable USB drive"]
fn live_non_destructive_usb_checks() {
    let usb = find_safe_removable_usb();
    println!(
        "[PASS] Discovery: {} ({}, {} bytes, mounts={:?})",
        usb.name, usb.id, usb.reported_bytes, usb.mount_points
    );

    let health = inspect_device_health(&usb).expect("inspect_device_health failed");
    println!(
        "[PASS] Health/USB: status={:?}, source={}, smart={}, usb={:?}",
        health.overall_status, health.source, health.smart_supported, health.usb_info
    );

    let wsl = detect_wsl_capabilities();
    println!(
        "[PASS] WSL 2 Bridge: available={}, distro={:?}, fs={:?}",
        wsl.available, wsl.default_distro, wsl.linux_filesystems
    );

    // Test non-destructive File Repair on a synthetic truncated JPEG in temp.
    let tmp = unique_temp_dir("repair");
    let broken_jpg = tmp.join("broken.jpg");
    let fixed_jpg = tmp.join("fixed.jpg");
    fs::write(
        &broken_jpg,
        [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46],
    )
    .expect("write jpg");
    let repair = repair_corrupted_file(&broken_jpg, &fixed_jpg).expect("repair jpeg");
    assert!(repair.repaired, "Expected truncated JPEG to be repaired");
    println!("[PASS] File Repair: {}", repair.summary);

    // Test Files & Folders Backup + Restore on the mounted USB drive if a mount point exists.
    if let Some(mount) = usb.mount_points.first() {
        let usb_test_src = PathBuf::from(mount).join("_sdt_regression_tmp");
        let backup_dst = tmp.join("backup_out");
        let restore_dst = tmp.join("restore_out");
        let cancel = AtomicBool::new(false);

        if fs::create_dir_all(usb_test_src.join("nested/empty_dir")).is_ok() {
            fs::write(usb_test_src.join("nested/hello.txt"), b"sdt-usb-regression")
                .expect("write test file on USB");

            let backup_rep = run_folder_backup(&usb_test_src, &backup_dst, true, &cancel, |_| {})
                .expect("folder backup failed");
            assert_eq!(backup_rep.files_processed, 1);
            assert!(backup_rep.checksums_verified);
            println!("[PASS] Folder Backup from USB: {}", backup_rep.summary);

            let restore_rep =
                run_folder_restore(&backup_dst, &restore_dst, true, true, &cancel, |_| {})
                    .expect("folder restore failed");
            assert_eq!(restore_rep.files_processed, 1);
            assert!(restore_dst.join("nested/empty_dir").is_dir());
            assert_eq!(
                fs::read(restore_dst.join("nested/hello.txt")).unwrap(),
                b"sdt-usb-regression"
            );
            println!("[PASS] Folder Restore: {}", restore_rep.summary);

            let _ = fs::remove_dir_all(&usb_test_src);
        }
    }

    let _ = fs::remove_dir_all(&tmp);
}

/// Full destructive + raw-I/O hardware regression (requires Administrator elevation on Windows).
#[test]
#[ignore = "DESTRUCTIVE: erases the attached removable USB drive; run elevated"]
fn full_destructive_usb_hardware_regression() {
    let usb = find_safe_removable_usb();
    println!(
        "=== Starting FULL Hardware Regression on {} ({}) ===",
        usb.name, usb.id
    );

    let cancel = AtomicBool::new(false);

    // 1. Fast Probe Fake-Capacity Verify
    {
        let mut dev = OsBlockDevice::open(&usb).expect("open USB for FastProbe (run as Admin!)");
        let rep = run_verify(&usb, &mut dev, VerifyMode::FastProbe, &cancel, |_| {})
            .expect("FastProbe failed");
        println!(
            "[PASS] FastProbe: reported={} B, usable={} B, fake_or_faulty={}, wraparound={}, summary={}",
            rep.reported_bytes,
            rep.usable_bytes,
            rep.is_fake_or_faulty,
            rep.wraparound_detected,
            rep.summary
        );
    }

    // 2. Speed Benchmark (16 MiB Seq + 128 Rand 4K, Read + Write)
    {
        let mut dev = OsBlockDevice::open(&usb).expect("open USB for Benchmark");
        let cfg = BenchmarkConfig {
            include_writes: true,
            seq_test_bytes: 16 * 1024 * 1024,
            rand4k_ops: 128,
        };
        let rep = run_benchmark(&usb, &mut dev, cfg, &cancel, |_| {}).expect("Benchmark failed");
        println!("[PASS] Benchmark: {}", rep.summary);
    }

    // 3. Format Device (GPT + exFAT) & Inspect Partition Table
    {
        let req = FormatRequest {
            filesystem: FilesystemType::Exfat,
            label: "SDT_REGRESS".to_string(),
            quick_format: true,
            cluster_size_bytes: None,
            partition_scheme: PartitionScheme::Gpt,
        };
        let res = format_device(&usb, &req, &mut |_| {}).expect("format_device failed");
        assert!(res.success);
        println!("[PASS] Format GPT+exFAT: {}", res.summary);

        let mut dev = OsBlockDevice::open_read_only(&usb).expect("open_read_only for inspect");
        let table = inspect_block_device(&usb.id, &mut dev).expect("inspect_block_device failed");
        assert_eq!(table.scheme, PartitionScheme::Gpt);
        assert!(!table.partitions.is_empty());
        println!(
            "[PASS] Partition Inspect: scheme={:?}, partitions={}",
            table.scheme,
            table.partitions.len()
        );
    }

    // 4. Reversible Soft Clean -> verify RAW -> Restore Soft Clean -> verify GPT returns
    {
        let tmp = unique_temp_dir("softclean");
        let backup_path = tmp.join("usb_softclean.sdt");

        {
            let mut dev = OsBlockDevice::open(&usb).expect("open USB for SoftClean");
            let rep = run_wipe(
                &usb,
                &mut dev,
                WipeMode::SoftClean,
                Some(&backup_path),
                &cancel,
                |_| {},
            )
            .expect("SoftClean failed");
            assert!(rep.reversible);
            println!("[PASS] SoftClean: {}", rep.summary);
        }

        {
            let mut dev =
                OsBlockDevice::open_read_only(&usb).expect("open_read_only after SoftClean");
            let table = inspect_block_device(&usb.id, &mut dev).expect("inspect after SoftClean");
            assert_eq!(table.scheme, PartitionScheme::Raw);
            println!("[PASS] Post-SoftClean table is RAW");
        }

        {
            let mut dev = OsBlockDevice::open(&usb).expect("open USB for Restore SoftClean");
            let rep = run_restore_soft_clean(&usb, &mut dev, &backup_path)
                .expect("restore_soft_clean failed");
            println!("[PASS] Restore SoftClean: {}", rep.summary);
        }

        {
            let mut dev =
                OsBlockDevice::open_read_only(&usb).expect("open_read_only after Restore");
            let table = inspect_block_device(&usb.id, &mut dev).expect("inspect after Restore");
            assert_eq!(table.scheme, PartitionScheme::Gpt);
            println!("[PASS] Post-Restore table is GPT again!");
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    // 5. Raw Signature Carving Scan (first few sectors / quick cancel or small scan)
    {
        let mut dev = OsBlockDevice::open_read_only(&usb).expect("open_read_only for Recovery");
        let quick_cancel = AtomicBool::new(false);
        let rep = scan_block_device(
            &usb,
            &mut dev,
            &["jpeg".into(), "png".into()],
            5,
            &quick_cancel,
            |evt| {
                if evt.scanned_bytes >= 8 * 1024 * 1024 {
                    quick_cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            },
        )
        .expect("scan_block_device failed");
        println!(
            "[PASS] Recovery Scan (8 MiB sample): scanned={} B, found={}",
            rep.scanned_bytes,
            rep.files.len()
        );
    }

    println!("=== ALL REAL USB HARDWARE REGRESSION CHECKS PASSED ===");
}
