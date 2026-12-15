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
    size_bytes: u64,
    sector_size: u32,
    read_only: bool,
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
        let file = open_raw_device(&device.id, false)?;

        Ok(Self {
            id: device.id.clone(),
            file,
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
            size_bytes: device.reported_bytes,
            sector_size,
            read_only: true,
        })
    }
}

#[cfg(target_os = "windows")]
fn open_raw_device(path: &str, read_only: bool) -> Result<std::fs::File, String> {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;

    let mut opts = OpenOptions::new();
    opts.read(true);
    if read_only {
        opts.custom_flags(FILE_FLAG_NO_BUFFERING);
    } else {
        opts.write(true)
            .custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH);
    }

    opts.open(path)
        .map_err(|err| format!("Failed to open Windows raw device '{path}': {err}"))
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
}
