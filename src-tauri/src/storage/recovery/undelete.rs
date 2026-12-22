//! Finds deleted files that NTFS, FAT32, and exFAT still remember, with their names and folders.
//!
//! Read-only. Records come from possibly damaged disks, so every value is checked before use.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::storage::{StorageDevice, partition::inspect_block_device, verify::BlockDevice};

use super::{
    CarveKind, FileExtent, RecoverableFile, RecoveryPhase, RecoveryProgressEvent,
    RecoveryScanReport,
    structure::{Probe, ProbeCache},
    validate_block_geometry,
};

const MAX_DIRECTORY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_DIRECTORIES: usize = 2_000_000;
const MAX_EXTENTS: usize = 100_000;
const MAX_PATH_DEPTH: usize = 128;
const FIRST_NTFS_USER_RECORD: u64 = 16;

struct Search<'a, 'b, D: BlockDevice> {
    probe: Probe<'a, D>,
    files: Vec<RecoverableFile>,
    limit: usize,
    /// Start of the current volume on the disk.
    base: u64,
    on_progress: &'b mut dyn FnMut(f64, usize),
}

/// How sure the scan is that a deleted file's contents are still intact.
#[derive(Clone, Copy)]
enum Condition {
    /// Location known and the space is still free.
    Intact,
    /// Space is free, but the location is partly assumed.
    Likely,
    /// Some of the space is used by another file now.
    Overwritten,
}

struct Found {
    name: String,
    folder: String,
    size: u64,
    extents: Vec<FileExtent>,
    inline_data: Option<Vec<u8>>,
    condition: Condition,
}

/// Lists deleted files recorded by the NTFS, FAT32, and exFAT volumes on `block_dev`.
pub fn scan_deleted_names<D: BlockDevice, F: FnMut(RecoveryProgressEvent)>(
    device: &StorageDevice,
    block_dev: &mut D,
    max_results: u32,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<RecoveryScanReport, String> {
    let (sector_size, total_bytes) = validate_block_geometry(device, block_dev)?;
    let started = Instant::now();
    let mut starts = vec![0u64];
    // A disk without a readable partition table can still hold a volume at its start.
    if let Ok(table) = inspect_block_device(&device.id, block_dev) {
        starts.extend(
            table
                .partitions
                .iter()
                .filter_map(|p| p.start_lba.checked_mul(sector_size))
                .filter(|at| *at > 0 && *at < total_bytes),
        );
    }

    let mut cache = ProbeCache::new(sector_size as usize)?;
    let volume_count = starts.len() as f64;
    let mut files = Vec::new();
    let mut volumes: Vec<&str> = Vec::new();
    let mut encrypted = false;
    let mut event = |phase, percent: f64, found: usize| {
        on_progress(RecoveryProgressEvent {
            phase,
            percent,
            scanned_bytes: (percent / 100.0 * total_bytes as f64) as u64,
            total_bytes,
            files_found: found as u32,
        });
    };

    for (index, base) in starts.into_iter().enumerate() {
        let mut report = |done: f64, found: usize| {
            let percent = (index as f64 + done.clamp(0.0, 1.0)) / volume_count * 100.0;
            event(RecoveryPhase::Scanning, percent, found);
        };
        let mut search = Search {
            probe: Probe::new(block_dev, &mut cache, total_bytes, cancel),
            files,
            limit: max_results as usize,
            base,
            on_progress: &mut report,
        };
        let boot: Option<[u8; 512]> = search.probe.bytes(base);
        if let Some(boot) = boot {
            match &boot[3..11] {
                b"NTFS    " if search.ntfs(&boot).is_some() => volumes.push("NTFS"),
                b"EXFAT   " if search.exfat(&boot).is_some() => volumes.push("exFAT"),
                b"-FVE-FS-" => encrypted = true,
                _ if &boot[82..87] == b"FAT32" && search.fat32(&boot).is_some() => {
                    volumes.push("FAT32");
                }
                _ => {}
            }
        }
        files = search.files;
    }
    if let Some(err) = cache.device_error.take() {
        return Err(err);
    }

    let cancelled = cancel.load(Ordering::SeqCst);
    if volumes.is_empty() && !cancelled {
        return Err(if encrypted {
            "This disk is encrypted with BitLocker, so deleted files can't be read from it."
        } else {
            "No NTFS, FAT32, or exFAT file system was found on this disk. Use the deep scan, which doesn't need one."
        }
        .to_string());
    }
    let limit_reached = files.len() >= max_results as usize;
    let count = files.len();
    event(
        if cancelled {
            RecoveryPhase::Cancelled
        } else {
            RecoveryPhase::Complete
        },
        if cancelled { 0.0 } else { 100.0 },
        count,
    );
    Ok(RecoveryScanReport {
        device_id: device.id.clone(),
        scanned_bytes: if cancelled { 0 } else { total_bytes },
        files,
        elapsed_ms: started.elapsed().as_millis() as u64,
        cancelled,
        limit_reached,
        unreadable_bytes: cache.unreadable_bytes(),
        summary: if cancelled {
            format!("Scan cancelled. {count} deleted file(s) found before it stopped.")
        } else if limit_reached {
            format!("Stopped at the limit of {count} files. Raise the limit to list more.")
        } else {
            format!(
                "Found {count} deleted file(s) on {}.",
                volumes.join(" and ")
            )
        },
    })
}

fn le16(raw: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(raw.get(at..at + 2)?.try_into().ok()?))
}

fn le32(raw: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(raw.get(at..at + 4)?.try_into().ok()?))
}

fn le64(raw: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(raw.get(at..at + 8)?.try_into().ok()?))
}

fn utf16_text(raw: &[u8]) -> String {
    let units: Vec<u16> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .take_while(|unit| *unit != 0 && *unit != 0xFFFF)
        .collect();
    String::from_utf16_lossy(&units)
}

fn join_path(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.to_string()
    } else {
        format!("{folder}/{name}")
    }
}

