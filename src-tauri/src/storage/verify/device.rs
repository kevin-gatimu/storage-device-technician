//! Block device abstraction, page/sector-aligned I/O buffers, OS raw handle wrappers,
//! and an in-memory simulated block device for unit tests.

use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};

use crate::storage::{StorageDevice, assert_destructive_allowed};

/// Minimum alignment (4 KiB) used for direct unbuffered I/O buffers across Windows, Linux, and macOS.
pub const DIRECT_IO_ALIGN: usize = 4096;

/// Abstraction over a sector-addressable block device supporting unbuffered-style aligned I/O.
pub trait BlockDevice {
    /// Total reported size of the device in bytes.
    fn size_bytes(&self) -> u64;

    /// Logical sector size in bytes (e.g. 512 or 4096).
    fn sector_size(&self) -> u32;

    /// Reads `buf.len()` bytes starting at byte `offset`. Both `offset`, `buf.len()`, and
    /// `buf.as_ptr()` must be aligned to `sector_size()`.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), String>;

    /// Writes `buf.len()` bytes starting at byte `offset`. Both `offset`, `buf.len()`, and
    /// `buf.as_ptr()` must be aligned to `sector_size()`.
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), String>;

    /// Flushes any device write caches to persistent storage.
    fn sync_all(&mut self) -> Result<(), String>;
}

/// Safe heap buffer aligned to at least `DIRECT_IO_ALIGN` (4096 bytes) for `FILE_FLAG_NO_BUFFERING`
/// and `O_DIRECT` transfers without requiring `unsafe` allocation.
#[derive(Debug, Clone)]
pub struct AlignedBuf {
    storage: Vec<u8>,
    offset: usize,
    len: usize,
}

impl AlignedBuf {
    /// Allocates a zero-initialized buffer of `len` bytes aligned to `max(align, 4096)`.
    pub fn new(len: usize, align: usize) -> Result<Self, String> {
        let eff_align = align.max(DIRECT_IO_ALIGN);
        if !eff_align.is_power_of_two() {
            return Err(format!(
                "AlignedBuf alignment must be a power of two, got {eff_align}"
            ));
        }

        let storage = vec![0u8; len + eff_align];
        let base_addr = storage.as_ptr() as usize;
        let offset = (eff_align - (base_addr % eff_align)) % eff_align;

        Ok(Self {
            storage,
            offset,
            len,
        })
    }

    /// Returns the aligned length in bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when the buffer length is zero.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns an immutable slice over the aligned region.
    pub fn as_slice(&self) -> &[u8] {
        &self.storage[self.offset..self.offset + self.len]
    }

    /// Returns a mutable slice over the aligned region.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.storage[self.offset..self.offset + self.len]
    }
}

/// Validates that `offset`, `buf_len`, and `buf_ptr` satisfy sector alignment and device bounds.
pub(crate) fn validate_aligned_io(
    offset: u64,
    buf_len: usize,
    buf_ptr: usize,
    sector_size: u32,
    total_bytes: u64,
) -> Result<(), String> {
    let sec_u64 = u64::from(sector_size);
    let sec_usize = sector_size as usize;

    if !offset.is_multiple_of(sec_u64) {
        return Err(format!(
            "Unaligned I/O offset {offset}: must be a multiple of sector size {sector_size}"
        ));
    }
    if !buf_len.is_multiple_of(sec_usize) {
        return Err(format!(
            "Unaligned I/O buffer length {buf_len}: must be a multiple of sector size {sector_size}"
        ));
    }
    if !buf_ptr.is_multiple_of(sec_usize) {
        return Err(format!(
            "Unaligned I/O buffer address 0x{buf_ptr:x}: must be aligned to sector size {sector_size}"
        ));
    }

    let end = offset
        .checked_add(buf_len as u64)
        .ok_or_else(|| format!("I/O offset overflow at {offset} + {buf_len}"))?;
    if end > total_bytes {
        return Err(format!(
            "I/O range [{offset}..{end}) exceeds device size {total_bytes}"
        ));
    }

    Ok(())
}

