import { useEffect, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import type { StorageDevice } from "../App";
import {
  formatBytes,
  formatDuration,
  formatErrorMessage,
} from "../utils/format";

export type WipeMode = "zeroFill" | "randomFill" | "nistClear" | "softClean";

export type WipePhase =
  | "backingUp"
  | "wiping"
  | "verifying"
  | "restoring"
  | "complete"
  | "cancelled";

export interface WipeProgressEvent {
  phase: WipePhase;
  percent: number;
  processedBytes: number;
  totalBytes: number;
  throughputMbPerSec: number;
}

export interface WipeReport {
  deviceId: string;
  mode: WipeMode;
  bytesProcessed: number;
  backupPath: string | null;
  backupSha256: string | null;
  reversible: boolean;
  elapsedMs: number;
  cancelled: boolean;
  summary: string;
}

interface WipePanelProps {
  selectedDevice: StorageDevice | null;
  isTargetArmed: boolean;
  onRunningChange?: (running: boolean) => void;
  onOperationComplete?: () => void;
}

interface WipeModeMeta {
  id: WipeMode;
  label: string;
  description: string;
  badgeText: string;
  isReversible: boolean;
}

const WIPE_MODES: readonly WipeModeMeta[] = [
  {
    id: "softClean",
    label: "Reversible Soft Clean",
    description:
      "Backs up MBR/GPT and boot sectors to disk before clearing partition metadata so it can be restored.",
    badgeText: "Reversible",
    isReversible: true,
  },
  {
    id: "zeroFill",
    label: "Zero Fill",
    description:
      "Overwrites all addressable sectors with 0x00 bytes across the target drive.",
    badgeText: "Irreversible",
    isReversible: false,
  },
  {
    id: "randomFill",
    label: "Random Fill",
    description:
      "Overwrites all addressable sectors with pseudorandom data to obscure prior contents.",
    badgeText: "Irreversible",
    isReversible: false,
  },
  {
    id: "nistClear",
    label: "NIST 800-88 Clear",
    description:
      "Multi-stage sanitization: random pass, zero pass, and read-back verification.",
    badgeText: "Random + Zero + Verify",
    isReversible: false,
  },
];

const PHASE_LABELS: Record<WipePhase, string> = {
  backingUp: "Backing Up",
  wiping: "Wiping",
  verifying: "Verifying",
  restoring: "Restoring",
  complete: "Complete",
  cancelled: "Cancelled",
};

const PHASE_BADGE_CLASSES: Record<WipePhase, string> = {
  backingUp: "phase-badge-backingUp",
  wiping: "phase-badge-wiping",
  verifying: "phase-badge-verifying",
  restoring: "phase-badge-restoring",
  complete: "phase-badge-complete",
  cancelled: "phase-badge-cancelled",
};

function clampPercent(value: number): number {
  if (!Number.isFinite(value)) {
    return 0;
  }
  return Math.min(100, Math.max(0, value));
}

function getWipeModeLabel(mode: WipeMode): string {
  return WIPE_MODES.find((item) => item.id === mode)?.label ?? mode;
}

function getWipeDisabledReason(
  selectedDevice: StorageDevice | null,
  isTargetArmed: boolean,
  mode: WipeMode,
  backupPath: string,
  confirmWipe: boolean,
): string | null {
  if (!selectedDevice) {
    return "Select a target device above to configure a wipe or soft clean.";
  }
  if (selectedDevice.isSystemDisk) {
    return "Blocked: wiping or clearing partition metadata cannot run on a system disk.";
  }
  if (!isTargetArmed) {
    return "Arm the target device above before running any wipe operation.";
  }
  if (mode === "softClean" && backupPath.trim().length === 0) {
    return "Enter a backup file path for MBR/GPT and boot sectors before running Reversible Soft Clean.";
  }
  if (!confirmWipe) {
    return "Confirm that you understand this wipe operation modifies sectors on the target device.";
  }
  return null;
}

function getRestoreDisabledReason(
  selectedDevice: StorageDevice | null,
  isTargetArmed: boolean,
  restoreBackupPath: string,
  confirmRestore: boolean,
): string | null {
  if (!selectedDevice) {
    return "Select the target device above to restore a soft-clean backup.";
  }
  if (selectedDevice.isSystemDisk) {
    return "Blocked: restoring boot/partition metadata cannot run on a system disk.";
  }
  if (!isTargetArmed) {
    return "Arm the target device above before restoring a soft-clean backup.";
  }
  if (restoreBackupPath.trim().length === 0) {
    return "Enter the path to a soft-clean backup file to restore.";
  }
  if (!confirmRestore) {
    return "Confirm that you want to write the backed-up MBR/GPT and boot sectors back onto the target device.";
  }
  return null;
}

export function WipePanel({
  selectedDevice,
  isTargetArmed,
  onRunningChange,
  onOperationComplete,
}: WipePanelProps) {
  const [mode, setMode] = useState<WipeMode>("softClean");
  const [backupPath, setBackupPath] = useState<string>("");
  const [confirmWipe, setConfirmWipe] = useState<boolean>(false);

  const [restoreBackupPath, setRestoreBackupPath] = useState<string>("");
  const [confirmRestore, setConfirmRestore] = useState<boolean>(false);

  const [isRunning, setIsRunning] = useState<boolean>(false);
  const [activeAction, setActiveAction] = useState<"wipe" | "restore" | null>(
    null,
  );
  const [lastOperation, setLastOperation] = useState<"wipe" | "restore">(
    "wipe",
  );
  const [isCancelling, setIsCancelling] = useState<boolean>(false);
  const [progress, setProgress] = useState<WipeProgressEvent | null>(null);
  const [report, setReport] = useState<WipeReport | null>(null);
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
      setConfirmWipe(false);
      setConfirmRestore(false);
    }
  }, [selectedDevice?.id]);

  useEffect(() => {
    if (!isTargetArmed) {
      setConfirmWipe(false);
      setConfirmRestore(false);
    }
  }, [isTargetArmed]);

  const trimmedBackupPath = backupPath.trim();
  const trimmedRestoreBackupPath = restoreBackupPath.trim();

  const canStartWipe =
    Boolean(selectedDevice) &&
    selectedDevice?.isSystemDisk === false &&
    isTargetArmed === true &&
    confirmWipe === true &&
    (mode !== "softClean" || trimmedBackupPath.length > 0) &&
    !isRunning;

  const canRestoreSoftClean =
    Boolean(selectedDevice) &&
    selectedDevice?.isSystemDisk === false &&
    isTargetArmed === true &&
    confirmRestore === true &&
    trimmedRestoreBackupPath.length > 0 &&
    !isRunning;

  const wipeDisabledReason = isRunning
    ? null
    : getWipeDisabledReason(
        selectedDevice,
        isTargetArmed,
        mode,
        backupPath,
        confirmWipe,
      );

  const restoreDisabledReason = isRunning
    ? null
    : getRestoreDisabledReason(
        selectedDevice,
        isTargetArmed,
        restoreBackupPath,
        confirmRestore,
      );

  const handleStartWipe = async () => {
    if (
      !selectedDevice ||
      selectedDevice.isSystemDisk ||
      !isTargetArmed ||
      !confirmWipe ||
      isRunning ||
      (mode === "softClean" && trimmedBackupPath.length === 0)
    ) {
      return;
    }

    const runId = ++activeRunIdRef.current;
    isRunningRef.current = true;
    setIsRunning(true);
    setActiveAction("wipe");
    setLastOperation("wipe");
    setIsCancelling(false);
    setError(null);
    setReport(null);
    setProgress({
      phase: mode === "softClean" ? "backingUp" : "wiping",
      percent: 0,
      processedBytes: 0,
      totalBytes: selectedDevice.reportedBytes,
      throughputMbPerSec: 0,
    });

    const channel = new Channel<WipeProgressEvent>();
    channel.onmessage = (event) => {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setProgress(event);
    };

    try {
      const result = await invoke<WipeReport>("start_wipe_device", {
        device: selectedDevice,
        mode,
        backupPath: mode === "softClean" ? trimmedBackupPath : null,
        onEvent: channel,
      });
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setReport(result);
      setConfirmWipe(false);
      if (result.backupPath && !result.cancelled) {
        setRestoreBackupPath((prev) =>
          prev.trim().length === 0 ? result.backupPath ?? prev : prev,
        );
      }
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
          "Wipe operation failed. Check device lock state, backup path, and elevation status.",
        ),
      );
    } finally {
      if (activeRunIdRef.current === runId) {
        isRunningRef.current = false;
        if (mountedRef.current) {
          setIsRunning(false);
          setActiveAction(null);
          setIsCancelling(false);
        }
      }
    }
  };

  const handleRestoreSoftClean = async () => {
    if (
      !selectedDevice ||
      selectedDevice.isSystemDisk ||
      !isTargetArmed ||
      !confirmRestore ||
      isRunning ||
      trimmedRestoreBackupPath.length === 0
    ) {
      return;
    }

    const runId = ++activeRunIdRef.current;
    isRunningRef.current = true;
    setIsRunning(true);
    setActiveAction("restore");
    setLastOperation("restore");
    setIsCancelling(false);
    setError(null);
    setReport(null);
    setProgress(null);

    try {
      const result = await invoke<WipeReport>("restore_soft_clean", {
        device: selectedDevice,
        backupPath: trimmedRestoreBackupPath,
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
          "Soft-clean restore failed. Verify the backup file exists and matches the target device.",
        ),
      );
    } finally {
      if (activeRunIdRef.current === runId) {
        isRunningRef.current = false;
        if (mountedRef.current) {
          setIsRunning(false);
          setActiveAction(null);
          setIsCancelling(false);
        }
      }
    }
  };

  const handleCancel = async () => {
    if (!isRunning || activeAction !== "wipe" || isCancelling) {
      return;
    }
    setIsCancelling(true);
    try {
      await invoke<boolean>("cancel_wipe_operation");
    } catch (err) {
      if (mountedRef.current) {
        setIsCancelling(false);
        setError(formatErrorMessage(err, "Unable to cancel wipe operation."));
      }
    }
  };

  const displayPhase: WipePhase | null = report
    ? report.cancelled
      ? "cancelled"
      : "complete"
    : activeAction === "restore"
      ? "restoring"
      : (progress?.phase ?? null);

  const displayPercent = report
    ? report.cancelled
      ? clampPercent(progress?.percent ?? 0)
      : 100
    : clampPercent(progress?.percent ?? 0);

  const showWipeTelemetry =
    (isRunning && activeAction === "wipe") ||
    progress !== null ||
    (report !== null && lastOperation === "wipe");

  const selectedModeMeta =
    WIPE_MODES.find((item) => item.id === mode) ?? WIPE_MODES[0];

  const isTargetGuarded =
    !selectedDevice || selectedDevice.isSystemDisk || !isTargetArmed;

  return (
    <div className="partition-stack">
      <section className="panel" aria-label="Low-Level Wipe & Soft Clean">
        <div className="panel-header">
          <div className="panel-title-group">
            <h3>Sanitization Mode &amp; Execution</h3>
            <span className="badge badge-neutral">
              {selectedModeMeta.label}
            </span>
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
            {isRunning && activeAction === "wipe" && (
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
              className="btn-danger"
              disabled={!canStartWipe}
              onClick={() => void handleStartWipe()}
            >
              {isRunning && activeAction === "wipe"
                ? mode === "softClean"
                  ? "Soft Cleaning..."
                  : "Wiping..."
                : mode === "softClean"
                  ? "Run Soft Clean"
                  : "Start Wipe"}
            </button>
          </div>
        </div>

        <div className="form-section">
          <span className="preset-label" id="wipe-mode-grid-label">
            Wipe Mode
          </span>
          <div
            className="fs-grid"
            role="radiogroup"
            aria-labelledby="wipe-mode-grid-label"
          >
            {WIPE_MODES.map((opt) => {
              const isSelected = mode === opt.id;
              return (
                <button
                  key={opt.id}
                  type="button"
                  role="radio"
                  aria-checked={isSelected}
                  className={`fs-option ${isSelected ? "selected" : ""}`}
                  disabled={isRunning}
                  onClick={() => {
                    if (!isRunning) {
                      setMode(opt.id);
                    }
                  }}
                >
                  <div className="fs-option-top">
                    <strong>{opt.label}</strong>
                    <div className="fs-option-pills">
                      <span
                        className={
                          opt.isReversible
                            ? "pill-reversible"
                            : "pill-irreversible"
                        }
                      >
                        {opt.badgeText}
                      </span>
                    </div>
                  </div>
                  <span className="muted">{opt.description}</span>
                </button>
              );
            })}
          </div>
        </div>

        {mode === "softClean" && (
          <div className="preset-group">
            <label className="preset-label" htmlFor="soft-clean-backup-path">
              Metadata Backup File Path (Required for Soft Clean)
            </label>
            <input
              id="soft-clean-backup-path"
              type="text"
              className="text-input mono"
              placeholder="e.g. D:\backups\drive-mbr-gpt.bin or /tmp/drive-header.bin"
              value={backupPath}
              disabled={isRunning}
              onChange={(e) => setBackupPath(e.target.value)}
            />
            <span className="muted field-help">
              MBR/GPT partition table and boot sectors are written and verified
              at this path before clearing metadata on the target disk.
            </span>
          </div>
        )}

        <label
          className={`checkbox-row checkbox-destructive ${
            isTargetGuarded ? "checkbox-disabled" : ""
          }`}
        >
          <input
            type="checkbox"
            checked={confirmWipe}
            disabled={isRunning || isTargetGuarded}
            onChange={(e) => setConfirmWipe(e.target.checked)}
          />
          <span>
            {mode === "softClean" ? (
              <>
                I understand Reversible Soft Clean backs up and then clears
                partition and boot metadata on{" "}
                <strong>{selectedDevice?.name || "the selected device"}</strong>
              </>
            ) : (
              <>
                I understand <strong>{selectedModeMeta.label}</strong>{" "}
                irreversibly overwrites data on{" "}
                <strong>{selectedDevice?.name || "the selected device"}</strong>
              </>
            )}
          </span>
        </label>

        {wipeDisabledReason && (
          <p className="muted verify-hint" role="status">
            {wipeDisabledReason}
          </p>
        )}

        {error && (
          <div className="banner banner-error" role="alert">
            <div className="banner-body">
              <strong>
                {lastOperation === "restore" ? "Restore error" : "Wipe error"}
              </strong>
              <p>{error}</p>
            </div>
          </div>
        )}

        {report && (
          <WipeReportBanner
            report={report}
            isRestoreResult={lastOperation === "restore"}
          />
        )}

        {showWipeTelemetry && (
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
                aria-label="Wipe operation progress"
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
                <dt>Processed / Total</dt>
                <dd className="tabular-nums">
                  {formatBytes(
                    progress?.processedBytes ??
                      (report ? report.bytesProcessed : 0),
                  )}{" "}
                  /{" "}
                  {formatBytes(
                    progress?.totalBytes ??
                      (report
                        ? report.bytesProcessed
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
                <dt>Mode</dt>
                <dd>{getWipeModeLabel(report?.mode ?? mode)}</dd>
              </div>
            </dl>
          </div>
        )}
      </section>

      <section className="panel" aria-label="Restore from Soft-Clean Backup">
        <div className="panel-header">
          <div className="panel-title-group">
            <h3>Restore from Soft-Clean Backup</h3>
            <span className="badge badge-neutral">Undo Soft Clean</span>
          </div>

          <button
            type="button"
            className="btn-armed"
            disabled={!canRestoreSoftClean}
            onClick={() => void handleRestoreSoftClean()}
          >
            {isRunning && activeAction === "restore"
              ? "Restoring Backup..."
              : "Restore Soft-Clean Backup"}
          </button>
        </div>

        <p className="muted">
          Restore previously backed-up MBR/GPT and boot sectors onto an armed
          non-system device to recover its partition layout after a soft clean.
        </p>

        <div className="preset-group">
          <label className="preset-label" htmlFor="soft-clean-restore-path">
            Soft-Clean Backup File Path
          </label>
          <input
            id="soft-clean-restore-path"
            type="text"
            className="text-input mono"
            placeholder="e.g. D:\backups\drive-mbr-gpt.bin or /tmp/drive-header.bin"
            value={restoreBackupPath}
            disabled={isRunning}
            onChange={(e) => setRestoreBackupPath(e.target.value)}
          />
        </div>

        <label
          className={`checkbox-row checkbox-destructive ${
            isTargetGuarded ? "checkbox-disabled" : ""
          }`}
        >
          <input
            type="checkbox"
            checked={confirmRestore}
            disabled={isRunning || isTargetGuarded}
            onChange={(e) => setConfirmRestore(e.target.checked)}
          />
          <span>
            I understand restoring this soft-clean backup overwrites the current
            MBR/GPT and boot sectors on{" "}
            <strong>{selectedDevice?.name || "the selected device"}</strong>
          </span>
        </label>

        {restoreDisabledReason && (
          <p className="muted verify-hint" role="status">
            {restoreDisabledReason}
          </p>
        )}
      </section>
    </div>
  );
}

function WipeReportBanner({
  report,
  isRestoreResult,
}: {
  report: WipeReport;
  isRestoreResult: boolean;
}) {
  const bannerClass = report.cancelled ? "banner-caution" : "banner-success";
  const title = report.cancelled
    ? "Wipe Operation Cancelled"
    : isRestoreResult
      ? "Soft-Clean Backup Restored"
      : report.reversible
        ? "Reversible Soft Clean Complete"
        : "Wipe Complete";

  return (
    <div className={`banner ${bannerClass} verdict-banner`} role="status">
      <div className="banner-body">
        <div className="result-banner-title">
          <strong>{title}</strong>
          <span
            className={`badge ${
              report.reversible ? "badge-readonly" : "badge-neutral"
            }`}
          >
            {report.reversible ? "Reversible Backup" : "Irreversible Wipe"}
          </span>
        </div>
        {report.summary && <p>{report.summary}</p>}
        <div className="verdict-metrics">
          <span>
            Mode: <b>{getWipeModeLabel(report.mode)}</b>
          </span>
          <span>
            Processed: <b>{formatBytes(report.bytesProcessed)}</b>
          </span>
          <span>
            Elapsed: <b>{formatDuration(report.elapsedMs)}</b>
          </span>
        </div>
        {report.backupPath && (
          <div className="hash-detail">
            <span className="muted">Backup File: </span>
            <span className="mono mono-break">{report.backupPath}</span>
          </div>
        )}
        {report.backupSha256 && (
          <div className="hash-detail">
            <span className="muted">Backup SHA-256: </span>
            <span className="mono mono-break">{report.backupSha256}</span>
          </div>
        )}
      </div>
    </div>
  );
}