fn push_extent(extents: &mut Vec<FileExtent>, offset: Option<u64>, length: u64) {
    if let Some(last) = extents.last_mut()
        && match (last.offset_bytes, offset) {
            (Some(a), Some(b)) => a.checked_add(last.length_bytes) == Some(b),
            (None, None) => true,
            _ => false,
        }
    {
        last.length_bytes += length;
        return;
    }
    extents.push(FileExtent {
        offset_bytes: offset,
        length_bytes: length,
    });
}

impl<D: BlockDevice> Search<'_, '_, D> {
    fn is_full(&self) -> bool {
        self.files.len() >= self.limit
    }

    fn add(&mut self, found: Found) {
        let extension = found
            .name
            .rsplit_once('.')
            .map(|(_, ext)| ext.to_ascii_lowercase())
            .filter(|ext| ext.len() <= 10 && ext.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or_default();
        let known = CarveKind::ALL
            .into_iter()
            .find(|kind| !extension.is_empty() && kind.matches_filter(&extension));
        let first = found.extents.iter().find_map(|extent| extent.offset_bytes);
        self.files.push(RecoverableFile {
            id: format!("del-{:06}", self.files.len() + 1),
            file_type: known.map_or_else(
                || {
                    if extension.is_empty() {
                        "file".to_string()
                    } else {
                        extension.clone()
                    }
                },
                |kind| kind.file_type().to_string(),
            ),
            category: known.map_or("other", CarveKind::category).to_string(),
            extension,
            offset_bytes: first.unwrap_or(self.base),
            size_bytes: found.size,
            confidence: match found.condition {
                Condition::Intact => "high",
                Condition::Likely => "medium",
                Condition::Overwritten => "low",
            }
            .to_string(),
            name: Some(found.name),
            folder: Some(found.folder),
            extents: found.extents,
            inline_data: found.inline_data,
        });
    }
}

// ---------------------------------------------------------------- NTFS

struct NtfsRecord {
    in_use: bool,
    is_directory: bool,
    sequence: u16,
    parent: u64,
    parent_sequence: u16,
    name: String,
    data: Option<NtfsData>,
}

enum NtfsData {
    Inline(Vec<u8>),
    Runs {
        runs: Vec<(Option<u64>, u64)>,
        size: u64,
        initialized: u64,
    },
}

/// Decodes a run list into `(first cluster, cluster count)` pairs. `None` marks a hole.
fn ntfs_runs(raw: &[u8]) -> Option<Vec<(Option<u64>, u64)>> {
    let mut runs = Vec::new();
    let mut at = 0usize;
    let mut cluster = 0i64;
    while let Some(&head) = raw.get(at) {
        if head == 0 {
            return Some(runs);
        }
        let (len_size, offset_size) = (usize::from(head & 15), usize::from(head >> 4));
        if len_size == 0 || len_size > 8 || offset_size > 8 || runs.len() >= MAX_EXTENTS {
            return None;
        }
        let len_raw = raw.get(at + 1..at + 1 + len_size)?;
        let offset_raw = raw.get(at + 1 + len_size..at + 1 + len_size + offset_size)?;
        let count = len_raw
            .iter()
            .rev()
            .fold(0u64, |n, b| n << 8 | u64::from(*b));
        if count == 0 {
            return None;
        }
        if offset_size == 0 {
            runs.push((None, count));
        } else {
            let negative = offset_raw[offset_size - 1] & 0x80 != 0;
            let delta = offset_raw
                .iter()
                .rev()
                .fold(if negative { -1i64 } else { 0 }, |n, b| {
                    n << 8 | i64::from(*b)
                });
            cluster = cluster.checked_add(delta)?;
            runs.push((Some(u64::try_from(cluster).ok()?), count));
        }
        at += 1 + len_size + offset_size;
    }
    None
}

/// Undoes the per-sector check values. Fails when the record was only partly written.
fn ntfs_fix_up(record: &mut [u8]) -> Option<()> {
    let table = usize::from(le16(record, 4)?);
    let count = usize::from(le16(record, 6)?);
    let check = le16(record, table)?;
    if count != record.len() / 512 + 1 {
        return None;
    }
    for sector in 1..count {
        let end = sector * 512 - 2;
        if le16(record, end)? != check {
            return None;
        }
        let original = le16(record, table + sector * 2)?;
        record[end..end + 2].copy_from_slice(&original.to_le_bytes());
    }
    Some(())
}

fn parse_ntfs_record(record: &mut [u8]) -> Option<NtfsRecord> {
    if record.get(..4)? != b"FILE" {
        return None;
    }
    ntfs_fix_up(record)?;
    let record = &*record;
    // Records that only extend another one have no name of their own.
    if le64(record, 32)? & 0xFFFF_FFFF_FFFF != 0 {
        return None;
    }
    let flags = le16(record, 22)?;
    let mut parsed = NtfsRecord {
        in_use: flags & 1 != 0,
        is_directory: flags & 2 != 0,
        sequence: le16(record, 16)?,
        parent: 0,
        parent_sequence: 0,
        name: String::new(),
        data: None,
    };
    let mut short_name_only = true;
    let mut at = usize::from(le16(record, 20)?);
    while let Some(kind) = le32(record, at) {
        if kind == u32::MAX {
            break;
        }
        let len = le32(record, at + 4)? as usize;
        let Some(attr) = at.checked_add(len).and_then(|end| record.get(at..end)) else {
            break;
        };
        if len < 24 {
            break;
        }
        let resident = attr[8] == 0;
        let value = || {
            let start = usize::from(le16(attr, 20)?);
            attr.get(start..start.checked_add(le32(attr, 16)? as usize)?)
        };
        match kind {
            0x30 if resident => {
                if let Some(value) = value()
                    && let (Some(parent), Some(&[units, namespace])) =
                        (le64(value, 0), value.get(64..66))
                    && let Some(name) = value.get(66..66 + usize::from(units) * 2)
                    && (parsed.name.is_empty() || (short_name_only && namespace != 2))
                {
                    parsed.parent = parent & 0xFFFF_FFFF_FFFF;
                    parsed.parent_sequence = (parent >> 48) as u16;
                    parsed.name = utf16_text(name);
                    short_name_only = namespace == 2;
                }
            }
            // The unnamed data attribute, unless it is compressed or encrypted.
            0x80 if attr[9] == 0 && le16(attr, 12)? & 0x40FF == 0 && parsed.data.is_none() => {
                parsed.data = if resident {
                    value().map(|value| NtfsData::Inline(value.to_vec()))
                } else if le64(attr, 16)? == 0 {
                    attr.get(usize::from(le16(attr, 32)?)..)
                        .and_then(ntfs_runs)
                        .zip(le64(attr, 48).zip(le64(attr, 56)))
                        .map(|(runs, (size, initialized))| NtfsData::Runs {
                            runs,
                            size,
                            initialized,
                        })
                } else {
                    None
                };
            }
            _ => {}
        }
        at += len;
    }
    Some(parsed)
}

impl<D: BlockDevice> Search<'_, '_, D> {
    fn ntfs(&mut self, boot: &[u8; 512]) -> Option<()> {
        let sector = u64::from(le16(boot, 11)?);
        let per_cluster = match boot[13] {
            n @ 1..=128 => u64::from(n),
            // Large clusters are stored as a negative power of two.
            n @ 0xF4..=0xFF => 1u64 << (256 - u32::from(n)),
            _ => return None,
        };
        let cluster = sector.checked_mul(per_cluster)?;
        let clusters = le64(boot, 40)?.checked_div(per_cluster)?;
        let record_len = match boot[64] as i8 {
            n @ 1..=127 => cluster * n as u64,
            n @ -16..=-9 => 1u64 << -i32::from(n),
            _ => return None,
        };
        if !(512..=4096).contains(&sector)
            || !sector.is_power_of_two()
            || !(512..=65_536).contains(&record_len)
            || !record_len.is_power_of_two()
        {
            return None;
        }

        let mft_start = le64(boot, 48)?
            .checked_mul(cluster)?
            .checked_add(self.base)?;
        let mut record = vec![0u8; record_len as usize];
        self.probe.fill(mft_start, &mut record)?;
        let NtfsData::Runs { runs, size, .. } = parse_ntfs_record(&mut record)?.data? else {
            return None;
        };
        let mft = self.ntfs_extents(&runs, cluster, clusters, size, size)?;

        // Record 6 says which clusters are in use now.
        let mut bitmap = Vec::new();
        let bitmap_at = map_offset(&mft, 6 * record_len).map(|(at, _)| at);
        if bitmap_at.is_some_and(|at| self.probe.fill(at, &mut record).is_some())
            && let Some(NtfsData::Runs { runs, size, .. }) =
                parse_ntfs_record(&mut record).and_then(|r| r.data)
        {
            bitmap = self
                .ntfs_extents(&runs, cluster, clusters, size, size)
                .unwrap_or_default();
        }

        let mut folders: HashMap<u64, (u64, u16, u16, String)> = HashMap::new();
        let mut deleted: Vec<(u64, u16, NtfsRecord)> = Vec::new();
        let record_count = size / record_len;
        let room = self.limit - self.files.len();
        for number in 0..record_count {
            if number % 4096 == 0 {
                if self.probe.is_cancelled() {
                    break;
                }
                let done = number as f64 / record_count as f64;
                (self.on_progress)(done, self.files.len() + deleted.len());
            }
            let Some(at) = map_offset(&mft, number * record_len).map(|(at, _)| at) else {
                continue;
            };
            if self.probe.fill(at, &mut record).is_none() {
                break;
            }
            let Some(parsed) = parse_ntfs_record(&mut record) else {
                continue;
            };
            if parsed.name.is_empty() {
                continue;
            }
            if parsed.is_directory {
                if folders.len() < MAX_DIRECTORIES {
                    // Deleting a folder raises its number by one, but its files keep the old one.
                    let sequence = if parsed.in_use {
                        parsed.sequence
                    } else {
                        parsed.sequence.wrapping_sub(1)
                    };
                    folders.insert(
                        number,
                        (parsed.parent, parsed.parent_sequence, sequence, parsed.name),
                    );
                }
            } else if !parsed.in_use
                && number >= FIRST_NTFS_USER_RECORD
                && parsed.data.is_some()
                && deleted.len() < room
            {
                deleted.push((parsed.parent, parsed.parent_sequence, parsed));
            }
        }

        for (parent, parent_sequence, file) in deleted {
            let folder = ntfs_folder(&folders, parent, parent_sequence);
            let found = match file.data? {
                NtfsData::Inline(data) if !data.is_empty() => Found {
                    name: file.name,
                    folder,
                    size: data.len() as u64,
                    extents: Vec::new(),
                    inline_data: Some(data),
                    condition: Condition::Intact,
                },
                NtfsData::Runs {
                    runs,
                    size,
                    initialized,
                } if size > 0 => {
                    let Some(extents) =
                        self.ntfs_extents(&runs, cluster, clusters, size, initialized)
                    else {
                        continue;
                    };
                    let condition = self.ntfs_condition(&bitmap, &runs);
                    Found {
                        name: file.name,
                        folder,
                        size,
                        extents,
                        inline_data: None,
                        condition,
                    }
                }
                _ => continue,
            };
            self.add(found);
        }
        Some(())
    }