/// Operating-system raw block device handle using unbuffered / direct I/O flags where supported.
pub struct OsBlockDevice {
    id: String,
    file: std::fs::File,
    #[cfg(target_os = "windows")]
    _locked_volumes: Vec<std::fs::File>,
    size_bytes: u64,
    sector_size: u32,
    read_only: bool,
}

#[cfg(target_os = "windows")]
impl Drop for OsBlockDevice {
    fn drop(&mut self) {
        if !self.read_only {
            // Ask Windows to refresh cached partition/volume geometry after raw writes.
            let _ = send_windows_ioctl(&self.file, IOCTL_DISK_UPDATE_PROPERTIES);
        }
    }
}

fn validate_device_geometry(device: &StorageDevice) -> Result<u32, String> {
    let sector_size = device.logical_sector_size;
    if sector_size < 512 || !sector_size.is_power_of_two() {
        return Err(format!(
            "Invalid logical sector size {sector_size} on device '{}'",
            device.id
        ));
    }
    if device.reported_bytes < u64::from(sector_size) {
        return Err(format!(
            "Device '{}' reported size ({} bytes) is smaller than one sector ({sector_size} bytes)",
            device.id, device.reported_bytes
        ));
    }
    Ok(sector_size)
}

impl OsBlockDevice {
    /// Opens a non-system `StorageDevice` for direct unbuffered read/write verification.
    ///
    /// Rejects system disks via `storage::assert_destructive_allowed` before opening any handle.
    pub fn open(device: &StorageDevice) -> Result<Self, String> {
        assert_destructive_allowed(device)?;
        let sector_size = validate_device_geometry(device)?;
        #[cfg(target_os = "windows")]
        let locked_volumes = lock_and_dismount_windows_volumes(device)?;
        let file = open_raw_device(&device.id, false)?;

        Ok(Self {
            id: device.id.clone(),
            file,
            #[cfg(target_os = "windows")]
            _locked_volumes: locked_volumes,
            size_bytes: device.reported_bytes,
            sector_size,
            read_only: false,
        })
    }

    /// Opens a `StorageDevice` for read-only direct unbuffered I/O (e.g. non-destructive benchmarks).
    ///
    /// Does not require `storage::assert_destructive_allowed` because the handle is opened
    /// read-only and rejects write operations.
    pub fn open_read_only(device: &StorageDevice) -> Result<Self, String> {
        let sector_size = validate_device_geometry(device)?;
        let file = open_raw_device(&device.id, true)?;

        Ok(Self {
            id: device.id.clone(),
            file,
            #[cfg(target_os = "windows")]
            _locked_volumes: Vec::new(),
            size_bytes: device.reported_bytes,
            sector_size,
            read_only: true,
        })
    }
}

/// Normalizes a Windows drive root (`E:\`) or volume GUID path (`\\?\Volume{...}\`)
/// into the Win32 device path expected by `CreateFileW` for `FSCTL_LOCK_VOLUME` / `FSCTL_DISMOUNT_VOLUME`.
#[cfg_attr(not(any(test, target_os = "windows")), allow(dead_code))]
pub(crate) fn normalize_windows_volume_device_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        return None;
    }

    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let letter = (bytes[0] as char).to_ascii_uppercase();
        return Some(format!(r"\\.\{letter}:"));
    }

    if trimmed.starts_with(r"\\?\Volume{") || trimmed.starts_with(r"\\.\") {
        return Some(trimmed.to_string());
    }

    None
}

#[cfg(target_os = "windows")]
const FSCTL_LOCK_VOLUME: u32 = 0x0009_0018;
#[cfg(target_os = "windows")]
const FSCTL_DISMOUNT_VOLUME: u32 = 0x0009_0020;
#[cfg(target_os = "windows")]
const IOCTL_DISK_UPDATE_PROPERTIES: u32 = 0x0007_0140;

