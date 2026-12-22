//! Folder backup and verified restore engine with SHA-256 manifest checking.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::sha256::Sha256;
use crate::storage::format_bytes;

/// Streaming I/O chunk size (256 KiB) for file backup, restore, and verification.
const FILE_CHUNK_BYTES: usize = 256 * 1024;

/// Name of the integrity manifest written at the root of a backup folder.
const MANIFEST_FILE_NAME: &str = "manifest.json";

/// Current schema version for `BackupManifest`.
const MANIFEST_VERSION: u32 = 1;

/// Direction of a folder backup or restore operation.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum FileBackupMode {
    Backup,
    Restore,
}

/// Lifecycle phase emitted in `FileBackupProgressEvent`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum FileBackupPhase {
    Scanning,
    Copying,
    Verifying,
    Complete,
    Cancelled,
}

/// Streaming progress update forwarded to the UI via Tauri `Channel`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FileBackupProgressEvent {
    pub phase: FileBackupPhase,
    pub percent: f64,
    pub files_processed: u64,
    pub total_files: u64,
    pub bytes_processed: u64,
    pub total_bytes: u64,
    pub current_path: String,
}

/// Final summary returned when a folder backup or restore finishes or is cancelled.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FileBackupReport {
    pub mode: FileBackupMode,
    pub source_dir: String,
    pub destination_dir: String,
    pub files_processed: u64,
    pub directories_created: u64,
    pub files_skipped: u64,
    pub bytes_transferred: u64,
    pub manifest_path: Option<String>,
    pub checksums_verified: bool,
    pub elapsed_ms: u64,
    pub cancelled: bool,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct BackupManifest {
    version: u32,
    directories: Vec<String>,
    files: Vec<ManifestFileEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct ManifestFileEntry {
    relative_path: String,
    size_bytes: u64,
    sha256: String,
}

struct ScannedFile {
    abs_path: PathBuf,
    relative_path: String,
    size_bytes: u64,
}

struct ScannedTree {
    directories: Vec<String>,
    files: Vec<ScannedFile>,
    total_bytes: u64,
}

/// Resolves `path` into a canonicalized path even when trailing subdirectories do not exist yet.
fn resolve_path_for_prefix_check(path: &Path) -> Result<PathBuf, String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|err| format!("Failed resolving current directory: {err}"))?
            .join(path)
    };

    let mut probe = abs.as_path();
    let mut tail: Vec<Component<'_>> = Vec::new();

    let canonical_base = loop {
        if let Ok(canon) = fs::canonicalize(probe) {
            break canon;
        }
        match probe.parent() {
            Some(parent) => {
                if let Some(last) = probe.components().next_back() {
                    tail.push(last);
                }
                probe = parent;
            }
            None => {
                // Fall back to lexical normalization when no existing ancestor can be canonicalized.
                break abs.clone();
            }
        }
    };

    let mut resolved = canonical_base;
    for comp in tail.into_iter().rev() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(seg) => resolved.push(seg),
            Component::RootDir | Component::Prefix(_) => {}
        }
    }
    Ok(resolved)
}

/// Job-lock key for a folder backup/restore destination. The `folder:` prefix keeps it from
/// colliding with device ids.
pub fn folder_job_key(destination: &Path) -> Result<String, String> {
    let components = normalized_components(&resolve_path_for_prefix_check(destination)?);
    let joined = components.join("/");
    // Default Windows and macOS volumes are case-insensitive.
    let joined = if cfg!(any(target_os = "windows", target_os = "macos")) {
        joined.to_lowercase()
    } else {
        joined
    };
    Ok(format!("folder:{joined}"))
}

/// Extracts normalized path components for cross-platform prefix containment checks.
fn normalized_components(path: &Path) -> Vec<String> {
    #[cfg(target_os = "windows")]
    {
        path.components()
            .map(|comp| {
                let raw = comp.as_os_str().to_string_lossy();
                let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
                    format!(r"\\{rest}")
                } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
                    rest.to_string()
                } else {
                    raw.into_owned()
                };
                stripped.to_ascii_lowercase()
            })
            .collect()
    }

    #[cfg(not(target_os = "windows"))]
    {
        path.components()
            .map(|comp| comp.as_os_str().to_string_lossy().into_owned())
            .collect()
    }
}

/// Returns an error if `candidate` is equal to or nested inside `root`.
fn ensure_not_equal_or_inside(
    root: &Path,
    candidate: &Path,
    operation: &str,
) -> Result<(), String> {
    let norm_root = normalized_components(&resolve_path_for_prefix_check(root)?);
    let norm_candidate = normalized_components(&resolve_path_for_prefix_check(candidate)?);

    if norm_candidate.len() >= norm_root.len() && norm_candidate[..norm_root.len()] == norm_root[..]
    {
        return Err(format!(
            "Refusing {operation}: destination '{}' cannot be the same as or inside source '{}'",
            candidate.display(),
            root.display()
        ));
    }
    Ok(())
}

/// Validates a manifest relative path and converts it into a safe relative `PathBuf`.
///
/// Rejects empty paths, `.`/`..` traversal segments, and root or Windows drive prefixes.
fn validate_relative_path(raw: &str) -> Result<PathBuf, String> {
    if raw.is_empty() || raw.contains('\0') {
        return Err("Invalid empty or NUL-containing path in manifest".to_string());
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(format!(
            "Invalid path '{raw}' in manifest: absolute or rooted paths are not allowed"
        ));
    }

    for comp in Path::new(raw).components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => {
                return Err(format!(
                    "Invalid path '{raw}' in manifest: root or drive prefix is not allowed"
                ));
            }
            Component::ParentDir => {
                return Err(format!(
                    "Invalid path '{raw}' in manifest: parent traversal '..' is not allowed"
                ));
            }
            Component::CurDir => {
                return Err(format!(
                    "Invalid path '{raw}' in manifest: '.' segment is not allowed"
                ));
            }
            Component::Normal(_) => {}
        }
    }

    let mut rel_buf = PathBuf::new();
    for segment in raw.split(['/', '\\']) {
        if segment.is_empty() {
            return Err(format!(
                "Invalid path '{raw}' in manifest: empty path segment is not allowed"
            ));
        }
        if segment == "." || segment == ".." {
            return Err(format!(
                "Invalid path '{raw}' in manifest: traversal segment '{segment}' is not allowed"
            ));
        }
        // Catch Windows drive prefixes like "C:foo" even when running on POSIX hosts.
        let bytes = segment.as_bytes();
        if rel_buf.as_os_str().is_empty()
            && bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
        {
            return Err(format!(
                "Invalid path '{raw}' in manifest: drive prefix is not allowed"
            ));
        }
        rel_buf.push(OsString::from(segment));
    }

    if rel_buf.as_os_str().is_empty() {
        return Err("Invalid empty path in manifest".to_string());
    }
    Ok(rel_buf)
}

fn compute_progress_percent(
    bytes_done: u64,
    total_bytes: u64,
    files_done: u64,
    total_files: u64,
    base: f64,
    span: f64,
) -> f64 {
    let ratio = if total_bytes > 0 {
        (bytes_done as f64 / total_bytes as f64).clamp(0.0, 1.0)
    } else if total_files > 0 {
        (files_done as f64 / total_files as f64).clamp(0.0, 1.0)
    } else {
        1.0
    };
    base + ratio * span
}

