//! Drive S.M.A.R.T. health inspection and USB controller metadata discovery.

use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::storage::StorageDevice;

#[cfg(target_os = "windows")]
use crate::storage::partition::parse_windows_disk_number;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::storage::partition::validate_posix_device_path;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Overall health classification derived from S.M.A.R.T. or storage reliability telemetry.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum HealthStatus {
    Healthy,
    Warning,
    Critical,
    Unknown,
}

/// Individual S.M.A.R.T. or storage reliability attribute reported for a device.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SmartAttribute {
    pub name: String,
    pub value: String,
    pub status: HealthStatus,
}

/// USB bridge / controller metadata extracted from OS device descriptors.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UsbControllerInfo {
    pub vendor_id: Option<String>,
    pub product_id: Option<String>,
    pub usb_speed: Option<String>,
    pub manufacturer: Option<String>,
    pub serial_number: Option<String>,
}

/// Complete S.M.A.R.T. and controller health report for a storage device.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeviceHealthReport {
    pub device_id: String,
    pub overall_status: HealthStatus,
    pub source: String,
    pub temperature_c: Option<i32>,
    pub wear_percent: Option<u8>,
    pub power_on_hours: Option<u64>,
    pub read_errors: Option<u64>,
    pub write_errors: Option<u64>,
    pub firmware_version: Option<String>,
    pub serial_number: Option<String>,
    pub smart_supported: bool,
    /// `false` only when `smartctl` could not be started, so its data is missing.
    pub smartctl_available: bool,
    pub attributes: Vec<SmartAttribute>,
    pub usb_info: Option<UsbControllerInfo>,
    pub summary: String,
}