#[cfg(target_os = "windows")]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn DeviceIoControl(
        h_device: *mut std::ffi::c_void,
        dw_io_control_code: u32,
        lp_in_buffer: *const std::ffi::c_void,
        n_in_buffer_size: u32,
        lp_out_buffer: *mut std::ffi::c_void,
        n_out_buffer_size: u32,
        lp_bytes_returned: *mut u32,
        lp_overlapped: *mut std::ffi::c_void,
    ) -> i32;
}

#[cfg(target_os = "windows")]
fn send_windows_ioctl(file: &std::fs::File, control_code: u32) -> Result<(), std::io::Error> {
    use std::os::windows::io::AsRawHandle;

    let mut bytes_returned: u32 = 0;
    // SAFETY: `file.as_raw_handle()` is a valid open Win32 HANDLE for the duration of this call;
    // input/output buffer pointers are null with zero sizes, `bytes_returned` is a valid aligned
    // mutable `u32`, and `lp_overlapped` is null for synchronous I/O.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            control_code,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Total bytes read from and written to a physical disk, from the Windows disk counters.
///
/// The handle asks for no access rights, so it neither locks the disk nor needs administrator rights.
#[cfg(target_os = "windows")]
pub(crate) fn windows_disk_io_totals(device_id: &str) -> Option<(u64, u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;

    const IOCTL_DISK_PERFORMANCE: u32 = 0x0007_0020;
    // DISK_PERFORMANCE is 88 bytes and starts with BytesRead and BytesWritten.
    let mut counters = [0i64; 11];
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .open(device_id)
        .ok()?;
    let mut bytes_returned: u32 = 0;
    // SAFETY: the handle stays open for the call, `counters` is an aligned writable buffer of the
    // stated size, `bytes_returned` is a valid `u32`, and there is no input or overlapped pointer.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            IOCTL_DISK_PERFORMANCE,
            std::ptr::null(),
            0,
            counters.as_mut_ptr().cast(),
            std::mem::size_of_val(&counters) as u32,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 || bytes_returned < 16 {
        return None;
    }
    Some((
        u64::try_from(counters[0]).ok()?,
        u64::try_from(counters[1]).ok()?,
    ))
}

#[cfg(target_os = "windows")]
fn discover_windows_disk_volume_paths(device: &StorageDevice) -> Vec<String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut paths: Vec<String> = Vec::new();
    for mp in &device.mount_points {
        if let Some(norm) = normalize_windows_volume_device_path(mp)
            && !paths.iter().any(|p| p.eq_ignore_ascii_case(&norm))
        {
            paths.push(norm);
        }
    }

    // Also query PowerShell for any unlettered Volume{GUID} extents on this PhysicalDrive.
    if let Some(disk_num) = device
        .id
        .to_ascii_lowercase()
        .strip_prefix(r"\\.\physicaldrive")
        .and_then(|s| s.parse::<u32>().ok())
        && let Ok(output) = Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Get-Partition -DiskNumber ([int]$env:SDT_DISK_NUM) -ErrorAction SilentlyContinue | ForEach-Object { if ($_.DriveLetter -and [int]$_.DriveLetter -ne 0) { \"$($_.DriveLetter):\\\" }; if ($_.AccessPaths) { $_.AccessPaths } }",
            ])
            .env("SDT_DISK_NUM", disk_num.to_string())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        && output.status.success()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            if let Some(norm) = normalize_windows_volume_device_path(line)
                && !paths.iter().any(|p| p.eq_ignore_ascii_case(&norm))
            {
                paths.push(norm);
            }
        }
    }

    paths
}