/// Recursively walks `root` without following symlinks, collecting directories and regular files.
///
/// Returns `Ok(None)` when cancelled mid-scan.
fn scan_directory_tree<F: FnMut(FileBackupProgressEvent)>(
    root: &Path,
    skip_root_manifest: bool,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<Option<ScannedTree>, String> {
    let mut directories = Vec::new();
    let mut files = Vec::new();
    let mut total_bytes = 0u64;

    if !walk_dir_recursive(
        root,
        "",
        skip_root_manifest,
        cancel,
        &mut directories,
        &mut files,
        &mut total_bytes,
        on_progress,
    )? {
        return Ok(None);
    }

    directories.sort();
    files.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));

    Ok(Some(ScannedTree {
        directories,
        files,
        total_bytes,
    }))
}

#[allow(clippy::too_many_arguments)]
fn walk_dir_recursive<F: FnMut(FileBackupProgressEvent)>(
    dir: &Path,
    rel_prefix: &str,
    skip_root_manifest: bool,
    cancel: &AtomicBool,
    directories: &mut Vec<String>,
    files: &mut Vec<ScannedFile>,
    total_bytes: &mut u64,
    on_progress: &mut F,
) -> Result<bool, String> {
    if cancel.load(Ordering::SeqCst) {
        return Ok(false);
    }

    let read_dir = fs::read_dir(dir)
        .map_err(|err| format!("Failed reading directory '{}': {err}", dir.display()))?;
    let mut entries = Vec::new();
    for entry_res in read_dir {
        let entry = entry_res
            .map_err(|err| format!("Failed reading entry in '{}': {err}", dir.display()))?;
        entries.push(entry);
    }
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        if cancel.load(Ordering::SeqCst) {
            return Ok(false);
        }

        let ft = entry.file_type().map_err(|err| {
            format!(
                "Failed inspecting entry type '{}': {err}",
                entry.path().display()
            )
        })?;
        if ft.is_symlink() {
            continue;
        }

        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if rel_prefix.is_empty() {
            name
        } else {
            format!("{rel_prefix}/{name}")
        };

        if ft.is_dir() {
            directories.push(rel.clone());
            on_progress(FileBackupProgressEvent {
                phase: FileBackupPhase::Scanning,
                percent: 0.0,
                files_processed: files.len() as u64,
                total_files: files.len() as u64,
                bytes_processed: *total_bytes,
                total_bytes: *total_bytes,
                current_path: rel.clone(),
            });
            if !walk_dir_recursive(
                &entry.path(),
                &rel,
                false,
                cancel,
                directories,
                files,
                total_bytes,
                on_progress,
            )? {
                return Ok(false);
            }
        } else if ft.is_file() {
            if skip_root_manifest && rel == MANIFEST_FILE_NAME {
                continue;
            }
            let meta = entry.metadata().map_err(|err| {
                format!(
                    "Failed reading file metadata '{}': {err}",
                    entry.path().display()
                )
            })?;
            let size_bytes = meta.len();
            *total_bytes = total_bytes.saturating_add(size_bytes);
            files.push(ScannedFile {
                abs_path: entry.path(),
                relative_path: rel.clone(),
                size_bytes,
            });
            on_progress(FileBackupProgressEvent {
                phase: FileBackupPhase::Scanning,
                percent: 0.0,
                files_processed: files.len() as u64,
                total_files: files.len() as u64,
                bytes_processed: *total_bytes,
                total_bytes: *total_bytes,
                current_path: rel,
            });
        }
    }

    Ok(true)
}

/// Streams a file in `buf`-sized chunks from `src` to `dst`, returning `(bytes_copied, sha256_hex)`.
///
/// Returns `Ok(None)` when `cancel` is triggered mid-copy.
fn stream_copy_with_sha256<F: FnMut(u64)>(
    src_path: &Path,
    dst_path: &Path,
    buf: &mut [u8],
    cancel: &AtomicBool,
    mut on_chunk: F,
) -> Result<Option<(u64, String)>, String> {
    if let Some(parent) = dst_path.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            format!(
                "Failed creating parent directory '{}': {err}",
                parent.display()
            )
        })?;
    }

    let mut src_file = File::open(src_path)
        .map_err(|err| format!("Failed opening source file '{}': {err}", src_path.display()))?;
    let mut dst_file = File::create(dst_path).map_err(|err| {
        format!(
            "Failed creating destination file '{}': {err}",
            dst_path.display()
        )
    })?;

    let mut hasher = Sha256::new();
    let mut copied = 0u64;

    loop {
        if cancel.load(Ordering::SeqCst) {
            return Ok(None);
        }

        let read_len = src_file
            .read(buf)
            .map_err(|err| format!("Failed reading '{}': {err}", src_path.display()))?;
        if read_len == 0 {
            break;
        }

        dst_file
            .write_all(&buf[..read_len])
            .map_err(|err| format!("Failed writing '{}': {err}", dst_path.display()))?;
        hasher.update(&buf[..read_len]);
        copied = copied.saturating_add(read_len as u64);
        on_chunk(read_len as u64);
    }

    dst_file
        .sync_all()
        .map_err(|err| format!("Failed syncing '{}': {err}", dst_path.display()))?;

    Ok(Some((copied, hasher.finalize_hex())))
}

/// Streams a file in `buf`-sized chunks to compute its SHA-256 hex digest and byte length.
///
/// Returns `Ok(None)` when `cancel` is triggered mid-read.
fn stream_hash_file<F: FnMut(u64)>(
    path: &Path,
    buf: &mut [u8],
    cancel: &AtomicBool,
    mut on_chunk: F,
) -> Result<Option<(u64, String)>, String> {
    let mut file = File::open(path).map_err(|err| {
        format!(
            "Failed opening '{}' for verification: {err}",
            path.display()
        )
    })?;
    let mut hasher = Sha256::new();
    let mut hashed = 0u64;

    loop {
        if cancel.load(Ordering::SeqCst) {
            return Ok(None);
        }

        let read_len = file.read(buf).map_err(|err| {
            format!(
                "Failed reading '{}' during verification: {err}",
                path.display()
            )
        })?;
        if read_len == 0 {
            break;
        }

        hasher.update(&buf[..read_len]);
        hashed = hashed.saturating_add(read_len as u64);
        on_chunk(read_len as u64);
    }

    Ok(Some((hashed, hasher.finalize_hex())))
}

fn validate_source_directory(path: &Path, label: &str) -> Result<(), String> {
    if path.to_string_lossy().trim().is_empty() {
        return Err(format!("{label} directory path cannot be empty"));
    }
    let meta = fs::metadata(path).map_err(|err| {
        format!(
            "{label} directory '{}' is not accessible: {err}",
            path.display()
        )
    })?;
    if !meta.is_dir() {
        return Err(format!(
            "{label} path '{}' is not a directory",
            path.display()
        ));
    }
    Ok(())
}

