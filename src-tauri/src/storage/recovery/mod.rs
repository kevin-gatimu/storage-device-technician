//! Streaming signature-based deleted-file carving and safe extraction engine.

pub mod repair;
pub(crate) mod salvage;
mod structure;
pub mod undelete;
pub mod wizard;

use std::fs::{self, OpenOptions, create_dir_all};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use self::{
    salvage::SalvageReader,
    structure::{Measured, Probe, ProbeCache},
};

use crate::storage::{
    StorageDevice,
    imaging::path_is_on_device_mounts,
    verify::{AlignedBuf, BlockDevice},
};

/// Streaming I/O chunk size (1 MiB) for signature carving scans and extractions.
const SCAN_CHUNK_BYTES: usize = 1024 * 1024;

/// Furthest an end marker is searched for when a file's own structure is damaged.
const MAX_MARKER_SEARCH_BYTES: u64 = 16 * 1024 * 1024;

/// Largest file whose size is trusted enough to skip its contents without seeing its end.
const MAX_BLIND_SKIP_BYTES: u64 = 16 * 1024 * 1024;

/// Size used when neither the structure nor an end marker shows where a file ends.
const FALLBACK_CARVE_BYTES: u64 = 2 * 1024 * 1024;

/// Same, for formats whose files are usually large.
const FALLBACK_VIDEO_BYTES: u64 = 256 * 1024 * 1024;

const JPEG_HEADER: &[u8] = &[0xFF, 0xD8, 0xFF];
const JPEG_FOOTER: &[u8] = &[0xFF, 0xD9];

const PNG_HEADER: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
const PNG_FOOTER: &[u8] = &[0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82];

const GIF87_HEADER: &[u8] = b"GIF87a";
const GIF89_HEADER: &[u8] = b"GIF89a";

const BMP_HEADER: &[u8] = b"BM";
const TIFF_LE_HEADER: &[u8] = &[0x49, 0x49, 0x2A, 0x00];
const TIFF_BE_HEADER: &[u8] = &[0x4D, 0x4D, 0x00, 0x2A];

const MKV_HEADER: &[u8] = &[0x1A, 0x45, 0xDF, 0xA3];
const MP3_ID3_HEADER: &[u8] = b"ID3";
const FLAC_HEADER: &[u8] = b"fLaC";

const PDF_HEADER: &[u8] = b"%PDF-";
const PDF_FOOTER: &[u8] = b"%%EOF";

const ZIP_HEADER: &[u8] = &[0x50, 0x4B, 0x03, 0x04];
const ZIP_EOCD: &[u8] = &[0x50, 0x4B, 0x05, 0x06];
const SEVEN_Z_HEADER: &[u8] = &[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
const RAR_HEADER: &[u8] = &[0x52, 0x61, 0x72, 0x21, 0x1A, 0x07];

const SQLITE_HEADER: &[u8] = b"SQLite format 3\0";

const KNOWN_MP4_BOXES: &[[u8; 4]] = &[
    *b"ftyp", *b"pdin", *b"moov", *b"moof", *b"mfra", *b"mdat", *b"free", *b"skip", *b"meta",
    *b"wide", *b"uuid", *b"meco", *b"styp", *b"sidx", *b"ssix", *b"prft", *b"emsg",
];

/// Metadata for a carved file candidate discovered during a block device scan.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RecoverableFile {
    pub id: String,
    pub file_type: String,
    pub category: String,
    pub extension: String,
    pub offset_bytes: u64,
    pub size_bytes: u64,
    pub confidence: String,
    /// Original name and folder, when the file system still records them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// Where the contents lie, in order. Empty means one piece at `offset_bytes`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extents: Vec<FileExtent>,
    /// Contents small enough to be stored inside the file system's own record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_data: Option<Vec<u8>>,
}

/// One contiguous piece of a file. A missing offset is a hole that reads as zeros.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FileExtent {
    pub offset_bytes: Option<u64>,
    pub length_bytes: u64,
}

/// Lifecycle phase emitted in `RecoveryProgressEvent`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum RecoveryPhase {
    Scanning,
    Extracting,
    Complete,
    Cancelled,
}

/// Streaming progress update forwarded to the UI via Tauri `Channel`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryProgressEvent {
    pub phase: RecoveryPhase,
    pub percent: f64,
    pub scanned_bytes: u64,
    pub total_bytes: u64,
    pub files_found: u32,
}

/// Final summary returned when a deleted-file recovery scan finishes or is cancelled.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryScanReport {
    pub device_id: String,
    pub scanned_bytes: u64,
    pub files: Vec<RecoverableFile>,
    pub elapsed_ms: u64,
    pub cancelled: bool,
    /// The scan stopped early because it found as many files as it was allowed to.
    pub limit_reached: bool,
    /// Bytes on bad sectors that were skipped.
    pub unreadable_bytes: u64,
    pub summary: String,
}

/// Final summary returned after extracting carved files to a target directory.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryExtractReport {
    pub output_dir: String,
    pub recovered_count: u32,
    pub total_bytes_recovered: u64,
    pub saved_paths: Vec<String>,
    /// One message for each file that could not be saved.
    pub failed: Vec<String>,
    /// Bytes on bad sectors, which are zeros in the saved files.
    pub unreadable_bytes: u64,
    pub cancelled: bool,
    pub summary: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CarveKind {
    Jpeg,
    Png,
    Gif,
    Webp,
    Bmp,
    Tiff,
    Heic,
    Mp4,
    Mov,
    Avi,
    Mkv,
    Mp3,
    Wav,
    Flac,
    M4a,
    Pdf,
    Docx,
    Xlsx,
    Pptx,
    Zip,
    SevenZ,
    Rar,
    Sqlite,
}