    /// Turns cluster runs into disk ranges covering `size` bytes.
    fn ntfs_extents(
        &self,
        runs: &[(Option<u64>, u64)],
        cluster: u64,
        clusters: u64,
        size: u64,
        initialized: u64,
    ) -> Option<Vec<FileExtent>> {
        let mut extents = Vec::new();
        let mut covered = 0u64;
        for (first, count) in runs {
            if covered >= size {
                break;
            }
            let length = count.checked_mul(cluster)?.min(size - covered);
            let offset = match first {
                Some(first) => {
                    if first.checked_add(*count)? > clusters {
                        return None;
                    }
                    Some(self.base.checked_add(first.checked_mul(cluster)?)?)
                }
                None => None,
            };
            // Space past the initialized size was reserved but never written.
            let written = initialized.saturating_sub(covered).min(length);
            if written > 0 {
                push_extent(&mut extents, offset, written);
            }
            if written < length {
                push_extent(&mut extents, None, length - written);
            }
            covered += length;
        }
        (covered >= size).then_some(extents)
    }

    fn ntfs_condition(&mut self, bitmap: &[FileExtent], runs: &[(Option<u64>, u64)]) -> Condition {
        if bitmap.is_empty() {
            return Condition::Likely;
        }
        for (first, count) in runs {
            let Some(first) = first else { continue };
            let mut cluster = *first;
            while cluster < first + count {
                let Some([bits]) =
                    map_offset(bitmap, cluster / 8).and_then(|(at, _)| self.probe.bytes::<1>(at))
                else {
                    return Condition::Likely;
                };
                let last = (first + count - cluster).min(8 - cluster % 8);
                let mask = (((1u16 << last) - 1) << (cluster % 8)) as u8;
                if bits & mask != 0 {
                    return Condition::Overwritten;
                }
                cluster += last;
            }
        }
        Condition::Intact
    }
}

/// Disk position of byte `at` within `extents`, and how many bytes follow it there.
fn map_offset(extents: &[FileExtent], mut at: u64) -> Option<(u64, u64)> {
    for extent in extents {
        if at < extent.length_bytes {
            return Some((extent.offset_bytes? + at, extent.length_bytes - at));
        }
        at -= extent.length_bytes;
    }
    None
}

fn ntfs_folder(
    folders: &HashMap<u64, (u64, u16, u16, String)>,
    mut parent: u64,
    mut sequence: u16,
) -> String {
    const ROOT: u64 = 5;
    let mut parts: Vec<&str> = Vec::new();
    while parent != ROOT {
        match folders.get(&parent) {
            Some((next, next_sequence, own, name))
                if *own == sequence && parts.len() < MAX_PATH_DEPTH =>
            {
                parts.push(name);
                (parent, sequence) = (*next, *next_sequence);
            }
            _ => {
                parts.push("Unknown folder");
                break;
            }
        }
    }
    parts.reverse();
    parts.join("/")
}

// ---------------------------------------------------------------- FAT32 and exFAT

/// Cluster layout shared by FAT32 and exFAT.
#[derive(Clone, Copy)]
struct FatLayout {
    fat: u64,
    data: u64,
    cluster: u64,
    /// One past the last valid cluster number.
    end: u32,
    mask: u32,
}

struct Folder {
    first: u32,
    path: String,
    depth: usize,
    /// Set when the clusters are known, or assumed, to be consecutive.
    contiguous: Option<u64>,
}

impl FatLayout {
    fn cluster_at(&self, cluster: u32) -> Option<u64> {
        (2..self.end)
            .contains(&cluster)
            .then(|| self.data + u64::from(cluster - 2) * self.cluster)
    }