/// Locks, flushes, and ejects every lettered volume. Nothing is changed if one is in use.
#[cfg(target_os = "windows")]
pub(crate) fn eject_windows_volumes(device: &StorageDevice) -> Result<(), String> {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_SHARE_READ_WRITE: u32 = 3;
    const IOCTL_STORAGE_EJECT_MEDIA: u32 = 0x002D_4808;

    let mut handles = Vec::new();
    for mount in &device.mount_points {
        let Some(path) = normalize_windows_volume_device_path(mount) else {
            continue;
        };
        let handle = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ_WRITE)
            .open(&path)
            .map_err(|err| format!("Could not open {mount}: {err}"))?;
        send_windows_ioctl(&handle, FSCTL_LOCK_VOLUME).map_err(|_| {
            format!("{mount} is in use. Close any files or windows open on it, then try again.")
        })?;
        handles.push((mount, handle));
    }
    for (mount, handle) in &handles {
        send_windows_ioctl(handle, FSCTL_DISMOUNT_VOLUME)
            .map_err(|err| format!("Could not release {mount}: {err}"))?;
        // Some drives don't support this, but once dismounted they are safe to unplug anyway.
        let _ = send_windows_ioctl(handle, IOCTL_STORAGE_EJECT_MEDIA);
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn lock_and_dismount_windows_volumes(device: &StorageDevice) -> Result<Vec<std::fs::File>, String> {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::Duration;

    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;

    let volume_paths = discover_windows_disk_volume_paths(device);
    let mut locked_handles = Vec::with_capacity(volume_paths.len());

    for vol_path in volume_paths {
        let Ok(handle) = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&vol_path)
        else {
            continue;
        };

        // Retry FSCTL_LOCK_VOLUME briefly in case Explorer/AV holds a transient handle.
        let mut locked = false;
        for attempt in 0..3 {
            if send_windows_ioctl(&handle, FSCTL_LOCK_VOLUME).is_ok() {
                locked = true;
                break;
            }
            if attempt < 2 {
                std::thread::sleep(Duration::from_millis(120));
            }
        }

        // FSCTL_DISMOUNT_VOLUME forces Windows to release filesystem ownership of the sectors
        // so raw PhysicalDrive writes succeed (even if another process held a read handle).
        if let Err(err) = send_windows_ioctl(&handle, FSCTL_DISMOUNT_VOLUME)
            && !locked
        {
            return Err(format!(
                "Failed to lock or dismount volume '{vol_path}' on '{}' before raw write: {err}. Close open Explorer windows or programs using this drive and retry.",
                device.id
            ));
        }

        locked_handles.push(handle);
    }

    Ok(locked_handles)
}

#[cfg(target_os = "windows")]
fn open_raw_device(path: &str, read_only: bool) -> Result<std::fs::File, String> {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;

    let mut opts = OpenOptions::new();
    opts.read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    if read_only {
        opts.custom_flags(FILE_FLAG_NO_BUFFERING);
    } else {
        opts.write(true)
            .custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH);
    }

    opts.open(path).map_err(|err| {
        if err.kind() == ErrorKind::PermissionDenied {
            format!(
                "Failed to open Windows raw device '{path}': {err}. Administrator privileges are required — run Storage Device Technician as Administrator."
            )
        } else {
            format!("Failed to open Windows raw device '{path}': {err}")
        }
    })
}

#[cfg(target_os = "linux")]
fn open_raw_device(path: &str, read_only: bool) -> Result<std::fs::File, String> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;

    #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
    const O_DIRECT: i32 = 0o20_0000;
    #[cfg(not(any(target_arch = "aarch64", target_arch = "arm")))]
    const O_DIRECT: i32 = 0o4_0000;
    const O_SYNC: i32 = 0o401_0000;

    let mut opts = OpenOptions::new();
    opts.read(true);
    if read_only {
        opts.custom_flags(O_DIRECT);
    } else {
        opts.write(true).custom_flags(O_DIRECT | O_SYNC);
    }

    opts.open(path)
        .map_err(|err| format!("Failed to open Linux raw device '{path}' with O_DIRECT: {err}"))
}