impl CarveKind {
    fn file_type(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::Png => "png",
            Self::Gif => "gif",
            Self::Webp => "webp",
            Self::Bmp => "bmp",
            Self::Tiff => "tiff",
            Self::Heic => "heic",
            Self::Mp4 => "mp4",
            Self::Mov => "mov",
            Self::Avi => "avi",
            Self::Mkv => "mkv",
            Self::Mp3 => "mp3",
            Self::Wav => "wav",
            Self::Flac => "flac",
            Self::M4a => "m4a",
            Self::Pdf => "pdf",
            Self::Docx => "docx",
            Self::Xlsx => "xlsx",
            Self::Pptx => "pptx",
            Self::Zip => "zip",
            Self::SevenZ => "7z",
            Self::Rar => "rar",
            Self::Sqlite => "sqlite",
        }
    }

    fn category(self) -> &'static str {
        match self {
            Self::Jpeg
            | Self::Png
            | Self::Gif
            | Self::Webp
            | Self::Bmp
            | Self::Tiff
            | Self::Heic => "photo",
            Self::Mp4 | Self::Mov | Self::Avi | Self::Mkv => "video",
            Self::Mp3 | Self::Wav | Self::Flac | Self::M4a => "audio",
            Self::Pdf | Self::Docx | Self::Xlsx | Self::Pptx => "document",
            Self::Zip | Self::SevenZ | Self::Rar => "archive",
            Self::Sqlite => "database",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
            Self::Gif => "gif",
            Self::Webp => "webp",
            Self::Bmp => "bmp",
            Self::Tiff => "tiff",
            Self::Heic => "heic",
            Self::Mp4 => "mp4",
            Self::Mov => "mov",
            Self::Avi => "avi",
            Self::Mkv => "mkv",
            Self::Mp3 => "mp3",
            Self::Wav => "wav",
            Self::Flac => "flac",
            Self::M4a => "m4a",
            Self::Pdf => "pdf",
            Self::Docx => "docx",
            Self::Xlsx => "xlsx",
            Self::Pptx => "pptx",
            Self::Zip => "zip",
            Self::SevenZ => "7z",
            Self::Rar => "rar",
            Self::Sqlite => "sqlite",
        }
    }
}

impl CarveKind {
    const ALL: [Self; 23] = [
        Self::Jpeg,
        Self::Png,
        Self::Gif,
        Self::Webp,
        Self::Bmp,
        Self::Tiff,
        Self::Heic,
        Self::Mp4,
        Self::Mov,
        Self::Avi,
        Self::Mkv,
        Self::Mp3,
        Self::Wav,
        Self::Flac,
        Self::M4a,
        Self::Pdf,
        Self::Docx,
        Self::Xlsx,
        Self::Pptx,
        Self::Zip,
        Self::SevenZ,
        Self::Rar,
        Self::Sqlite,
    ];

    /// True when `filter` names this format, its extension, or its category (singular or plural).
    fn matches_filter(self, filter: &str) -> bool {
        let filter = filter.trim().to_ascii_lowercase();
        [self.file_type(), self.extension(), self.category()].contains(&filter.as_str())
            || filter.strip_suffix('s') == Some(self.category())
            || matches!(
                (self, filter.as_str()),
                (Self::Tiff, "tif") | (Self::Sqlite, "sqlite3") | (Self::Heic, "heif")
            )
    }

    fn is_zip_based(self) -> bool {
        matches!(self, Self::Zip | Self::Docx | Self::Xlsx | Self::Pptx)
    }
}

/// Formats selected by `file_types`. An empty filter selects all of them.
fn enabled_kinds(file_types: &[String]) -> Vec<CarveKind> {
    CarveKind::ALL
        .into_iter()
        .filter(|kind| {
            file_types.is_empty() || file_types.iter().any(|raw| kind.matches_filter(raw))
        })
        .collect()
}

pub(crate) fn validate_block_geometry<D: BlockDevice>(
    device: &StorageDevice,
    block_dev: &D,
) -> Result<(u64, u64), String> {
    let sector_size = u64::from(block_dev.sector_size());
    if sector_size < 512 || !sector_size.is_power_of_two() {
        return Err(format!(
            "Unsupported logical sector size {sector_size} on '{}'",
            device.id
        ));
    }
    let addressable_bytes = (block_dev.size_bytes() / sector_size) * sector_size;
    if addressable_bytes == 0 {
        return Err(format!(
            "Device '{}' size ({} bytes) is smaller than one sector ({sector_size} bytes)",
            device.id,
            block_dev.size_bytes()
        ));
    }
    Ok((sector_size, addressable_bytes))
}

pub(crate) fn select_chunk_bytes(total_bytes: u64, sector_size: u64) -> usize {
    let sec_usize = sector_size as usize;
    let aligned_target = (SCAN_CHUNK_BYTES / sec_usize).max(1) * sec_usize;
    let capped = (aligned_target as u64).min(total_bytes) as usize;
    (capped / sec_usize).max(1) * sec_usize
}

pub(crate) fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Identifies the format that starts at the beginning of `sector`.
fn detect_signature(sector: &[u8]) -> Option<CarveKind> {
    if sector.len() < 32 {
        return None;
    }
    let brand = &sector[8..12];
    Some(match sector {
        s if s.starts_with(JPEG_HEADER) => CarveKind::Jpeg,
        s if s.starts_with(PNG_HEADER) => CarveKind::Png,
        s if s.starts_with(GIF87_HEADER) || s.starts_with(GIF89_HEADER) => CarveKind::Gif,
        s if s.starts_with(b"RIFF") => match brand {
            b"WEBP" => CarveKind::Webp,
            b"AVI " => CarveKind::Avi,
            b"WAVE" => CarveKind::Wav,
            _ => return None,
        },
        s if s.starts_with(BMP_HEADER) => CarveKind::Bmp,
        s if s.starts_with(TIFF_LE_HEADER) || s.starts_with(TIFF_BE_HEADER) => CarveKind::Tiff,
        s if s.starts_with(PDF_HEADER) => CarveKind::Pdf,
        s if s.starts_with(ZIP_HEADER) => {
            let probe = &s[..s.len().min(512)];
            if find_subslice(probe, b"word/").is_some() {
                CarveKind::Docx
            } else if find_subslice(probe, b"xl/").is_some() {
                CarveKind::Xlsx
            } else if find_subslice(probe, b"ppt/").is_some() {
                CarveKind::Pptx
            } else {
                CarveKind::Zip
            }
        }
        s if s.starts_with(SEVEN_Z_HEADER) => CarveKind::SevenZ,
        s if s.starts_with(RAR_HEADER) => CarveKind::Rar,
        s if &s[4..8] == b"ftyp" => {
            let box_size = u32::from_be_bytes([s[0], s[1], s[2], s[3]]);
            if !(12..=4096).contains(&box_size) || !brand.iter().all(|b| (0x20..0x7F).contains(b)) {
                return None;
            }
            match brand {
                b"qt  " => CarveKind::Mov,
                b"heic" | b"heix" | b"hevc" | b"mif1" | b"msf1" | b"avif" => CarveKind::Heic,
                b"M4A " | b"M4B " => CarveKind::M4a,
                _ => CarveKind::Mp4,
            }
        }
        s if s.starts_with(MKV_HEADER) => CarveKind::Mkv,
        s if s.starts_with(MP3_ID3_HEADER) => CarveKind::Mp3,
        s if s.starts_with(FLAC_HEADER) => CarveKind::Flac,
        s if s.starts_with(SQLITE_HEADER) => CarveKind::Sqlite,
        _ => return None,
    })
}