fn non_empty_trimmed(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

struct HealthClassificationInput {
    smart_supported: bool,
    passed: Option<bool>,
    temperature_c: Option<i32>,
    wear_percent: Option<u8>,
    read_errors: Option<u64>,
    write_errors: Option<u64>,
    critical_flag: bool,
    warning_flag: bool,
}

fn classify_health_status(input: HealthClassificationInput) -> HealthStatus {
    if input.passed == Some(false)
        || input.critical_flag
        || input.read_errors.is_some_and(|e| e > 0)
        || input.write_errors.is_some_and(|e| e > 0)
        || input.wear_percent.is_some_and(|w| w >= 95)
        || input.temperature_c.is_some_and(|t| t >= 70)
    {
        return HealthStatus::Critical;
    }

    if !input.smart_supported && input.passed.is_none() {
        return HealthStatus::Unknown;
    }

    if input.warning_flag
        || input.wear_percent.is_some_and(|w| w >= 80)
        || input.temperature_c.is_some_and(|t| t >= 55)
    {
        return HealthStatus::Warning;
    }

    HealthStatus::Healthy
}

fn format_health_summary(
    device_id: &str,
    status: HealthStatus,
    smart_supported: bool,
    temperature_c: Option<i32>,
    wear_percent: Option<u8>,
    source: &str,
) -> String {
    if !smart_supported && status == HealthStatus::Unknown {
        return format!(
            "S.M.A.R.T. telemetry is unsupported or unavailable on '{device_id}' (source: {source})"
        );
    }

    let status_label = match status {
        HealthStatus::Healthy => "Healthy",
        HealthStatus::Warning => "Warning",
        HealthStatus::Critical => "Critical",
        HealthStatus::Unknown => "Unknown",
    };

    let mut details = Vec::new();
    if let Some(temp) = temperature_c {
        details.push(format!("{temp}°C"));
    }
    if let Some(wear) = wear_percent {
        details.push(format!("{wear}% wear"));
    }

    if details.is_empty() {
        format!("Drive '{device_id}' health: {status_label} (source: {source})")
    } else {
        format!(
            "Drive '{device_id}' health: {status_label} ({}) (source: {source})",
            details.join(", ")
        )
    }
}

/// Parses `smartctl -a -j` JSON output into a `DeviceHealthReport`.
pub(crate) fn parse_smartctl_json(
    device_id: &str,
    json: &str,
) -> Result<DeviceHealthReport, String> {
    let trimmed = json.trim();
    if trimmed.is_empty() {
        return Err("smartctl returned empty JSON output".to_string());
    }

    let root: Value = serde_json::from_str(trimmed)
        .map_err(|err| format!("Failed to parse smartctl JSON: {err}"))?;

    let passed = root
        .get("smart_status")
        .and_then(|s| s.get("passed"))
        .and_then(Value::as_bool);

    let firmware_version = non_empty_trimmed(root.get("firmware_version").and_then(Value::as_str));
    let serial_number = non_empty_trimmed(root.get("serial_number").and_then(Value::as_str));

    let nvme_log = root.get("nvme_smart_health_information_log");

    let mut temperature_c = root
        .get("temperature")
        .and_then(|t| t.get("current"))
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
        .or_else(|| {
            nvme_log
                .and_then(|n| n.get("temperature"))
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok())
        });

    let mut power_on_hours = root
        .get("power_on_time")
        .and_then(|p| p.get("hours"))
        .and_then(Value::as_u64)
        .or_else(|| {
            nvme_log
                .and_then(|n| n.get("power_on_hours"))
                .and_then(Value::as_u64)
        });

    let mut wear_percent = nvme_log
        .and_then(|n| n.get("percentage_used"))
        .and_then(Value::as_u64)
        .map(|v| v.min(100) as u8);

    let mut read_errors = nvme_log
        .and_then(|n| n.get("media_errors"))
        .and_then(Value::as_u64);

    let mut write_errors: Option<u64> = None;
    if let Some(scsi_err) = root.get("scsi_error_counter_log") {
        if read_errors.is_none() {
            read_errors = scsi_err
                .get("read")
                .and_then(|r| r.get("total_uncorrected_errors"))
                .and_then(Value::as_u64);
        }
        write_errors = scsi_err
            .get("write")
            .and_then(|w| w.get("total_uncorrected_errors"))
            .and_then(Value::as_u64);
    }

    let mut attributes = Vec::new();
    let mut critical_flag = false;
    let mut warning_flag = false;

    if let Some(nvme) = nvme_log {
        if let Some(cw) = nvme.get("critical_warning").and_then(Value::as_u64) {
            let status = if cw > 0 {
                critical_flag = true;
                HealthStatus::Critical
            } else {
                HealthStatus::Healthy
            };
            attributes.push(SmartAttribute {
                name: "Critical Warning".to_string(),
                value: format!("0x{cw:02X}"),
                status,
            });
        }
        if let Some(spare) = nvme.get("available_spare").and_then(Value::as_u64) {
            let thresh = nvme
                .get("available_spare_threshold")
                .and_then(Value::as_u64)
                .unwrap_or(10);
            let status = if spare <= thresh {
                critical_flag = true;
                HealthStatus::Critical
            } else if spare <= thresh.saturating_add(10) {
                warning_flag = true;
                HealthStatus::Warning
            } else {
                HealthStatus::Healthy
            };
            attributes.push(SmartAttribute {
                name: "Available Spare".to_string(),
                value: format!("{spare}%"),
                status,
            });
        }
        if let Some(used) = wear_percent {
            let status = if used >= 95 {
                HealthStatus::Critical
            } else if used >= 80 {
                HealthStatus::Warning
            } else {
                HealthStatus::Healthy
            };
            attributes.push(SmartAttribute {
                name: "Percentage Used".to_string(),
                value: format!("{used}%"),
                status,
            });
        }
        if let Some(media_errs) = nvme.get("media_errors").and_then(Value::as_u64) {
            let status = if media_errs > 0 {
                HealthStatus::Critical
            } else {
                HealthStatus::Healthy
            };
            attributes.push(SmartAttribute {
                name: "Media and Data Integrity Errors".to_string(),
                value: media_errs.to_string(),
                status,
            });
        }
        if let Some(unsafe_sd) = nvme.get("unsafe_shutdowns").and_then(Value::as_u64) {
            attributes.push(SmartAttribute {
                name: "Unsafe Shutdowns".to_string(),
                value: unsafe_sd.to_string(),
                status: HealthStatus::Healthy,
            });
        }
        if let Some(dur) = nvme.get("data_units_read").and_then(Value::as_u64) {
            attributes.push(SmartAttribute {
                name: "Data Units Read".to_string(),
                value: dur.to_string(),
                status: HealthStatus::Healthy,
            });
        }
        if let Some(duw) = nvme.get("data_units_written").and_then(Value::as_u64) {
            attributes.push(SmartAttribute {
                name: "Data Units Written".to_string(),
                value: duw.to_string(),
                status: HealthStatus::Healthy,
            });
        }
    }

    if let Some(table) = root
        .get("ata_smart_attributes")
        .and_then(|a| a.get("table"))
        .and_then(Value::as_array)
    {
        let mut ata_sector_errors: u64 = 0;
        let mut saw_sector_attr = false;

        for entry in table {
            let id = entry.get("id").and_then(Value::as_u64).unwrap_or(0);
            let Some(name) = non_empty_trimmed(entry.get("name").and_then(Value::as_str)) else {
                continue;
            };
            let norm_val = entry.get("value").and_then(Value::as_u64);
            let thresh = entry.get("thresh").and_then(Value::as_u64).unwrap_or(0);
            let raw_val = entry
                .get("raw")
                .and_then(|r| r.get("value"))
                .and_then(Value::as_u64);
            let raw_str = non_empty_trimmed(
                entry
                    .get("raw")
                    .and_then(|r| r.get("string"))
                    .and_then(Value::as_str),
            )
            .or_else(|| raw_val.map(|v| v.to_string()))
            .or_else(|| norm_val.map(|v| v.to_string()))
            .unwrap_or_else(|| "-".to_string());

            let when_failed = non_empty_trimmed(entry.get("when_failed").and_then(Value::as_str));

            if (id == 190 || id == 194)
                && temperature_c.is_none()
                && let Some(raw_temp) = raw_val
            {
                let low_byte = (raw_temp & 0xFF) as i32;
                if (0..=150).contains(&low_byte) {
                    temperature_c = Some(low_byte);
                }
            }
            if id == 9 && power_on_hours.is_none() {
                power_on_hours = raw_val;
            }
            if wear_percent.is_none()
                && matches!(id, 177 | 231 | 233)
                && let Some(life_left) = norm_val
                && life_left <= 100
            {
                wear_percent = Some((100 - life_left) as u8);
            }

            if matches!(id, 5 | 197 | 198) {
                saw_sector_attr = true;
                ata_sector_errors = ata_sector_errors.saturating_add(raw_val.unwrap_or(0));
            }

            let attr_status = if let Some(failed) = when_failed.as_deref() {
                if failed.eq_ignore_ascii_case("now") || failed.eq_ignore_ascii_case("failing_now")
                {
                    critical_flag = true;
                    HealthStatus::Critical
                } else {
                    warning_flag = true;
                    HealthStatus::Warning
                }
            } else if (thresh > 0 && norm_val.is_some_and(|v| v <= thresh))
                || (matches!(id, 5 | 187 | 197 | 198) && raw_val.is_some_and(|v| v > 0))
            {
                critical_flag = true;
                HealthStatus::Critical
            } else {
                HealthStatus::Healthy
            };

            attributes.push(SmartAttribute {
                name,
                value: raw_str,
                status: attr_status,
            });
        }

        if read_errors.is_none() && saw_sector_attr {
            read_errors = Some(ata_sector_errors);
        }
    }

    let smart_supported = passed.is_some() || nvme_log.is_some() || !attributes.is_empty();
    let overall_status = classify_health_status(HealthClassificationInput {
        smart_supported,
        passed,
        temperature_c,
        wear_percent,
        read_errors,
        write_errors,
        critical_flag,
        warning_flag,
    });

    let summary = format_health_summary(
        device_id,
        overall_status,
        smart_supported,
        temperature_c,
        wear_percent,
        "smartctl",
    );

    Ok(DeviceHealthReport {
        device_id: device_id.to_string(),
        overall_status,
        source: "smartctl".to_string(),
        temperature_c,
        wear_percent,
        power_on_hours,
        read_errors,
        write_errors,
        firmware_version,
        serial_number,
        smart_supported,
        smartctl_available: true,
        attributes,
        usb_info: None,
        summary,
    })
}

