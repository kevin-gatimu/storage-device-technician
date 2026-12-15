//! Streaming signature-based deleted-file carving and safe extraction engine.

pub mod repair;
pub mod wizard;

use std::fs::{File, create_dir_all};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::storage::{
    StorageDevice,
    imaging::path_is_on_device_mounts,
    verify::{AlignedBuf, BlockDevice},
};

/// Streaming I/O chunk size (1 MiB) for signature carving scans and extractions.
const SCAN_CHUNK_BYTES: usize = 1024 * 1024;

/// Overlap bytes retained across chunk boundaries so footers and box headers are never split.
const CHUNK_TAIL_OVERLAP: usize = 64;

/// Maximum lookahead span (16 MiB) when searching for a carved file's footer across chunks.
const MAX_CARVE_CAP_BYTES: u64 = 16 * 1024 * 1024;

/// Fallback size (2 MiB) used when a valid header has no detectable footer before EOF or cap.
const FALLBACK_CARVE_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum concurrent open carve candidates tracked across chunk boundaries.
const MAX_OPEN_CARVES: usize = 64;

const JPEG_HEADER: &[u8] = &[0xFF, 0xD8, 0xFF];
const JPEG_FOOTER: &[u8] = &[0xFF, 0xD9];

const PNG_HEADER: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
const PNG_FOOTER: &[u8] = &[0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82];

const GIF87_HEADER: &[u8] = b"GIF87a";
const GIF89_HEADER: &[u8] = b"GIF89a";
const GIF_TRAILER: &[u8] = &[0x3B];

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
const ZIP_EOCD_MIN_BYTES: usize = 22;
const SEVEN_Z_HEADER: &[u8] = &[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
const RAR_HEADER: &[u8] = &[0x52, 0x61, 0x72, 0x21, 0x1A, 0x07];

const SQLITE_HEADER: &[u8] = b"SQLite format 3\0";
const SQLITE_HEADER_PROBE_BYTES: usize = 32;

const KNOWN_MP4_BOXES: &[[u8; 4]] = &[
    *b"ftyp", *b"pdin", *b"moov", *b"moof", *b"mfra", *b"mdat", *b"free", *b"skip", *b"meta",
    *b"wide", *b"uuid", *b"meco", *b"styp", *b"sidx", *b"ssix", *b"prft", *b"emsg",
];

/// Metadata for a carved file candidate discovered during a block device scan.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RecoverableFile {
    pub id: String,
    pub file_type: String,
    pub category: String,
    pub extension: String,
    pub offset_bytes: u64,
    pub size_bytes: u64,
    pub confidence: String,
}