    fn fits(&self, first: u32, size: u64) -> bool {
        first >= 2
            && u64::from(first)
                .checked_add(size.div_ceil(self.cluster))
                .is_some_and(|end| end <= u64::from(self.end))
    }

    fn run(&self, first: u32, size: u64) -> Option<Vec<FileExtent>> {
        self.fits(first, size).then(|| {
            vec![FileExtent {
                offset_bytes: self.cluster_at(first),
                length_bytes: size,
            }]
        })
    }
}

impl<D: BlockDevice> Search<'_, '_, D> {
    fn fat_entry(&mut self, layout: &FatLayout, cluster: u32) -> Option<u32> {
        let raw = self.probe.bytes(layout.fat + u64::from(cluster) * 4)?;
        Some(u32::from_le_bytes(raw) & layout.mask)
    }

    /// Reads a folder's entries, following the allocation table unless it is contiguous.
    fn read_folder(&mut self, layout: &FatLayout, folder: &Folder) -> Vec<u8> {
        let mut raw = Vec::new();
        let mut cluster = folder.first;
        let limit = folder
            .contiguous
            .unwrap_or(MAX_DIRECTORY_BYTES)
            .min(MAX_DIRECTORY_BYTES);
        while (raw.len() as u64) < limit {
            let Some(at) = layout.cluster_at(cluster) else {
                break;
            };
            let start = raw.len();
            raw.resize(start + layout.cluster as usize, 0);
            if self.probe.fill(at, &mut raw[start..]).is_none() {
                raw.truncate(start);
                break;
            }
            cluster = if folder.contiguous.is_some() {
                cluster + 1
            } else {
                match self.fat_entry(layout, cluster) {
                    Some(next) => next,
                    None => break,
                }
            };
        }
        raw
    }

    /// Visits every folder reachable from `root`, reporting progress as it goes.
    fn walk_folders(
        &mut self,
        layout: &FatLayout,
        root: Folder,
        mut visit: impl FnMut(&mut Self, &Folder, &[u8]) -> Vec<Folder>,
    ) {
        let mut pending = vec![root];
        let mut seen = HashSet::new();
        while let Some(folder) = pending.pop() {
            if self.is_full() || self.probe.is_cancelled() || seen.len() >= MAX_DIRECTORIES {
                break;
            }
            if folder.depth > MAX_PATH_DEPTH || !seen.insert(folder.first) {
                continue;
            }
            let raw = self.read_folder(layout, &folder);
            pending.extend(visit(self, &folder, &raw));
            // The number of folders is unknown up front, so this only shows movement.
            let done = seen.len() as f64 / (seen.len() + pending.len()) as f64;
            (self.on_progress)(done, self.files.len());
        }
    }

    fn fat32(&mut self, boot: &[u8; 512]) -> Option<()> {
        let sector = u64::from(le16(boot, 11)?);
        let per_cluster = u64::from(boot[13]);
        let reserved = u64::from(le16(boot, 14)?);
        let fats = u64::from(boot[16]);
        let sectors = u64::from(le32(boot, 32)?);
        let fat_sectors = u64::from(le32(boot, 36)?);
        let root = le32(boot, 44)?;
        if !(512..=4096).contains(&sector)
            || !sector.is_power_of_two()
            || !per_cluster.is_power_of_two()
            || !(1..=2).contains(&fats)
        {
            return None;
        }
        let first_data = reserved + fats * fat_sectors;
        let clusters = sectors.checked_sub(first_data)? / per_cluster;
        let layout = FatLayout {
            fat: self.base + reserved * sector,
            data: self.base + first_data * sector,
            cluster: per_cluster * sector,
            end: u32::try_from(clusters + 2)
                .ok()
                .filter(|end| *end < 0x0FFF_FFF0)?,
            mask: 0x0FFF_FFFF,
        };
        layout.cluster_at(root)?;
        let root = Folder {
            first: root,
            path: String::new(),
            depth: 0,
            contiguous: None,
        };
        self.walk_folders(&layout, root, |search, folder, raw| {
            search.fat32_folder(&layout, folder, raw)
        });
        Some(())
    }