/// Extracts uppercase 4-character hex `(VID, PID)` from a Windows PnP device ID such as
/// `USB\VID_0781&PID_5581\4C53000123456`.
#[cfg_attr(not(any(test, target_os = "windows")), allow(dead_code))]
pub(crate) fn extract_vid_pid(pnp_id: &str) -> (Option<String>, Option<String>) {
    let vid = extract_hex_tag(pnp_id, "VID_");
    let pid = extract_hex_tag(pnp_id, "PID_");
    (vid, pid)
}

#[cfg_attr(not(any(test, target_os = "windows")), allow(dead_code))]
fn extract_hex_tag(input: &str, tag: &str) -> Option<String> {
    let upper = input.to_ascii_uppercase();
    let idx = upper.find(tag)?;
    let rest = &upper[idx + tag.len()..];
    let code: String = rest
        .chars()
        .take_while(char::is_ascii_hexdigit)
        .take(4)
        .collect();
    if code.len() == 4 { Some(code) } else { None }
}

#[cfg_attr(not(any(test, target_os = "windows")), allow(dead_code))]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawWindowsHealth {
    #[serde(default, alias = "healthStatus")]
    health_status: Option<String>,
    #[serde(default, alias = "firmwareVersion")]
    firmware_version: Option<String>,
    #[serde(default, alias = "serialNumber")]
    serial_number: Option<String>,
    #[serde(default, alias = "busType")]
    bus_type: Option<String>,
    #[serde(
        default,
        alias = "temperature",
        alias = "temperatureC",
        alias = "TemperatureCelsius"
    )]
    temperature: Option<i32>,
    #[serde(default, alias = "wear", alias = "wearPercent", alias = "WearPercent")]
    wear: Option<u64>,
    #[serde(default, alias = "powerOnHours")]
    power_on_hours: Option<u64>,
    #[serde(default, alias = "readErrorsTotal")]
    read_errors_total: Option<u64>,
    #[serde(default, alias = "readErrorsUncorrected")]
    read_errors_uncorrected: Option<u64>,
    #[serde(default, alias = "writeErrorsTotal")]
    write_errors_total: Option<u64>,
    #[serde(default, alias = "writeErrorsUncorrected")]
    write_errors_uncorrected: Option<u64>,
    #[serde(default, alias = "PnPDeviceID", alias = "pnpDeviceId")]
    pnp_device_id: Option<String>,
    #[serde(default, alias = "manufacturer")]
    manufacturer: Option<String>,
    #[serde(default, alias = "usbSpeed")]
    usb_speed: Option<String>,
}

