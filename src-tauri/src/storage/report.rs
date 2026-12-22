//! Writes exported result reports to a user-chosen file.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_REPORT_BYTES: usize = 16 * 1024 * 1024;

/// Atomically writes `contents` to the `.json` or `.html` file at `path`, replacing it.
///
/// The native save dialog has already confirmed any overwrite.
pub fn save_report(path: &str, contents: &str) -> Result<(), String> {
    let destination = validate_report_path(path)?;
    if contents.len() > MAX_REPORT_BYTES {
        return Err(format!(
            "Report is too large to save ({} bytes, limit {MAX_REPORT_BYTES})",
            contents.len()
        ));
    }
    write_then_rename(&temp_path(&destination), &destination, contents.as_bytes())
        .map_err(|err| format!("Failed to save report '{}': {err}", destination.display()))
}

fn validate_report_path(path: &str) -> Result<PathBuf, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("Report file path cannot be empty".to_string());
    }
    let destination = PathBuf::from(trimmed);
    if !destination.is_absolute() {
        return Err(format!("Report path must be absolute: '{trimmed}'"));
    }
    let allowed = destination
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json") || ext.eq_ignore_ascii_case("html"));
    if !allowed {
        return Err(format!(
            "Report path must end in .json or .html: '{trimmed}'"
        ));
    }
    if destination.is_dir() {
        return Err(format!("Report path is a folder: '{trimmed}'"));
    }
    Ok(destination)
}

/// A name in the destination's folder, so the final rename stays on one volume.
fn temp_path(destination: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    destination.with_file_name(format!(
        ".sdt-report-{}-{nanos}-{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

fn write_then_rename(temp: &Path, destination: &Path, contents: &[u8]) -> io::Result<()> {
    // `create_new` never reuses a file, so a failure here leaves nothing of ours to remove.
    let mut file = OpenOptions::new().write(true).create_new(true).open(temp)?;
    let written = file.write_all(contents).and_then(|()| file.sync_all());
    drop(file);

    written
        .and_then(|()| fs::rename(temp, destination))
        .map_err(|err| match fs::remove_file(temp) {
            Ok(()) => err,
            Err(cleanup) => io::Error::new(
                err.kind(),
                format!(
                    "{err} (also failed to remove temporary file '{}': {cleanup})",
                    temp.display()
                ),
            ),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sdt_report_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn writes_and_overwrites_json_and_html_without_leftovers() {
        let dir = test_dir("write");
        for name in ["a.json", "b.HTML"] {
            let path = dir.join(name);
            let path = path.to_str().unwrap();
            save_report(path, "first and longer").unwrap();
            save_report(path, "second \u{e9}").unwrap();
            assert_eq!(fs::read_to_string(path).unwrap(), "second \u{e9}");
        }
        assert_eq!(file_names(&dir), ["a.json", "b.HTML"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_invalid_paths_and_oversized_contents() {
        let dir = test_dir("refuse");
        let folder = dir.join("folder.json");
        fs::create_dir(&folder).unwrap();

        assert!(save_report("", "x").is_err());
        assert!(save_report("   ", "x").is_err());
        assert!(save_report("relative.json", "x").is_err());
        for name in ["report.txt", "report", ".json", "report.json.exe"] {
            let path = dir.join(name);
            assert!(save_report(path.to_str().unwrap(), "x").is_err(), "{name}");
        }
        assert!(save_report(folder.to_str().unwrap(), "x").is_err());

        let big = "x".repeat(MAX_REPORT_BYTES + 1);
        let path = dir.join("big.json");
        assert!(save_report(path.to_str().unwrap(), &big).is_err());

        assert_eq!(file_names(&dir), ["folder.json"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_parent_folder_is_reported() {
        let dir = test_dir("missing");
        let path = dir.join("nope").join("report.json");
        let err = save_report(path.to_str().unwrap(), "x").unwrap_err();
        assert!(err.contains("Failed to save report"), "{err}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn failed_rename_removes_temp_file_and_keeps_destination() {
        let dir = test_dir("rename");
        let destination = dir.join("taken.json");
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("keep"), "k").unwrap();

        let temp = temp_path(&destination);
        assert!(write_then_rename(&temp, &destination, b"x").is_err());
        assert!(!temp.exists());
        assert_eq!(file_names(&dir), ["taken.json"]);
        assert_eq!(file_names(&destination), ["keep"]);
        fs::remove_dir_all(&dir).unwrap();
    }
}