    fn fat32_folder(&mut self, layout: &FatLayout, folder: &Folder, raw: &[u8]) -> Vec<Folder> {
        let mut children = Vec::new();
        // Long names come before their entry, last part first.
        let mut long_name: Vec<u8> = Vec::new();
        let mut long_key = (false, 0u8);
        for entry in raw.as_chunks::<32>().0 {
            if entry[0] == 0 || self.is_full() {
                break;
            }
            let is_deleted = entry[0] == 0xE5;
            if entry[11] == 0x0F {
                let key = (is_deleted, entry[13]);
                if key != long_key || (!is_deleted && entry[0] & 0x40 != 0) {
                    long_name.clear();
                }
                long_key = key;
                let part = [&entry[1..11], &entry[14..26], &entry[28..32]].concat();
                long_name.splice(..0, part);
                continue;
            }
            let long = std::mem::take(&mut long_name);
            let attributes = entry[11];
            if attributes & 0x08 != 0 || entry[0] == b'.' {
                continue;
            }
            let name = if long.is_empty() || long_key.0 != is_deleted {
                fat_short_name(entry)
            } else {
                utf16_text(&long)
            };
            let low = u32::from(u16::from_le_bytes([entry[26], entry[27]]));
            let high = u32::from(u16::from_le_bytes([entry[20], entry[21]]));
            let size = u32::from_le_bytes([entry[28], entry[29], entry[30], entry[31]]);
            let mut first = high << 16 | low;

            // Windows can clear the upper half on deletion. Files usually sit near their folder.
            if is_deleted && high == 0 {
                let nearby = folder.first & 0xFFFF_0000 | low;
                if nearby != first
                    && self.fat_entry(layout, first) != Some(0)
                    && self.fat_entry(layout, nearby) == Some(0)
                {
                    first = nearby;
                }
            }
            if attributes & 0x10 != 0 {
                let is_folder = layout
                    .cluster_at(first)
                    .and_then(|at| self.probe.bytes::<33>(at))
                    .is_some_and(|raw| raw.starts_with(b".       ") && raw[32] == b'.');
                if is_folder {
                    children.push(Folder {
                        first,
                        path: join_path(&folder.path, &name),
                        depth: folder.depth + 1,
                        // Deleting a folder clears its chain, leaving only the first cluster.
                        contiguous: is_deleted.then_some(layout.cluster),
                    });
                }
                continue;
            }
            if !is_deleted || size == 0 {
                continue;
            }
            if let Some((extents, condition)) = self.fat32_contents(layout, first, u64::from(size))
            {
                self.add(Found {
                    name,
                    folder: folder.path.clone(),
                    size: u64::from(size),
                    extents,
                    inline_data: None,
                    condition,
                });
            }
        }
        children
    }

    /// FAT32 forgets a deleted file's chain, so this takes the free clusters after its start.
    fn fat32_contents(
        &mut self,
        layout: &FatLayout,
        first: u32,
        size: u64,
    ) -> Option<(Vec<FileExtent>, Condition)> {
        let contiguous = layout.run(first, size)?;
        if self.fat_entry(layout, first) != Some(0) {
            return Some((contiguous, Condition::Overwritten));
        }
        let mut extents = Vec::new();
        let mut covered = 0u64;
        let mut cluster = first;
        let mut skipped = false;
        while covered < size {
            if cluster >= layout.end || extents.len() >= MAX_EXTENTS {
                return Some((contiguous, Condition::Overwritten));
            }
            if self.fat_entry(layout, cluster)? == 0 {
                let length = layout.cluster.min(size - covered);
                push_extent(&mut extents, layout.cluster_at(cluster), length);
                covered += length;
            } else {
                skipped = true;
            }
            cluster += 1;
        }
        Some((
            extents,
            if skipped {
                Condition::Overwritten
            } else {
                Condition::Likely
            },
        ))
    }

    fn exfat(&mut self, boot: &[u8; 512]) -> Option<()> {
        let (sector_shift, cluster_shift) = (u32::from(boot[108]), u32::from(boot[109]));
        if !(9..=12).contains(&sector_shift) || sector_shift + cluster_shift > 25 {
            return None;
        }
        let sectors = |at| Some(u64::from(le32(boot, at)?) << sector_shift);
        let layout = FatLayout {
            fat: self.base + sectors(80)?,
            data: self.base + sectors(88)?,
            cluster: 1 << (sector_shift + cluster_shift),
            end: le32(boot, 92)?.checked_add(2)?,
            mask: u32::MAX,
        };
        let root = Folder {
            first: le32(boot, 96)?,
            path: String::new(),
            depth: 0,
            contiguous: None,
        };
        layout.cluster_at(root.first)?;
        // The root folder lists where the allocation bitmap is.
        let bitmap = self
            .read_folder(&layout, &root)
            .as_chunks::<32>()
            .0
            .iter()
            .take_while(|entry| entry[0] != 0)
            .find(|entry| entry[0] == 0x81)
            .and_then(|entry| layout.cluster_at(le32(entry, 20)?));
        self.walk_folders(&layout, root, |search, folder, raw| {
            search.exfat_folder(&layout, bitmap, folder, raw)
        });
        Some(())
    }

