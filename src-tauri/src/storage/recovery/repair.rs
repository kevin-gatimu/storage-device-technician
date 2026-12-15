//! Non-destructive structural file repair for truncated or tail-corrupted recovered files.

use std::fs::{self, File, create_dir_all};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::find_subslice;

const JPEG_HEADER: &[u8] = &[0xFF, 0xD8, 0xFF];
const JPEG_EOI: &[u8] = &[0xFF, 0xD9];
const JPEG_SOS: &[u8] = &[0xFF, 0xDA];

const PNG_HEADER: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
const PNG_IEND_BODY_CRC: &[u8] = &[0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82];
const PNG_IEND_FULL_CHUNK: &[u8] = &[
    0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
];

const ZIP_LOCAL_HEADER: &[u8] = &[0x50, 0x4B, 0x03, 0x04];
const ZIP_EOCD: &[u8] = &[0x50, 0x4B, 0x05, 0x06];
const ZIP_EOCD_MIN_BYTES: usize = 22;

const MAX_REPAIR_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// Summary report returned after analyzing and repairing a corrupted file into a new output path.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FileRepairReport {
    pub input_path: String,
    pub output_path: String,
    pub file_type: String,
    pub repaired: bool,
    pub issues_found: Vec<String>,
    pub actions_taken: Vec<String>,
    pub original_bytes: u64,
    pub repaired_bytes: u64,
    pub summary: String,
}

fn resolve_for_same_file_check(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Ok(canon_parent) = fs::canonicalize(parent)
        && let Some(name) = path.file_name()
    {
        return canon_parent.join(name);
    }
    path.to_path_buf()
}

fn detect_repair_file_type(data: &[u8], input_path: &Path) -> String {
    if data.starts_with(JPEG_HEADER) {
        return "jpeg".to_string();
    }
    if data.starts_with(PNG_HEADER) {
        return "png".to_string();
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return "gif".to_string();
    }
    if data.len() >= 12 && &data[4..8] == b"ftyp" {
        if &data[8..12] == b"qt  " {
            return "mov".to_string();
        }
        return "mp4".to_string();
    }
    if data.starts_with(b"%PDF-") {
        return "pdf".to_string();
    }
    if data.starts_with(ZIP_LOCAL_HEADER) {
        let probe = &data[..data.len().min(512)];
        if find_subslice(probe, b"word/").is_some() {
            return "docx".to_string();
        }
        if find_subslice(probe, b"xl/").is_some() {
            return "xlsx".to_string();
        }
        if find_subslice(probe, b"ppt/").is_some() {
            return "pptx".to_string();
        }
        return "zip".to_string();
    }

    match input_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg" | "jpeg") => "jpeg".to_string(),
        Some("png") => "png".to_string(),
        Some("gif") => "gif".to_string(),
        Some("mp4") => "mp4".to_string(),
        Some("mov") => "mov".to_string(),
        Some("pdf") => "pdf".to_string(),
        Some("docx") => "docx".to_string(),
        Some("xlsx") => "xlsx".to_string(),
        Some("pptx") => "pptx".to_string(),
        Some("zip") => "zip".to_string(),
        _ => "unknown".to_string(),
    }
}

fn repair_jpeg(data: &mut Vec<u8>, issues: &mut Vec<String>, actions: &mut Vec<String>) {
    if !data.starts_with(JPEG_HEADER) {
        issues.push("Missing JPEG SOI header (FF D8 FF)".to_string());
    }
    let search_start = if let Some(sos) = find_subslice(data, JPEG_SOS) {
        sos + 2
    } else {
        data.len().min(3)
    };

    if let Some(rel_eoi) = data[search_start..].windows(2).rposition(|w| w == JPEG_EOI) {
        let eoi_end = search_start + rel_eoi + 2;
        if eoi_end < data.len() {
            let extra = data.len() - eoi_end;
            issues.push(format!(
                "Found {extra} trailing byte(s) after JPEG EOI marker (FF D9)"
            ));
            data.truncate(eoi_end);
            actions.push("Stripped trailing garbage after JPEG EOI marker (FF D9)".to_string());
        }
    } else {
        issues.push("Missing JPEG EOI marker (FF D9)".to_string());
        data.extend_from_slice(JPEG_EOI);
        actions.push("Appended missing JPEG EOI marker (FF D9)".to_string());
    }
}