/// Best guess for a file whose own structure is damaged. Returns `None` for signatures too
/// short to mean anything on their own.
fn estimate_size<D: BlockDevice>(
    probe: &mut Probe<'_, D>,
    kind: CarveKind,
    start: u64,
    total_bytes: u64,
) -> Option<u64> {
    let marker: &[u8] = match kind {
        CarveKind::Bmp => return None,
        CarveKind::Jpeg => JPEG_FOOTER,
        CarveKind::Png => PNG_FOOTER,
        CarveKind::Pdf => PDF_FOOTER,
        _ if kind.is_zip_based() => ZIP_EOCD,
        _ => &[],
    };
    let remaining = total_bytes - start;
    if !marker.is_empty() {
        let limit = start + MAX_MARKER_SEARCH_BYTES.min(remaining);
        if let Some(at) = probe.find(start + 4, limit, marker) {
            let tail = if kind.is_zip_based() {
                22
            } else {
                marker.len()
            };
            return Some((at + tail as u64 - start).min(remaining));
        }
    }
    let guess = match kind {
        CarveKind::Flac => probe
            .flac_upper_bound(start)
            .unwrap_or(FALLBACK_CARVE_BYTES),
        CarveKind::Mp4 | CarveKind::Mov | CarveKind::Avi | CarveKind::Mkv => FALLBACK_VIDEO_BYTES,
        _ => FALLBACK_CARVE_BYTES,
    };
    Some(guess.min(remaining))
}

/// Scans `block_dev` for file signatures at sector boundaries and measures each file found.
///
/// `file_types` holds formats or categories (empty selects all). Bad sectors are skipped and
/// counted. Cancelling returns what was found so far.
pub fn scan_block_device<D: BlockDevice, F: FnMut(RecoveryProgressEvent)>(
    device: &StorageDevice,
    block_dev: &mut D,
    file_types: &[String],
    max_results: u32,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<RecoveryScanReport, String> {
    let (sector_size, total_bytes) = validate_block_geometry(device, block_dev)?;
    let enabled = enabled_kinds(file_types);
    let started = Instant::now();
    let limit = max_results as usize;
    let sec_usize = sector_size as usize;
    let chunk_bytes = select_chunk_bytes(total_bytes, sector_size);
    let mut read_buf = AlignedBuf::new(chunk_bytes, sec_usize)?;
    let mut cache = ProbeCache::new(sec_usize)?;
    let mut salvage = SalvageReader::default();
    let mut files: Vec<RecoverableFile> = Vec::new();
    let mut offset: u64 = 0;
    // End of the last file whose extent is certain. Nothing new starts before it.
    let mut skip_until: u64 = 0;
    let mut cancelled = cancel.load(Ordering::SeqCst);

    while !cancelled && !enabled.is_empty() && offset < total_bytes && files.len() < limit {
        let len = (chunk_bytes as u64).min(total_bytes - offset) as usize;
        salvage.read(block_dev, offset, &mut read_buf.as_mut_slice()[..len])?;

        for rel in (0..len).step_by(sec_usize) {
            let start = offset + rel as u64;
            if start < skip_until {
                continue;
            }
            let Some(kind) = detect_signature(&read_buf.as_slice()[rel..rel + sec_usize]) else {
                continue;
            };
            // An archive's real type is only known once its entries have been read.
            let wanted = |kind: CarveKind| enabled.contains(&kind);
            if !wanted(kind)
                && !(kind == CarveKind::Zip && enabled.iter().any(|k| k.is_zip_based()))
            {
                continue;
            }

            let mut probe = Probe::new(block_dev, &mut cache, total_bytes, cancel);
            let (kind, size, confidence) = match probe.measure(kind, start) {
                Some(Measured {
                    kind,
                    size,
                    end_seen,
                }) => {
                    if end_seen || size <= MAX_BLIND_SKIP_BYTES {
                        skip_until = start + size;
                    }
                    (kind, size, "high")
                }
                None => match estimate_size(&mut probe, kind, start, total_bytes) {
                    Some(size) => (kind, size, "medium"),
                    None => continue,
                },
            };
            if cancel.load(Ordering::SeqCst) {
                break;
            }
            if !wanted(kind) {
                continue;
            }
            files.push(RecoverableFile {
                id: format!("rec-{:04}", files.len() + 1),
                file_type: kind.file_type().to_string(),
                category: kind.category().to_string(),
                extension: kind.extension().to_string(),
                offset_bytes: start,
                size_bytes: size,
                confidence: confidence.to_string(),
                ..Default::default()
            });
            if files.len() >= limit {
                break;
            }
        }

        // Jump over a file that was already read in full while measuring it.
        offset = (offset + len as u64).max(skip_until / sector_size * sector_size);
        cancelled = cancel.load(Ordering::SeqCst);
        on_progress(RecoveryProgressEvent {
            phase: RecoveryPhase::Scanning,
            percent: (offset as f64 / total_bytes as f64) * 100.0,
            scanned_bytes: offset,
            total_bytes,
            files_found: files.len() as u32,
        });
    }

    let limit_reached = !cancelled && limit > 0 && files.len() >= limit && offset < total_bytes;
    on_progress(RecoveryProgressEvent {
        phase: if cancelled {
            RecoveryPhase::Cancelled
        } else {
            RecoveryPhase::Complete
        },
        percent: if cancelled {
            (offset as f64 / total_bytes as f64) * 100.0
        } else {
            100.0
        },
        scanned_bytes: offset,
        total_bytes,
        files_found: files.len() as u32,
    });

    let count = files.len();
    Ok(RecoveryScanReport {
        device_id: device.id.clone(),
        scanned_bytes: offset,
        files,
        elapsed_ms: started.elapsed().as_millis() as u64,
        cancelled,
        limit_reached,
        unreadable_bytes: salvage.unreadable_bytes,
        summary: if cancelled {
            format!("Scan cancelled. {count} file(s) found before it stopped.")
        } else if limit_reached {
            format!(
                "Stopped at the limit of {count} files. Raise the limit to scan the rest of the disk."
            )
        } else {
            format!("Scan complete. {count} file(s) found.")
        },
    })
}

fn sanitize_extension(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .trim_start_matches('.')
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(16)
        .collect();
    if cleaned.is_empty() {
        "bin".to_string()
    } else {
        cleaned.to_ascii_lowercase()
    }
}

/// Atomically creates a new, empty `recovery-<unix seconds>[-n]` folder inside `base`.
fn create_run_dir(base: &Path) -> Result<PathBuf, String> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for attempt in 1..=10_000u32 {
        let name = if attempt == 1 {
            format!("recovery-{stamp}")
        } else {
            format!("recovery-{stamp}-{attempt}")
        };
        let candidate = base.join(name);
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(format!(
                    "Failed to create recovery run folder '{}': {err}",
                    candidate.display()
                ));
            }
        }
    }
    Err(format!(
        "Could not find a free recovery folder name in '{}'",
        base.display()
    ))
}