/// Parses PowerShell `Get-Disk` + `Get-StorageReliabilityCounter` + PnP USB JSON into `DeviceHealthReport`.
#[cfg_attr(not(any(test, target_os = "windows")), allow(dead_code))]
pub(crate) fn parse_windows_health_json(
    device_id: &str,
    json: &str,
) -> Result<DeviceHealthReport, String> {
    let trimmed = json.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Err("Windows health inspection returned empty JSON".to_string());
    }

    let raw: RawWindowsHealth = serde_json::from_str(trimmed)
        .map_err(|err| format!("Failed to parse Windows health JSON: {err}"))?;

    let temperature_c = raw.temperature;
    let wear_percent = raw.wear.map(|w| w.min(100) as u8);
    let power_on_hours = raw.power_on_hours;
    let read_errors = raw.read_errors_uncorrected.or(raw.read_errors_total);
    let write_errors = raw.write_errors_uncorrected.or(raw.write_errors_total);
    let firmware_version = non_empty_trimmed(raw.firmware_version.as_deref());
    let serial_number = non_empty_trimmed(raw.serial_number.as_deref());
    let manufacturer = non_empty_trimmed(raw.manufacturer.as_deref());
    let usb_speed = non_empty_trimmed(raw.usb_speed.as_deref());
    let pnp_id = non_empty_trimmed(raw.pnp_device_id.as_deref());

    let (vendor_id, product_id) = pnp_id
        .as_deref()
        .map(extract_vid_pid)
        .unwrap_or((None, None));

    let is_usb = raw
        .bus_type
        .as_deref()
        .is_some_and(|b| b.eq_ignore_ascii_case("usb"));

    let usb_info = if vendor_id.is_some()
        || product_id.is_some()
        || usb_speed.is_some()
        || manufacturer.is_some()
        || is_usb
    {
        Some(UsbControllerInfo {
            vendor_id,
            product_id,
            usb_speed,
            manufacturer,
            serial_number: serial_number.clone(),
        })
    } else {
        None
    };

    let smart_supported = temperature_c.is_some()
        || wear_percent.is_some()
        || power_on_hours.is_some()
        || read_errors.is_some()
        || write_errors.is_some();

    let mut critical_flag = false;
    let mut warning_flag = false;
    if let Some(win_status) = non_empty_trimmed(raw.health_status.as_deref()) {
        if win_status.eq_ignore_ascii_case("unhealthy")
            || win_status.eq_ignore_ascii_case("critical")
        {
            critical_flag = true;
        } else if win_status.eq_ignore_ascii_case("warning") {
            warning_flag = true;
        }
    }

    let mut attributes = Vec::new();
    if let Some(win_status) = non_empty_trimmed(raw.health_status.as_deref()) {
        let attr_status = if win_status.eq_ignore_ascii_case("unhealthy")
            || win_status.eq_ignore_ascii_case("critical")
        {
            HealthStatus::Critical
        } else if win_status.eq_ignore_ascii_case("warning") {
            HealthStatus::Warning
        } else if win_status.eq_ignore_ascii_case("healthy") && smart_supported {
            HealthStatus::Healthy
        } else {
            HealthStatus::Unknown
        };
        attributes.push(SmartAttribute {
            name: "Windows Health Status".to_string(),
            value: win_status,
            status: attr_status,
        });
    }
    if let Some(temp) = temperature_c {
        let status = if temp >= 70 {
            HealthStatus::Critical
        } else if temp >= 55 {
            HealthStatus::Warning
        } else {
            HealthStatus::Healthy
        };
        attributes.push(SmartAttribute {
            name: "Temperature".to_string(),
            value: format!("{temp} °C"),
            status,
        });
    }
    if let Some(wear) = wear_percent {
        let status = if wear >= 95 {
            HealthStatus::Critical
        } else if wear >= 80 {
            HealthStatus::Warning
        } else {
            HealthStatus::Healthy
        };
        attributes.push(SmartAttribute {
            name: "Wear Level".to_string(),
            value: format!("{wear}%"),
            status,
        });
    }
    if let Some(poh) = power_on_hours {
        attributes.push(SmartAttribute {
            name: "Power-On Hours".to_string(),
            value: poh.to_string(),
            status: HealthStatus::Healthy,
        });
    }
    if let Some(r_err) = read_errors {
        let status = if r_err > 0 {
            HealthStatus::Critical
        } else {
            HealthStatus::Healthy
        };
        attributes.push(SmartAttribute {
            name: "Read Errors".to_string(),
            value: r_err.to_string(),
            status,
        });
    }
    if let Some(w_err) = write_errors {
        let status = if w_err > 0 {
            HealthStatus::Critical
        } else {
            HealthStatus::Healthy
        };
        attributes.push(SmartAttribute {
            name: "Write Errors".to_string(),
            value: w_err.to_string(),
            status,
        });
    }

    let overall_status = classify_health_status(HealthClassificationInput {
        smart_supported,
        passed: if smart_supported && !critical_flag && !warning_flag {
            Some(true)
        } else {
            None
        },
        temperature_c,
        wear_percent,
        read_errors,
        write_errors,
        critical_flag,
        warning_flag,
    });

    let summary = format_health_summary(
        device_id,
        overall_status,
        smart_supported,
        temperature_c,
        wear_percent,
        "windows-storage",
    );

    Ok(DeviceHealthReport {
        device_id: device_id.to_string(),
        overall_status,
        source: "windows-storage".to_string(),
        temperature_c,
        wear_percent,
        power_on_hours,
        read_errors,
        write_errors,
        firmware_version,
        serial_number,
        smart_supported,
        smartctl_available: false,
        attributes,
        usb_info,
        summary,
    })
}

fn validate_device_id_for_os(device: &StorageDevice) -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        let disk_num = parse_windows_disk_number(&device.id)?;
        Ok(format!(r"\\.\PhysicalDrive{disk_num}"))
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let validated = validate_posix_device_path(&device.id)?;
        Ok(validated.to_string())
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        Ok(device.id.trim().to_string())
    }
}

/// Outcome of asking `smartctl` about a device.
struct SmartctlProbe {
    /// Whether `smartctl` could be started at all.
    available: bool,
    /// Its report, when the output held usable S.M.A.R.T. data.
    report: Option<DeviceHealthReport>,
}

fn try_smartctl(program: &str, device_id: &str) -> SmartctlProbe {
    let mut cmd = Command::new(program);
    cmd.args(["-a", "-j", device_id])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let Ok(child) = cmd.spawn() else {
        return SmartctlProbe {
            available: false,
            report: None,
        };
    };
    let report = child
        .wait_with_output()
        .ok()
        .and_then(|output| usable_smartctl_report(device_id, &output.stdout));
    SmartctlProbe {
        available: true,
        report,
    }
}

fn usable_smartctl_report(device_id: &str, stdout: &[u8]) -> Option<DeviceHealthReport> {
    let report = parse_smartctl_json(device_id, &String::from_utf8_lossy(stdout)).ok()?;
    report.smart_supported.then_some(report)
}

