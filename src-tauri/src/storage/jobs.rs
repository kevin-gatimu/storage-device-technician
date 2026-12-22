use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use serde::Serialize;

/// Public summary of a currently running storage job.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobSummary {
    pub job_id: String,
    pub tool_id: String,
    pub device_id: String,
    pub device_name: String,
    pub label: String,
    pub exclusive: bool,
}

#[derive(Debug)]
struct ActiveJob {
    summary: JobSummary,
    cancel: Arc<AtomicBool>,
}

#[derive(Debug, Default)]
struct JobManagerInner {
    next_id: u64,
    active_jobs: Vec<ActiveJob>,
}

impl JobManagerInner {
    fn has_job(&self, job_id: &str) -> bool {
        self.active_jobs
            .iter()
            .any(|job| job.summary.job_id == job_id)
    }
}

/// Thread-safe registry tracking active storage jobs and enforcing per-device exclusive locks.
#[derive(Debug, Clone, Default)]
pub struct JobManager {
    inner: Arc<Mutex<JobManagerInner>>,
}

impl JobManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a job under a server-generated id that no active job uses.
    ///
    /// Exclusive jobs reject when another active exclusive job already targets the same `device_id`.
    pub fn start_job(
        &self,
        tool_id: &str,
        device_id: &str,
        device_name: &str,
        label: &str,
        exclusive: bool,
    ) -> Result<JobLease, String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let job_id = loop {
            inner.next_id += 1;
            let candidate = format!("job-{}-{}", tool_id, inner.next_id);
            if !inner.has_job(&candidate) {
                break candidate;
            }
        };
        self.register(
            &mut inner,
            job_id,
            tool_id,
            device_id,
            device_name,
            label,
            exclusive,
        )
    }

    /// Registers a job under a caller-chosen id so the caller can cancel exactly that job.
    /// Rejects empty ids and ids already used by an active job.
    pub fn start_job_with_id(
        &self,
        job_id: &str,
        tool_id: &str,
        device_id: &str,
        device_name: &str,
        label: &str,
        exclusive: bool,
    ) -> Result<JobLease, String> {
        if job_id.trim().is_empty() {
            return Err("Job id cannot be empty".to_string());
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.has_job(job_id) {
            return Err(format!("Job id '{job_id}' is already in use"));
        }
        self.register(
            &mut inner,
            job_id.to_string(),
            tool_id,
            device_id,
            device_name,
            label,
            exclusive,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn register(
        &self,
        inner: &mut JobManagerInner,
        job_id: String,
        tool_id: &str,
        device_id: &str,
        device_name: &str,
        label: &str,
        exclusive: bool,
    ) -> Result<JobLease, String> {
        if exclusive
            && let Some(existing) = inner
                .active_jobs
                .iter()
                .find(|job| job.summary.exclusive && job.summary.device_id == device_id)
        {
            return Err(format!(
                "Device '{}' ({}) is currently busy running '{}'. Cancel it or select another device.",
                existing.summary.device_name, existing.summary.device_id, existing.summary.label
            ));
        }

        let cancel = Arc::new(AtomicBool::new(false));

        inner.active_jobs.push(ActiveJob {
            summary: JobSummary {
                job_id: job_id.clone(),
                tool_id: tool_id.to_string(),
                device_id: device_id.to_string(),
                device_name: device_name.to_string(),
                label: label.to_string(),
                exclusive,
            },
            cancel: Arc::clone(&cancel),
        });

        Ok(JobLease {
            job_id,
            cancel,
            manager: Arc::clone(&self.inner),
        })
    }

    /// Returns snapshots of all currently active jobs.
    pub fn list_active_jobs(&self) -> Vec<JobSummary> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .active_jobs
            .iter()
            .map(|job| job.summary.clone())
            .collect()
    }

    /// Signals cancellation for a single active job by `job_id`.
    pub fn cancel_job(&self, job_id: &str) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = inner
            .active_jobs
            .iter()
            .find(|job| job.summary.job_id == job_id)
        {
            job.cancel.store(true, Ordering::SeqCst);
            return true;
        }
        false
    }
}

/// RAII lease representing a running job; removes the job from [`JobManager`] when dropped.
#[derive(Debug)]
pub struct JobLease {
    job_id: String,
    cancel: Arc<AtomicBool>,
    manager: Arc<Mutex<JobManagerInner>>,
}

impl JobLease {
    pub fn job_id(&self) -> &str {
        &self.job_id
    }

    /// Returns the shared cancellation token for this job.
    pub fn cancel_token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }
}

