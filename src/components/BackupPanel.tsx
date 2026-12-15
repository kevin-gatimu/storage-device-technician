import { useEffect, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import type { StorageDevice } from "../App";
import {
  formatBytes,
  formatDuration,
  formatErrorMessage,
} from "../utils/format";

export type ImagePhase =
  | "reading"
  | "writing"
  | "verifying"
  | "complete"
  | "cancelled";

export type ImageMode = "backup" | "restore";

export interface ImageProgressEvent {
  phase: ImagePhase;
  percent: number;
  processedBytes: number;
  totalBytes: number;
  throughputMbPerSec: number;
}

export interface ImageReport {
  deviceId: string;
  mode: ImageMode;
  imagePath: string;
  bytesTransferred: number;
  sha256: string;
  checksumVerified: boolean;
  elapsedMs: number;
  cancelled: boolean;
  summary: string;
}

interface BackupPanelProps {
  selectedDevice: StorageDevice | null;
  isTargetArmed: boolean;
  onRunningChange?: (running: boolean) => void;
  onOperationComplete?: () => void;
}

const PHASE_LABELS: Record<ImagePhase, string> = {
  reading: "Reading",
  writing: "Writing",
  verifying: "Verifying",
  complete: "Complete",
  cancelled: "Cancelled",
};

const PHASE_BADGE_CLASSES: Record<ImagePhase, string> = {
  reading: "phase-badge-reading",
  writing: "phase-badge-writing",
  verifying: "phase-badge-verifying",
  complete: "phase-badge-complete",
  cancelled: "phase-badge-cancelled",
};

function clampPercent(value: number): number {
  if (!Number.isFinite(value)) {
    return 0;
  }
  return Math.min(100, Math.max(0, value));
}

function getBackupDisabledReason(
  selectedDevice: StorageDevice | null,
  outputPath: string,
): string | null {
  if (!selectedDevice) {
    return "Select a source device above to back up to a .img file.";
  }
  if (outputPath.trim().length === 0) {
    return "Enter an output .img file path to start the backup.";
  }
  return null;
}

function getRestoreDisabledReason(
  selectedDevice: StorageDevice | null,
  isTargetArmed: boolean,
  inputPath: string,
  confirmRestore: boolean,
): string | null {
  if (!selectedDevice) {
    return "Select a target device above to restore from a .img file.";
  }
  if (selectedDevice.isSystemDisk) {
    return "Blocked: image restore overwrites all sectors and cannot run on a system disk.";
  }
  if (!isTargetArmed) {
    return "Arm the target device above before starting a destructive image restore.";
  }
  if (inputPath.trim().length === 0) {
    return "Enter an input .img file path to restore.";
  }
  if (!confirmRestore) {
    return "Confirm that you understand restoring an image overwrites all data on the target device.";
  }
  return null;
}

export function BackupPanel({
  selectedDevice,
  isTargetArmed,
  onRunningChange,
  onOperationComplete,
}: BackupPanelProps) {
  const [mode, setMode] = useState<ImageMode>("backup");
  const [outputPath, setOutputPath] = useState<string>("");
  const [verifyChecksum, setVerifyChecksum] = useState<boolean>(true);
  const [inputPath, setInputPath] = useState<string>("");
  const [expectedSha256, setExpectedSha256] = useState<string>("");
  const [confirmRestore, setConfirmRestore] = useState<boolean>(false);

  const [isRunning, setIsRunning] = useState<boolean>(false);
  const [isCancelling, setIsCancelling] = useState<boolean>(false);
  const [progress, setProgress] = useState<ImageProgressEvent | null>(null);
  const [report, setReport] = useState<ImageReport | null>(null);
  const [error, setError] = useState<string | null>(null);

  const mountedRef = useRef<boolean>(true);
  const activeRunIdRef = useRef<number>(0);
  const isRunningRef = useRef<boolean>(false);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      onRunningChange?.(false);
    };
  }, [onRunningChange]);

  useEffect(() => {
    onRunningChange?.(isRunning);
  }, [isRunning, onRunningChange]);

  useEffect(() => {
    if (!isRunningRef.current) {
      setProgress(null);
      setReport(null);
      setError(null);
      setIsCancelling(false);
      setConfirmRestore(false);
    }
  }, [selectedDevice?.id]);

  useEffect(() => {
    if (!isTargetArmed) {
      setConfirmRestore(false);
    }
  }, [isTargetArmed]);

  const handleModeChange = (nextMode: ImageMode) => {
    if (isRunning || nextMode === mode) {
      return;
    }
    setMode(nextMode);
    setProgress(null);
    setReport(null);
    setError(null);
    setConfirmRestore(false);
  };

  const trimmedOutputPath = outputPath.trim();
  const trimmedInputPath = inputPath.trim();
  const trimmedExpectedSha256 = expectedSha256.trim();

  const canStartBackup =
    Boolean(selectedDevice) && trimmedOutputPath.length > 0 && !isRunning;

  const canStartRestore =
    Boolean(selectedDevice) &&
    selectedDevice?.isSystemDisk === false &&
    isTargetArmed === true &&
    trimmedInputPath.length > 0 &&
    confirmRestore === true &&
    !isRunning;

  const canStart = mode === "backup" ? canStartBackup : canStartRestore;

  const disabledReason = isRunning
    ? null
    : mode === "backup"
      ? getBackupDisabledReason(selectedDevice, outputPath)
      : getRestoreDisabledReason(
          selectedDevice,
          isTargetArmed,
          inputPath,
          confirmRestore,
        );

  const handleStartBackup = async () => {
    if (!selectedDevice || isRunning || trimmedOutputPath.length === 0) {
      return;
    }

    const runId = ++activeRunIdRef.current;
    isRunningRef.current = true;
    setIsRunning(true);
    setIsCancelling(false);
    setError(null);
    setReport(null);
    setProgress({
      phase: "reading",
      percent: 0,
      processedBytes: 0,
      totalBytes: selectedDevice.reportedBytes,
      throughputMbPerSec: 0,
    });

    const channel = new Channel<ImageProgressEvent>();
    channel.onmessage = (event) => {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setProgress(event);
    };

    try {
      const result = await invoke<ImageReport>("start_disk_backup", {
        device: selectedDevice,
        outputPath: trimmedOutputPath,
        verifyChecksum,
        onEvent: channel,
      });
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setReport(result);
    } catch (err) {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setError(
        formatErrorMessage(
          err,
          "Disk backup failed. Check destination path permissions and elevation status.",
        ),
      );
    } finally {
      if (activeRunIdRef.current === runId) {
        isRunningRef.current = false;
        if (mountedRef.current) {
          setIsRunning(false);
          setIsCancelling(false);
        }
      }
    }
  };

  const handleStartRestore = async () => {
    if (
      !selectedDevice ||
      selectedDevice.isSystemDisk ||
      !isTargetArmed ||
      !confirmRestore ||
      isRunning ||
      trimmedInputPath.length === 0
    ) {
      return;
    }

    const runId = ++activeRunIdRef.current;
    isRunningRef.current = true;
    setIsRunning(true);
    setIsCancelling(false);
    setError(null);
    setReport(null);
    setProgress({
      phase: "writing",
      percent: 0,
      processedBytes: 0,
      totalBytes: selectedDevice.reportedBytes,
      throughputMbPerSec: 0,
    });

    const channel = new Channel<ImageProgressEvent>();
    channel.onmessage = (event) => {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setProgress(event);
    };

    try {
      const result = await invoke<ImageReport>("start_disk_restore", {
        device: selectedDevice,
        inputPath: trimmedInputPath,
        expectedSha256: trimmedExpectedSha256 || null,
        onEvent: channel,
      });
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setReport(result);
      setConfirmRestore(false);
      if (!result.cancelled) {
        onOperationComplete?.();
      }
    } catch (err) {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setError(
        formatErrorMessage(
          err,
          "Image restore failed. Check source image path, target lock state, and elevation status.",
        ),
      );
    } finally {
      if (activeRunIdRef.current === runId) {
        isRunningRef.current = false;
        if (mountedRef.current) {
          setIsRunning(false);
          setIsCancelling(false);
        }
      }
    }
  };

  const handleCancel = async () => {
    if (!isRunning || isCancelling) {
      return;
    }
    setIsCancelling(true);
    try {
      await invoke<boolean>("cancel_image_operation");
    } catch (err) {
      if (mountedRef.current) {
        setIsCancelling(false);
        setError(
          formatErrorMessage(err, "Unable to cancel image operation."),
        );
      }
    }
  };

  const displayPhase: ImagePhase | null = report
    ? report.cancelled
      ? "cancelled"
      : "complete"
    : (progress?.phase ?? null);

  const displayPercent = report
    ? report.cancelled
      ? clampPercent(progress?.percent ?? 0)
      : 100
    : clampPercent(progress?.percent ?? 0);

  const showTelemetry = isRunning || progress !== null || report !== null;

  return (
    <section className="panel" aria-label="Backup & Restore Image">
      <div className="panel-header">
        <div className="panel-title-group">
          <h3>Disk Image Operations</h3>
          {displayPhase && (
            <span
              className={`badge ${PHASE_BADGE_CLASSES[displayPhase]}`}
              data-phase={displayPhase}
            >
              {PHASE_LABELS[displayPhase]}
            </span>
          )}
        </div>

        <div className="verify-actions">
          {isRunning && (
            <button
              type="button"
              className="btn-danger"
              onClick={() => void handleCancel()}
              disabled={isCancelling}
            >
              {isCancelling ? "Cancelling..." : "Cancel"}
            </button>
          )}
          <button
            type="button"
            className={mode === "backup" ? "btn-primary" : "btn-danger"}
            disabled={!canStart}
            onClick={() =>
              void (mode === "backup"
                ? handleStartBackup()
                : handleStartRestore())
            }
          >
            {isRunning
              ? mode === "backup"
                ? "Backing Up..."
                : "Restoring..."
              : mode === "backup"
                ? "Start Backup"
                : "Restore Image"}
          </button>
        </div>
      </div>

      <div className="mode-tabs" role="tablist" aria-label="Image mode">
        <button
          type="button"
          role="tab"
          aria-selected={mode === "backup"}
          className={`mode-tab ${mode === "backup" ? "active" : ""}`}
          disabled={isRunning}
          onClick={() => handleModeChange("backup")}
        >
          <strong>Backup to .img (Read-Only)</strong>
          <span className="muted">
            Stream raw blocks to an image file with SHA-256 checksum. Safe on
            system disks.
          </span>
        </button>

        <button
          type="button"
          role="tab"
          aria-selected={mode === "restore"}
          className={`mode-tab mode-tab-destructive ${
            mode === "restore" ? "active" : ""
          }`}
          disabled={isRunning}
          onClick={() => handleModeChange("restore")}
        >
          <strong>Restore from .img (Destructive)</strong>
          <span className="muted">
            Overwrite target sectors from a .img file. Requires armed non-system
            disk.
          </span>
        </button>
      </div>

      {mode === "backup" ? (
        <div className="form-section">
          {selectedDevice?.isSystemDisk && (
            <div className="banner banner-info" role="status">
              <div className="banner-body">
                <strong>Read-only backup allowed on system disk</strong>
                <p>
                  {selectedDevice.name} is a protected system disk, so
                  destructive restore is blocked, but read-only imaging to a
                  separate destination path is permitted.
                </p>
              </div>
            </div>
          )}

          <div className="preset-group">
            <label className="preset-label" htmlFor="backup-output-path">
              Destination .img File Path
            </label>
            <input
              id="backup-output-path"
              type="text"
              className="text-input mono"
              placeholder="e.g. D:\images\disk-backup.img or /mnt/backups/disk.img"
              value={outputPath}
              disabled={isRunning}
              onChange={(e) => setOutputPath(e.target.value)}
            />
            <span className="muted field-help">
              Save the image file on a different volume with enough free space
              for the source drive.
            </span>
          </div>

          <label className="checkbox-row">
            <input
              type="checkbox"
              checked={verifyChecksum}
              disabled={isRunning}
              onChange={(e) => setVerifyChecksum(e.target.checked)}
            />
            <span>
              <strong>Verify SHA-256 after write</strong>{" "}
              <span className="muted">
                — re-read the output .img file after writing to confirm its
                SHA-256 digest matches
              </span>
            </span>
          </label>
        </div>
      ) : (
        <div className="form-section">
          <div className="format-controls-grid">
            <div className="preset-group">
              <label className="preset-label" htmlFor="restore-input-path">
                Source .img File Path
              </label>
              <input
                id="restore-input-path"
                type="text"
                className="text-input mono"
                placeholder="e.g. D:\images\disk-backup.img or /mnt/backups/disk.img"
                value={inputPath}
                disabled={isRunning}
                onChange={(e) => setInputPath(e.target.value)}
              />
              <span className="muted field-help">
                Raw disk image file to write block-for-block onto the target
                device.
              </span>
            </div>

            <div className="preset-group">
              <label className="preset-label" htmlFor="restore-expected-sha256">
                Expected SHA-256 (Optional)
              </label>
              <input
                id="restore-expected-sha256"
                type="text"
                className="text-input mono"
                placeholder="64-character hex SHA-256 digest (optional)"
                value={expectedSha256}
                disabled={isRunning}
                onChange={(e) => setExpectedSha256(e.target.value)}
              />
              <span className="muted field-help">
                When provided, the image is verified against this digest before
                or during restore.
              </span>
            </div>
          </div>

          <label
            className={`checkbox-row checkbox-destructive ${
              !selectedDevice || selectedDevice.isSystemDisk || !isTargetArmed
                ? "checkbox-disabled"
                : ""
            }`}
          >
            <input
              type="checkbox"
              checked={confirmRestore}
              disabled={
                isRunning ||
                !selectedDevice ||
                selectedDevice.isSystemDisk ||
                !isTargetArmed
              }
              onChange={(e) => setConfirmRestore(e.target.checked)}
            />
            <span>
              I understand restoring this image overwrites all partitions and
              data on{" "}
              <strong>{selectedDevice?.name || "the selected device"}</strong>
            </span>
          </label>
        </div>
      )}

      {disabledReason && (
        <p className="muted verify-hint" role="status">
          {disabledReason}
        </p>
      )}

      {error && (
        <div className="banner banner-error" role="alert">
          <div className="banner-body">
            <strong>
              {mode === "backup" ? "Backup error" : "Restore error"}
            </strong>
            <p>{error}</p>
          </div>
        </div>
      )}

      {report && <ImageReportBanner report={report} />}

      {showTelemetry && (
        <div className="verify-telemetry" aria-live="polite">
          <div className="progress-block">
            <div className="progress-header">
              <span className="progress-label">
                {displayPhase
                  ? `${PHASE_LABELS[displayPhase]} progress`
                  : "Progress"}
              </span>
              <span className="progress-percent">
                {displayPercent.toFixed(1)}%
              </span>
            </div>
            <div
              className="progress-track"
              role="progressbar"
              aria-valuemin={0}
              aria-valuemax={100}
              aria-valuenow={Math.round(displayPercent)}
              aria-label="Disk image operation progress"
            >
              <div
                className={`progress-fill ${
                  report?.cancelled
                    ? "progress-fill-cancelled"
                    : "progress-fill-active"
                }`}
                style={{ width: `${displayPercent}%` }}
              />
            </div>
          </div>

          <dl className="telemetry-grid">
            <div className="summary-item">
              <dt>Transferred / Total</dt>
              <dd className="tabular-nums">
                {formatBytes(
                  progress?.processedBytes ??
                    (report ? report.bytesTransferred : 0),
                )}{" "}
                /{" "}
                {formatBytes(
                  progress?.totalBytes ??
                    (report
                      ? report.bytesTransferred
                      : (selectedDevice?.reportedBytes ?? 0)),
                )}
              </dd>
            </div>
            <div className="summary-item">
              <dt>Throughput</dt>
              <dd className="tabular-nums">
                {(progress?.throughputMbPerSec ?? 0).toFixed(1)} MB/s
              </dd>
            </div>
            <div className="summary-item">
              <dt>Operation Mode</dt>
              <dd>
                {(report?.mode ?? mode) === "backup"
                  ? "Backup (Read-Only)"
                  : "Restore (Destructive)"}
              </dd>
            </div>
          </dl>
        </div>
      )}
    </section>
  );
}