/// Prefers the `smartctl` report, filling its gaps from the OS-native one.
fn merge_reports(probe: SmartctlProbe, native: DeviceHealthReport) -> DeviceHealthReport {
    let mut report = match probe.report {
        Some(mut report) => {
            report.usb_info = report.usb_info.or(native.usb_info);
            report.serial_number = report.serial_number.or(native.serial_number);
            report.firmware_version = report.firmware_version.or(native.firmware_version);
            report
        }
        None => native,
    };
    report.smartctl_available = probe.available;
    report
}

#[cfg(target_os = "windows")]
fn inspect_windows_native(device: &StorageDevice) -> Result<DeviceHealthReport, String> {
    use std::os::windows::process::CommandExt;

    let disk_num = parse_windows_disk_number(&device.id)?;
    let script = format!(
        r#"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$disk = Get-Disk -Number {disk_num} -ErrorAction SilentlyContinue
if (-not $disk) {{ exit 0 }}
$phys = Get-PhysicalDisk -ErrorAction SilentlyContinue | Where-Object {{ $_.DeviceId -eq "{disk_num}" }} | Select-Object -First 1
$rel = if ($phys) {{ Get-StorageReliabilityCounter -PhysicalDisk $phys -ErrorAction SilentlyContinue }} else {{ $null }}
$wmi = Get-CimInstance Win32_DiskDrive -Filter "Index={disk_num}" -ErrorAction SilentlyContinue | Select-Object -First 1
$pnpId = if ($wmi) {{ [string]$wmi.PNPDeviceID }} else {{ $null }}
if ($pnpId -and $pnpId -notmatch 'VID_[0-9A-Fa-f]{{4}}') {{
  $parent = (Get-PnpDeviceProperty -InstanceId $pnpId -KeyName 'DEVPKEY_Device_Parent' -ErrorAction SilentlyContinue).Data
  if ($parent -and $parent -match 'VID_[0-9A-Fa-f]{{4}}') {{
    $pnpId = [string]$parent
  }}
}}
[PSCustomObject]@{{
  HealthStatus = if ($phys) {{ [string]$phys.HealthStatus }} else {{ [string]$disk.HealthStatus }}
  FirmwareVersion = if ($phys -and $phys.FirmwareVersion) {{ [string]$phys.FirmwareVersion }} elseif ($wmi) {{ [string]$wmi.FirmwareRevision }} else {{ $null }}
  SerialNumber = if ($phys -and $phys.SerialNumber) {{ [string]$phys.SerialNumber }} elseif ($wmi) {{ [string]$wmi.SerialNumber }} else {{ [string]$disk.SerialNumber }}
  BusType = [string]$disk.BusType
  Temperature = if ($rel -and $null -ne $rel.Temperature) {{ [int]$rel.Temperature }} else {{ $null }}
  Wear = if ($rel -and $null -ne $rel.Wear) {{ [int]$rel.Wear }} else {{ $null }}
  PowerOnHours = if ($rel -and $null -ne $rel.PowerOnHours) {{ [int64]$rel.PowerOnHours }} else {{ $null }}
  ReadErrorsTotal = if ($rel -and $null -ne $rel.ReadErrorsTotal) {{ [int64]$rel.ReadErrorsTotal }} else {{ $null }}
  ReadErrorsUncorrected = if ($rel -and $null -ne $rel.ReadErrorsUncorrected) {{ [int64]$rel.ReadErrorsUncorrected }} else {{ $null }}
  WriteErrorsTotal = if ($rel -and $null -ne $rel.WriteErrorsTotal) {{ [int64]$rel.WriteErrorsTotal }} else {{ $null }}
  WriteErrorsUncorrected = if ($rel -and $null -ne $rel.WriteErrorsUncorrected) {{ [int64]$rel.WriteErrorsUncorrected }} else {{ $null }}
  PnPDeviceID = $pnpId
  Manufacturer = if ($wmi -and $wmi.Manufacturer -and $wmi.Manufacturer -ne '(Standard disk drives)') {{ [string]$wmi.Manufacturer }} else {{ $null }}
  UsbSpeed = $null
}} | ConvertTo-Json -Depth 3
"#
    );

    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| format!("Failed to invoke PowerShell for health inspection: {err}"))?;

    if !output.status.success() {
        return Ok(unknown_health_report(device, "windows-storage"));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    match parse_windows_health_json(&device.id, &stdout) {
        Ok(report) => Ok(report),
        Err(_) => Ok(unknown_health_report(device, "windows-storage")),
    }
}

