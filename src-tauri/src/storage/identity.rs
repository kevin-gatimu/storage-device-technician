//! Disk identity revalidation.
//!
//! A [`StorageDevice`] received from the UI is only a *claim* about which disk the user picked.
//! OS device paths such as `PhysicalDrive1` or `/dev/sdb` are reassigned when disks are swapped,
//! so every command must rediscover the disk and use the freshly discovered record.

use crate::storage::{
    StorageDevice,
    discovery::discover_devices,
    jobs::{JobLease, JobManager},
};

const REFRESH_HINT: &str = "Refresh the device list and select the disk again.";

/// Returns the current record for `expected` from `current`, or an actionable error when the disk
/// is missing or a different disk now answers to the same device id.
pub fn match_device(
    expected: &StorageDevice,
    current: &[StorageDevice],
) -> Result<StorageDevice, String> {
    let Some(found) = current.iter().find(|device| device.id == expected.id) else {
        return Err(format!(
            "Device '{}' ({}) is no longer connected. {REFRESH_HINT}",
            expected.name, expected.id
        ));
    };

    let changed = |what: &str| {
        Err(format!(
            "Device '{}' ({}) no longer matches the selected disk: {what} changed. {REFRESH_HINT}",
            expected.name, expected.id
        ))
    };

    if found.stable_id != expected.stable_id {
        return changed("hardware identifier");
    }
    if found.reported_bytes != expected.reported_bytes {
        return changed("capacity");
    }
    if found.logical_sector_size != expected.logical_sector_size {
        return changed("sector size");
    }
    if expected.stable_id.is_none() {
        if found.name != expected.name {
            return changed("model name");
        }
        if found.bus_type != expected.bus_type {
            return changed("bus type");
        }
    }

    Ok(found.clone())
}

/// Rediscovers disks and revalidates `expected`. Blocking; call from a worker thread.
pub fn revalidate_device(expected: &StorageDevice) -> Result<StorageDevice, String> {
    match_device(expected, &discover_devices()?)
}

/// Revalidates a source and target disk against a single discovery pass. Blocking.
pub fn revalidate_pair(
    source: &StorageDevice,
    target: &StorageDevice,
) -> Result<(StorageDevice, StorageDevice), String> {
    let current = discover_devices()?;
    Ok((
        match_device(source, &current)?,
        match_device(target, &current)?,
    ))
}

/// Returns `true` if `device` has the drive root `<letter>:` among its mount points.
pub(crate) fn owns_drive_letter(device: &StorageDevice, letter: char) -> bool {
    device.mount_points.iter().any(|mount| {
        let mut chars = mount.trim().trim_end_matches(['\\', '/']).chars();
        matches!(
            (chars.next(), chars.next(), chars.next()),
            (Some(first), Some(':'), None) if first.eq_ignore_ascii_case(&letter)
        )
    })
}