#[cfg(target_os = "macos")]
fn open_raw_device(path: &str, read_only: bool) -> Result<std::fs::File, String> {
    use std::fs::OpenOptions;

    let mut opts = OpenOptions::new();
    opts.read(true);
    if !read_only {
        opts.write(true);
    }

    opts.open(path)
        .map_err(|err| format!("Failed to open macOS raw device '{path}': {err}"))
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn open_raw_device(path: &str, _read_only: bool) -> Result<std::fs::File, String> {
    Err(format!(
        "Raw block device access for '{path}' is not supported on OS '{}'",
        std::env::consts::OS
    ))
}

impl BlockDevice for OsBlockDevice {
    fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), String> {
        validate_aligned_io(
            offset,
            buf.len(),
            buf.as_ptr() as usize,
            self.sector_size,
            self.size_bytes,
        )?;
        if buf.is_empty() {
            return Ok(());
        }

        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|err| format!("Seek failed on '{}' at offset {offset}: {err}", self.id))?;

        let mut filled = 0usize;
        while filled < buf.len() {
            match self.file.read(&mut buf[filled..]) {
                Ok(0) => {
                    return Err(format!(
                        "Unexpected EOF reading '{}' at offset {} ({filled}/{} bytes read)",
                        self.id,
                        offset + filled as u64,
                        buf.len()
                    ));
                }
                Ok(n) => {
                    if !n.is_multiple_of(self.sector_size as usize) {
                        return Err(format!(
                            "Unaligned partial read ({n} bytes) on '{}' at offset {}",
                            self.id,
                            offset + filled as u64
                        ));
                    }
                    filled += n;
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => {
                    return Err(format!(
                        "Read failed on '{}' at offset {}: {err}",
                        self.id,
                        offset + filled as u64
                    ));
                }
            }
        }
        Ok(())
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), String> {
        if self.read_only {
            return Err(format!(
                "Refusing write on read-only device handle '{}'",
                self.id
            ));
        }
        validate_aligned_io(
            offset,
            buf.len(),
            buf.as_ptr() as usize,
            self.sector_size,
            self.size_bytes,
        )?;
        if buf.is_empty() {
            return Ok(());
        }

        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|err| format!("Seek failed on '{}' at offset {offset}: {err}", self.id))?;

        let mut written = 0usize;
        while written < buf.len() {
            match self.file.write(&buf[written..]) {
                Ok(0) => {
                    return Err(format!(
                        "Short write (0 bytes) on '{}' at offset {} ({written}/{} bytes written)",
                        self.id,
                        offset + written as u64,
                        buf.len()
                    ));
                }
                Ok(n) => {
                    if !n.is_multiple_of(self.sector_size as usize) {
                        return Err(format!(
                            "Unaligned partial write ({n} bytes) on '{}' at offset {}",
                            self.id,
                            offset + written as u64
                        ));
                    }
                    written += n;
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => {
                    return Err(format!(
                        "Write failed on '{}' at offset {}: {err}",
                        self.id,
                        offset + written as u64
                    ));
                }
            }
        }
        Ok(())
    }

    fn sync_all(&mut self) -> Result<(), String> {
        if self.read_only {
            return Err(format!("Cannot sync read-only device handle '{}'", self.id));
        }
        self.file
            .sync_all()
            .map_err(|err| format!("Failed to sync device '{}': {err}", self.id))
    }
}

#[cfg(test)]
pub mod sim {
    use std::collections::{HashMap, HashSet};
    use std::time::Duration;

    use super::{BlockDevice, validate_aligned_io};