    fn exfat_folder(
        &mut self,
        layout: &FatLayout,
        bitmap: Option<u64>,
        folder: &Folder,
        raw: &[u8],
    ) -> Vec<Folder> {
        let entries = raw.as_chunks::<32>().0;
        let mut children = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            if entry[0] == 0 || self.is_full() {
                break;
            }
            // Deletion clears the top bit of each entry type and leaves the rest.
            let is_deleted = entry[0] == 0x05;
            if !is_deleted && entry[0] != 0x85 {
                continue;
            }
            let live_bit = entry[0] & 0x80;
            let Some(stream) = entries
                .get(index + 1)
                .filter(|next| next[0] == 0x40 | live_bit)
            else {
                continue;
            };
            let name_raw: Vec<u8> = entries[index + 2..]
                .iter()
                .take(usize::from(entry[1]).saturating_sub(1).min(17))
                .take_while(|next| next[0] == 0x41 | live_bit)
                .flat_map(|next| next[2..32].iter().copied())
                .collect();
            let name = utf16_text(&name_raw[..name_raw.len().min(usize::from(stream[3]) * 2)]);
            let (Some(first), Some(size)) = (le32(stream, 20), le64(stream, 24)) else {
                continue;
            };
            let no_chain = stream[1] & 2 != 0;
            if name.is_empty() || size == 0 || !layout.fits(first, size) {
                continue;
            }
            if entry[4] & 0x10 != 0 {
                children.push(Folder {
                    first,
                    path: join_path(&folder.path, &name),
                    depth: folder.depth + 1,
                    contiguous: no_chain.then_some(size),
                });
            } else if is_deleted
                && let Some((extents, condition)) =
                    self.exfat_contents(layout, bitmap, first, size, no_chain)
            {
                self.add(Found {
                    name,
                    folder: folder.path.clone(),
                    size,
                    extents,
                    inline_data: None,
                    condition,
                });
            }
        }
        children
    }

    fn exfat_contents(
        &mut self,
        layout: &FatLayout,
        bitmap: Option<u64>,
        first: u32,
        size: u64,
        no_chain: bool,
    ) -> Option<(Vec<FileExtent>, Condition)> {
        let mut condition = if bitmap.is_some() {
            Condition::Intact
        } else {
            Condition::Likely
        };
        let mut extents = Vec::new();
        let mut covered = 0u64;
        let mut cluster = first;
        while covered < size {
            let at = layout.cluster_at(cluster);
            if at.is_none() || extents.len() >= MAX_EXTENTS {
                // The chain is gone, so assume the file was in one piece.
                return Some((layout.run(first, size)?, Condition::Overwritten));
            }
            let length = layout.cluster.min(size - covered);
            push_extent(&mut extents, at, length);
            covered += length;
            if let Some(bitmap) = bitmap {
                let bit = cluster - 2;
                let [bits] = self.probe.bytes(bitmap + u64::from(bit / 8))?;
                if bits >> (bit % 8) & 1 != 0 {
                    condition = Condition::Overwritten;
                }
            }
            cluster = if no_chain {
                cluster + 1
            } else if covered < size {
                self.fat_entry(layout, cluster)?
            } else {
                cluster
            };
        }
        Some((extents, condition))
    }
}

/// Rebuilds an 8.3 name. Deletion overwrites its first letter.
fn fat_short_name(entry: &[u8]) -> String {
    let text = |raw: &[u8]| {
        raw.iter()
            .map(|b| {
                if b.is_ascii_graphic() || *b == b' ' {
                    *b as char
                } else {
                    '_'
                }
            })
            .collect::<String>()
            .trim_end()
            .to_string()
    };
    let (base, ext) = (text(&entry[..8]), text(&entry[8..11]));
    if ext.is_empty() {
        base
    } else {
        format!("{base}.{ext}")
    }
}

#[cfg(test)]
mod tests {
    use super::super::salvage::tests::FaultyDisk;
    use super::super::{read_item, salvage::SalvageReader};
    use super::*;

    fn disk(data: Vec<u8>) -> (StorageDevice, FaultyDisk) {
        let device = StorageDevice {
            id: "disk".into(),
            name: "Test".into(),
            bus_type: "USB".into(),
            reported_bytes: data.len() as u64,
            logical_sector_size: 512,
            removable: true,
            is_system_disk: false,
            mount_points: Vec::new(),
            stable_id: None,
        };
        let disk = FaultyDisk {
            data,
            bad: Vec::new(),
            unplugged: false,
        };
        (device, disk)
    }

    fn scan(data: Vec<u8>) -> (Vec<RecoverableFile>, FaultyDisk) {
        let (device, mut disk) = disk(data);
        let cancel = AtomicBool::new(false);
        let report = scan_deleted_names(&device, &mut disk, 100, &cancel, |_| {}).unwrap();
        (report.files, disk)
    }

    fn contents(disk: &mut FaultyDisk, file: &RecoverableFile) -> Vec<u8> {
        let mut out = Vec::new();
        read_item(
            disk,
            file,
            u64::MAX,
            &mut SalvageReader::default(),
            |part| {
                out.extend_from_slice(part);
                Ok(())
            },
        )
        .unwrap();
        out
    }