fn validate_target_directory_path(path: &Path, label: &str) -> Result<(), String> {
    if path.to_string_lossy().trim().is_empty() {
        return Err(format!("{label} directory path cannot be empty"));
    }
    if let Ok(meta) = fs::symlink_metadata(path)
        && !meta.is_dir()
    {
        return Err(format!(
            "{label} path '{}' exists and is not a directory",
            path.display()
        ));
    }
    Ok(())
}

fn create_directory_tree(root: &Path, relative_dirs: &[PathBuf]) -> Result<u64, String> {
    fs::create_dir_all(root)
        .map_err(|err| format!("Failed creating directory '{}': {err}", root.display()))?;

    let mut created = 0u64;
    for rel in relative_dirs {
        let dir_path = root.join(rel);
        if fs::symlink_metadata(&dir_path).is_err() {
            created += 1;
        }
        fs::create_dir_all(&dir_path)
            .map_err(|err| format!("Failed creating directory '{}': {err}", dir_path.display()))?;
    }
    Ok(created)
}

#[allow(clippy::too_many_arguments)]
fn cancelled_report(
    mode: FileBackupMode,
    source_dir: &Path,
    destination_dir: &Path,
    files_processed: u64,
    total_files: u64,
    directories_created: u64,
    files_skipped: u64,
    bytes_transferred: u64,
    bytes_progress: u64,
    total_bytes: u64,
    percent: f64,
    current_path: String,
    started: Instant,
    on_progress: &mut impl FnMut(FileBackupProgressEvent),
) -> FileBackupReport {
    on_progress(FileBackupProgressEvent {
        phase: FileBackupPhase::Cancelled,
        percent,
        files_processed,
        total_files,
        bytes_processed: bytes_progress,
        total_bytes,
        current_path,
    });

    let label = match mode {
        FileBackupMode::Backup => "Folder backup",
        FileBackupMode::Restore => "Folder restore",
    };
    FileBackupReport {
        mode,
        source_dir: source_dir.to_string_lossy().into_owned(),
        destination_dir: destination_dir.to_string_lossy().into_owned(),
        files_processed,
        directories_created,
        files_skipped,
        bytes_transferred,
        manifest_path: None,
        checksums_verified: false,
        elapsed_ms: started.elapsed().as_millis() as u64,
        cancelled: true,
        summary: format!(
            "{label} cancelled after {files_processed}/{total_files} files ({size})",
            size = format_bytes(bytes_transferred)
        ),
    }
}