function ImageReportBanner({ report }: { report: ImageReport }) {
  const bannerClass = report.cancelled ? "banner-caution" : "banner-success";
  const title = report.cancelled
    ? report.mode === "backup"
      ? "Backup Cancelled"
      : "Restore Cancelled"
    : report.mode === "backup"
      ? "Backup Complete"
      : "Restore Complete";

  return (
    <div className={`banner ${bannerClass} verdict-banner`} role="status">
      <div className="banner-body">
        <div className="result-banner-title">
          <strong>{title}</strong>
          <span
            className={`badge ${
              report.checksumVerified ? "badge-readonly" : "badge-neutral"
            }`}
          >
            {report.checksumVerified
              ? "SHA-256 Verified"
              : "SHA-256 Computed (Unverified)"}
          </span>
        </div>
        {report.summary && <p>{report.summary}</p>}
        <div className="verdict-metrics">
          <span>
            Mode: <b>{report.mode === "backup" ? "Backup" : "Restore"}</b>
          </span>
          <span>
            Transferred: <b>{formatBytes(report.bytesTransferred)}</b>
          </span>
          <span>
            Elapsed: <b>{formatDuration(report.elapsedMs)}</b>
          </span>
        </div>
        <div className="hash-detail">
          <span className="muted">Image Path: </span>
          <span className="mono mono-break">{report.imagePath}</span>
        </div>
        {report.sha256 && (
          <div className="hash-detail">
            <span className="muted">SHA-256: </span>
            <span className="mono mono-break">{report.sha256}</span>
          </div>
        )}
      </div>
    </div>
  );
}