fn repair_png(data: &mut Vec<u8>, issues: &mut Vec<String>, actions: &mut Vec<String>) {
    if !data.starts_with(PNG_HEADER) {
        issues.push("Invalid or missing 8-byte PNG signature".to_string());
    }

    if let Some(pos) = find_subslice(data, PNG_IEND_BODY_CRC) {
        let iend_end = pos + PNG_IEND_BODY_CRC.len();
        if iend_end < data.len() {
            let extra = data.len() - iend_end;
            issues.push(format!(
                "Found {extra} trailing byte(s) after PNG IEND chunk"
            ));
            data.truncate(iend_end);
            actions.push("Stripped trailing bytes after PNG IEND chunk".to_string());
        }
    } else {
        issues.push("Missing PNG IEND terminator chunk".to_string());
        data.extend_from_slice(PNG_IEND_FULL_CHUNK);
        actions.push("Appended missing PNG IEND chunk".to_string());
    }
}

fn repair_gif(data: &mut Vec<u8>, issues: &mut Vec<String>, actions: &mut Vec<String>) {
    if !data.starts_with(b"GIF87a") && !data.starts_with(b"GIF89a") {
        issues.push("Invalid or missing GIF87a/GIF89a header".to_string());
    }
    if !data.ends_with(&[0x3B]) {
        issues.push("Missing GIF trailer byte (0x3B)".to_string());
        data.push(0x3B);
        actions.push("Appended missing GIF trailer byte (0x3B)".to_string());
    }
}

fn repair_isobmff(
    data: &mut Vec<u8>,
    issues: &mut Vec<String>,
    actions: &mut Vec<String>,
) -> String {
    let mut offset: usize = 0;
    let mut valid_end: usize = 0;
    let mut saw_ftyp = false;
    let mut saw_moov = false;
    let mut saw_mdat = false;
    let mut truncated_tail = false;

    while offset < data.len() {
        if offset + 8 > data.len() {
            issues.push(format!(
                "Truncated ISO BMFF box header at offset {offset} ({} trailing byte(s))",
                data.len() - offset
            ));
            truncated_tail = true;
            break;
        }

        let raw_size = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]);
        let fourcc: [u8; 4] = [
            data[offset + 4],
            data[offset + 5],
            data[offset + 6],
            data[offset + 7],
        ];
        if !fourcc.iter().all(|&b| (0x20..=0x7E).contains(&b)) {
            issues.push(format!("Corrupt ISO BMFF box FourCC at offset {offset}"));
            truncated_tail = true;
            break;
        }

        let box_size: usize = if raw_size == 1 {
            if offset + 16 > data.len() {
                issues.push(format!(
                    "Truncated 64-bit ISO BMFF box header at offset {offset}"
                ));
                truncated_tail = true;
                break;
            }
            let ext = u64::from_be_bytes([
                data[offset + 8],
                data[offset + 9],
                data[offset + 10],
                data[offset + 11],
                data[offset + 12],
                data[offset + 13],
                data[offset + 14],
                data[offset + 15],
            ]);
            if ext < 16 {
                issues.push(format!("Invalid 64-bit box size {ext} at offset {offset}"));
                truncated_tail = true;
                break;
            }
            usize::try_from(ext).unwrap_or(usize::MAX)
        } else if raw_size == 0 {
            if &fourcc == b"ftyp" {
                saw_ftyp = true;
            } else if &fourcc == b"moov" {
                saw_moov = true;
            } else if &fourcc == b"mdat" {
                saw_mdat = true;
            }
            valid_end = data.len();
            break;
        } else {
            if raw_size < 8 {
                issues.push(format!("Invalid box size {raw_size} at offset {offset}"));
                truncated_tail = true;
                break;
            }
            raw_size as usize
        };

        let Some(next_offset) = offset.checked_add(box_size) else {
            issues.push(format!("Box size overflow at offset {offset}"));
            truncated_tail = true;
            break;
        };
        if next_offset > data.len() {
            let tag = String::from_utf8_lossy(&fourcc);
            issues.push(format!(
                "Truncated '{tag}' box at offset {offset} (declared {box_size} bytes, only {} available)",
                data.len() - offset
            ));
            truncated_tail = true;
            break;
        }

        if &fourcc == b"ftyp" {
            saw_ftyp = true;
        } else if &fourcc == b"moov" {
            saw_moov = true;
        } else if &fourcc == b"mdat" {
            saw_mdat = true;
        }

        offset = next_offset;
        valid_end = next_offset;
    }

    if truncated_tail && valid_end > 0 && valid_end < data.len() {
        let removed = data.len() - valid_end;
        data.truncate(valid_end);
        actions.push(format!(
            "Stripped {removed} truncated/corrupt trailing byte(s) after last intact atom"
        ));
    }

    if !saw_ftyp {
        issues.push("Missing 'ftyp' container header atom".to_string());
    }
    if !saw_moov {
        issues.push("Missing 'moov' movie metadata atom".to_string());
    }
    if !saw_mdat {
        issues.push("Missing 'mdat' media payload atom".to_string());
    }

    format!(
        "atoms: ftyp={}, moov={}, mdat={}",
        if saw_ftyp { "intact" } else { "missing" },
        if saw_moov { "intact" } else { "missing" },
        if saw_mdat { "intact" } else { "missing" }
    )
}