#[cfg(target_os = "linux")]
fn inspect_linux_native(device: &StorageDevice) -> Result<DeviceHealthReport, String> {
    use std::path::PathBuf;

    let validated = validate_posix_device_path(&device.id)?;
    let dev_name = validated.rsplit('/').next().unwrap_or("");
    let sys_block = PathBuf::from("/sys/block").join(dev_name);

    let read_sysfs = |p: PathBuf| -> Option<String> {
        std::fs::read_to_string(p)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };

    let firmware_version = read_sysfs(sys_block.join("device/rev"));
    let mut serial_number = read_sysfs(sys_block.join("device/serial"));
    let vendor = read_sysfs(sys_block.join("device/vendor"));

    let mut usb_info = None;
    if let Ok(canonical_dev) = std::fs::canonicalize(sys_block.join("device")) {
        let mut cursor = canonical_dev.as_path();
        for _ in 0..8 {
            let vid = read_sysfs(cursor.join("idVendor")).map(|s| s.to_ascii_uppercase());
            let pid = read_sysfs(cursor.join("idProduct")).map(|s| s.to_ascii_uppercase());
            if vid.is_some() || pid.is_some() {
                let speed = read_sysfs(cursor.join("speed")).map(|s| format!("{s} Mbps"));
                let manufacturer = read_sysfs(cursor.join("manufacturer")).or(vendor.clone());
                let usb_serial = read_sysfs(cursor.join("serial")).or(serial_number.clone());
                if serial_number.is_none() {
                    serial_number = usb_serial.clone();
                }
                usb_info = Some(UsbControllerInfo {
                    vendor_id: vid,
                    product_id: pid,
                    usb_speed: speed,
                    manufacturer,
                    serial_number: usb_serial,
                });
                break;
            }
            let Some(parent) = cursor.parent() else {
                break;
            };
            cursor = parent;
        }
    }

    if usb_info.is_none() && device.bus_type.eq_ignore_ascii_case("usb") {
        usb_info = Some(UsbControllerInfo {
            vendor_id: None,
            product_id: None,
            usb_speed: None,
            manufacturer: vendor,
            serial_number: serial_number.clone(),
        });
    }

    Ok(DeviceHealthReport {
        device_id: device.id.clone(),
        overall_status: HealthStatus::Unknown,
        source: "linux-sysfs".to_string(),
        temperature_c: None,
        wear_percent: None,
        power_on_hours: None,
        read_errors: None,
        write_errors: None,
        firmware_version,
        serial_number,
        smart_supported: false,
        smartctl_available: false,
        attributes: Vec::new(),
        usb_info,
        summary: format_health_summary(
            &device.id,
            HealthStatus::Unknown,
            false,
            None,
            None,
            "linux-sysfs",
        ),
    })
}

#[cfg(target_os = "macos")]
fn inspect_macos_native(device: &StorageDevice) -> Result<DeviceHealthReport, String> {
    let validated = validate_posix_device_path(&device.id)?;
    let Ok(output) = Command::new("diskutil").args(["info", validated]).output() else {
        return Ok(unknown_health_report(device, "macos-diskutil"));
    };
    if !output.status.success() {
        return Ok(unknown_health_report(device, "macos-diskutil"));
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut smart_line: Option<String> = None;
    let mut protocol: Option<String> = None;
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("SMART Status") {
                smart_line = Some(val.to_string());
            } else if key.eq_ignore_ascii_case("Protocol") {
                protocol = Some(val.to_string());
            }
        }
    }

    let (overall_status, smart_supported) = match smart_line.as_deref() {
        Some(s) if s.eq_ignore_ascii_case("Verified") => (HealthStatus::Healthy, true),
        Some(s) if s.eq_ignore_ascii_case("Failing") => (HealthStatus::Critical, true),
        _ => (HealthStatus::Unknown, false),
    };

    let usb_info = if protocol
        .as_deref()
        .is_some_and(|p| p.eq_ignore_ascii_case("USB"))
        || device.bus_type.eq_ignore_ascii_case("USB")
    {
        Some(UsbControllerInfo {
            vendor_id: None,
            product_id: None,
            usb_speed: None,
            manufacturer: None,
            serial_number: None,
        })
    } else {
        None
    };

    let mut attributes = Vec::new();
    if let Some(s) = smart_line {
        attributes.push(SmartAttribute {
            name: "SMART Status".to_string(),
            value: s,
            status: overall_status,
        });
    }

    Ok(DeviceHealthReport {
        device_id: device.id.clone(),
        overall_status,
        source: "macos-diskutil".to_string(),
        temperature_c: None,
        wear_percent: None,
        power_on_hours: None,
        read_errors: None,
        write_errors: None,
        firmware_version: None,
        serial_number: None,
        smart_supported,
        smartctl_available: false,
        attributes,
        usb_info,
        summary: format_health_summary(
            &device.id,
            overall_status,
            smart_supported,
            None,
            None,
            "macos-diskutil",
        ),
    })
}

#[allow(dead_code)]
fn unknown_health_report(device: &StorageDevice, source: &str) -> DeviceHealthReport {
    let usb_info = if device.bus_type.eq_ignore_ascii_case("usb") {
        Some(UsbControllerInfo {
            vendor_id: None,
            product_id: None,
            usb_speed: None,
            manufacturer: None,
            serial_number: None,
        })
    } else {
        None
    };

    DeviceHealthReport {
        device_id: device.id.clone(),
        overall_status: HealthStatus::Unknown,
        source: source.to_string(),
        temperature_c: None,
        wear_percent: None,
        power_on_hours: None,
        read_errors: None,
        write_errors: None,
        firmware_version: None,
        serial_number: None,
        smart_supported: false,
        smartctl_available: false,
        attributes: Vec::new(),
        usb_info,
        summary: format_health_summary(
            &device.id,
            HealthStatus::Unknown,
            false,
            None,
            None,
            source,
        ),
    }
}