    fn put(disk: &mut [u8], at: usize, bytes: &[u8]) {
        disk[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn utf16(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    fn fat_entry(name: &[u8; 11], attributes: u8, cluster: u32, size: u32) -> [u8; 32] {
        let mut entry = [0u8; 32];
        entry[..11].copy_from_slice(name);
        entry[11] = attributes;
        entry[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
        entry[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
        entry[28..].copy_from_slice(&size.to_le_bytes());
        entry
    }

    #[test]
    fn fat32_restores_long_names_folders_and_skips_used_clusters() {
        // One sector per cluster, FAT at sector 1, data from sector 2.
        let mut raw = vec![0u8; 64 * 512];
        put(&mut raw, 11, &[0, 2, 1, 1, 0, 1]);
        put(&mut raw, 32, &64u32.to_le_bytes());
        put(&mut raw, 36, &1u32.to_le_bytes());
        put(&mut raw, 44, &2u32.to_le_bytes());
        put(&mut raw, 82, b"FAT32");
        let at = |cluster: usize| cluster * 512;
        for used in [2usize, 3, 6] {
            put(&mut raw, 512 + used * 4, &0x0FFF_FFFFu32.to_le_bytes());
        }
        // Root: a live folder. Folder: a deleted file whose second cluster is taken.
        put(&mut raw, at(2), &fat_entry(b"PHOTOS     ", 0x10, 3, 0));
        put(&mut raw, at(3), &fat_entry(b".          ", 0x10, 3, 0));
        put(&mut raw, at(3) + 32, &fat_entry(b"..         ", 0x10, 0, 0));
        let long = utf16("Holiday 01.jpg");
        for (slot, part) in [(2, &long[26..]), (3, &long[..26])] {
            let mut chars = part.to_vec();
            chars.resize(26, 0);
            let mut entry = [0u8; 32];
            entry[0] = 0xE5;
            entry[11] = 0x0F;
            entry[13] = 0x5A;
            entry[1..11].copy_from_slice(&chars[..10]);
            entry[14..26].copy_from_slice(&chars[10..22]);
            entry[28..].copy_from_slice(&chars[22..]);
            put(&mut raw, at(3) + slot * 32, &entry);
        }
        let deleted = fat_entry(b"\xE5OLIDA~1JPG", 0x20, 5, 700);
        put(&mut raw, at(3) + 4 * 32, &deleted);
        let plain = fat_entry(b"\xE5OTE    TXT", 0x20, 9, 5);
        put(&mut raw, at(3) + 5 * 32, &plain);
        raw[at(5)..at(6)].fill(1);
        raw[at(6)..at(7)].fill(9);
        raw[at(7)..at(8)].fill(2);
        put(&mut raw, at(9), b"hello");

        let (files, mut disk) = scan(raw);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].name.as_deref(), Some("Holiday 01.jpg"));
        assert_eq!(files[0].folder.as_deref(), Some("PHOTOS"));
        assert_eq!(files[0].category, "photo");
        assert_eq!(files[0].confidence, "low");
        let data = contents(&mut disk, &files[0]);
        assert_eq!(data, [vec![1u8; 512], vec![2; 188]].concat());
        assert_eq!(files[1].name.as_deref(), Some("_OTE.TXT"));
        assert_eq!(files[1].confidence, "medium");
        assert_eq!(contents(&mut disk, &files[1]), b"hello");
    }

    #[test]
    fn exfat_follows_the_kept_chain_and_checks_the_bitmap() {
        let mut raw = vec![0u8; 64 * 512];
        put(&mut raw, 3, b"EXFAT   ");
        // FAT at sector 1, data from sector 2, 60 clusters, root in cluster 2.
        for (at, value) in [(80, 1u32), (84, 1), (88, 2), (92, 60), (96, 2)] {
            put(&mut raw, at, &value.to_le_bytes());
        }
        raw[108] = 9;
        let at = |cluster: usize| cluster * 512;
        for (cluster, next) in [(2usize, u32::MAX), (5, 8), (8, u32::MAX)] {
            put(&mut raw, 512 + cluster * 4, &next.to_le_bytes());
        }
        let mut entries: Vec<[u8; 32]> = Vec::new();
        let mut bitmap = [0u8; 32];
        bitmap[0] = 0x81;
        bitmap[20] = 3;
        entries.push(bitmap);
        for (name, first, size, flags) in
            [("Clip ü.mp4", 5u8, 600u64, 1u8), ("used.bin", 12, 512, 3)]
        {
            let mut file = [0u8; 32];
            (file[0], file[1], file[4]) = (0x05, 2, 0x20);
            let mut stream = [0u8; 32];
            (stream[0], stream[1], stream[20]) = (0x40, flags, first);
            stream[3] = name.encode_utf16().count() as u8;
            stream[24..].copy_from_slice(&size.to_le_bytes());
            let mut text = [0u8; 32];
            text[0] = 0x41;
            put(&mut text, 2, &utf16(name));
            entries.extend([file, stream, text]);
        }
        for (slot, entry) in entries.iter().enumerate() {
            put(&mut raw, at(2) + slot * 32, entry);
        }
        // Cluster 12 is bit 10.
        put(&mut raw, at(3), &[0b11, 0b100]);
        raw[at(5)..at(6)].fill(5);
        raw[at(8)..at(9)].fill(8);

        let (files, mut disk) = scan(raw);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].name.as_deref(), Some("Clip ü.mp4"));
        assert_eq!(files[0].confidence, "high");
        let data = contents(&mut disk, &files[0]);
        assert_eq!(data, [vec![5u8; 512], vec![8; 88]].concat());
        assert_eq!(files[1].confidence, "low");
    }

    fn resident(kind: u32, value: &[u8]) -> Vec<u8> {
        let len = (24 + value.len()).next_multiple_of(8);
        let mut attr = vec![0u8; len];
        put(&mut attr, 0, &kind.to_le_bytes());
        put(&mut attr, 4, &(len as u32).to_le_bytes());
        put(&mut attr, 16, &(value.len() as u32).to_le_bytes());
        attr[20] = 24;
        put(&mut attr, 24, value);
        attr
    }

    fn with_runs(runs: &[u8], size: u64) -> Vec<u8> {
        let len = (64 + runs.len() + 1).next_multiple_of(8);
        let mut attr = vec![0u8; len];
        attr[0] = 0x80;
        put(&mut attr, 4, &(len as u32).to_le_bytes());
        attr[8] = 1;
        attr[32] = 64;
        for at in [48, 56] {
            put(&mut attr, at, &size.to_le_bytes());
        }
        put(&mut attr, 64, runs);
        attr
    }

    fn ntfs_name(parent: u64, sequence: u64, name: &str) -> Vec<u8> {
        let mut value = vec![0u8; 66];
        put(&mut value, 0, &(parent | sequence << 48).to_le_bytes());
        value[64] = name.encode_utf16().count() as u8;
        value[65] = 1;
        value.extend(utf16(name));
        resident(0x30, &value)
    }

    fn ntfs_record(sequence: u16, flags: u16, attributes: &[Vec<u8>]) -> Vec<u8> {
        let mut record = vec![0u8; 1024];
        put(&mut record, 0, b"FILE");
        put(&mut record, 4, &[48, 0, 3, 0]);
        put(&mut record, 16, &sequence.to_le_bytes());
        record[20] = 56;
        put(&mut record, 22, &flags.to_le_bytes());
        let mut at = 56;
        for attr in attributes {
            put(&mut record, at, attr);
            at += attr.len();
        }
        put(&mut record, at, &[0xFF; 4]);
        put(&mut record, 48, &[0x7E, 0x01]);
        for (slot, end) in [(50, 510), (52, 1022)] {
            let original = [record[end], record[end + 1]];
            put(&mut record, slot, &original);
            put(&mut record, end, &[0x7E, 0x01]);
        }
        record
    }

    #[test]
    fn ntfs_restores_fragmented_and_tiny_files_with_their_folders() {
        // 1 KiB clusters, MFT of 24 records at cluster 4, bitmap in cluster 40.
        let mut raw = vec![0u8; 64 * 1024];
        put(&mut raw, 3, b"NTFS    ");
        put(&mut raw, 11, &[0, 2, 2]);
        put(&mut raw, 40, &128u64.to_le_bytes());
        put(&mut raw, 48, &4u64.to_le_bytes());
        raw[64] = 0xF6;
        let root = 5;
        let records = [
            (
                0,
                ntfs_record(1, 1, &[with_runs(&[0x11, 24, 4], 24 * 1024)]),
            ),
            (6, ntfs_record(1, 1, &[with_runs(&[0x11, 1, 40], 16)])),
            (16, ntfs_record(3, 3, &[ntfs_name(root, 5, "Docs")])),
            // A deleted folder: its number was raised from 4 to 5.
            (17, ntfs_record(5, 2, &[ntfs_name(16, 3, "Old")])),
            (
                18,
                ntfs_record(
                    2,
                    0,
                    &[
                        ntfs_name(17, 4, "report.pdf"),
                        // Clusters 50-51, a hole, then back to 45.
                        with_runs(&[0x11, 2, 50, 0x01, 1, 0x11, 1, 0xFB], 3500),
                    ],
                ),
            ),
            (
                19,
                ntfs_record(
                    2,
                    0,
                    &[ntfs_name(root, 5, "todo.txt"), resident(0x80, b"milk")],
                ),
            ),
            (
                20,
                ntfs_record(
                    2,
                    0,
                    &[ntfs_name(16, 9, "lost.bin"), with_runs(&[0x11, 1, 55], 100)],
                ),
            ),
            (21, ntfs_record(1, 1, &[ntfs_name(root, 5, "live.txt")])),
        ];
        for (number, record) in records {
            put(&mut raw, (4 + number) * 1024, &record);
        }
        // Cluster 55 belongs to another file now.
        raw[40 * 1024 + 6] = 0x80;
        raw[50 * 1024..52 * 1024].fill(1);
        raw[45 * 1024..46 * 1024].fill(3);

        let (files, mut disk) = scan(raw);
        let names: Vec<_> = files
            .iter()
            .map(|f| {
                (
                    f.folder.as_deref().unwrap(),
                    f.name.as_deref().unwrap(),
                    f.confidence.as_str(),
                )
            })
            .collect();
        assert_eq!(
            names,
            [
                ("Docs/Old", "report.pdf", "high"),
                ("", "todo.txt", "high"),
                ("Unknown folder", "lost.bin", "low"),
            ]
        );
        let expected = [vec![1u8; 2048], vec![0; 1024], vec![3; 428]].concat();
        assert_eq!(contents(&mut disk, &files[0]), expected);
        assert_eq!(contents(&mut disk, &files[1]), b"milk");
    }

    #[test]
    fn damaged_or_missing_volumes_never_panic() {
        let cancel = AtomicBool::new(false);
        let (device, mut blank) = disk(vec![0; 65_536]);
        assert!(scan_deleted_names(&device, &mut blank, 10, &cancel, |_| {}).is_err());

        let mut state = 0x2545_F491_4F6C_DD1Du64;
        for round in 0..300 {
            let mut raw: Vec<u8> = (0..65_536)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    if round % 3 == 0 { 0xFF } else { state as u8 }
                })
                .collect();
            match round % 3 {
                0 => put(&mut raw, 3, b"NTFS    \0\x02\x02"),
                1 => put(&mut raw, 3, b"EXFAT   "),
                _ => {
                    put(&mut raw, 11, &[0, 2, 1, 1, 0, 1]);
                    put(&mut raw, 82, b"FAT32");
                    put(&mut raw, 32, &128u32.to_le_bytes());
                    put(&mut raw, 36, &1u32.to_le_bytes());
                    put(&mut raw, 44, &2u32.to_le_bytes());
                }
            }
            raw[108] = 9;
            raw[109] = 0;
            let (device, mut disk) = disk(raw);
            let _ = scan_deleted_names(&device, &mut disk, 50, &cancel, |_| {});
            let mut record = disk.data[1024..2048].to_vec();
            put(&mut record, 0, b"FILE");
            put(&mut record, 4, &[48, 0, 3, 0]);
            let check = [record[48], record[49]];
            put(&mut record, 510, &check);
            put(&mut record, 1022, &check);
            put(&mut record, 32, &[0; 6]);
            put(&mut record, 20, &[56, 0]);
            let _ = parse_ntfs_record(&mut record);
        }
    }

    /// Checks a real volume: `SDT_VOLUME_IMAGE` is an image and `SDT_VOLUME_FILES` a folder
    /// holding the files that were deleted from it.
    #[test]
    #[ignore = "needs an image made by a real file system driver"]
    fn recovers_files_deleted_from_a_real_volume() {
        let image = std::env::var("SDT_VOLUME_IMAGE").expect("SDT_VOLUME_IMAGE");
        let originals = std::env::var("SDT_VOLUME_FILES").expect("SDT_VOLUME_FILES");
        let (files, mut disk) = scan(std::fs::read(image).unwrap());
        for file in &files {
            println!(
                "{} {}/{} {} bytes in {} piece(s)",
                file.confidence,
                file.folder.as_deref().unwrap_or(""),
                file.name.as_deref().unwrap_or(""),
                file.size_bytes,
                file.extents.len()
            );
        }
        for entry in std::fs::read_dir(originals).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            let expected = std::fs::read(entry.path()).unwrap();
            let found = files
                .iter()
                .find(|f| f.name.as_deref() == Some(name.as_str()))
                .unwrap_or_else(|| panic!("{name} was not found"));
            assert!(contents(&mut disk, found) == expected, "{name} differs");
        }
    }
}