fn repair_pdf(data: &mut Vec<u8>, issues: &mut Vec<String>, actions: &mut Vec<String>) {
    if !data.starts_with(b"%PDF-") {
        issues.push("Missing %PDF- header".to_string());
    }
    let has_eof = data.windows(5).rposition(|w| w == b"%%EOF").is_some();
    if !has_eof {
        issues.push("Missing PDF %%EOF end-of-file marker".to_string());
        if !data.ends_with(b"\n") {
            data.push(b'\n');
        }
        data.extend_from_slice(b"%%EOF\n");
        actions.push("Appended missing PDF %%EOF marker".to_string());
    }
}

fn count_zip_local_entries(data: &[u8]) -> usize {
    let mut count = 0usize;
    let mut pos = 0usize;
    while pos + ZIP_LOCAL_HEADER.len() <= data.len() {
        if let Some(rel) = find_subslice(&data[pos..], ZIP_LOCAL_HEADER) {
            count += 1;
            pos += rel + ZIP_LOCAL_HEADER.len();
        } else {
            break;
        }
    }
    count
}

fn repair_zip_container(data: &mut Vec<u8>, issues: &mut Vec<String>, actions: &mut Vec<String>) {
    let local_entries = count_zip_local_entries(data);
    if local_entries == 0 {
        issues.push("No intact ZIP local file headers (PK\\x03\\x04) found".to_string());
    }

    let mut found_valid_eocd: Option<usize> = None;
    let mut search_end = data.len();
    while search_end >= ZIP_EOCD_MIN_BYTES {
        if let Some(eocd_pos) = data[..search_end]
            .windows(ZIP_EOCD.len())
            .rposition(|w| w == ZIP_EOCD)
        {
            if eocd_pos + ZIP_EOCD_MIN_BYTES <= data.len() {
                let comment_len =
                    u16::from_le_bytes([data[eocd_pos + 20], data[eocd_pos + 21]]) as usize;
                let eocd_end = eocd_pos + ZIP_EOCD_MIN_BYTES + comment_len;
                if eocd_end <= data.len() {
                    found_valid_eocd = Some(eocd_end);
                    break;
                }
            }
            if eocd_pos == 0 {
                break;
            }
            search_end = eocd_pos + ZIP_EOCD.len() - 1;
        } else {
            break;
        }
    }

    if let Some(eocd_end) = found_valid_eocd {
        if eocd_end < data.len() {
            let extra = data.len() - eocd_end;
            issues.push(format!(
                "Found {extra} trailing corrupt byte(s) after ZIP End of Central Directory (EOCD)"
            ));
            data.truncate(eocd_end);
            actions.push("Stripped trailing corruption after ZIP EOCD".to_string());
        }
    } else {
        issues.push(format!(
            "ZIP End of Central Directory (EOCD) missing or damaged ({local_entries} intact local file entry header(s) found)"
        ));
    }
}