/// Takes an exclusive lease on every disk backing drive `letter`, then rediscovers to confirm the
/// letter still belongs to the same disk(s). Refuses when no owning disk is found. Blocking.
pub fn lock_drive_owners<F>(
    jobs: &JobManager,
    letter: char,
    label: &str,
    mut discover: F,
) -> Result<Vec<JobLease>, String>
where
    F: FnMut() -> Result<Vec<StorageDevice>, String>,
{
    let owners: Vec<StorageDevice> = discover()?
        .into_iter()
        .filter(|device| owns_drive_letter(device, letter))
        .collect();
    if owners.is_empty() {
        return Err(format!(
            "Refusing {label}: no connected disk owns drive {letter}:. {REFRESH_HINT}"
        ));
    }

    let leases = owners
        .iter()
        .map(|device| jobs.start_job("partition", &device.id, &device.name, label, true))
        .collect::<Result<Vec<_>, _>>()?;

    let current = discover()?;
    for owner in &owners {
        if !owns_drive_letter(&match_device(owner, &current)?, letter) {
            return Err(format!(
                "Refusing {label}: drive {letter}: moved to another disk. {REFRESH_HINT}"
            ));
        }
    }

    Ok(leases)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usb(stable_id: Option<&str>) -> StorageDevice {
        StorageDevice {
            id: r"\\.\PhysicalDrive1".into(),
            name: "USB Flash".into(),
            bus_type: "USB".into(),
            reported_bytes: 64_000_000_000,
            logical_sector_size: 512,
            removable: true,
            is_system_disk: false,
            mount_points: vec!["E:\\".into()],
            stable_id: stable_id.map(str::to_string),
        }
    }

    #[test]
    fn returns_fresh_record_so_ui_mounts_and_system_flag_are_not_trusted() {
        let expected = usb(Some("serial:A"));
        let mut current = usb(Some("serial:A"));
        current.is_system_disk = true;
        current.mount_points = vec!["C:\\".into()];

        let fresh = match_device(&expected, std::slice::from_ref(&current)).unwrap();
        assert_eq!(fresh, current);
        assert!(crate::storage::assert_destructive_allowed(&fresh).is_err());
    }

    #[test]
    fn rejects_missing_disk() {
        let mut other = usb(Some("serial:A"));
        other.id = r"\\.\PhysicalDrive2".into();
        let err = match_device(&usb(Some("serial:A")), &[other]).unwrap_err();
        assert!(err.contains("no longer connected"));
        assert!(match_device(&usb(None), &[]).is_err());
    }

    #[test]
    fn detects_swapped_disk_under_same_device_id() {
        let expected = usb(Some("serial:A"));
        for current in [usb(Some("serial:B")), usb(None)] {
            let err = match_device(&expected, &[current]).unwrap_err();
            assert!(err.contains("hardware identifier"), "{err}");
        }
        assert!(match_device(&usb(None), std::slice::from_ref(&expected)).is_err());

        let mut bigger = expected.clone();
        bigger.reported_bytes += 512;
        assert!(match_device(&expected, &[bigger]).is_err());

        let mut sectors = expected.clone();
        sectors.logical_sector_size = 4096;
        assert!(match_device(&expected, &[sectors]).is_err());
    }

    #[test]
    fn compares_name_and_bus_only_without_stable_id() {
        let mut renamed = usb(Some("serial:A"));
        renamed.name = "Renamed".into();
        renamed.bus_type = "SCSI".into();
        assert!(match_device(&usb(Some("serial:A")), &[renamed.clone()]).is_ok());

        let mut name_only = usb(None);
        name_only.name = "Renamed".into();
        assert!(match_device(&usb(None), &[name_only]).is_err());

        let mut bus_only = usb(None);
        bus_only.bus_type = "SCSI".into();
        assert!(match_device(&usb(None), &[bus_only]).is_err());
        assert!(match_device(&usb(None), &[usb(None)]).is_ok());
    }

    #[test]
    fn drive_letter_ownership_requires_a_matching_drive_root() {
        let mut dev = usb(None);
        dev.mount_points = vec!["e:\\".into(), r"C:\mount\f".into()];
        assert!(owns_drive_letter(&dev, 'E'));
        assert!(!owns_drive_letter(&dev, 'F'));
        assert!(!owns_drive_letter(&dev, 'C'));
    }

    #[test]
    fn lock_drive_owners_takes_exclusive_lease_on_owner() {
        let jobs = JobManager::new();
        let leases = lock_drive_owners(&jobs, 'E', "BitLocker", || Ok(vec![usb(None)])).unwrap();
        assert_eq!(leases.len(), 1);
        assert_eq!(jobs.list_active_jobs()[0].device_id, usb(None).id);
        assert!(lock_drive_owners(&jobs, 'E', "BitLocker", || Ok(vec![usb(None)])).is_err());
        drop(leases);
        assert!(jobs.list_active_jobs().is_empty());
    }

    #[test]
    fn lock_drive_owners_refuses_unknown_or_moved_letter() {
        let jobs = JobManager::new();
        let err = lock_drive_owners(&jobs, 'Z', "BitLocker", || Ok(vec![usb(None)])).unwrap_err();
        assert!(err.contains("no connected disk owns drive Z:"));

        let mut calls = 0;
        let err = lock_drive_owners(&jobs, 'E', "BitLocker", || {
            calls += 1;
            let mut dev = usb(None);
            if calls > 1 {
                dev.mount_points.clear();
            }
            Ok(vec![dev])
        })
        .unwrap_err();
        assert!(err.contains("moved to another disk"));
        assert!(jobs.list_active_jobs().is_empty());
    }
}