/// Inspects S.M.A.R.T. health and USB controller metadata for `device`.
///
/// Queries `smartctl -a -j` first and falls back to OS-native storage telemetry without failing
/// on USB flash drives that do not expose S.M.A.R.T. counters.
pub fn inspect_device_health(device: &StorageDevice) -> Result<DeviceHealthReport, String> {
    let validated_id = validate_device_id_for_os(device)?;

    let probe = try_smartctl("smartctl", &validated_id);

    #[cfg(target_os = "windows")]
    let native_report = inspect_windows_native(device)?;
    #[cfg(target_os = "linux")]
    let native_report = inspect_linux_native(device)?;
    #[cfg(target_os = "macos")]
    let native_report = inspect_macos_native(device)?;
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    let native_report = unknown_health_report(device, "unsupported-os");

    Ok(merge_reports(probe, native_report))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_healthy_nvme_smartctl_json() {
        let json = r#"{
            "smartctl": { "exit_status": 0 },
            "firmware_version": "5B2QGXA7",
            "serial_number": "S5GXNX0R123456",
            "smart_status": { "passed": true },
            "temperature": { "current": 37 },
            "power_on_time": { "hours": 1420 },
            "nvme_smart_health_information_log": {
                "critical_warning": 0,
                "temperature": 37,
                "available_spare": 100,
                "available_spare_threshold": 10,
                "percentage_used": 4,
                "data_units_read": 12000,
                "data_units_written": 9500,
                "unsafe_shutdowns": 3,
                "media_errors": 0
            }
        }"#;

        let report = parse_smartctl_json(r"\\.\PhysicalDrive0", json).unwrap();
        assert_eq!(report.overall_status, HealthStatus::Healthy);
        assert!(report.smart_supported);
        assert_eq!(report.source, "smartctl");
        assert_eq!(report.temperature_c, Some(37));
        assert_eq!(report.wear_percent, Some(4));
        assert_eq!(report.power_on_hours, Some(1420));
        assert_eq!(report.read_errors, Some(0));
        assert_eq!(report.firmware_version.as_deref(), Some("5B2QGXA7"));
        assert_eq!(report.serial_number.as_deref(), Some("S5GXNX0R123456"));
        assert!(!report.attributes.is_empty());
    }

    #[test]
    fn classifies_warning_on_high_wear_or_elevated_temperature() {
        let high_wear_json = r#"{
            "smart_status": { "passed": true },
            "temperature": { "current": 42 },
            "power_on_time": { "hours": 8000 },
            "nvme_smart_health_information_log": {
                "percentage_used": 85,
                "media_errors": 0
            }
        }"#;
        let wear_report = parse_smartctl_json("/dev/nvme0n1", high_wear_json).unwrap();
        assert_eq!(wear_report.overall_status, HealthStatus::Warning);
        assert_eq!(wear_report.wear_percent, Some(85));

        let hot_json = r#"{
            "smart_status": { "passed": true },
            "temperature": { "current": 60 },
            "nvme_smart_health_information_log": {
                "percentage_used": 10,
                "media_errors": 0
            }
        }"#;
        let hot_report = parse_smartctl_json("/dev/nvme0n1", hot_json).unwrap();
        assert_eq!(hot_report.overall_status, HealthStatus::Warning);
        assert_eq!(hot_report.temperature_c, Some(60));
    }

    #[test]
    fn classifies_critical_on_failed_smart_errors_extreme_wear_or_temp() {
        let failed_json = r#"{
            "smart_status": { "passed": false },
            "temperature": { "current": 40 },
            "ata_smart_attributes": {
                "table": [
                    {
                        "id": 5,
                        "name": "Reallocated_Sector_Ct",
                        "value": 5,
                        "thresh": 10,
                        "when_failed": "now",
                        "raw": { "value": 42, "string": "42" }
                    }
                ]
            }
        }"#;
        let failed_report = parse_smartctl_json("/dev/sda", failed_json).unwrap();
        assert_eq!(failed_report.overall_status, HealthStatus::Critical);
        assert_eq!(failed_report.read_errors, Some(42));

        let media_err_json = r#"{
            "smart_status": { "passed": true },
            "temperature": { "current": 35 },
            "nvme_smart_health_information_log": {
                "percentage_used": 12,
                "media_errors": 2
            }
        }"#;
        assert_eq!(
            parse_smartctl_json("/dev/nvme0", media_err_json)
                .unwrap()
                .overall_status,
            HealthStatus::Critical
        );

        let extreme_wear_json = r#"{
            "smart_status": { "passed": true },
            "temperature": { "current": 35 },
            "nvme_smart_health_information_log": {
                "percentage_used": 95,
                "media_errors": 0
            }
        }"#;
        assert_eq!(
            parse_smartctl_json("/dev/nvme0", extreme_wear_json)
                .unwrap()
                .overall_status,
            HealthStatus::Critical
        );

        let overheat_json = r#"{
            "smart_status": { "passed": true },
            "temperature": { "current": 70 },
            "nvme_smart_health_information_log": {
                "percentage_used": 10,
                "media_errors": 0
            }
        }"#;
        assert_eq!(
            parse_smartctl_json("/dev/nvme0", overheat_json)
                .unwrap()
                .overall_status,
            HealthStatus::Critical
        );
    }

    #[test]
    fn extracts_usb_vid_pid_and_parses_windows_reliability_json() {
        let (vid, pid) = extract_vid_pid(r"USB\VID_0781&PID_5581\4C530001234567890");
        assert_eq!(vid.as_deref(), Some("0781"));
        assert_eq!(pid.as_deref(), Some("5581"));

        let (no_vid, no_pid) = extract_vid_pid(r"SCSI\DISK&VEN_SAMSUNG&PROD_MZAL");
        assert!(no_vid.is_none());
        assert!(no_pid.is_none());

        let win_json = r#"{
            "HealthStatus": "Healthy",
            "FirmwareVersion": "1.00",
            "SerialNumber": "4C53000123456",
            "BusType": "USB",
            "Temperature": 33,
            "Wear": 5,
            "PowerOnHours": 120,
            "ReadErrorsTotal": 0,
            "ReadErrorsUncorrected": 0,
            "WriteErrorsTotal": 0,
            "WriteErrorsUncorrected": 0,
            "PnPDeviceID": "USB\\VID_0781&PID_5581\\4C53000123456",
            "Manufacturer": "SanDisk",
            "UsbSpeed": "SuperSpeed (5 Gbps)"
        }"#;

        let report = parse_windows_health_json(r"\\.\PhysicalDrive2", win_json).unwrap();
        assert_eq!(report.overall_status, HealthStatus::Healthy);
        assert!(report.smart_supported);
        assert_eq!(report.temperature_c, Some(33));
        assert_eq!(report.wear_percent, Some(5));
        assert_eq!(report.power_on_hours, Some(120));
        let usb = report.usb_info.unwrap();
        assert_eq!(usb.vendor_id.as_deref(), Some("0781"));
        assert_eq!(usb.product_id.as_deref(), Some("5581"));
        assert_eq!(usb.manufacturer.as_deref(), Some("SanDisk"));
        assert_eq!(usb.usb_speed.as_deref(), Some("SuperSpeed (5 Gbps)"));
    }

    #[test]
    fn unsupported_usb_flash_reports_unknown_without_panicking() {
        let cheap_usb_json = r#"{
            "HealthStatus": "Healthy",
            "BusType": "USB",
            "PnPDeviceID": "USB\\VID_0781&PID_5581\\0001",
            "Temperature": null,
            "Wear": null,
            "PowerOnHours": null
        }"#;

        let report = parse_windows_health_json(r"\\.\PhysicalDrive3", cheap_usb_json).unwrap();
        assert!(!report.smart_supported);
        assert_eq!(report.overall_status, HealthStatus::Unknown);
        let usb = report.usb_info.unwrap();
        assert_eq!(usb.vendor_id.as_deref(), Some("0781"));
        assert_eq!(usb.product_id.as_deref(), Some("5581"));
    }

    #[test]
    fn health_types_serialize_with_camel_case_keys() {
        let report = DeviceHealthReport {
            device_id: r"\\.\PhysicalDrive1".into(),
            overall_status: HealthStatus::Healthy,
            source: "smartctl".into(),
            temperature_c: Some(36),
            wear_percent: Some(2),
            power_on_hours: Some(500),
            read_errors: Some(0),
            write_errors: Some(0),
            firmware_version: Some("1.0".into()),
            serial_number: Some("ABC123".into()),
            smart_supported: true,
            smartctl_available: true,
            attributes: vec![SmartAttribute {
                name: "Temperature".into(),
                value: "36 C".into(),
                status: HealthStatus::Healthy,
            }],
            usb_info: Some(UsbControllerInfo {
                vendor_id: Some("0781".into()),
                product_id: Some("5581".into()),
                usb_speed: Some("USB 3.0".into()),
                manufacturer: Some("SanDisk".into()),
                serial_number: Some("ABC123".into()),
            }),
            summary: "Healthy".into(),
        };

        let val = serde_json::to_value(&report).unwrap();
        let obj = val.as_object().unwrap();
        assert!(obj.contains_key("deviceId"));
        assert_eq!(obj["overallStatus"], "healthy");
        assert!(obj.contains_key("temperatureC"));
        assert!(obj.contains_key("wearPercent"));
        assert!(obj.contains_key("powerOnHours"));
        assert!(obj.contains_key("readErrors"));
        assert!(obj.contains_key("writeErrors"));
        assert!(obj.contains_key("firmwareVersion"));
        assert!(obj.contains_key("serialNumber"));
        assert!(obj.contains_key("smartSupported"));
        assert_eq!(obj["smartctlAvailable"], true);
        assert!(obj.contains_key("usbInfo"));

        let usb_obj = obj["usbInfo"].as_object().unwrap();
        assert!(usb_obj.contains_key("vendorId"));
        assert!(usb_obj.contains_key("productId"));
        assert!(usb_obj.contains_key("usbSpeed"));
        assert!(usb_obj.contains_key("serialNumber"));
    }

    #[test]
    fn smartctl_that_cannot_start_is_unavailable() {
        let probe = try_smartctl("sdt-no-such-smartctl-binary", "/dev/sda");
        assert!(!probe.available);
        assert!(probe.report.is_none());
    }

    #[test]
    fn unusable_smartctl_output_yields_no_report() {
        for stdout in [&b""[..], b"not json", b"{}"] {
            assert!(usable_smartctl_report("/dev/sda", stdout).is_none());
        }
        let usable = br#"{"smart_status":{"passed":true}}"#;
        assert!(usable_smartctl_report("/dev/sda", usable).is_some());
    }

    #[test]
    fn merged_report_carries_smartctl_availability_on_every_path() {
        let native = || parse_windows_health_json("disk", r#"{"SerialNumber":"N1"}"#).unwrap();
        for available in [false, true] {
            let merged = merge_reports(
                SmartctlProbe {
                    available,
                    report: None,
                },
                native(),
            );
            assert_eq!(merged.smartctl_available, available);
            assert_eq!(merged.source, "windows-storage");
        }

        let merged = merge_reports(
            SmartctlProbe {
                available: true,
                report: usable_smartctl_report("disk", br#"{"smart_status":{"passed":true}}"#),
            },
            native(),
        );
        assert!(merged.smartctl_available);
        assert_eq!(merged.source, "smartctl");
        assert_eq!(merged.serial_number.as_deref(), Some("N1"));
    }
}