/// Streams the contents of `item` to `sink`, up to `limit` bytes.
pub(crate) fn read_item<D: BlockDevice>(
    block_dev: &mut D,
    item: &RecoverableFile,
    limit: u64,
    salvage: &mut SalvageReader,
    mut sink: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let mut remaining = item.size_bytes.min(limit);
    if let Some(data) = &item.inline_data {
        return sink(&data[..data.len().min(remaining as usize)]);
    }

    let sector_size = u64::from(block_dev.sector_size());
    let addressable = block_dev.size_bytes() / sector_size * sector_size;
    let chunk_bytes = select_chunk_bytes(addressable, sector_size);
    let mut buf = AlignedBuf::new(chunk_bytes, sector_size as usize)?;
    let whole = [FileExtent {
        offset_bytes: Some(item.offset_bytes),
        length_bytes: item.size_bytes,
    }];
    let extents = if item.extents.is_empty() {
        &whole[..]
    } else {
        &item.extents[..]
    };

    for extent in extents {
        let mut left = extent.length_bytes.min(remaining);
        remaining -= left;
        let Some(mut at) = extent.offset_bytes else {
            buf.as_mut_slice().fill(0);
            while left > 0 {
                let n = left.min(chunk_bytes as u64);
                sink(&buf.as_slice()[..n as usize])?;
                left -= n;
            }
            continue;
        };
        if at.checked_add(left).is_none_or(|end| end > addressable) {
            return Err("its data lies past the end of the disk".to_string());
        }
        while left > 0 {
            let start = at / sector_size * sector_size;
            let skip = (at - start) as usize;
            let span = (skip as u64 + left)
                .div_ceil(sector_size)
                .saturating_mul(sector_size)
                .min(chunk_bytes as u64) as usize;
            salvage.read(block_dev, start, &mut buf.as_mut_slice()[..span])?;
            let n = left.min((span - skip) as u64);
            sink(&buf.as_slice()[skip..skip + n as usize])?;
            at += n;
            left -= n;
        }
    }
    if remaining > 0 {
        return Err("part of its data could not be located".to_string());
    }
    Ok(())
}

/// Picks an unused path in `run_dir` for `item`, keeping its original name and folder if known.
fn create_output_file(
    run_dir: &Path,
    item: &RecoverableFile,
    index: usize,
) -> Result<(PathBuf, fs::File), String> {
    let mut dir = run_dir.to_path_buf();
    for part in item.folder.iter().flat_map(|f| f.split(['/', '\\'])) {
        if !part.is_empty() {
            dir.push(wizard::sanitize_restore_basename(part, 0));
        }
    }
    create_dir_all(&dir).map_err(|err| format!("cannot create '{}': {err}", dir.display()))?;
    let name = match &item.name {
        Some(name) => wizard::sanitize_restore_basename(name, index),
        None => format!(
            "recovered_{index:04}.{}",
            sanitize_extension(&item.extension)
        ),
    };
    let as_path = Path::new(&name);
    let stem = as_path.file_stem().unwrap_or_default().to_string_lossy();
    let ext = as_path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    for attempt in 1..=10_000u32 {
        let path = if attempt == 1 {
            dir.join(&name)
        } else {
            dir.join(format!("{stem} ({attempt}){ext}"))
        };
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(format!("cannot create '{}': {err}", path.display())),
        }
    }
    Err(format!("no free name for '{name}'"))
}