impl Drop for JobLease {
    fn drop(&mut self) {
        let mut inner = self.manager.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .active_jobs
            .retain(|job| job.summary.job_id != self.job_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_concurrent_exclusive_jobs_on_different_devices() {
        let manager = JobManager::new();
        let lease1 = manager
            .start_job(
                "verify",
                "\\\\.\\PhysicalDrive1",
                "USB Drive 1",
                "Verify Capacity",
                true,
            )
            .expect("first device should acquire exclusive lease");
        let lease2 = manager
            .start_job(
                "wipe",
                "\\\\.\\PhysicalDrive2",
                "USB Drive 2",
                "Secure Wipe",
                true,
            )
            .expect("second device should acquire exclusive lease concurrently");

        let active = manager.list_active_jobs();
        assert_eq!(active.len(), 2);
        assert_eq!(active[0].job_id, lease1.job_id());
        assert_eq!(active[1].job_id, lease2.job_id());
    }

    #[test]
    fn rejects_second_exclusive_job_on_same_device_until_lease_drops() {
        let manager = JobManager::new();
        let first_lease = manager
            .start_job(
                "verify",
                "\\\\.\\PhysicalDrive1",
                "SanDisk Ultra",
                "Full Write-Read Verify",
                true,
            )
            .expect("initial exclusive job should succeed");

        let conflict = manager
            .start_job(
                "format",
                "\\\\.\\PhysicalDrive1",
                "SanDisk Ultra",
                "Format Volume",
                true,
            )
            .expect_err("second exclusive job on same device should be rejected");
        assert!(conflict.contains("currently busy running"));
        assert!(conflict.contains("Full Write-Read Verify"));
        assert!(conflict.contains("\\\\.\\PhysicalDrive1"));

        drop(first_lease);
        assert!(manager.list_active_jobs().is_empty());

        let second_lease = manager
            .start_job(
                "format",
                "\\\\.\\PhysicalDrive1",
                "SanDisk Ultra",
                "Format Volume",
                true,
            )
            .expect("exclusive job should succeed after prior lease drops");
        assert_eq!(manager.list_active_jobs().len(), 1);
        drop(second_lease);
    }

    #[test]
    fn allows_read_only_job_concurrently_with_exclusive_job_on_same_device() {
        let manager = JobManager::new();
        let _exclusive_lease = manager
            .start_job(
                "verify",
                "\\\\.\\PhysicalDrive1",
                "Samsung T7",
                "Verify Capacity",
                true,
            )
            .expect("exclusive job should start");

        let _readonly_lease = manager
            .start_job(
                "recovery",
                "\\\\.\\PhysicalDrive1",
                "Samsung T7",
                "Scan Deleted Files",
                false,
            )
            .expect("read-only job should succeed concurrently on same device");

        assert_eq!(manager.list_active_jobs().len(), 2);
    }

    #[test]
    fn cancel_job_updates_only_the_exact_token() {
        let manager = JobManager::new();
        let verify_lease = manager
            .start_job(
                "verify",
                "\\\\.\\PhysicalDrive1",
                "Disk 1",
                "Verify Capacity",
                true,
            )
            .unwrap();
        let backup_lease_a = manager
            .start_job(
                "backup",
                "\\\\.\\PhysicalDrive2",
                "Disk 2",
                "Disk Backup",
                false,
            )
            .unwrap();
        let backup_lease_b = manager
            .start_job(
                "backup",
                "\\\\.\\PhysicalDrive3",
                "Disk 3",
                "Disk Backup",
                false,
            )
            .unwrap();

        let verify_token = verify_lease.cancel_token();
        let backup_token_a = backup_lease_a.cancel_token();
        let backup_token_b = backup_lease_b.cancel_token();

        assert!(!verify_token.load(Ordering::SeqCst));
        assert!(manager.cancel_job(verify_lease.job_id()));
        assert!(verify_token.load(Ordering::SeqCst));
        assert!(!backup_token_a.load(Ordering::SeqCst));
        assert!(!backup_token_b.load(Ordering::SeqCst));

        assert!(!manager.cancel_job("non-existent-job"));

        // Two jobs of the same tool: cancelling one leaves the other running.
        assert!(manager.cancel_job(backup_lease_a.job_id()));
        assert!(backup_token_a.load(Ordering::SeqCst));
        assert!(!backup_token_b.load(Ordering::SeqCst));
    }

    #[test]
    fn client_job_ids_cancel_precisely_and_reject_empty_or_duplicate() {
        let manager = JobManager::new();
        let start = |id: &str, device: &str| {
            manager.start_job_with_id(id, "backup", device, "Disk", "Disk Backup", false)
        };
        assert!(start("", "a").is_err());
        assert!(start("   ", "a").is_err());

        let first = start("job-backup-1", "a").unwrap();
        assert!(start("job-backup-1", "b").is_err());
        let second = start("uuid-2", "b").unwrap();

        // Server-generated ids skip ids already claimed by a client.
        let server = manager
            .start_job("backup", "c", "Disk", "Disk Backup", false)
            .unwrap();
        assert_ne!(server.job_id(), first.job_id());

        assert!(manager.cancel_job("uuid-2"));
        assert!(second.cancel_token().load(Ordering::SeqCst));
        assert!(!first.cancel_token().load(Ordering::SeqCst));
        assert!(!server.cancel_token().load(Ordering::SeqCst));

        drop(second);
        assert!(!manager.cancel_job("uuid-2"));
        assert!(start("uuid-2", "b").is_ok());
    }

    #[test]
    fn job_lease_releases_lock_when_worker_panics() {
        let manager = JobManager::new();
        let lease = manager
            .start_job("wipe", "\\\\.\\PhysicalDrive1", "Disk 1", "Zero Wipe", true)
            .unwrap();

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _held = lease;
            panic!("simulated worker panic");
        }));
        assert!(result.is_err());
        assert!(manager.list_active_jobs().is_empty());

        let reacquired =
            manager.start_job("wipe", "\\\\.\\PhysicalDrive1", "Disk 1", "Zero Wipe", true);
        assert!(reacquired.is_ok());
    }

    #[test]
    fn job_summary_serializes_in_camel_case() {
        let summary = JobSummary {
            job_id: "job-verify-1".to_string(),
            tool_id: "verify".to_string(),
            device_id: "\\\\.\\PhysicalDrive1".to_string(),
            device_name: "USB Flash".to_string(),
            label: "Full Write-Read Verify".to_string(),
            exclusive: true,
        };

        let json = serde_json::to_value(&summary).unwrap();
        assert_eq!(json["jobId"], "job-verify-1");
        assert_eq!(json["toolId"], "verify");
        assert_eq!(json["deviceId"], "\\\\.\\PhysicalDrive1");
        assert_eq!(json["deviceName"], "USB Flash");
        assert_eq!(json["label"], "Full Write-Read Verify");
        assert_eq!(json["exclusive"], true);
    }
}
