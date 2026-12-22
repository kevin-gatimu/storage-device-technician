//! Small OS services: privilege check, sleep prevention, and safe removal.

use super::StorageDevice;

/// True when the app can open disks directly (administrator or root).
pub fn is_elevated() -> bool {
    #[cfg(target_os = "windows")]
    {
        #[link(name = "shell32")]
        unsafe extern "system" {
            fn IsUserAnAdmin() -> i32;
        }
        // SAFETY: takes no arguments and only reads the process token.
        unsafe { IsUserAnAdmin() != 0 }
    }
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn geteuid() -> u32;
        }
        // SAFETY: takes no arguments and cannot fail.
        unsafe { geteuid() == 0 }
    }
}

/// Keeps the computer awake until dropped. Must stay on the thread that created it.
pub struct KeepAwake {
    #[cfg(target_os = "macos")]
    helper: Option<std::process::Child>,
    _thread_bound: std::marker::PhantomData<*const ()>,
}

#[cfg(target_os = "windows")]
fn set_execution_state(flags: u32) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(flags: u32) -> u32;
    }
    const ES_CONTINUOUS: u32 = 0x8000_0000;
    // SAFETY: only sets power flags for the current thread.
    unsafe {
        SetThreadExecutionState(ES_CONTINUOUS | flags);
    }
}

impl KeepAwake {
    pub fn new() -> Self {
        #[cfg(target_os = "windows")]
        {
            const ES_SYSTEM_REQUIRED: u32 = 1;
            set_execution_state(ES_SYSTEM_REQUIRED);
        }
        Self {
            #[cfg(target_os = "macos")]
            helper: std::process::Command::new("caffeinate")
                .args(["-i", "-w", &std::process::id().to_string()])
                .spawn()
                .ok(),
            _thread_bound: std::marker::PhantomData,
        }
    }
}

impl Default for KeepAwake {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        set_execution_state(0);
        #[cfg(target_os = "macos")]
        if let Some(mut helper) = self.helper.take() {
            let _ = helper.kill();
            let _ = helper.wait();
        }
    }
}

/// Refuses to eject anything that is not an external, non-system disk.
pub fn validate_eject(device: &StorageDevice) -> Result<(), String> {
    if device.is_system_disk {
        return Err("The system disk can't be ejected.".to_string());
    }
    if !device.removable && !device.bus_type.eq_ignore_ascii_case("usb") {
        return Err(format!("'{}' is not a removable disk.", device.name));
    }
    Ok(())
}

/// Flushes and releases `device` so it can be unplugged. Fails while something is using it.
pub fn eject_device(device: &StorageDevice) -> Result<(), String> {
    validate_eject(device)?;
    #[cfg(target_os = "windows")]
    {
        super::verify::device::eject_windows_volumes(device)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let id = super::partition::validate_posix_device_path(&device.id)?;
        let mut cmd = if cfg!(target_os = "macos") {
            let mut cmd = std::process::Command::new("diskutil");
            cmd.arg("eject");
            cmd
        } else {
            std::process::Command::new("eject")
        };
        let output = cmd
            .arg(id)
            .output()
            .map_err(|err| format!("Could not eject the disk: {err}"))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!(
                "Could not eject the disk: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_external_non_system_disks_can_be_ejected() {
        let mut device = StorageDevice {
            id: "disk".into(),
            name: "USB".into(),
            bus_type: "USB".into(),
            reported_bytes: 1,
            logical_sector_size: 512,
            removable: false,
            is_system_disk: false,
            mount_points: Vec::new(),
            stable_id: None,
        };
        assert!(validate_eject(&device).is_ok());
        device.is_system_disk = true;
        assert!(validate_eject(&device).is_err());
        device.is_system_disk = false;
        device.bus_type = "NVMe".into();
        assert!(validate_eject(&device).is_err());
    }
}