/// Saves `items` from `block_dev` into a new subfolder of `output_dir`.
///
/// Refuses an `output_dir` that is empty or on `device` itself. Earlier recoveries are never
/// overwritten. A file that cannot be saved is reported in `failed` and the rest continue.
pub fn extract_carved_files<D: BlockDevice, F: FnMut(RecoveryProgressEvent)>(
    device: &StorageDevice,
    block_dev: &mut D,
    items: &[RecoverableFile],
    output_dir: &Path,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<RecoveryExtractReport, String> {
    let out_str = output_dir.to_string_lossy().into_owned();
    if out_str.trim().is_empty() {
        return Err("Recovery output directory cannot be empty".to_string());
    }
    if path_is_on_device_mounts(&out_str, &device.mount_points) {
        return Err(format!(
            "Refusing recovery extraction: output directory '{}' is located on source device '{}'",
            output_dir.display(),
            device.id
        ));
    }
    validate_block_geometry(device, block_dev)?;
    create_dir_all(output_dir).map_err(|err| {
        format!(
            "Failed to create recovery output directory '{}': {err}",
            output_dir.display()
        )
    })?;
    let run_dir = create_run_dir(output_dir)?;

    let total_bytes = items
        .iter()
        .fold(0u64, |n, i| n.saturating_add(i.size_bytes));
    let mut salvage = SalvageReader::default();
    let mut saved_paths = Vec::with_capacity(items.len());
    let mut failed = Vec::new();
    let mut bytes_saved: u64 = 0;
    let mut bytes_done: u64 = 0;
    let mut cancelled = false;

    for (index, item) in items.iter().enumerate() {
        cancelled = cancel.load(Ordering::SeqCst);
        if cancelled {
            break;
        }
        let label = item.name.as_deref().unwrap_or(&item.id);
        let (path, mut file) = match create_output_file(&run_dir, item, index) {
            Ok(created) => created,
            Err(err) => {
                failed.push(format!("{label}: {err}"));
                continue;
            }
        };

        let mut write_failed = false;
        let mut file_bytes = 0u64;
        let result = read_item(block_dev, item, u64::MAX, &mut salvage, |data| {
            if cancel.load(Ordering::SeqCst) {
                cancelled = true;
                return Err("cancelled".to_string());
            }
            file.write_all(data).map_err(|err| {
                write_failed = true;
                format!("cannot write the file: {err}")
            })?;
            file_bytes += data.len() as u64;
            on_progress(RecoveryProgressEvent {
                phase: RecoveryPhase::Extracting,
                percent: ((bytes_done + file_bytes) as f64 / total_bytes.max(1) as f64) * 100.0,
                scanned_bytes: bytes_done + file_bytes,
                total_bytes,
                files_found: saved_paths.len() as u32,
            });
            Ok(())
        })
        .and_then(|()| {
            file.sync_all().map_err(|err| {
                write_failed = true;
                format!("cannot finish writing the file: {err}")
            })
        });
        drop(file);
        bytes_done = bytes_done.saturating_add(item.size_bytes);

        match result {
            Ok(()) => {
                bytes_saved += file_bytes;
                saved_paths.push(path.to_string_lossy().into_owned());
            }
            Err(err) => {
                // Do not leave a partial file that looks recovered.
                let _ = fs::remove_file(&path);
                if cancelled {
                    break;
                }
                failed.push(format!("{label}: {err}"));
                // A full or missing target disk would fail every other file too.
                if write_failed {
                    let left = items.len() - index - 1;
                    if left > 0 {
                        failed.push(format!("{left} more file(s) were not attempted"));
                    }
                    break;
                }
            }
        }
    }

    let recovered_count = saved_paths.len() as u32;
    on_progress(RecoveryProgressEvent {
        phase: if cancelled {
            RecoveryPhase::Cancelled
        } else {
            RecoveryPhase::Complete
        },
        percent: if cancelled {
            (bytes_done as f64 / total_bytes.max(1) as f64) * 100.0
        } else {
            100.0
        },
        scanned_bytes: bytes_done,
        total_bytes,
        files_found: recovered_count,
    });
    Ok(RecoveryExtractReport {
        output_dir: run_dir.to_string_lossy().into_owned(),
        recovered_count,
        total_bytes_recovered: bytes_saved,
        saved_paths,
        failed,
        unreadable_bytes: salvage.unreadable_bytes,
        cancelled,
        summary: format!(
            "{} {recovered_count} of {} file(s) to '{}'",
            if cancelled {
                "Cancelled after saving"
            } else {
                "Saved"
            },
            items.len(),
            run_dir.display()
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::verify::device::{FaultMode, SimBlockDevice};
    use std::path::PathBuf;

    fn test_device(size: u64, mounts: Vec<String>) -> StorageDevice {
        StorageDevice {
            id: r"\\.\PhysicalDrive1".into(),
            name: "Test USB".into(),
            bus_type: "USB".into(),
            reported_bytes: size,
            logical_sector_size: 512,
            removable: true,
            is_system_disk: false,
            mount_points: mounts,
            stable_id: None,
        }
    }

    fn write_bytes_at_sector(dev: &mut SimBlockDevice, sector_offset: u64, payload: &[u8]) {
        let sec = u64::from(dev.sector_size());
        assert_eq!(sector_offset % sec, 0);
        let aligned_len = payload.len().div_ceil(sec as usize) * (sec as usize);
        let mut buf = AlignedBuf::new(aligned_len, sec as usize).unwrap();
        buf.as_mut_slice()[..payload.len()].copy_from_slice(payload);
        dev.write_at(sector_offset, buf.as_slice()).unwrap();
    }

    fn temp_output_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "sdt_recovery_test_{name}_{}_{nanos}",
            std::process::id()
        ))
    }

    fn jpeg_file(body: usize) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8, 0xFF, 0xDA, 0, 8, 0, 0, 0, 0, 0, 0];
        out.resize(out.len() + body, 0x11);
        out.extend_from_slice(JPEG_FOOTER);
        out
    }

    fn png_file(body: u32) -> Vec<u8> {
        let mut out = PNG_HEADER.to_vec();
        for (len, name) in [(13, b"IHDR"), (body, b"IDAT")] {
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(name);
            out.resize(out.len() + len as usize + 4, 0x22);
        }
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(PNG_FOOTER);
        out
    }

    fn zip_file(name: &[u8], body: usize) -> Vec<u8> {
        let mut out = ZIP_HEADER.to_vec();
        out.extend_from_slice(&[0; 14]);
        out.extend_from_slice(&(body as u32).to_le_bytes());
        out.extend_from_slice(&(body as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&[0; 2]);
        out.extend_from_slice(name);
        out.resize(out.len() + body, 0x33);
        out.extend_from_slice(ZIP_EOCD);
        out.extend_from_slice(&[0; 18]);
        out
    }

    fn save_all(
        device: &StorageDevice,
        dev: &mut impl BlockDevice,
        items: &[RecoverableFile],
        out: &Path,
    ) -> Result<RecoveryExtractReport, String> {
        extract_carved_files(device, dev, items, out, &AtomicBool::new(false), |_| {})
    }

    #[test]
    fn carves_and_extracts_jpeg_png_pdf_and_zip_byte_for_byte() {
        let size = 256 * 1024u64;
        let device = test_device(size, vec![]);
        let mut sim = SimBlockDevice::new(size, 512, FaultMode::Healthy);

        let jpeg = jpeg_file(640);
        let png = png_file(900);

        let mut pdf = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\n".to_vec();
        pdf.extend_from_slice(&[b'A'; 300]);
        pdf.extend_from_slice(b"\n%%EOF");

        let zip = zip_file(b"a.txt", 700);

        write_bytes_at_sector(&mut sim, 4096, &jpeg);
        write_bytes_at_sector(&mut sim, 16384, &png);
        write_bytes_at_sector(&mut sim, 32768, &pdf);
        write_bytes_at_sector(&mut sim, 49152, &zip);
        sim.sync_all().unwrap();

        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();
        let scan = scan_block_device(&device, &mut sim, &[], 100, &cancel, |evt| {
            events.push(evt);
        })
        .unwrap();

        assert!(!scan.cancelled);
        assert_eq!(scan.scanned_bytes, size);
        assert_eq!(scan.files.len(), 4);
        assert!(events.iter().any(|e| e.phase == RecoveryPhase::Complete));

        assert_eq!(scan.files[0].file_type, "jpeg");
        assert_eq!(scan.files[0].offset_bytes, 4096);
        assert_eq!(scan.files[0].size_bytes, jpeg.len() as u64);
        assert_eq!(scan.files[0].confidence, "high");

        assert_eq!(scan.files[1].file_type, "png");
        assert_eq!(scan.files[1].offset_bytes, 16384);
        assert_eq!(scan.files[1].size_bytes, png.len() as u64);
        assert_eq!(scan.files[1].confidence, "high");

        assert_eq!(scan.files[2].file_type, "pdf");
        assert_eq!(scan.files[2].offset_bytes, 32768);
        assert_eq!(scan.files[2].size_bytes, pdf.len() as u64);
        assert_eq!(scan.files[2].confidence, "high");

        assert_eq!(scan.files[3].file_type, "zip");
        assert_eq!(scan.files[3].offset_bytes, 49152);
        assert_eq!(scan.files[3].size_bytes, zip.len() as u64);
        assert_eq!(scan.files[3].confidence, "high");

        let out_dir = temp_output_dir("extract_all");
        let extract = save_all(&device, &mut sim, &scan.files, &out_dir).unwrap();
        assert_eq!(extract.recovered_count, 4);
        assert_eq!(
            extract.total_bytes_recovered,
            (jpeg.len() + png.len() + pdf.len() + zip.len()) as u64
        );
        assert_eq!(extract.saved_paths.len(), 4);

        assert_eq!(std::fs::read(&extract.saved_paths[0]).unwrap(), jpeg);
        assert_eq!(std::fs::read(&extract.saved_paths[1]).unwrap(), png);
        assert_eq!(std::fs::read(&extract.saved_paths[2]).unwrap(), pdf);
        assert_eq!(std::fs::read(&extract.saved_paths[3]).unwrap(), zip);

        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn carves_across_one_mib_chunk_boundary_and_marks_missing_footer_medium() {
        let size = 2 * 1024 * 1024u64;
        let device = test_device(size, vec![]);
        let mut sim = SimBlockDevice::new(size, 512, FaultMode::Healthy);

        // Place a PNG starting just before the 1 MiB chunk boundary with its IEND footer past 1 MiB.
        let png_offset = 1024 * 1024 - 512;
        let spanning_png = png_file(1024);
        write_bytes_at_sector(&mut sim, png_offset, &spanning_png);

        // Place a truncated JPEG near the end without an EOI footer.
        let trunc_offset = 1536 * 1024;
        let mut trunc_jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0];
        trunc_jpeg.extend_from_slice(&[0x77; 256]);
        write_bytes_at_sector(&mut sim, trunc_offset, &trunc_jpeg);
        sim.sync_all().unwrap();

        let cancel = AtomicBool::new(false);
        let scan = scan_block_device(&device, &mut sim, &[], 100, &cancel, |_| {}).unwrap();
        assert_eq!(scan.files.len(), 2);

        assert_eq!(scan.files[0].file_type, "png");
        assert_eq!(scan.files[0].offset_bytes, png_offset);
        assert_eq!(scan.files[0].size_bytes, spanning_png.len() as u64);
        assert_eq!(scan.files[0].confidence, "high");

        assert_eq!(scan.files[1].file_type, "jpeg");
        assert_eq!(scan.files[1].offset_bytes, trunc_offset);
        assert_eq!(scan.files[1].confidence, "medium");
        assert_eq!(scan.files[1].size_bytes, size - trunc_offset);

        let out_dir = temp_output_dir("cross_chunk");
        let extract = save_all(&device, &mut sim, &scan.files[..1], &out_dir).unwrap();
        assert_eq!(
            std::fs::read(&extract.saved_paths[0]).unwrap(),
            spanning_png
        );
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn carves_mp4_and_sqlite_and_respects_file_type_filter_and_max_results() {
        let size = 128 * 1024u64;
        let device = test_device(size, vec![]);
        let mut sim = SimBlockDevice::new(size, 512, FaultMode::Healthy);

        let mut mp4 = Vec::new();
        mp4.extend_from_slice(&20u32.to_be_bytes());
        mp4.extend_from_slice(b"ftypisom");
        mp4.extend_from_slice(&0u32.to_be_bytes());
        mp4.extend_from_slice(b"isom");
        mp4.extend_from_slice(&32u32.to_be_bytes());
        mp4.extend_from_slice(b"moov");
        mp4.extend_from_slice(&[0x55; 24]);

        let mut sqlite = vec![0u8; 4096];
        sqlite[..16].copy_from_slice(SQLITE_HEADER);
        sqlite[16..18].copy_from_slice(&1024u16.to_be_bytes());
        sqlite[28..32].copy_from_slice(&4u32.to_be_bytes());

        write_bytes_at_sector(&mut sim, 2048, &mp4);
        write_bytes_at_sector(&mut sim, 8192, &sqlite);
        sim.sync_all().unwrap();

        let cancel = AtomicBool::new(false);
        let only_sqlite = scan_block_device(
            &device,
            &mut sim,
            &["sqlite".to_string()],
            10,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(only_sqlite.files.len(), 1);
        assert_eq!(only_sqlite.files[0].file_type, "sqlite");
        assert_eq!(only_sqlite.files[0].size_bytes, 4096);
        assert_eq!(only_sqlite.files[0].confidence, "high");

        let capped = scan_block_device(&device, &mut sim, &[], 1, &cancel, |_| {}).unwrap();
        assert_eq!(capped.files.len(), 1);
        assert_eq!(capped.files[0].file_type, "mp4");
        assert_eq!(capped.files[0].size_bytes, mp4.len() as u64);
        assert_eq!(capped.files[0].confidence, "high");
    }

    #[test]
    fn repeated_extraction_uses_new_folder_and_never_overwrites() {
        let size = 64 * 1024u64;
        let device = test_device(size, vec![]);
        let mut sim = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        write_bytes_at_sector(&mut sim, 512, &[0x5A; 256]);
        sim.sync_all().unwrap();
        let item = RecoverableFile {
            id: "rec-0001".into(),
            file_type: "jpeg".into(),
            category: "photo".into(),
            extension: "jpg".into(),
            offset_bytes: 512,
            size_bytes: 256,
            confidence: "high".into(),
            ..Default::default()
        };

        let out_dir = temp_output_dir("no_overwrite");
        std::fs::create_dir_all(&out_dir).unwrap();
        let existing = out_dir.join("recovered_0000.jpg");
        std::fs::write(&existing, b"keep me").unwrap();

        let items = std::slice::from_ref(&item);
        let first = save_all(&device, &mut sim, items, &out_dir).unwrap();
        std::fs::write(&first.saved_paths[0], b"user edit").unwrap();
        let second = save_all(&device, &mut sim, items, &out_dir).unwrap();

        assert_ne!(first.output_dir, second.output_dir);
        for report in [&first, &second] {
            let run_dir = std::path::Path::new(&report.output_dir);
            assert_eq!(run_dir.parent().unwrap(), out_dir.as_path());
            assert!(std::path::Path::new(&report.saved_paths[0]).starts_with(run_dir));
        }
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep me");
        assert_eq!(std::fs::read(&first.saved_paths[0]).unwrap(), b"user edit");
        assert_eq!(std::fs::read(&second.saved_paths[0]).unwrap(), [0x5A; 256]);

        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn refuses_extracting_onto_source_device_mount_point() {
        let size = 64 * 1024u64;
        #[cfg(target_os = "windows")]
        let (mounts, target_on_src) = (vec!["E:\\".to_string()], PathBuf::from(r"E:\recovered"));
        #[cfg(not(target_os = "windows"))]
        let (mounts, target_on_src) = (
            vec!["/mnt/usb".to_string()],
            PathBuf::from("/mnt/usb/recovered"),
        );

        let device = test_device(size, mounts);
        let mut sim = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        let item = RecoverableFile {
            id: "rec-0001".into(),
            file_type: "jpeg".into(),
            category: "photo".into(),
            extension: "jpg".into(),
            offset_bytes: 512,
            size_bytes: 256,
            confidence: "high".into(),
            ..Default::default()
        };

        let err = save_all(&device, &mut sim, &[item], &target_on_src).unwrap_err();
        assert!(err.contains("located on source device"));
        assert_eq!(sim.read_count, 0);
    }

    #[test]
    fn cancellation_stops_scan_cleanly() {
        let size = 64 * 1024u64;
        let device = test_device(size, vec![]);
        let mut sim = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        let cancel = AtomicBool::new(true);
        let mut events = Vec::new();

        let report = scan_block_device(&device, &mut sim, &[], 100, &cancel, |evt| {
            events.push(evt);
        })
        .unwrap();

        assert!(report.cancelled);
        assert_eq!(report.scanned_bytes, 0);
        assert_eq!(sim.read_count, 0);
        assert!(events.iter().any(|e| e.phase == RecoveryPhase::Cancelled));
    }

    #[test]
    fn recovery_types_serialize_with_camel_case_keys() {
        let file = RecoverableFile {
            id: "rec-0001".into(),
            file_type: "jpeg".into(),
            category: "photo".into(),
            extension: "jpg".into(),
            offset_bytes: 4096,
            size_bytes: 1024,
            confidence: "high".into(),
            ..Default::default()
        };
        let file_json = serde_json::to_value(&file).unwrap();
        let file_obj = file_json.as_object().unwrap();
        assert!(file_obj.contains_key("fileType"));
        assert!(file_obj.contains_key("category"));
        assert!(file_obj.contains_key("offsetBytes"));
        assert!(file_obj.contains_key("sizeBytes"));

        let evt = RecoveryProgressEvent {
            phase: RecoveryPhase::Scanning,
            percent: 50.0,
            scanned_bytes: 1024,
            total_bytes: 2048,
            files_found: 2,
        };
        let evt_json = serde_json::to_value(&evt).unwrap();
        let evt_obj = evt_json.as_object().unwrap();
        assert_eq!(evt_obj["phase"], "scanning");
        assert!(evt_obj.contains_key("scannedBytes"));
        assert!(evt_obj.contains_key("totalBytes"));
        assert!(evt_obj.contains_key("filesFound"));

        let scan = RecoveryScanReport {
            device_id: "dev1".into(),
            scanned_bytes: 2048,
            files: vec![file],
            elapsed_ms: 12,
            cancelled: false,
            limit_reached: false,
            unreadable_bytes: 0,
            summary: "ok".into(),
        };
        let scan_json = serde_json::to_value(&scan).unwrap();
        let scan_obj = scan_json.as_object().unwrap();
        assert!(scan_obj.contains_key("deviceId"));
        assert!(scan_obj.contains_key("scannedBytes"));
        assert!(scan_obj.contains_key("elapsedMs"));

        let extract = RecoveryExtractReport {
            output_dir: "/tmp/out".into(),
            recovered_count: 1,
            total_bytes_recovered: 1024,
            saved_paths: vec!["/tmp/out/recovered_0000.jpg".into()],
            failed: Vec::new(),
            unreadable_bytes: 0,
            cancelled: false,
            summary: "ok".into(),
        };
        let extract_json = serde_json::to_value(&extract).unwrap();
        let extract_obj = extract_json.as_object().unwrap();
        assert!(extract_obj.contains_key("outputDir"));
        assert!(extract_obj.contains_key("recoveredCount"));
        assert!(extract_obj.contains_key("totalBytesRecovered"));
        assert!(extract_obj.contains_key("savedPaths"));
    }

    #[test]
    fn carves_expanded_formats_and_filters_by_category() {
        let size = 256 * 1024u64;
        let device = test_device(size, vec![]);
        let mut sim = SimBlockDevice::new(size, 512, FaultMode::Healthy);

        let mut gif = b"GIF89a\x10\x00\x10\x00\x00\x00\x00".to_vec();
        gif.extend_from_slice(&[0x2C, 0, 0, 0, 0, 16, 0, 16, 0, 0, 2, 120]);
        gif.extend_from_slice(&[0x22; 120]);
        gif.extend_from_slice(&[0, 0x3B]);

        // WEBP (RIFF + size + WEBP)
        let mut webp = Vec::new();
        webp.extend_from_slice(b"RIFF");
        webp.extend_from_slice(&200u32.to_le_bytes());
        webp.extend_from_slice(b"WEBP");
        webp.extend_from_slice(&[0x33; 196]);

        // WAV (RIFF + size + WAVE)
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&300u32.to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(&[0x44; 296]);

        // 7z (32-byte header + next_offset=100 + next_size=40)
        let mut seven_z = vec![0u8; 32 + 100 + 40];
        seven_z[..6].copy_from_slice(SEVEN_Z_HEADER);
        seven_z[12..20].copy_from_slice(&100u64.to_le_bytes());
        seven_z[20..28].copy_from_slice(&40u64.to_le_bytes());

        // DOCX (ZIP local header with "word/" inside first 512 bytes + EOCD)
        let docx = zip_file(b"word/document.xml", 200);

        // MOV (ftypqt  )
        let mut mov = Vec::new();
        mov.extend_from_slice(&20u32.to_be_bytes());
        mov.extend_from_slice(b"ftypqt  ");
        mov.extend_from_slice(&0u32.to_be_bytes());
        mov.extend_from_slice(b"qt  ");
        mov.extend_from_slice(&24u32.to_be_bytes());
        mov.extend_from_slice(b"moov");
        mov.extend_from_slice(&[0x66; 16]);

        write_bytes_at_sector(&mut sim, 4096, &gif);
        write_bytes_at_sector(&mut sim, 8192, &webp);
        write_bytes_at_sector(&mut sim, 12288, &wav);
        write_bytes_at_sector(&mut sim, 16384, &seven_z);
        write_bytes_at_sector(&mut sim, 20480, &docx);
        write_bytes_at_sector(&mut sim, 24576, &mov);
        sim.sync_all().unwrap();

        let cancel = AtomicBool::new(false);
        let all = scan_block_device(&device, &mut sim, &[], 50, &cancel, |_| {}).unwrap();
        assert_eq!(all.files.len(), 6);

        assert_eq!(all.files[0].file_type, "gif");
        assert_eq!(all.files[0].category, "photo");
        assert_eq!(all.files[0].size_bytes, gif.len() as u64);
        assert_eq!(all.files[0].confidence, "high");

        assert_eq!(all.files[1].file_type, "webp");
        assert_eq!(all.files[1].category, "photo");
        assert_eq!(all.files[1].size_bytes, webp.len() as u64);
        assert_eq!(all.files[1].confidence, "high");

        assert_eq!(all.files[2].file_type, "wav");
        assert_eq!(all.files[2].category, "audio");
        assert_eq!(all.files[2].size_bytes, wav.len() as u64);
        assert_eq!(all.files[2].confidence, "high");

        assert_eq!(all.files[3].file_type, "7z");
        assert_eq!(all.files[3].category, "archive");
        assert_eq!(all.files[3].size_bytes, seven_z.len() as u64);
        assert_eq!(all.files[3].confidence, "high");

        assert_eq!(all.files[4].file_type, "docx");
        assert_eq!(all.files[4].category, "document");
        assert_eq!(all.files[4].size_bytes, docx.len() as u64);
        assert_eq!(all.files[4].confidence, "high");

        assert_eq!(all.files[5].file_type, "mov");
        assert_eq!(all.files[5].category, "video");
        assert_eq!(all.files[5].size_bytes, mov.len() as u64);
        assert_eq!(all.files[5].confidence, "high");

        // Category filtering checks
        let photos = scan_block_device(
            &device,
            &mut sim,
            &["photo".to_string()],
            50,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(photos.files.len(), 2);
        assert!(photos.files.iter().all(|f| f.category == "photo"));

        let docs = scan_block_device(
            &device,
            &mut sim,
            &["document".to_string()],
            50,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(docs.files.len(), 1);
        assert_eq!(docs.files[0].file_type, "docx");

        let archives = scan_block_device(
            &device,
            &mut sim,
            &["archive".to_string()],
            50,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(archives.files.len(), 1);
        assert_eq!(archives.files[0].file_type, "7z");

        let audio = scan_block_device(
            &device,
            &mut sim,
            &["audio".to_string()],
            50,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(audio.files.len(), 1);
        assert_eq!(audio.files[0].file_type, "wav");
    }

    #[test]
    fn scan_survives_bad_sectors_and_reports_the_limit() {
        let size = 4 * 1024 * 1024u64;
        let device = test_device(size, vec![]);
        let photo = jpeg_file(3000);
        let mut disk = salvage::tests::FaultyDisk {
            data: vec![0; size as usize],
            bad: std::iter::once(1_310_720..1_312_000).collect(),
            unplugged: false,
        };
        for at in [8192usize, 3 * 1024 * 1024] {
            disk.data[at..at + photo.len()].copy_from_slice(&photo);
        }
        let cancel = AtomicBool::new(false);
        let all = scan_block_device(&device, &mut disk, &[], 10, &cancel, |_| {}).unwrap();
        assert_eq!(all.files.len(), 2);
        assert_eq!(all.files[1].size_bytes, photo.len() as u64);
        assert_eq!(all.unreadable_bytes, 4096);
        assert!(!all.limit_reached);

        let first = scan_block_device(&device, &mut disk, &[], 1, &cancel, |_| {}).unwrap();
        assert!(first.limit_reached);
    }

    #[test]
    fn extraction_keeps_names_joins_pieces_and_continues_after_a_bad_item() {
        let size = 64 * 1024u64;
        let device = test_device(size, vec![]);
        let mut sim = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        write_bytes_at_sector(&mut sim, 4096, &[1; 512]);
        write_bytes_at_sector(&mut sim, 1024, &[2; 512]);
        sim.sync_all().unwrap();
        let extent = |offset, length| FileExtent {
            offset_bytes: offset,
            length_bytes: length,
        };
        let named = |name: &str, size, extents| RecoverableFile {
            name: Some(name.into()),
            folder: Some("../Photos/2026".into()),
            size_bytes: size,
            extents,
            ..Default::default()
        };
        let split = vec![
            extent(Some(4096), 512),
            extent(None, 100),
            extent(Some(1024), 512),
        ];
        let items = [
            named("gone.txt", 10, vec![extent(Some(size), 512)]),
            named("trip.jpg", 1000, split.clone()),
            named("trip.jpg", 20, split),
            RecoverableFile {
                inline_data: Some(b"note".to_vec()),
                ..named("note.txt", 4, Vec::new())
            },
        ];
        let out = temp_output_dir("named");
        let report = save_all(&device, &mut sim, &items, &out).unwrap();
        assert_eq!(report.recovered_count, 3);
        assert_eq!(report.failed.len(), 1);
        assert!(report.failed[0].starts_with("gone.txt"));
        for path in &report.saved_paths {
            assert!(Path::new(path).starts_with(&report.output_dir));
            assert!(!path.contains(".."));
        }
        let mut expected = vec![1u8; 512];
        expected.resize(612, 0);
        expected.resize(1000, 2);
        assert_eq!(fs::read(&report.saved_paths[0]).unwrap(), expected);
        assert!(report.saved_paths[1].ends_with("trip (2).jpg"));
        assert_eq!(fs::read(&report.saved_paths[2]).unwrap(), b"note");
        let _ = fs::remove_dir_all(&out);
    }
}