    /// Fault injection modes for `SimBlockDevice`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum FaultMode {
        /// Normal storage where all written sectors read back intact.
        Healthy,
        /// Fake controller aliasing addresses modulo `real_bytes`.
        Wraparound { real_bytes: u64 },
        /// Fake controller silently discarding writes at or past `real_bytes` and returning zeros.
        SilentDrop { real_bytes: u64 },
        /// Corrupted sectors at the listed byte offsets.
        BadSectors { bad_offsets: Vec<u64> },
    }

    /// Sparse in-memory block device for deterministic verification testing without raw hardware.
    pub struct SimBlockDevice {
        reported_bytes: u64,
        sector_size: u32,
        fault_mode: FaultMode,
        sectors: HashMap<u64, Vec<u8>>,
        bad_sector_set: HashSet<u64>,
        pub write_count: u64,
        pub read_count: u64,
        pub sync_count: u64,
        slow_delay_offsets: HashMap<u64, Duration>,
    }

    impl SimBlockDevice {
        /// Creates a simulated block device with the given reported size, sector size, and fault mode.
        pub fn new(reported_bytes: u64, sector_size: u32, fault_mode: FaultMode) -> Self {
            let mut bad_sector_set = HashSet::new();
            if let FaultMode::BadSectors { bad_offsets } = &fault_mode {
                let sec = u64::from(sector_size);
                for &off in bad_offsets {
                    bad_sector_set.insert(off / sec);
                }
            }

            Self {
                reported_bytes,
                sector_size,
                fault_mode,
                sectors: HashMap::new(),
                bad_sector_set,
                write_count: 0,
                read_count: 0,
                sync_count: 0,
                slow_delay_offsets: HashMap::new(),
            }
        }

        /// Injects an artificial read/write delay when touching `offset` (for testing `SectorHealth::Slow`).
        pub fn add_slow_offset(&mut self, offset: u64, delay: Duration) {
            self.slow_delay_offsets
                .insert(offset / u64::from(self.sector_size), delay);
        }

        fn effective_sector(&self, logical_sector: u64) -> Option<u64> {
            let sec_u64 = u64::from(self.sector_size);
            match &self.fault_mode {
                FaultMode::Healthy | FaultMode::BadSectors { .. } => Some(logical_sector),
                FaultMode::Wraparound { real_bytes } => {
                    let real_sectors = (*real_bytes / sec_u64).max(1);
                    Some(logical_sector % real_sectors)
                }
                FaultMode::SilentDrop { real_bytes } => {
                    let real_sectors = *real_bytes / sec_u64;
                    if logical_sector < real_sectors {
                        Some(logical_sector)
                    } else {
                        None
                    }
                }
            }
        }
    }

    impl BlockDevice for SimBlockDevice {
        fn size_bytes(&self) -> u64 {
            self.reported_bytes
        }

        fn sector_size(&self) -> u32 {
            self.sector_size
        }

        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), String> {
            validate_aligned_io(
                offset,
                buf.len(),
                buf.as_ptr() as usize,
                self.sector_size,
                self.reported_bytes,
            )?;
            self.read_count += 1;

            let sec_usize = self.sector_size as usize;
            let sec_u64 = u64::from(self.sector_size);
            let start_lba = offset / sec_u64;

            for (i, dst) in buf.chunks_exact_mut(sec_usize).enumerate() {
                let lba = start_lba + i as u64;
                if let Some(&delay) = self.slow_delay_offsets.get(&lba) {
                    std::thread::sleep(delay);
                }

                if self.bad_sector_set.contains(&lba) {
                    dst.fill(0xA5);
                    continue;
                }

                match self.effective_sector(lba) {
                    Some(eff_lba) => {
                        if let Some(stored) = self.sectors.get(&eff_lba) {
                            dst.copy_from_slice(stored);
                        } else {
                            dst.fill(0);
                        }
                    }
                    None => dst.fill(0),
                }
            }
            Ok(())
        }

        fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), String> {
            validate_aligned_io(
                offset,
                buf.len(),
                buf.as_ptr() as usize,
                self.sector_size,
                self.reported_bytes,
            )?;
            self.write_count += 1;

            let sec_usize = self.sector_size as usize;
            let sec_u64 = u64::from(self.sector_size);
            let start_lba = offset / sec_u64;

            for (i, src) in buf.chunks_exact(sec_usize).enumerate() {
                let lba = start_lba + i as u64;
                if let Some(eff_lba) = self.effective_sector(lba) {
                    self.sectors.insert(eff_lba, src.to_vec());
                }
            }
            Ok(())
        }

        fn sync_all(&mut self) -> Result<(), String> {
            self.sync_count += 1;
            Ok(())
        }
    }
}