/// Recursively backs up `source_dir` into `destination_dir`, preserving empty directories and writing `manifest.json`.
///
/// Refuses if `destination_dir` is equal to or inside `source_dir`, and skips symlinks without following them.
pub fn run_folder_backup<F: FnMut(FileBackupProgressEvent)>(
    source_dir: &Path,
    destination_dir: &Path,
    verify_checksums: bool,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<FileBackupReport, String> {
    validate_source_directory(source_dir, "Source")?;
    validate_target_directory_path(destination_dir, "Destination")?;
    ensure_not_equal_or_inside(source_dir, destination_dir, "folder backup")?;

    let started = Instant::now();
    if cancel.load(Ordering::SeqCst) {
        return Ok(cancelled_report(
            FileBackupMode::Backup,
            source_dir,
            destination_dir,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0.0,
            String::new(),
            started,
            &mut on_progress,
        ));
    }

    on_progress(FileBackupProgressEvent {
        phase: FileBackupPhase::Scanning,
        percent: 0.0,
        files_processed: 0,
        total_files: 0,
        bytes_processed: 0,
        total_bytes: 0,
        current_path: String::new(),
    });

    let Some(tree) = scan_directory_tree(source_dir, false, cancel, &mut on_progress)? else {
        return Ok(cancelled_report(
            FileBackupMode::Backup,
            source_dir,
            destination_dir,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0.0,
            String::new(),
            started,
            &mut on_progress,
        ));
    };

    let total_files = tree.files.len() as u64;
    let total_bytes = tree.total_bytes;

    let validated_dirs: Vec<PathBuf> = tree
        .directories
        .iter()
        .map(|d| validate_relative_path(d))
        .collect::<Result<Vec<_>, _>>()?;
    let directories_created = create_directory_tree(destination_dir, &validated_dirs)?;

    let copy_span = if verify_checksums { 50.0 } else { 100.0 };
    let mut buf = vec![0u8; FILE_CHUNK_BYTES];
    let mut files_processed = 0u64;
    let mut bytes_transferred = 0u64;
    let mut manifest_entries = Vec::with_capacity(tree.files.len());

    for file in &tree.files {
        if cancel.load(Ordering::SeqCst) {
            let pct = compute_progress_percent(
                bytes_transferred,
                total_bytes,
                files_processed,
                total_files,
                0.0,
                copy_span,
            );
            return Ok(cancelled_report(
                FileBackupMode::Backup,
                source_dir,
                destination_dir,
                files_processed,
                total_files,
                directories_created,
                0,
                bytes_transferred,
                bytes_transferred,
                total_bytes,
                pct,
                file.relative_path.clone(),
                started,
                &mut on_progress,
            ));
        }

        let rel_buf = validate_relative_path(&file.relative_path)?;
        let dst_path = destination_dir.join(&rel_buf);

        let mut file_bytes_done = 0u64;
        let copy_res =
            stream_copy_with_sha256(&file.abs_path, &dst_path, &mut buf, cancel, |chunk_bytes| {
                file_bytes_done = file_bytes_done.saturating_add(chunk_bytes);
                let total_done = bytes_transferred.saturating_add(file_bytes_done);
                let pct = compute_progress_percent(
                    total_done,
                    total_bytes,
                    files_processed,
                    total_files,
                    0.0,
                    copy_span,
                );
                on_progress(FileBackupProgressEvent {
                    phase: FileBackupPhase::Copying,
                    percent: pct,
                    files_processed,
                    total_files,
                    bytes_processed: total_done,
                    total_bytes,
                    current_path: file.relative_path.clone(),
                });
            })?;

        let Some((copied_size, sha256_hex)) = copy_res else {
            let total_done = bytes_transferred.saturating_add(file_bytes_done);
            let pct = compute_progress_percent(
                total_done,
                total_bytes,
                files_processed,
                total_files,
                0.0,
                copy_span,
            );
            return Ok(cancelled_report(
                FileBackupMode::Backup,
                source_dir,
                destination_dir,
                files_processed,
                total_files,
                directories_created,
                0,
                total_done,
                total_done,
                total_bytes,
                pct,
                file.relative_path.clone(),
                started,
                &mut on_progress,
            ));
        };

        bytes_transferred = bytes_transferred.saturating_add(copied_size);
        files_processed += 1;
        manifest_entries.push(ManifestFileEntry {
            relative_path: file.relative_path.clone(),
            size_bytes: copied_size,
            sha256: sha256_hex,
        });

        let pct = compute_progress_percent(
            bytes_transferred,
            total_bytes,
            files_processed,
            total_files,
            0.0,
            copy_span,
        );
        on_progress(FileBackupProgressEvent {
            phase: FileBackupPhase::Copying,
            percent: pct,
            files_processed,
            total_files,
            bytes_processed: bytes_transferred,
            total_bytes,
            current_path: file.relative_path.clone(),
        });
    }

    if verify_checksums {
        let mut verified_files = 0u64;
        let mut verified_bytes = 0u64;

        for entry in &manifest_entries {
            if cancel.load(Ordering::SeqCst) {
                let pct = compute_progress_percent(
                    verified_bytes,
                    total_bytes,
                    verified_files,
                    total_files,
                    50.0,
                    50.0,
                );
                return Ok(cancelled_report(
                    FileBackupMode::Backup,
                    source_dir,
                    destination_dir,
                    files_processed,
                    total_files,
                    directories_created,
                    0,
                    bytes_transferred,
                    verified_bytes,
                    total_bytes,
                    pct,
                    entry.relative_path.clone(),
                    started,
                    &mut on_progress,
                ));
            }

            let rel_buf = validate_relative_path(&entry.relative_path)?;
            let dst_path = destination_dir.join(rel_buf);
            let mut file_verified = 0u64;

            let hash_res = stream_hash_file(&dst_path, &mut buf, cancel, |chunk_bytes| {
                file_verified = file_verified.saturating_add(chunk_bytes);
                let total_verified = verified_bytes.saturating_add(file_verified);
                let pct = compute_progress_percent(
                    total_verified,
                    total_bytes,
                    verified_files,
                    total_files,
                    50.0,
                    50.0,
                );
                on_progress(FileBackupProgressEvent {
                    phase: FileBackupPhase::Verifying,
                    percent: pct,
                    files_processed: verified_files,
                    total_files,
                    bytes_processed: total_verified,
                    total_bytes,
                    current_path: entry.relative_path.clone(),
                });
            })?;

            let Some((actual_len, actual_sha)) = hash_res else {
                let total_verified = verified_bytes.saturating_add(file_verified);
                let pct = compute_progress_percent(
                    total_verified,
                    total_bytes,
                    verified_files,
                    total_files,
                    50.0,
                    50.0,
                );
                return Ok(cancelled_report(
                    FileBackupMode::Backup,
                    source_dir,
                    destination_dir,
                    files_processed,
                    total_files,
                    directories_created,
                    0,
                    bytes_transferred,
                    total_verified,
                    total_bytes,
                    pct,
                    entry.relative_path.clone(),
                    started,
                    &mut on_progress,
                ));
            };

            if actual_len != entry.size_bytes {
                return Err(format!(
                    "Backup verification failed for '{}': expected {} bytes, found {actual_len}",
                    entry.relative_path, entry.size_bytes
                ));
            }
            if actual_sha != entry.sha256 {
                return Err(format!(
                    "Backup checksum verification failed for '{}': expected {}, got {actual_sha}",
                    entry.relative_path, entry.sha256
                ));
            }

            verified_bytes = verified_bytes.saturating_add(actual_len);
            verified_files += 1;
            let pct = compute_progress_percent(
                verified_bytes,
                total_bytes,
                verified_files,
                total_files,
                50.0,
                50.0,
            );
            on_progress(FileBackupProgressEvent {
                phase: FileBackupPhase::Verifying,
                percent: pct,
                files_processed: verified_files,
                total_files,
                bytes_processed: verified_bytes,
                total_bytes,
                current_path: entry.relative_path.clone(),
            });
        }
    }

    let manifest = BackupManifest {
        version: MANIFEST_VERSION,
        directories: tree.directories,
        files: manifest_entries,
    };
    let manifest_json = serde_json::to_string_pretty(&manifest)
        .map_err(|err| format!("Failed serializing backup manifest: {err}"))?;
    let manifest_path = destination_dir.join(MANIFEST_FILE_NAME);
    let mut manifest_file = File::create(&manifest_path).map_err(|err| {
        format!(
            "Failed creating backup manifest '{}': {err}",
            manifest_path.display()
        )
    })?;
    manifest_file
        .write_all(manifest_json.as_bytes())
        .map_err(|err| {
            format!(
                "Failed writing backup manifest '{}': {err}",
                manifest_path.display()
            )
        })?;
    manifest_file.sync_all().map_err(|err| {
        format!(
            "Failed syncing backup manifest '{}': {err}",
            manifest_path.display()
        )
    })?;

    let elapsed_ms = started.elapsed().as_millis() as u64;
    on_progress(FileBackupProgressEvent {
        phase: FileBackupPhase::Complete,
        percent: 100.0,
        files_processed,
        total_files,
        bytes_processed: bytes_transferred,
        total_bytes,
        current_path: String::new(),
    });

    Ok(FileBackupReport {
        mode: FileBackupMode::Backup,
        source_dir: source_dir.to_string_lossy().into_owned(),
        destination_dir: destination_dir.to_string_lossy().into_owned(),
        files_processed,
        directories_created,
        files_skipped: 0,
        bytes_transferred,
        manifest_path: Some(manifest_path.to_string_lossy().into_owned()),
        checksums_verified: verify_checksums,
        elapsed_ms,
        cancelled: false,
        summary: format!(
            "Backed up {files_processed} files ({size}, {directories_created} directories) with manifest (checksums verified: {verify_checksums})",
            size = format_bytes(bytes_transferred)
        ),
    })
}

/// Restores files and folders from `backup_dir` into `target_dir`.
///
/// Uses `manifest.json` (with path-traversal validation and optional SHA-256 verification) when present,
/// or falls back to recursive non-symlink directory copy when no manifest exists.
pub fn run_folder_restore<F: FnMut(FileBackupProgressEvent)>(
    backup_dir: &Path,
    target_dir: &Path,
    overwrite_existing: bool,
    verify_checksums: bool,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<FileBackupReport, String> {
    validate_source_directory(backup_dir, "Backup")?;
    validate_target_directory_path(target_dir, "Target")?;
    ensure_not_equal_or_inside(backup_dir, target_dir, "folder restore")?;

    let started = Instant::now();
    if cancel.load(Ordering::SeqCst) {
        return Ok(cancelled_report(
            FileBackupMode::Restore,
            backup_dir,
            target_dir,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0.0,
            String::new(),
            started,
            &mut on_progress,
        ));
    }

    on_progress(FileBackupProgressEvent {
        phase: FileBackupPhase::Scanning,
        percent: 0.0,
        files_processed: 0,
        total_files: 0,
        bytes_processed: 0,
        total_bytes: 0,
        current_path: String::new(),
    });

    let manifest_path = backup_dir.join(MANIFEST_FILE_NAME);
    if fs::symlink_metadata(&manifest_path).is_ok() {
        restore_from_manifest(
            backup_dir,
            target_dir,
            &manifest_path,
            overwrite_existing,
            verify_checksums,
            cancel,
            started,
            &mut on_progress,
        )
    } else {
        restore_without_manifest(
            backup_dir,
            target_dir,
            overwrite_existing,
            cancel,
            started,
            &mut on_progress,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn restore_from_manifest<F: FnMut(FileBackupProgressEvent)>(
    backup_dir: &Path,
    target_dir: &Path,
    manifest_path: &Path,
    overwrite_existing: bool,
    verify_checksums: bool,
    cancel: &AtomicBool,
    started: Instant,
    on_progress: &mut F,
) -> Result<FileBackupReport, String> {
    let raw_manifest = fs::read_to_string(manifest_path).map_err(|err| {
        format!(
            "Failed reading backup manifest '{}': {err}",
            manifest_path.display()
        )
    })?;
    let manifest: BackupManifest = serde_json::from_str(&raw_manifest).map_err(|err| {
        format!(
            "Failed parsing backup manifest '{}': {err}",
            manifest_path.display()
        )
    })?;
    if manifest.version != MANIFEST_VERSION {
        return Err(format!(
            "Unsupported backup manifest version {} in '{}'",
            manifest.version,
            manifest_path.display()
        ));
    }

    let validated_dirs: Vec<PathBuf> = manifest
        .directories
        .iter()
        .map(|d| validate_relative_path(d))
        .collect::<Result<Vec<_>, _>>()?;

    let mut validated_files: Vec<(&ManifestFileEntry, PathBuf)> =
        Vec::with_capacity(manifest.files.len());
    let mut total_bytes = 0u64;
    for entry in &manifest.files {
        let rel_buf = validate_relative_path(&entry.relative_path)?;
        if rel_buf == Path::new(MANIFEST_FILE_NAME) {
            continue;
        }
        total_bytes = total_bytes.saturating_add(entry.size_bytes);
        validated_files.push((entry, rel_buf));
    }

    let total_files = validated_files.len() as u64;
    let mut buf = vec![0u8; FILE_CHUNK_BYTES];

    if verify_checksums {
        let mut verified_files = 0u64;
        let mut verified_bytes = 0u64;

        for (entry, rel_buf) in &validated_files {
            if cancel.load(Ordering::SeqCst) {
                let pct = compute_progress_percent(
                    verified_bytes,
                    total_bytes,
                    verified_files,
                    total_files,
                    0.0,
                    50.0,
                );
                return Ok(cancelled_report(
                    FileBackupMode::Restore,
                    backup_dir,
                    target_dir,
                    0,
                    total_files,
                    0,
                    0,
                    0,
                    verified_bytes,
                    total_bytes,
                    pct,
                    entry.relative_path.clone(),
                    started,
                    on_progress,
                ));
            }

            let src_path = backup_dir.join(rel_buf);
            let src_meta = fs::symlink_metadata(&src_path).map_err(|err| {
                format!(
                    "Backup file '{}' listed in manifest is missing or inaccessible: {err}",
                    entry.relative_path
                )
            })?;
            if src_meta.file_type().is_symlink() || !src_meta.is_file() {
                return Err(format!(
                    "Backup entry '{}' is not a regular file",
                    entry.relative_path
                ));
            }

            let mut file_verified = 0u64;
            let hash_res = stream_hash_file(&src_path, &mut buf, cancel, |chunk_bytes| {
                file_verified = file_verified.saturating_add(chunk_bytes);
                let total_verified = verified_bytes.saturating_add(file_verified);
                let pct = compute_progress_percent(
                    total_verified,
                    total_bytes,
                    verified_files,
                    total_files,
                    0.0,
                    50.0,
                );
                on_progress(FileBackupProgressEvent {
                    phase: FileBackupPhase::Verifying,
                    percent: pct,
                    files_processed: verified_files,
                    total_files,
                    bytes_processed: total_verified,
                    total_bytes,
                    current_path: entry.relative_path.clone(),
                });
            })?;

            let Some((actual_len, actual_sha)) = hash_res else {
                let total_verified = verified_bytes.saturating_add(file_verified);
                let pct = compute_progress_percent(
                    total_verified,
                    total_bytes,
                    verified_files,
                    total_files,
                    0.0,
                    50.0,
                );
                return Ok(cancelled_report(
                    FileBackupMode::Restore,
                    backup_dir,
                    target_dir,
                    0,
                    total_files,
                    0,
                    0,
                    0,
                    total_verified,
                    total_bytes,
                    pct,
                    entry.relative_path.clone(),
                    started,
                    on_progress,
                ));
            };

            if actual_len != entry.size_bytes {
                return Err(format!(
                    "Refusing restore: size mismatch for '{}' (expected {} bytes, got {actual_len})",
                    entry.relative_path, entry.size_bytes
                ));
            }
            let expected_sha = entry.sha256.trim().to_ascii_lowercase();
            if actual_sha != expected_sha {
                return Err(format!(
                    "Refusing restore: SHA-256 mismatch for '{}' (expected {expected_sha}, got {actual_sha})",
                    entry.relative_path
                ));
            }

            verified_bytes = verified_bytes.saturating_add(actual_len);
            verified_files += 1;
            let pct = compute_progress_percent(
                verified_bytes,
                total_bytes,
                verified_files,
                total_files,
                0.0,
                50.0,
            );
            on_progress(FileBackupProgressEvent {
                phase: FileBackupPhase::Verifying,
                percent: pct,
                files_processed: verified_files,
                total_files,
                bytes_processed: verified_bytes,
                total_bytes,
                current_path: entry.relative_path.clone(),
            });
        }
    }

    let directories_created = create_directory_tree(target_dir, &validated_dirs)?;

    let copy_base = if verify_checksums { 50.0 } else { 0.0 };
    let copy_span = if verify_checksums { 50.0 } else { 100.0 };
    let mut files_processed = 0u64;
    let mut files_skipped = 0u64;
    let mut bytes_transferred = 0u64;
    let mut bytes_progress = 0u64;

    for (entry, rel_buf) in &validated_files {
        if cancel.load(Ordering::SeqCst) {
            let pct = compute_progress_percent(
                bytes_progress,
                total_bytes,
                files_processed + files_skipped,
                total_files,
                copy_base,
                copy_span,
            );
            return Ok(cancelled_report(
                FileBackupMode::Restore,
                backup_dir,
                target_dir,
                files_processed,
                total_files,
                directories_created,
                files_skipped,
                bytes_transferred,
                bytes_progress,
                total_bytes,
                pct,
                entry.relative_path.clone(),
                started,
                on_progress,
            ));
        }

        let dst_path = target_dir.join(rel_buf);
        if !overwrite_existing && fs::symlink_metadata(&dst_path).is_ok() {
            files_skipped += 1;
            bytes_progress = bytes_progress.saturating_add(entry.size_bytes);
            let pct = compute_progress_percent(
                bytes_progress,
                total_bytes,
                files_processed + files_skipped,
                total_files,
                copy_base,
                copy_span,
            );
            on_progress(FileBackupProgressEvent {
                phase: FileBackupPhase::Copying,
                percent: pct,
                files_processed,
                total_files,
                bytes_processed: bytes_progress,
                total_bytes,
                current_path: entry.relative_path.clone(),
            });
            continue;
        }

        let src_path = backup_dir.join(rel_buf);
        let src_meta = fs::symlink_metadata(&src_path).map_err(|err| {
            format!(
                "Backup file '{}' listed in manifest is missing or inaccessible: {err}",
                entry.relative_path
            )
        })?;
        if src_meta.file_type().is_symlink() || !src_meta.is_file() {
            return Err(format!(
                "Backup entry '{}' is not a regular file",
                entry.relative_path
            ));
        }

        let mut file_bytes_done = 0u64;
        let copy_res =
            stream_copy_with_sha256(&src_path, &dst_path, &mut buf, cancel, |chunk_bytes| {
                file_bytes_done = file_bytes_done.saturating_add(chunk_bytes);
                let total_done = bytes_progress.saturating_add(file_bytes_done);
                let pct = compute_progress_percent(
                    total_done,
                    total_bytes,
                    files_processed + files_skipped,
                    total_files,
                    copy_base,
                    copy_span,
                );
                on_progress(FileBackupProgressEvent {
                    phase: FileBackupPhase::Copying,
                    percent: pct,
                    files_processed,
                    total_files,
                    bytes_processed: total_done,
                    total_bytes,
                    current_path: entry.relative_path.clone(),
                });
            })?;

        let Some((copied_size, actual_sha)) = copy_res else {
            let total_done = bytes_progress.saturating_add(file_bytes_done);
            let pct = compute_progress_percent(
                total_done,
                total_bytes,
                files_processed + files_skipped,
                total_files,
                copy_base,
                copy_span,
            );
            return Ok(cancelled_report(
                FileBackupMode::Restore,
                backup_dir,
                target_dir,
                files_processed,
                total_files,
                directories_created,
                files_skipped,
                bytes_transferred.saturating_add(file_bytes_done),
                total_done,
                total_bytes,
                pct,
                entry.relative_path.clone(),
                started,
                on_progress,
            ));
        };

        if verify_checksums {
            let expected_sha = entry.sha256.trim().to_ascii_lowercase();
            if copied_size != entry.size_bytes || actual_sha != expected_sha {
                return Err(format!(
                    "Restore verification failed while copying '{}': expected {} bytes / {expected_sha}, got {copied_size} bytes / {actual_sha}",
                    entry.relative_path, entry.size_bytes
                ));
            }
        }

        bytes_transferred = bytes_transferred.saturating_add(copied_size);
        bytes_progress = bytes_progress.saturating_add(copied_size);
        files_processed += 1;

        let pct = compute_progress_percent(
            bytes_progress,
            total_bytes,
            files_processed + files_skipped,
            total_files,
            copy_base,
            copy_span,
        );
        on_progress(FileBackupProgressEvent {
            phase: FileBackupPhase::Copying,
            percent: pct,
            files_processed,
            total_files,
            bytes_processed: bytes_progress,
            total_bytes,
            current_path: entry.relative_path.clone(),
        });
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    on_progress(FileBackupProgressEvent {
        phase: FileBackupPhase::Complete,
        percent: 100.0,
        files_processed,
        total_files,
        bytes_processed: bytes_progress,
        total_bytes,
        current_path: String::new(),
    });

    Ok(FileBackupReport {
        mode: FileBackupMode::Restore,
        source_dir: backup_dir.to_string_lossy().into_owned(),
        destination_dir: target_dir.to_string_lossy().into_owned(),
        files_processed,
        directories_created,
        files_skipped,
        bytes_transferred,
        manifest_path: Some(manifest_path.to_string_lossy().into_owned()),
        checksums_verified: verify_checksums,
        elapsed_ms,
        cancelled: false,
        summary: format!(
            "Restored {files_processed} files ({size}, {files_skipped} skipped, {directories_created} directories created) from manifest (checksums verified: {verify_checksums})",
            size = format_bytes(bytes_transferred)
        ),
    })
}

fn restore_without_manifest<F: FnMut(FileBackupProgressEvent)>(
    backup_dir: &Path,
    target_dir: &Path,
    overwrite_existing: bool,
    cancel: &AtomicBool,
    started: Instant,
    on_progress: &mut F,
) -> Result<FileBackupReport, String> {
    let Some(tree) = scan_directory_tree(backup_dir, true, cancel, on_progress)? else {
        return Ok(cancelled_report(
            FileBackupMode::Restore,
            backup_dir,
            target_dir,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0.0,
            String::new(),
            started,
            on_progress,
        ));
    };

    let validated_dirs: Vec<PathBuf> = tree
        .directories
        .iter()
        .map(|d| validate_relative_path(d))
        .collect::<Result<Vec<_>, _>>()?;
    let directories_created = create_directory_tree(target_dir, &validated_dirs)?;

    let total_files = tree.files.len() as u64;
    let total_bytes = tree.total_bytes;
    let mut buf = vec![0u8; FILE_CHUNK_BYTES];
    let mut files_processed = 0u64;
    let mut files_skipped = 0u64;
    let mut bytes_transferred = 0u64;
    let mut bytes_progress = 0u64;

    for file in &tree.files {
        if cancel.load(Ordering::SeqCst) {
            let pct = compute_progress_percent(
                bytes_progress,
                total_bytes,
                files_processed + files_skipped,
                total_files,
                0.0,
                100.0,
            );
            return Ok(cancelled_report(
                FileBackupMode::Restore,
                backup_dir,
                target_dir,
                files_processed,
                total_files,
                directories_created,
                files_skipped,
                bytes_transferred,
                bytes_progress,
                total_bytes,
                pct,
                file.relative_path.clone(),
                started,
                on_progress,
            ));
        }

        let rel_buf = validate_relative_path(&file.relative_path)?;
        let dst_path = target_dir.join(rel_buf);
        if !overwrite_existing && fs::symlink_metadata(&dst_path).is_ok() {
            files_skipped += 1;
            bytes_progress = bytes_progress.saturating_add(file.size_bytes);
            let pct = compute_progress_percent(
                bytes_progress,
                total_bytes,
                files_processed + files_skipped,
                total_files,
                0.0,
                100.0,
            );
            on_progress(FileBackupProgressEvent {
                phase: FileBackupPhase::Copying,
                percent: pct,
                files_processed,
                total_files,
                bytes_processed: bytes_progress,
                total_bytes,
                current_path: file.relative_path.clone(),
            });
            continue;
        }

        let mut file_bytes_done = 0u64;
        let copy_res =
            stream_copy_with_sha256(&file.abs_path, &dst_path, &mut buf, cancel, |chunk_bytes| {
                file_bytes_done = file_bytes_done.saturating_add(chunk_bytes);
                let total_done = bytes_progress.saturating_add(file_bytes_done);
                let pct = compute_progress_percent(
                    total_done,
                    total_bytes,
                    files_processed + files_skipped,
                    total_files,
                    0.0,
                    100.0,
                );
                on_progress(FileBackupProgressEvent {
                    phase: FileBackupPhase::Copying,
                    percent: pct,
                    files_processed,
                    total_files,
                    bytes_processed: total_done,
                    total_bytes,
                    current_path: file.relative_path.clone(),
                });
            })?;

        let Some((copied_size, _)) = copy_res else {
            let total_done = bytes_progress.saturating_add(file_bytes_done);
            let pct = compute_progress_percent(
                total_done,
                total_bytes,
                files_processed + files_skipped,
                total_files,
                0.0,
                100.0,
            );
            return Ok(cancelled_report(
                FileBackupMode::Restore,
                backup_dir,
                target_dir,
                files_processed,
                total_files,
                directories_created,
                files_skipped,
                bytes_transferred.saturating_add(file_bytes_done),
                total_done,
                total_bytes,
                pct,
                file.relative_path.clone(),
                started,
                on_progress,
            ));
        };

        bytes_transferred = bytes_transferred.saturating_add(copied_size);
        bytes_progress = bytes_progress.saturating_add(copied_size);
        files_processed += 1;

        let pct = compute_progress_percent(
            bytes_progress,
            total_bytes,
            files_processed + files_skipped,
            total_files,
            0.0,
            100.0,
        );
        on_progress(FileBackupProgressEvent {
            phase: FileBackupPhase::Copying,
            percent: pct,
            files_processed,
            total_files,
            bytes_processed: bytes_progress,
            total_bytes,
            current_path: file.relative_path.clone(),
        });
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    on_progress(FileBackupProgressEvent {
        phase: FileBackupPhase::Complete,
        percent: 100.0,
        files_processed,
        total_files,
        bytes_processed: bytes_progress,
        total_bytes,
        current_path: String::new(),
    });

    Ok(FileBackupReport {
        mode: FileBackupMode::Restore,
        source_dir: backup_dir.to_string_lossy().into_owned(),
        destination_dir: target_dir.to_string_lossy().into_owned(),
        files_processed,
        directories_created,
        files_skipped,
        bytes_transferred,
        manifest_path: None,
        checksums_verified: false,
        elapsed_ms,
        cancelled: false,
        summary: format!(
            "Restored {files_processed} files ({size}, {files_skipped} skipped, {directories_created} directories created) without manifest",
            size = format_bytes(bytes_transferred)
        ),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn folder_job_key_normalizes_equivalent_destinations() {
        let base = std::env::temp_dir().join("sdt_folder_key_missing");
        let key = super::folder_job_key(&base.join("out")).unwrap();
        assert!(key.starts_with("folder:"));
        let dotted = base.join(".").join("sub").join("..").join("out");
        let trailing = format!("{}/", base.join("out").display());
        assert_eq!(super::folder_job_key(&dotted).unwrap(), key);
        assert_eq!(
            super::folder_job_key(std::path::Path::new(&trailing)).unwrap(),
            key
        );
        assert_ne!(super::folder_job_key(&base.join("other")).unwrap(), key);
    }

    use super::*;
    use std::sync::atomic::AtomicUsize;

    static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let seq = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "sdt_files_test_{name}_{}_{nanos}_{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_bytes(path: &Path, data: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, data).unwrap();
    }

    #[test]
    fn round_trip_backup_and_restore_preserves_nested_and_empty_folders_with_manifest() {
        let root = TempDirGuard::new("roundtrip");
        let src = root.path.join("source");
        let backup = root.path.join("backup");
        let restored = root.path.join("restored");

        fs::create_dir_all(src.join("empty_top")).unwrap();
        fs::create_dir_all(src.join("nested/deep_empty")).unwrap();

        let text_bytes = b"Hello, storage technician!\nLine two.\n";
        let bin_bytes: Vec<u8> = (0..300_000usize)
            .map(|i| ((i * 37 + 13) & 0xFF) as u8)
            .collect();
        let nested_bytes = b"nested file payload";

        write_bytes(&src.join("readme.txt"), text_bytes);
        write_bytes(&src.join("nested/payload.bin"), &bin_bytes);
        write_bytes(&src.join("nested/sub/note.md"), nested_bytes);
        write_bytes(&src.join("zero.dat"), b"");

        let cancel = AtomicBool::new(false);
        let mut backup_events = Vec::new();
        let backup_report = run_folder_backup(&src, &backup, true, &cancel, |evt| {
            backup_events.push(evt);
        })
        .unwrap();

        assert_eq!(backup_report.mode, FileBackupMode::Backup);
        assert!(!backup_report.cancelled);
        assert!(backup_report.checksums_verified);
        assert_eq!(backup_report.files_processed, 4);
        assert_eq!(backup_report.files_skipped, 0);
        assert_eq!(
            backup_report.bytes_transferred,
            (text_bytes.len() + bin_bytes.len() + nested_bytes.len()) as u64
        );
        assert!(backup_report.manifest_path.is_some());
        assert!(backup.join("manifest.json").is_file());
        assert!(
            backup_events
                .iter()
                .any(|e| e.phase == FileBackupPhase::Scanning)
        );
        assert!(
            backup_events
                .iter()
                .any(|e| e.phase == FileBackupPhase::Copying)
        );
        assert!(
            backup_events
                .iter()
                .any(|e| e.phase == FileBackupPhase::Verifying)
        );
        assert_eq!(
            backup_events.last().map(|e| e.phase),
            Some(FileBackupPhase::Complete)
        );

        let manifest: BackupManifest =
            serde_json::from_str(&fs::read_to_string(backup.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest.version, 1);
        assert!(manifest.directories.contains(&"empty_top".to_string()));
        assert!(
            manifest
                .directories
                .contains(&"nested/deep_empty".to_string())
        );
        assert_eq!(manifest.files.len(), 4);

        let mut restore_events = Vec::new();
        let restore_report = run_folder_restore(&backup, &restored, true, true, &cancel, |evt| {
            restore_events.push(evt);
        })
        .unwrap();

        assert_eq!(restore_report.mode, FileBackupMode::Restore);
        assert!(!restore_report.cancelled);
        assert!(restore_report.checksums_verified);
        assert_eq!(restore_report.files_processed, 4);
        assert_eq!(restore_report.files_skipped, 0);
        assert_eq!(
            restore_report.bytes_transferred,
            backup_report.bytes_transferred
        );
        assert!(
            restore_events
                .iter()
                .any(|e| e.phase == FileBackupPhase::Verifying)
        );
        assert_eq!(
            restore_events.last().map(|e| e.phase),
            Some(FileBackupPhase::Complete)
        );

        assert!(restored.join("empty_top").is_dir());
        assert!(restored.join("nested/deep_empty").is_dir());
        assert_eq!(fs::read(restored.join("readme.txt")).unwrap(), text_bytes);
        assert_eq!(
            fs::read(restored.join("nested/payload.bin")).unwrap(),
            bin_bytes
        );
        assert_eq!(
            fs::read(restored.join("nested/sub/note.md")).unwrap(),
            nested_bytes
        );
        assert_eq!(fs::read(restored.join("zero.dat")).unwrap(), b"");
        assert!(!restored.join("manifest.json").exists());
    }

    #[test]
    fn restore_rejects_tampered_backup_file_when_verify_checksums_enabled() {
        let root = TempDirGuard::new("tampered");
        let src = root.path.join("source");
        let backup = root.path.join("backup");
        let restored = root.path.join("restored");

        write_bytes(&src.join("important.bin"), b"original-clean-bytes");

        let cancel = AtomicBool::new(false);
        run_folder_backup(&src, &backup, true, &cancel, |_| {}).unwrap();

        // Tamper with the backed-up file without updating manifest.json.
        write_bytes(&backup.join("important.bin"), b"tampered-evil-bytes!");

        let err = run_folder_restore(&backup, &restored, true, true, &cancel, |_| {}).unwrap_err();
        assert!(err.contains("SHA-256 mismatch"));
        assert!(!restored.join("important.bin").exists());
    }

    #[test]
    fn restore_skips_existing_files_when_overwrite_existing_is_false() {
        let root = TempDirGuard::new("no_overwrite");
        let src = root.path.join("source");
        let backup = root.path.join("backup");
        let restored = root.path.join("restored");

        write_bytes(&src.join("keep.txt"), b"from-backup");
        write_bytes(&src.join("sub/added.txt"), b"fresh-file");

        let cancel = AtomicBool::new(false);
        run_folder_backup(&src, &backup, true, &cancel, |_| {}).unwrap();

        write_bytes(&restored.join("keep.txt"), b"existing-local-content");

        let report = run_folder_restore(&backup, &restored, false, true, &cancel, |_| {}).unwrap();

        assert_eq!(report.files_skipped, 1);
        assert_eq!(report.files_processed, 1);
        assert_eq!(
            fs::read(restored.join("keep.txt")).unwrap(),
            b"existing-local-content"
        );
        assert_eq!(
            fs::read(restored.join("sub/added.txt")).unwrap(),
            b"fresh-file"
        );
    }

    #[test]
    fn refuses_destination_equal_to_or_inside_source() {
        let root = TempDirGuard::new("nested_dest");
        let src = root.path.join("source");
        write_bytes(&src.join("file.txt"), b"abc");

        let cancel = AtomicBool::new(false);

        let same_err = run_folder_backup(&src, &src, false, &cancel, |_| {}).unwrap_err();
        assert!(same_err.contains("cannot be the same as or inside source"));

        let inside = src.join("sub/backup");
        let inside_err = run_folder_backup(&src, &inside, false, &cancel, |_| {}).unwrap_err();
        assert!(inside_err.contains("cannot be the same as or inside source"));

        let dotdot_inside = src.join("new_dir/../nested_backup");
        let dotdot_err =
            run_folder_backup(&src, &dotdot_inside, false, &cancel, |_| {}).unwrap_err();
        assert!(dotdot_err.contains("cannot be the same as or inside source"));

        // Sibling path whose name starts with the source folder name must succeed.
        let sibling = root.path.join("source_backup");
        let ok_report = run_folder_backup(&src, &sibling, false, &cancel, |_| {}).unwrap();
        assert_eq!(ok_report.files_processed, 1);
    }

    #[test]
    fn restore_rejects_path_traversal_in_manifest() {
        let root = TempDirGuard::new("traversal");
        let backup = root.path.join("backup");
        let target = root.path.join("target");
        fs::create_dir_all(&backup).unwrap();
        fs::create_dir_all(&target).unwrap();

        let malicious = BackupManifest {
            version: 1,
            directories: vec![],
            files: vec![ManifestFileEntry {
                relative_path: "../escape.txt".to_string(),
                size_bytes: 4,
                sha256: "0".repeat(64),
            }],
        };
        fs::write(
            backup.join("manifest.json"),
            serde_json::to_string_pretty(&malicious).unwrap(),
        )
        .unwrap();
        write_bytes(&root.path.join("escape.txt"), b"test");

        let cancel = AtomicBool::new(false);
        let err = run_folder_restore(&backup, &target, true, false, &cancel, |_| {}).unwrap_err();
        assert!(err.contains("not allowed"));

        // Also validate backslash traversal and rooted paths directly.
        assert!(validate_relative_path(r"..\escape.txt").is_err());
        assert!(validate_relative_path("/etc/passwd").is_err());
        assert!(validate_relative_path(r"C:\escape.txt").is_err());
        assert!(validate_relative_path("").is_err());
    }

    #[test]
    fn cancellation_stops_backup_cleanly() {
        let root = TempDirGuard::new("cancel");
        let src = root.path.join("source");
        let backup = root.path.join("backup");

        let chunk = vec![0xABu8; 300_000];
        write_bytes(&src.join("a.bin"), &chunk);
        write_bytes(&src.join("b.bin"), &chunk);

        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();
        let report = run_folder_backup(&src, &backup, true, &cancel, |evt| {
            if evt.phase == FileBackupPhase::Copying {
                cancel.store(true, Ordering::SeqCst);
            }
            events.push(evt);
        })
        .unwrap();

        assert!(report.cancelled);
        assert!(report.manifest_path.is_none());
        assert!(!report.checksums_verified);
        assert!(!backup.join("manifest.json").exists());
        assert_eq!(
            events.last().map(|e| e.phase),
            Some(FileBackupPhase::Cancelled)
        );
    }

    #[test]
    fn restore_falls_back_to_recursive_copy_when_manifest_missing() {
        let root = TempDirGuard::new("no_manifest");
        let backup = root.path.join("backup");
        let target = root.path.join("target");

        fs::create_dir_all(backup.join("empty_dir")).unwrap();
        write_bytes(&backup.join("a.txt"), b"alpha");
        write_bytes(&backup.join("sub/b.txt"), b"beta");
        write_bytes(&target.join("a.txt"), b"keep-existing");

        let cancel = AtomicBool::new(false);
        let report = run_folder_restore(&backup, &target, false, true, &cancel, |_| {}).unwrap();

        assert!(!report.cancelled);
        assert!(report.manifest_path.is_none());
        assert!(!report.checksums_verified);
        assert_eq!(report.files_skipped, 1);
        assert_eq!(report.files_processed, 1);
        assert!(target.join("empty_dir").is_dir());
        assert_eq!(fs::read(target.join("a.txt")).unwrap(), b"keep-existing");
        assert_eq!(fs::read(target.join("sub/b.txt")).unwrap(), b"beta");
    }

    #[test]
    fn camel_case_serde_serialization_matches_contract() {
        let evt = FileBackupProgressEvent {
            phase: FileBackupPhase::Copying,
            percent: 42.5,
            files_processed: 3,
            total_files: 10,
            bytes_processed: 1024,
            total_bytes: 2048,
            current_path: "docs/a.txt".to_string(),
        };
        let evt_json = serde_json::to_value(&evt).unwrap();
        assert_eq!(evt_json["phase"], "copying");
        assert_eq!(evt_json["filesProcessed"], 3);
        assert_eq!(evt_json["totalFiles"], 10);
        assert_eq!(evt_json["bytesProcessed"], 1024);
        assert_eq!(evt_json["totalBytes"], 2048);
        assert_eq!(evt_json["currentPath"], "docs/a.txt");

        let report = FileBackupReport {
            mode: FileBackupMode::Restore,
            source_dir: "src".to_string(),
            destination_dir: "dst".to_string(),
            files_processed: 1,
            directories_created: 2,
            files_skipped: 3,
            bytes_transferred: 4,
            manifest_path: Some("dst/manifest.json".to_string()),
            checksums_verified: true,
            elapsed_ms: 12,
            cancelled: false,
            summary: "ok".to_string(),
        };
        let rep_json = serde_json::to_value(&report).unwrap();
        assert_eq!(rep_json["mode"], "restore");
        assert_eq!(rep_json["sourceDir"], "src");
        assert_eq!(rep_json["destinationDir"], "dst");
        assert_eq!(rep_json["filesProcessed"], 1);
        assert_eq!(rep_json["directoriesCreated"], 2);
        assert_eq!(rep_json["filesSkipped"], 3);
        assert_eq!(rep_json["bytesTransferred"], 4);
        assert_eq!(rep_json["manifestPath"], "dst/manifest.json");
        assert_eq!(rep_json["checksumsVerified"], true);
        assert_eq!(rep_json["elapsedMs"], 12);
    }
}