/// Inspects and non-destructively repairs structural truncation/tail corruption into `output_path`.
pub fn repair_corrupted_file(
    input_path: &Path,
    output_path: &Path,
) -> Result<FileRepairReport, String> {
    if !input_path.exists() {
        return Err(format!(
            "Input file '{}' does not exist",
            input_path.display()
        ));
    }
    if !input_path.is_file() {
        return Err(format!(
            "Input path '{}' is not a regular file",
            input_path.display()
        ));
    }
    if output_path.as_os_str().is_empty() || output_path.to_string_lossy().trim().is_empty() {
        return Err("Output file path cannot be empty".to_string());
    }
    if input_path == output_path
        || resolve_for_same_file_check(input_path) == resolve_for_same_file_check(output_path)
    {
        return Err(format!(
            "Refusing in-place overwrite: output path '{}' must differ from input path '{}'",
            output_path.display(),
            input_path.display()
        ));
    }

    let meta = fs::metadata(input_path).map_err(|err| {
        format!(
            "Failed reading metadata for '{}': {err}",
            input_path.display()
        )
    })?;
    if meta.len() > MAX_REPAIR_FILE_BYTES {
        return Err(format!(
            "Input file '{}' ({} bytes) exceeds maximum repair buffer size ({MAX_REPAIR_FILE_BYTES} bytes)",
            input_path.display(),
            meta.len()
        ));
    }

    let mut data = fs::read(input_path).map_err(|err| {
        format!(
            "Failed reading input file '{}': {err}",
            input_path.display()
        )
    })?;
    let original_bytes = data.len() as u64;
    let file_type = detect_repair_file_type(&data, input_path);

    let mut issues_found = Vec::new();
    let mut actions_taken = Vec::new();
    let mut extra_note: Option<String> = None;

    match file_type.as_str() {
        "jpeg" => repair_jpeg(&mut data, &mut issues_found, &mut actions_taken),
        "png" => repair_png(&mut data, &mut issues_found, &mut actions_taken),
        "gif" => repair_gif(&mut data, &mut issues_found, &mut actions_taken),
        "mp4" | "mov" => {
            extra_note = Some(repair_isobmff(
                &mut data,
                &mut issues_found,
                &mut actions_taken,
            ));
        }
        "pdf" => repair_pdf(&mut data, &mut issues_found, &mut actions_taken),
        "zip" | "docx" | "xlsx" | "pptx" => {
            repair_zip_container(&mut data, &mut issues_found, &mut actions_taken);
        }
        _ => {
            issues_found
                .push("Unrecognized file format; copied without structural edits".to_string());
        }
    }

    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        create_dir_all(parent).map_err(|err| {
            format!(
                "Failed creating output parent directory '{}': {err}",
                parent.display()
            )
        })?;
    }

    let mut out_file = File::create(output_path).map_err(|err| {
        format!(
            "Failed creating repaired output file '{}': {err}",
            output_path.display()
        )
    })?;
    out_file.write_all(&data).map_err(|err| {
        format!(
            "Failed writing repaired output file '{}': {err}",
            output_path.display()
        )
    })?;
    out_file.sync_all().map_err(|err| {
        format!(
            "Failed syncing repaired output file '{}': {err}",
            output_path.display()
        )
    })?;

    let repaired = !actions_taken.is_empty();
    let repaired_bytes = data.len() as u64;
    let summary = if repaired {
        let note_suffix = extra_note
            .as_deref()
            .map(|n| format!(" ({n})"))
            .unwrap_or_default();
        format!(
            "Repaired {file_type} file ({original_bytes} -> {repaired_bytes} bytes): {}{note_suffix}",
            actions_taken.join("; ")
        )
    } else if issues_found.is_empty() {
        let note_suffix = extra_note
            .as_deref()
            .map(|n| format!(" ({n})"))
            .unwrap_or_default();
        format!(
            "No structural truncation detected in {file_type} file ({original_bytes} bytes){note_suffix}"
        )
    } else {
        format!(
            "Analyzed {file_type} file ({original_bytes} bytes): {}",
            issues_found.join("; ")
        )
    };

    Ok(FileRepairReport {
        input_path: input_path.to_string_lossy().into_owned(),
        output_path: output_path.to_string_lossy().into_owned(),
        file_type,
        repaired,
        issues_found,
        actions_taken,
        original_bytes,
        repaired_bytes,
        summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "sdt_repair_test_{name}_{}_{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn repairs_truncated_jpeg_png_pdf_and_strips_mp4_corrupt_tail() {
        let dir = temp_dir("repair_formats");
        create_dir_all(&dir).unwrap();

        // 1. Truncated JPEG (missing FF D9)
        let jpg_in = dir.join("trunc.jpg");
        let jpg_out = dir.join("trunc_repaired.jpg");
        let jpg_data = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x11, 0x22, 0x33];
        fs::write(&jpg_in, &jpg_data).unwrap();
        let jpg_report = repair_corrupted_file(&jpg_in, &jpg_out).unwrap();
        assert!(jpg_report.repaired);
        assert_eq!(jpg_report.file_type, "jpeg");
        assert_eq!(
            jpg_report.repaired_bytes,
            (jpg_data.len() + JPEG_EOI.len()) as u64
        );
        let jpg_repaired = fs::read(&jpg_out).unwrap();
        assert!(jpg_repaired.ends_with(JPEG_EOI));

        // 2. Truncated PNG (missing IEND)
        let png_in = dir.join("trunc.png");
        let png_out = dir.join("trunc_repaired.png");
        let mut png_data = PNG_HEADER.to_vec();
        png_data.extend_from_slice(&[0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R', 0x55, 0x66]);
        fs::write(&png_in, &png_data).unwrap();
        let png_report = repair_corrupted_file(&png_in, &png_out).unwrap();
        assert!(png_report.repaired);
        assert_eq!(png_report.file_type, "png");
        let png_repaired = fs::read(&png_out).unwrap();
        assert!(png_repaired.ends_with(PNG_IEND_FULL_CHUNK));

        // 3. Truncated PDF (missing %%EOF)
        let pdf_in = dir.join("trunc.pdf");
        let pdf_out = dir.join("trunc_repaired.pdf");
        fs::write(&pdf_in, b"%PDF-1.7\n1 0 obj\n<<>>\nendobj").unwrap();
        let pdf_report = repair_corrupted_file(&pdf_in, &pdf_out).unwrap();
        assert!(pdf_report.repaired);
        assert_eq!(pdf_report.file_type, "pdf");
        let pdf_repaired = fs::read_to_string(&pdf_out).unwrap();
        assert!(pdf_repaired.contains("%%EOF"));

        // 4. MP4 with valid ftyp + moov + truncated trailing atom
        let mp4_in = dir.join("corrupt.mp4");
        let mp4_out = dir.join("corrupt_repaired.mp4");
        let mut mp4_data = Vec::new();
        mp4_data.extend_from_slice(&20u32.to_be_bytes());
        mp4_data.extend_from_slice(b"ftypisom");
        mp4_data.extend_from_slice(&0u32.to_be_bytes());
        mp4_data.extend_from_slice(b"isom");
        mp4_data.extend_from_slice(&16u32.to_be_bytes());
        mp4_data.extend_from_slice(b"moov");
        mp4_data.extend_from_slice(&[0xAA; 8]);
        let valid_mp4_len = mp4_data.len();
        // Append truncated mdat box claiming 500 bytes with only 12 present
        mp4_data.extend_from_slice(&500u32.to_be_bytes());
        mp4_data.extend_from_slice(b"mdat");
        mp4_data.extend_from_slice(&[0xBB; 4]);
        fs::write(&mp4_in, &mp4_data).unwrap();

        let mp4_report = repair_corrupted_file(&mp4_in, &mp4_out).unwrap();
        assert!(mp4_report.repaired);
        assert_eq!(mp4_report.file_type, "mp4");
        assert_eq!(mp4_report.repaired_bytes, valid_mp4_len as u64);
        assert!(mp4_report.summary.contains("ftyp=intact"));
        assert!(mp4_report.summary.contains("moov=intact"));
        assert_eq!(fs::read(&mp4_out).unwrap().len(), valid_mp4_len);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_same_input_and_output_path_and_missing_input() {
        let dir = temp_dir("repair_guards");
        create_dir_all(&dir).unwrap();
        let file = dir.join("photo.jpg");
        fs::write(&file, [0xFF, 0xD8, 0xFF, 0xD9]).unwrap();

        let err = repair_corrupted_file(&file, &file).unwrap_err();
        assert!(err.contains("must differ"));

        let missing = dir.join("missing.jpg");
        let out = dir.join("out.jpg");
        let err_missing = repair_corrupted_file(&missing, &out).unwrap_err();
        assert!(err_missing.contains("does not exist"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repair_report_serializes_in_camel_case() {
        let report = FileRepairReport {
            input_path: "/tmp/in.jpg".into(),
            output_path: "/tmp/out.jpg".into(),
            file_type: "jpeg".into(),
            repaired: true,
            issues_found: vec!["Missing EOI".into()],
            actions_taken: vec!["Appended FF D9".into()],
            original_bytes: 100,
            repaired_bytes: 102,
            summary: "ok".into(),
        };
        let json = serde_json::to_value(&report).unwrap();
        let obj = json.as_object().unwrap();
        assert!(obj.contains_key("inputPath"));
        assert!(obj.contains_key("outputPath"));
        assert!(obj.contains_key("fileType"));
        assert!(obj.contains_key("issuesFound"));
        assert!(obj.contains_key("actionsTaken"));
        assert!(obj.contains_key("originalBytes"));
        assert!(obj.contains_key("repairedBytes"));
    }
}