/// Lifecycle phase emitted in `RecoveryProgressEvent`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum RecoveryPhase {
    Scanning,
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
    Mp4,
    Mov,
    Avi,
    Mkv,
    Mp3,
    Wav,
    Flac,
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
            Self::Mp4 => "mp4",
            Self::Mov => "mov",
            Self::Avi => "avi",
            Self::Mkv => "mkv",
            Self::Mp3 => "mp3",
            Self::Wav => "wav",
            Self::Flac => "flac",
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
            Self::Jpeg | Self::Png | Self::Gif | Self::Webp | Self::Bmp | Self::Tiff => "photo",
            Self::Mp4 | Self::Mov | Self::Avi | Self::Mkv => "video",
            Self::Mp3 | Self::Wav | Self::Flac => "audio",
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
            Self::Mp4 => "mp4",
            Self::Mov => "mov",
            Self::Avi => "avi",
            Self::Mkv => "mkv",
            Self::Mp3 => "mp3",
            Self::Wav => "wav",
            Self::Flac => "flac",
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

    fn header_len(self) -> usize {
        match self {
            Self::Jpeg => JPEG_HEADER.len(),
            Self::Png => PNG_HEADER.len(),
            Self::Gif => 13,
            Self::Webp | Self::Avi | Self::Wav | Self::Mp4 | Self::Mov => 12,
            Self::Bmp => 6,
            Self::Tiff => 4,
            Self::Mkv => MKV_HEADER.len(),
            Self::Mp3 => MP3_ID3_HEADER.len(),
            Self::Flac => FLAC_HEADER.len(),
            Self::Pdf => PDF_HEADER.len(),
            Self::Docx | Self::Xlsx | Self::Pptx | Self::Zip => ZIP_HEADER.len(),
            Self::SevenZ => 32,
            Self::Rar => RAR_HEADER.len(),
            Self::Sqlite => SQLITE_HEADER.len(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct EnabledTypes {
    jpeg: bool,
    png: bool,
    gif: bool,
    webp: bool,
    bmp: bool,
    tiff: bool,
    mp4: bool,
    mov: bool,
    avi: bool,
    mkv: bool,
    mp3: bool,
    wav: bool,
    flac: bool,
    pdf: bool,
    docx: bool,
    xlsx: bool,
    pptx: bool,
    zip: bool,
    seven_z: bool,
    rar: bool,
    sqlite: bool,
}

impl EnabledTypes {
    fn from_filter(file_types: &[String]) -> Self {
        if file_types.is_empty() {
            return Self {
                jpeg: true,
                png: true,
                gif: true,
                webp: true,
                bmp: true,
                tiff: true,
                mp4: true,
                mov: true,
                avi: true,
                mkv: true,
                mp3: true,
                wav: true,
                flac: true,
                pdf: true,
                docx: true,
                xlsx: true,
                pptx: true,
                zip: true,
                seven_z: true,
                rar: true,
                sqlite: true,
            };
        }

        let mut enabled = Self::default();
        for raw in file_types {
            match raw.trim().to_ascii_lowercase().as_str() {
                "jpeg" | "jpg" => enabled.jpeg = true,
                "png" => enabled.png = true,
                "gif" => enabled.gif = true,
                "webp" => enabled.webp = true,
                "bmp" => enabled.bmp = true,
                "tiff" | "tif" => enabled.tiff = true,
                "mp4" => enabled.mp4 = true,
                "mov" => enabled.mov = true,
                "avi" => enabled.avi = true,
                "mkv" => enabled.mkv = true,
                "mp3" => enabled.mp3 = true,
                "wav" => enabled.wav = true,
                "flac" => enabled.flac = true,
                "pdf" => enabled.pdf = true,
                "docx" => enabled.docx = true,
                "xlsx" => enabled.xlsx = true,
                "pptx" => enabled.pptx = true,
                "zip" => enabled.zip = true,
                "7z" => enabled.seven_z = true,
                "rar" => enabled.rar = true,
                "sqlite" | "sqlite3" => enabled.sqlite = true,
                "photo" | "photos" => {
                    enabled.jpeg = true;
                    enabled.png = true;
                    enabled.gif = true;
                    enabled.webp = true;
                    enabled.bmp = true;
                    enabled.tiff = true;
                }
                "video" | "videos" => {
                    enabled.mp4 = true;
                    enabled.mov = true;
                    enabled.avi = true;
                    enabled.mkv = true;
                }
                "audio" => {
                    enabled.mp3 = true;
                    enabled.wav = true;
                    enabled.flac = true;
                }
                "document" | "documents" => {
                    enabled.pdf = true;
                    enabled.docx = true;
                    enabled.xlsx = true;
                    enabled.pptx = true;
                }
                "archive" | "archives" => {
                    enabled.zip = true;
                    enabled.seven_z = true;
                    enabled.rar = true;
                }
                "database" | "databases" => {
                    enabled.sqlite = true;
                }
                _ => {}
            }
        }
        enabled
    }

    fn is_enabled(self, kind: CarveKind) -> bool {
        match kind {
            CarveKind::Jpeg => self.jpeg,
            CarveKind::Png => self.png,
            CarveKind::Gif => self.gif,
            CarveKind::Webp => self.webp,
            CarveKind::Bmp => self.bmp,
            CarveKind::Tiff => self.tiff,
            CarveKind::Mp4 => self.mp4,
            CarveKind::Mov => self.mov,
            CarveKind::Avi => self.avi,
            CarveKind::Mkv => self.mkv,
            CarveKind::Mp3 => self.mp3,
            CarveKind::Wav => self.wav,
            CarveKind::Flac => self.flac,
            CarveKind::Pdf => self.pdf,
            CarveKind::Docx => self.docx,
            CarveKind::Xlsx => self.xlsx,
            CarveKind::Pptx => self.pptx,
            CarveKind::Zip => self.zip,
            CarveKind::SevenZ => self.seven_z,
            CarveKind::Rar => self.rar,
            CarveKind::Sqlite => self.sqlite,
        }
    }

    fn any(self) -> bool {
        self.jpeg
            || self.png
            || self.gif
            || self.webp
            || self.bmp
            || self.tiff
            || self.mp4
            || self.mov
            || self.avi
            || self.mkv
            || self.mp3
            || self.wav
            || self.flac
            || self.pdf
            || self.docx
            || self.xlsx
            || self.pptx
            || self.zip
            || self.seven_z
            || self.rar
            || self.sqlite
    }
}

#[derive(Debug, Clone)]
enum OpenKindState {
    Footer {
        searched_until: u64,
    },
    IsoBmff {
        next_box_offset: u64,
        saw_media_box: bool,
    },
    Riff,
    Bmp,
    SevenZ,
    Sqlite,
    Fallback,
}

#[derive(Debug, Clone)]
struct OpenCarve {
    kind: CarveKind,
    start_offset: u64,
    state: OpenKindState,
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

fn build_carved_file(
    kind: CarveKind,
    offset_bytes: u64,
    size_bytes: u64,
    confidence: &str,
) -> RecoverableFile {
    RecoverableFile {
        id: String::new(),
        file_type: kind.file_type().to_string(),
        category: kind.category().to_string(),
        extension: kind.extension().to_string(),
        offset_bytes,
        size_bytes,
        confidence: confidence.to_string(),
    }
}

fn capped_fallback_size(start_offset: u64, upper_bound: u64) -> u64 {
    upper_bound
        .saturating_sub(start_offset)
        .clamp(1, FALLBACK_CARVE_BYTES)
}

/// Attempts to advance an open carve across `window` (`[window_base .. window_end)`).
///
/// Returns `Some(RecoverableFile)` once the file's boundary or carve cap is resolved, or `None`
/// if more bytes from subsequent chunks are needed.
fn try_advance_open_carve(
    open: &mut OpenCarve,
    window: &[u8],
    window_base: u64,
    total_bytes: u64,
) -> Option<RecoverableFile> {
    let window_end = window_base + window.len() as u64;
    let max_end = open
        .start_offset
        .saturating_add(MAX_CARVE_CAP_BYTES)
        .min(total_bytes);

    match &mut open.state {
        OpenKindState::Footer { searched_until } => {
            let footer_start_min = open.start_offset + open.kind.header_len() as u64;
            let search_abs = (*searched_until).max(footer_start_min);
            if search_abs >= window_end {
                return None;
            }
            let start_idx = search_abs.saturating_sub(window_base) as usize;
            let limit_abs = window_end.min(max_end);
            let end_idx = limit_abs.saturating_sub(window_base) as usize;
            if end_idx <= start_idx {
                if window_end >= max_end {
                    return Some(build_carved_file(
                        open.kind,
                        open.start_offset,
                        capped_fallback_size(open.start_offset, total_bytes),
                        "medium",
                    ));
                }
                return None;
            }
            let slice = &window[start_idx..end_idx];

            match open.kind {
                CarveKind::Jpeg => {
                    if let Some(pos) = find_subslice(slice, JPEG_FOOTER) {
                        let end_abs = window_base + (start_idx + pos + JPEG_FOOTER.len()) as u64;
                        return Some(build_carved_file(
                            CarveKind::Jpeg,
                            open.start_offset,
                            end_abs - open.start_offset,
                            "high",
                        ));
                    }
                    *searched_until = limit_abs.saturating_sub(JPEG_FOOTER.len() as u64 - 1);
                }
                CarveKind::Png => {
                    if let Some(pos) = find_subslice(slice, PNG_FOOTER) {
                        let end_abs = window_base + (start_idx + pos + PNG_FOOTER.len()) as u64;
                        return Some(build_carved_file(
                            CarveKind::Png,
                            open.start_offset,
                            end_abs - open.start_offset,
                            "high",
                        ));
                    }
                    *searched_until = limit_abs.saturating_sub(PNG_FOOTER.len() as u64 - 1);
                }
                CarveKind::Gif => {
                    if let Some(pos) = find_subslice(slice, GIF_TRAILER) {
                        let end_abs = window_base + (start_idx + pos + GIF_TRAILER.len()) as u64;
                        return Some(build_carved_file(
                            CarveKind::Gif,
                            open.start_offset,
                            end_abs - open.start_offset,
                            "high",
                        ));
                    }
                    *searched_until = limit_abs;
                }
                CarveKind::Pdf => {
                    if let Some(pos) = find_subslice(slice, PDF_FOOTER) {
                        let end_abs = window_base + (start_idx + pos + PDF_FOOTER.len()) as u64;
                        return Some(build_carved_file(
                            CarveKind::Pdf,
                            open.start_offset,
                            end_abs - open.start_offset,
                            "high",
                        ));
                    }
                    *searched_until = limit_abs.saturating_sub(PDF_FOOTER.len() as u64 - 1);
                }
                CarveKind::Zip | CarveKind::Docx | CarveKind::Xlsx | CarveKind::Pptx => {
                    let mut scan_offset = 0usize;
                    while let Some(rel) = find_subslice(&slice[scan_offset..], ZIP_EOCD) {
                        let eocd_idx = start_idx + scan_offset + rel;
                        if eocd_idx + ZIP_EOCD_MIN_BYTES <= window.len() {
                            let comment_len =
                                u16::from_le_bytes([window[eocd_idx + 20], window[eocd_idx + 21]])
                                    as u64;
                            let end_abs = (window_base + (eocd_idx + ZIP_EOCD_MIN_BYTES) as u64)
                                .saturating_add(comment_len)
                                .min(total_bytes);
                            if end_abs <= max_end {
                                return Some(build_carved_file(
                                    open.kind,
                                    open.start_offset,
                                    end_abs - open.start_offset,
                                    "high",
                                ));
                            }
                        } else if window_end < total_bytes && window_end < max_end {
                            // Keep EOCD candidate straddling chunk end in overlap for the next chunk.
                            *searched_until = (window_base + eocd_idx as u64).max(footer_start_min);
                            return None;
                        }
                        scan_offset += rel + 1;
                    }
                    *searched_until = limit_abs.saturating_sub((ZIP_EOCD_MIN_BYTES - 1) as u64);
                }
                _ => {}
            }

            if window_end >= max_end {
                return Some(build_carved_file(
                    open.kind,
                    open.start_offset,
                    capped_fallback_size(open.start_offset, total_bytes),
                    "medium",
                ));
            }
            None
        }
        OpenKindState::IsoBmff {
            next_box_offset,
            saw_media_box,
        } => {
            loop {
                if *next_box_offset >= max_end {
                    let size = if *saw_media_box {
                        max_end - open.start_offset
                    } else {
                        capped_fallback_size(open.start_offset, total_bytes)
                    };
                    let conf = if *saw_media_box { "high" } else { "medium" };
                    return Some(build_carved_file(open.kind, open.start_offset, size, conf));
                }

                if *next_box_offset + 8 > window_end {
                    return None;
                }

                let idx = (*next_box_offset - window_base) as usize;
                let raw_size = u32::from_be_bytes([
                    window[idx],
                    window[idx + 1],
                    window[idx + 2],
                    window[idx + 3],
                ]);
                let fourcc: [u8; 4] = [
                    window[idx + 4],
                    window[idx + 5],
                    window[idx + 6],
                    window[idx + 7],
                ];

                if !KNOWN_MP4_BOXES.contains(&fourcc) {
                    let size = if *saw_media_box {
                        (*next_box_offset - open.start_offset).max(1)
                    } else {
                        capped_fallback_size(open.start_offset, total_bytes)
                    };
                    let conf = if *saw_media_box { "high" } else { "medium" };
                    return Some(build_carved_file(open.kind, open.start_offset, size, conf));
                }

                let box_size = if raw_size == 1 {
                    if *next_box_offset + 16 > window_end {
                        return None;
                    }
                    u64::from_be_bytes([
                        window[idx + 8],
                        window[idx + 9],
                        window[idx + 10],
                        window[idx + 11],
                        window[idx + 12],
                        window[idx + 13],
                        window[idx + 14],
                        window[idx + 15],
                    ])
                } else if raw_size == 0 {
                    // Size 0 in ISO BMFF means the box extends to end of stream.
                    let conf = if *saw_media_box { "high" } else { "medium" };
                    let size = capped_fallback_size(open.start_offset, total_bytes);
                    return Some(build_carved_file(open.kind, open.start_offset, size, conf));
                } else {
                    u64::from(raw_size)
                };

                let min_hdr = if raw_size == 1 { 16 } else { 8 };
                if box_size < min_hdr {
                    let size = if *saw_media_box {
                        (*next_box_offset - open.start_offset).max(1)
                    } else {
                        capped_fallback_size(open.start_offset, total_bytes)
                    };
                    let conf = if *saw_media_box { "high" } else { "medium" };
                    return Some(build_carved_file(open.kind, open.start_offset, size, conf));
                }

                if matches!(&fourcc, b"moov" | b"mdat" | b"moof") {
                    *saw_media_box = true;
                }
                *next_box_offset = next_box_offset.saturating_add(box_size);
            }
        }
        OpenKindState::Riff => {
            if open.start_offset + 12 > window_end {
                return if window_end >= total_bytes {
                    Some(build_carved_file(
                        open.kind,
                        open.start_offset,
                        capped_fallback_size(open.start_offset, total_bytes),
                        "medium",
                    ))
                } else {
                    None
                };
            }
            let idx = (open.start_offset - window_base) as usize;
            let riff_size = u32::from_le_bytes([
                window[idx + 4],
                window[idx + 5],
                window[idx + 6],
                window[idx + 7],
            ]);
            let total_riff = 8u64.saturating_add(u64::from(riff_size));
            let remaining = total_bytes.saturating_sub(open.start_offset);
            if riff_size >= 4 && total_riff <= remaining && total_riff <= MAX_CARVE_CAP_BYTES {
                Some(build_carved_file(
                    open.kind,
                    open.start_offset,
                    total_riff,
                    "high",
                ))
            } else {
                Some(build_carved_file(
                    open.kind,
                    open.start_offset,
                    capped_fallback_size(open.start_offset, total_bytes),
                    "medium",
                ))
            }
        }
        OpenKindState::Bmp => {
            if open.start_offset + 6 > window_end {
                return if window_end >= total_bytes {
                    Some(build_carved_file(
                        CarveKind::Bmp,
                        open.start_offset,
                        capped_fallback_size(open.start_offset, total_bytes),
                        "medium",
                    ))
                } else {
                    None
                };
            }
            let idx = (open.start_offset - window_base) as usize;
            let file_size = u64::from(u32::from_le_bytes([
                window[idx + 2],
                window[idx + 3],
                window[idx + 4],
                window[idx + 5],
            ]));
            let remaining = total_bytes.saturating_sub(open.start_offset);
            if file_size >= 14 && file_size <= remaining && file_size <= MAX_CARVE_CAP_BYTES {
                Some(build_carved_file(
                    CarveKind::Bmp,
                    open.start_offset,
                    file_size,
                    "high",
                ))
            } else {
                Some(build_carved_file(
                    CarveKind::Bmp,
                    open.start_offset,
                    capped_fallback_size(open.start_offset, total_bytes),
                    "medium",
                ))
            }
        }
        OpenKindState::SevenZ => {
            if open.start_offset + 32 > window_end {
                return if window_end >= total_bytes {
                    Some(build_carved_file(
                        CarveKind::SevenZ,
                        open.start_offset,
                        capped_fallback_size(open.start_offset, total_bytes),
                        "medium",
                    ))
                } else {
                    None
                };
            }
            let idx = (open.start_offset - window_base) as usize;
            let next_offset = u64::from_le_bytes([
                window[idx + 12],
                window[idx + 13],
                window[idx + 14],
                window[idx + 15],
                window[idx + 16],
                window[idx + 17],
                window[idx + 18],
                window[idx + 19],
            ]);
            let next_size = u64::from_le_bytes([
                window[idx + 20],
                window[idx + 21],
                window[idx + 22],
                window[idx + 23],
                window[idx + 24],
                window[idx + 25],
                window[idx + 26],
                window[idx + 27],
            ]);
            let remaining = total_bytes.saturating_sub(open.start_offset);
            if let Some(total_7z) = 32u64
                .checked_add(next_offset)
                .and_then(|v| v.checked_add(next_size))
                && next_size > 0
                && total_7z <= remaining
                && total_7z <= MAX_CARVE_CAP_BYTES
            {
                return Some(build_carved_file(
                    CarveKind::SevenZ,
                    open.start_offset,
                    total_7z,
                    "high",
                ));
            }
            Some(build_carved_file(
                CarveKind::SevenZ,
                open.start_offset,
                capped_fallback_size(open.start_offset, total_bytes),
                "medium",
            ))
        }
        OpenKindState::Sqlite => {
            let probe_end = open.start_offset + SQLITE_HEADER_PROBE_BYTES as u64;
            if probe_end > window_end {
                if window_end >= total_bytes {
                    return Some(build_carved_file(
                        CarveKind::Sqlite,
                        open.start_offset,
                        capped_fallback_size(open.start_offset, total_bytes),
                        "medium",
                    ));
                }
                return None;
            }

            let idx = (open.start_offset - window_base) as usize;
            let raw_page_size = u16::from_be_bytes([window[idx + 16], window[idx + 17]]);
            let page_size = if raw_page_size == 1 {
                65_536u64
            } else {
                u64::from(raw_page_size)
            };
            let page_count = u64::from(u32::from_be_bytes([
                window[idx + 28],
                window[idx + 29],
                window[idx + 30],
                window[idx + 31],
            ]));

            let valid_page_size =
                (512..=65_536).contains(&page_size) && page_size.is_power_of_two();
            if valid_page_size && page_count > 0 {
                let db_bytes = page_size.saturating_mul(page_count);
                if db_bytes <= total_bytes.saturating_sub(open.start_offset)
                    && db_bytes <= MAX_CARVE_CAP_BYTES
                {
                    return Some(build_carved_file(
                        CarveKind::Sqlite,
                        open.start_offset,
                        db_bytes,
                        "high",
                    ));
                }
            }

            Some(build_carved_file(
                CarveKind::Sqlite,
                open.start_offset,
                capped_fallback_size(open.start_offset, total_bytes),
                "medium",
            ))
        }
        OpenKindState::Fallback => Some(build_carved_file(
            open.kind,
            open.start_offset,
            capped_fallback_size(open.start_offset, total_bytes),
            "medium",
        )),
    }
}

fn detect_sector_signature(sector: &[u8], enabled: EnabledTypes) -> Option<OpenCarve> {
    let candidate = if sector.starts_with(JPEG_HEADER) {
        Some(OpenCarve {
            kind: CarveKind::Jpeg,
            start_offset: 0,
            state: OpenKindState::Footer { searched_until: 0 },
        })
    } else if sector.starts_with(PNG_HEADER) {
        Some(OpenCarve {
            kind: CarveKind::Png,
            start_offset: 0,
            state: OpenKindState::Footer { searched_until: 0 },
        })
    } else if sector.len() >= 14
        && (sector.starts_with(GIF87_HEADER) || sector.starts_with(GIF89_HEADER))
    {
        Some(OpenCarve {
            kind: CarveKind::Gif,
            start_offset: 0,
            state: OpenKindState::Footer { searched_until: 0 },
        })
    } else if sector.len() >= 12 && &sector[0..4] == b"RIFF" {
        match &sector[8..12] {
            b"WEBP" => Some(OpenCarve {
                kind: CarveKind::Webp,
                start_offset: 0,
                state: OpenKindState::Riff,
            }),
            b"AVI " => Some(OpenCarve {
                kind: CarveKind::Avi,
                start_offset: 0,
                state: OpenKindState::Riff,
            }),
            b"WAVE" => Some(OpenCarve {
                kind: CarveKind::Wav,
                start_offset: 0,
                state: OpenKindState::Riff,
            }),
            _ => None,
        }
    } else if sector.len() >= 14 && sector.starts_with(BMP_HEADER) {
        let bmp_size = u32::from_le_bytes([sector[2], sector[3], sector[4], sector[5]]);
        if (14..=256 * 1024 * 1024).contains(&bmp_size) {
            Some(OpenCarve {
                kind: CarveKind::Bmp,
                start_offset: 0,
                state: OpenKindState::Bmp,
            })
        } else {
            None
        }
    } else if sector.starts_with(TIFF_LE_HEADER) || sector.starts_with(TIFF_BE_HEADER) {
        Some(OpenCarve {
            kind: CarveKind::Tiff,
            start_offset: 0,
            state: OpenKindState::Fallback,
        })
    } else if sector.starts_with(PDF_HEADER) {
        Some(OpenCarve {
            kind: CarveKind::Pdf,
            start_offset: 0,
            state: OpenKindState::Footer { searched_until: 0 },
        })
    } else if sector.starts_with(ZIP_HEADER) {
        let probe = &sector[..sector.len().min(512)];
        let kind = if find_subslice(probe, b"word/").is_some() {
            CarveKind::Docx
        } else if find_subslice(probe, b"xl/").is_some() {
            CarveKind::Xlsx
        } else if find_subslice(probe, b"ppt/").is_some() {
            CarveKind::Pptx
        } else {
            CarveKind::Zip
        };
        Some(OpenCarve {
            kind,
            start_offset: 0,
            state: OpenKindState::Footer { searched_until: 0 },
        })
    } else if sector.starts_with(SEVEN_Z_HEADER) {
        Some(OpenCarve {
            kind: CarveKind::SevenZ,
            start_offset: 0,
            state: OpenKindState::SevenZ,
        })
    } else if sector.starts_with(RAR_HEADER) {
        Some(OpenCarve {
            kind: CarveKind::Rar,
            start_offset: 0,
            state: OpenKindState::Fallback,
        })
    } else if sector.len() >= 12 && &sector[4..8] == b"ftyp" {
        let box_size = u32::from_be_bytes([sector[0], sector[1], sector[2], sector[3]]);
        let brand_ok = sector[8..12].iter().all(|&b| (0x20..=0x7E).contains(&b));
        if (12..=4096).contains(&box_size) && brand_ok {
            let kind = if &sector[8..12] == b"qt  " {
                CarveKind::Mov
            } else {
                CarveKind::Mp4
            };
            Some(OpenCarve {
                kind,
                start_offset: 0,
                state: OpenKindState::IsoBmff {
                    next_box_offset: u64::from(box_size),
                    saw_media_box: false,
                },
            })
        } else {
            None
        }
    } else if sector.starts_with(MKV_HEADER) {
        Some(OpenCarve {
            kind: CarveKind::Mkv,
            start_offset: 0,
            state: OpenKindState::Fallback,
        })
    } else if sector.starts_with(MP3_ID3_HEADER) {
        Some(OpenCarve {
            kind: CarveKind::Mp3,
            start_offset: 0,
            state: OpenKindState::Fallback,
        })
    } else if sector.starts_with(FLAC_HEADER) {
        Some(OpenCarve {
            kind: CarveKind::Flac,
            start_offset: 0,
            state: OpenKindState::Fallback,
        })
    } else if sector.starts_with(SQLITE_HEADER) {
        Some(OpenCarve {
            kind: CarveKind::Sqlite,
            start_offset: 0,
            state: OpenKindState::Sqlite,
        })
    } else {
        None
    };

    candidate.filter(|c| enabled.is_enabled(c.kind))
}

/// Scans `block_dev` in streaming aligned 1 MiB chunks at sector boundaries for deleted-file signatures.
///
/// Respects `file_types` (empty = all 6 types), `max_results`, and cooperative `cancel`.
pub fn scan_block_device<D: BlockDevice, F: FnMut(RecoveryProgressEvent)>(
    device: &StorageDevice,
    block_dev: &mut D,
    file_types: &[String],
    max_results: u32,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<RecoveryScanReport, String> {
    let (sector_size, total_bytes) = validate_block_geometry(device, block_dev)?;
    let enabled = EnabledTypes::from_filter(file_types);
    let started = Instant::now();

    if cancel.load(Ordering::SeqCst) {
        on_progress(RecoveryProgressEvent {
            phase: RecoveryPhase::Cancelled,
            percent: 0.0,
            scanned_bytes: 0,
            total_bytes,
            files_found: 0,
        });
        return Ok(RecoveryScanReport {
            device_id: device.id.clone(),
            scanned_bytes: 0,
            files: Vec::new(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            cancelled: true,
            summary: format!(
                "Recovery scan cancelled for '{}' before starting",
                device.id
            ),
        });
    }

    if !enabled.any() || max_results == 0 {
        on_progress(RecoveryProgressEvent {
            phase: RecoveryPhase::Complete,
            percent: 100.0,
            scanned_bytes: 0,
            total_bytes,
            files_found: 0,
        });
        return Ok(RecoveryScanReport {
            device_id: device.id.clone(),
            scanned_bytes: 0,
            files: Vec::new(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            cancelled: false,
            summary: format!("Recovery scan completed for '{}': 0 files found", device.id),
        });
    }

    let max_results_usize = max_results as usize;
    let sec_usize = sector_size as usize;
    let chunk_bytes = select_chunk_bytes(total_bytes, sector_size);
    let mut read_buf = AlignedBuf::new(chunk_bytes, sec_usize)?;
    let mut tail: Vec<u8> = Vec::with_capacity(CHUNK_TAIL_OVERLAP);
    let mut window: Vec<u8> = Vec::with_capacity(CHUNK_TAIL_OVERLAP + chunk_bytes);

    let mut results: Vec<RecoverableFile> = Vec::new();
    let mut open_carves: Vec<OpenCarve> = Vec::new();
    let mut skip_until_offset: u64 = 0;
    let mut offset: u64 = 0;

    while offset < total_bytes && results.len() < max_results_usize {
        if cancel.load(Ordering::SeqCst) {
            on_progress(RecoveryProgressEvent {
                phase: RecoveryPhase::Cancelled,
                percent: (offset as f64 / total_bytes as f64) * 100.0,
                scanned_bytes: offset,
                total_bytes,
                files_found: results.len() as u32,
            });
            finalize_results(&mut results, max_results_usize);
            return Ok(RecoveryScanReport {
                device_id: device.id.clone(),
                scanned_bytes: offset,
                files: results,
                elapsed_ms: started.elapsed().as_millis() as u64,
                cancelled: true,
                summary: format!(
                    "Recovery scan cancelled for '{}' after {offset}/{total_bytes} bytes",
                    device.id
                ),
            });
        }

        let len = (chunk_bytes as u64).min(total_bytes - offset) as usize;
        block_dev.read_at(offset, &mut read_buf.as_mut_slice()[..len])?;
        let chunk = &read_buf.as_slice()[..len];

        let window_base = offset - tail.len() as u64;
        window.clear();
        window.extend_from_slice(&tail);
        window.extend_from_slice(chunk);

        // First advance open carves carried over from earlier chunks.
        let mut still_open = Vec::with_capacity(open_carves.len());
        for mut open in open_carves.drain(..) {
            if results.len() >= max_results_usize {
                break;
            }
            if let Some(done) = try_advance_open_carve(&mut open, &window, window_base, total_bytes)
            {
                if done.confidence == "high" {
                    skip_until_offset = skip_until_offset.max(done.offset_bytes + done.size_bytes);
                }
                results.push(done);
            } else {
                still_open.push(open);
            }
        }
        open_carves = still_open;

        // Scan each sector boundary in this chunk for new signatures.
        let mut rel = 0usize;
        while rel < len && results.len() < max_results_usize {
            let abs_pos = offset + rel as u64;
            if abs_pos < skip_until_offset {
                rel += sec_usize;
                continue;
            }

            let sector_slice = &chunk[rel..rel + sec_usize];
            if let Some(mut candidate) = detect_sector_signature(sector_slice, enabled) {
                candidate.start_offset = abs_pos;
                match &mut candidate.state {
                    OpenKindState::Footer { searched_until } => {
                        *searched_until = abs_pos + candidate.kind.header_len() as u64;
                    }
                    OpenKindState::IsoBmff {
                        next_box_offset, ..
                    } => {
                        *next_box_offset += abs_pos;
                    }
                    OpenKindState::Riff
                    | OpenKindState::Bmp
                    | OpenKindState::SevenZ
                    | OpenKindState::Sqlite
                    | OpenKindState::Fallback => {}
                }

                // If an earlier open carve of the same type hasn't closed, finalize it as medium.
                if let Some(prev_idx) = open_carves.iter().position(|c| c.kind == candidate.kind) {
                    let prev = open_carves.remove(prev_idx);
                    if results.len() < max_results_usize {
                        results.push(build_carved_file(
                            prev.kind,
                            prev.start_offset,
                            capped_fallback_size(prev.start_offset, abs_pos),
                            "medium",
                        ));
                    }
                }

                if results.len() >= max_results_usize {
                    break;
                }

                if let Some(done) =
                    try_advance_open_carve(&mut candidate, &window, window_base, total_bytes)
                {
                    if done.confidence == "high" {
                        skip_until_offset =
                            skip_until_offset.max(done.offset_bytes + done.size_bytes);
                    }
                    results.push(done);
                } else if open_carves.len() < MAX_OPEN_CARVES {
                    open_carves.push(candidate);
                }
            }

            rel += sec_usize;
        }

        tail.clear();
        let keep = window.len().min(CHUNK_TAIL_OVERLAP);
        tail.extend_from_slice(&window[window.len() - keep..]);
        offset += len as u64;

        on_progress(RecoveryProgressEvent {
            phase: RecoveryPhase::Scanning,
            percent: (offset as f64 / total_bytes as f64) * 100.0,
            scanned_bytes: offset,
            total_bytes,
            files_found: results.len() as u32,
        });
    }

    // Finalize any open carves that reached EOF without a footer as medium-confidence.
    for open in open_carves.drain(..) {
        if results.len() >= max_results_usize {
            break;
        }
        results.push(build_carved_file(
            open.kind,
            open.start_offset,
            capped_fallback_size(open.start_offset, total_bytes),
            "medium",
        ));
    }

    finalize_results(&mut results, max_results_usize);
    let elapsed = started.elapsed();

    on_progress(RecoveryProgressEvent {
        phase: RecoveryPhase::Complete,
        percent: 100.0,
        scanned_bytes: offset,
        total_bytes,
        files_found: results.len() as u32,
    });

    Ok(RecoveryScanReport {
        device_id: device.id.clone(),
        scanned_bytes: offset,
        files: results.clone(),
        elapsed_ms: elapsed.as_millis() as u64,
        cancelled: false,
        summary: format!(
            "Scanned {offset} bytes on '{}': found {} recoverable file(s)",
            device.id,
            results.len()
        ),
    })
}

fn finalize_results(results: &mut Vec<RecoverableFile>, max_results: usize) {
    results.sort_by_key(|f| f.offset_bytes);
    results.truncate(max_results);
    for (idx, item) in results.iter_mut().enumerate() {
        item.id = format!("rec-{:04}", idx + 1);
    }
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

/// Safely extracts carved `items` from `block_dev` into `output_dir`.
///
/// Refuses to write if `output_dir` is empty or located on any mount point of `device`.
pub fn extract_carved_files<D: BlockDevice>(
    device: &StorageDevice,
    block_dev: &mut D,
    items: &[RecoverableFile],
    output_dir: &Path,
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

    let (sector_size, addressable_bytes) = validate_block_geometry(device, block_dev)?;
    create_dir_all(output_dir).map_err(|err| {
        format!(
            "Failed to create recovery output directory '{}': {err}",
            output_dir.display()
        )
    })?;

    let sec_usize = sector_size as usize;
    let chunk_bytes = select_chunk_bytes(addressable_bytes, sector_size);
    let mut buf = AlignedBuf::new(chunk_bytes, sec_usize)?;

    let mut saved_paths = Vec::with_capacity(items.len());
    let mut total_bytes_recovered: u64 = 0;

    for (index, item) in items.iter().enumerate() {
        if item.size_bytes == 0 {
            return Err(format!(
                "Cannot extract zero-byte item '{}' at offset {}",
                item.id, item.offset_bytes
            ));
        }

        let item_end = item
            .offset_bytes
            .checked_add(item.size_bytes)
            .ok_or_else(|| format!("Offset overflow extracting item '{}'", item.id))?;
        let aligned_start = (item.offset_bytes / sector_size) * sector_size;
        let aligned_end = item_end.div_ceil(sector_size) * sector_size;
        if aligned_end > addressable_bytes {
            return Err(format!(
                "Item '{}' range [{}..{}) exceeds addressable device size {addressable_bytes}",
                item.id, item.offset_bytes, item_end
            ));
        }

        let ext = sanitize_extension(&item.extension);
        let file_name = format!("recovered_{index:04}.{ext}");
        let dest_path = output_dir.join(&file_name);
        let mut out_file = File::create(&dest_path).map_err(|err| {
            format!(
                "Failed to create recovered file '{}': {err}",
                dest_path.display()
            )
        })?;

        let mut read_pos = aligned_start;
        while read_pos < aligned_end {
            let to_read = (chunk_bytes as u64).min(aligned_end - read_pos) as usize;
            block_dev.read_at(read_pos, &mut buf.as_mut_slice()[..to_read])?;

            let slice_start = item.offset_bytes.saturating_sub(read_pos) as usize;
            let slice_end = (item_end - read_pos).min(to_read as u64) as usize;
            if slice_end > slice_start {
                out_file
                    .write_all(&buf.as_slice()[slice_start..slice_end])
                    .map_err(|err| {
                        format!(
                            "Failed writing recovered file '{}': {err}",
                            dest_path.display()
                        )
                    })?;
            }
            read_pos += to_read as u64;
        }

        out_file.sync_all().map_err(|err| {
            format!(
                "Failed syncing recovered file '{}': {err}",
                dest_path.display()
            )
        })?;

        total_bytes_recovered += item.size_bytes;
        saved_paths.push(dest_path.to_string_lossy().into_owned());
    }

    let recovered_count = saved_paths.len() as u32;
    Ok(RecoveryExtractReport {
        output_dir: out_str,
        recovered_count,
        total_bytes_recovered,
        saved_paths,
        summary: format!(
            "Extracted {recovered_count} file(s) ({total_bytes_recovered} bytes) to '{}'",
            output_dir.display()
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

    #[test]
    fn carves_and_extracts_jpeg_png_pdf_and_zip_byte_for_byte() {
        let size = 256 * 1024u64;
        let device = test_device(size, vec![]);
        let mut sim = SimBlockDevice::new(size, 512, FaultMode::Healthy);

        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0];
        jpeg.extend_from_slice(&[0x11; 640]);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);

        let mut png = PNG_HEADER.to_vec();
        png.extend_from_slice(&[0x22; 900]);
        png.extend_from_slice(PNG_FOOTER);

        let mut pdf = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\n".to_vec();
        pdf.extend_from_slice(&[b'A'; 300]);
        pdf.extend_from_slice(b"\n%%EOF");

        let mut zip = ZIP_HEADER.to_vec();
        zip.extend_from_slice(&[0x33; 700]);
        zip.extend_from_slice(ZIP_EOCD);
        zip.extend_from_slice(&[0u8; 18]);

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
        let extract = extract_carved_files(&device, &mut sim, &scan.files, &out_dir).unwrap();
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
        let mut spanning_png = PNG_HEADER.to_vec();
        spanning_png.extend_from_slice(&[0x44; 1024]);
        spanning_png.extend_from_slice(PNG_FOOTER);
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
        let extract = extract_carved_files(&device, &mut sim, &scan.files[..1], &out_dir).unwrap();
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
        };

        let err = extract_carved_files(&device, &mut sim, &[item], &target_on_src).unwrap_err();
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

        // GIF89a with 7-byte LSD (non-0x3B dims) + data + 0x3B trailer
        let mut gif = b"GIF89a\x10\x00\x10\x00\x00\x00\x00".to_vec();
        gif.extend_from_slice(&[0x22; 120]);
        gif.push(0x3B);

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
        let mut docx = ZIP_HEADER.to_vec();
        docx.extend_from_slice(&[0u8; 26]);
        docx.extend_from_slice(b"word/document.xml");
        docx.extend_from_slice(&[0x55; 200]);
        docx.extend_from_slice(ZIP_EOCD);
        docx.extend_from_slice(&[0u8; 18]);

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
}