#[cfg(test)]
pub(crate) use sim::{FaultMode, SimBlockDevice};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_buf_is_page_aligned() {
        for len in [512, 4096, 65536] {
            let buf = AlignedBuf::new(len, 512).unwrap();
            assert_eq!(buf.len(), len);
            assert_eq!((buf.as_slice().as_ptr() as usize) % DIRECT_IO_ALIGN, 0);
        }
    }

    #[test]
    fn sim_device_rejects_unaligned_io() {
        let mut dev = SimBlockDevice::new(4096, 512, FaultMode::Healthy);
        let mut buf = AlignedBuf::new(512, 512).unwrap();
        let err = dev.read_at(1, buf.as_mut_slice()).unwrap_err();
        assert!(err.contains("Unaligned I/O offset"));

        let err_len = dev.write_at(0, &buf.as_slice()[..256]).unwrap_err();
        assert!(err_len.contains("Unaligned I/O buffer length"));
    }

    #[test]
    fn os_block_device_rejects_system_disk() {
        let sys_disk = StorageDevice {
            id: r"\\.\PhysicalDrive0".into(),
            name: "System NVMe".into(),
            bus_type: "NVMe".into(),
            reported_bytes: 512_000_000,
            logical_sector_size: 512,
            removable: false,
            is_system_disk: true,
            mount_points: vec!["C:\\".into()],
            stable_id: None,
        };
        let err = OsBlockDevice::open(&sys_disk).err().unwrap();
        assert!(err.contains("Refusing destructive operation"));
    }

    #[test]
    fn os_block_device_open_read_only_allows_system_disk_past_safety_guard() {
        let mut sys_disk = StorageDevice {
            id: r"\\.\NonExistentBenchmarkTestDrive999".into(),
            name: "System NVMe".into(),
            bus_type: "NVMe".into(),
            reported_bytes: 512_000_000,
            logical_sector_size: 512,
            removable: false,
            is_system_disk: true,
            mount_points: vec!["C:\\".into()],
            stable_id: None,
        };

        // Read-only open must not fail with the destructive-operation guard even on a system disk.
        let err = OsBlockDevice::open_read_only(&sys_disk).err().unwrap();
        assert!(!err.contains("Refusing destructive operation"));

        // Still validates sector size and reported size.
        sys_disk.logical_sector_size = 300;
        let bad_sec = OsBlockDevice::open_read_only(&sys_disk).err().unwrap();
        assert!(bad_sec.contains("Invalid logical sector size"));

        sys_disk.logical_sector_size = 512;
        sys_disk.reported_bytes = 256;
        let too_small = OsBlockDevice::open_read_only(&sys_disk).err().unwrap();
        assert!(too_small.contains("smaller than one sector"));
    }

    #[test]
    fn normalizes_windows_volume_device_paths_for_locking() {
        assert_eq!(
            normalize_windows_volume_device_path(r"e:\").as_deref(),
            Some(r"\\.\E:")
        );
        assert_eq!(
            normalize_windows_volume_device_path("F:").as_deref(),
            Some(r"\\.\F:")
        );
        assert_eq!(
            normalize_windows_volume_device_path(r"\\?\Volume{1234-5678}\").as_deref(),
            Some(r"\\?\Volume{1234-5678}")
        );
        assert_eq!(normalize_windows_volume_device_path(""), None);
        assert_eq!(normalize_windows_volume_device_path("/mnt/usb"), None);
    }
}
