import { useEffect, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import type { StorageDevice } from "../App";
import { deviceIdentityKey } from "../utils/deviceIdentity";
import {
  CANCEL_NOT_ACCEPTED_MESSAGE,
  clearCancelNotice,
} from "../utils/jobs";
import {
  formatBytes,
  formatDuration,
  formatErrorMessage,
} from "../utils/format";
import { ProgressPercent } from "./ProgressPercent";
import { ALL_FILES, PathField } from "./PathField";

const IMAGE_FILTERS = [
  { name: "Disk image", extensions: ["img", "bin", "raw"] },
  ALL_FILES,
];

export type BackupScope = "files" | "image";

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
  unreadableBytes: number;
  summary: string;
}

export type FileBackupMode = "backup" | "restore";

export type FileBackupPhase =
  | "scanning"
  | "copying"
  | "verifying"
  | "complete"
  | "cancelled";

export interface FileBackupProgressEvent {
  phase: FileBackupPhase;
  percent: number;
  filesProcessed: number;
  totalFiles: number;
  bytesProcessed: number;
  totalBytes: number;
  currentPath: string;
}

export interface FileBackupReport {
  mode: FileBackupMode;
  sourceDir: string;
  destinationDir: string;
  filesProcessed: number;
  directoriesCreated: number;
  filesSkipped: number;
  bytesTransferred: number;
  manifestPath: string | null;
  checksumsVerified: boolean;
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

const IMAGE_PHASE_LABELS: Record<ImagePhase, string> = {
  reading: "Reading",
  writing: "Writing",
  verifying: "Verifying",
  complete: "Complete",
  cancelled: "Cancelled",
};

const IMAGE_PHASE_BADGE_CLASSES: Record<ImagePhase, string> = {
  reading: "phase-badge-reading",
  writing: "phase-badge-writing",
  verifying: "phase-badge-verifying",
  complete: "phase-badge-complete",
  cancelled: "phase-badge-cancelled",
};

const FILE_PHASE_LABELS: Record<FileBackupPhase, string> = {
  scanning: "Scanning",
  copying: "Copying",
  verifying: "Verifying",
  complete: "Complete",
  cancelled: "Cancelled",
};

const FILE_PHASE_BADGE_CLASSES: Record<FileBackupPhase, string> = {
  scanning: "phase-badge-reading",
  copying: "phase-badge-writing",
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
    return "Unlock the disk above before starting a destructive image restore.";
  }
  if (inputPath.trim().length === 0) {
    return "Enter an input .img file path to restore.";
  }
  if (!confirmRestore) {
    return "Confirm that you understand restoring an image overwrites all data on the target device.";
  }
  return null;
}

function getFileBackupDisabledReason(
  sourceDir: string,
  destinationDir: string,
): string | null {
  if (sourceDir.trim().length === 0) {
    return "Enter or select a source folder / drive path to back up.";
  }
  if (destinationDir.trim().length === 0) {
    return "Enter a destination backup folder path.";
  }
  return null;
}

function getFileRestoreDisabledReason(
  backupDir: string,
  targetDir: string,
): string | null {
  if (backupDir.trim().length === 0) {
    return "Enter the backup folder path to restore from.";
  }
  if (targetDir.trim().length === 0) {
    return "Enter or select a target restore folder path.";
  }
  return null;
}

export function BackupPanel({
  selectedDevice,
  isTargetArmed,
  onRunningChange,
  onOperationComplete,
}: BackupPanelProps) {
  const [scope, setScope] = useState<BackupScope>("files");

  // Files & Folders state
  const [fileMode, setFileMode] = useState<FileBackupMode>("backup");
  const [sourceDir, setSourceDir] = useState<string>("");
  const [destinationDir, setDestinationDir] = useState<string>("");
  const [verifyFileBackupChecksums, setVerifyFileBackupChecksums] =
    useState<boolean>(true);
  const [backupDir, setBackupDir] = useState<string>("");
  const [targetDir, setTargetDir] = useState<string>("");
  const [overwriteExisting, setOverwriteExisting] = useState<boolean>(false);
  const [verifyFileRestoreChecksums, setVerifyFileRestoreChecksums] =
    useState<boolean>(true);
  const [fileProgress, setFileProgress] =
    useState<FileBackupProgressEvent | null>(null);
  const [fileReport, setFileReport] = useState<FileBackupReport | null>(null);

  // Raw Disk Image (.img) state
  const [imageMode, setImageMode] = useState<ImageMode>("backup");
  const [outputPath, setOutputPath] = useState<string>("");
  const [verifyChecksum, setVerifyChecksum] = useState<boolean>(true);
  const [inputPath, setInputPath] = useState<string>("");
  const [expectedSha256, setExpectedSha256] = useState<string>("");
  const [confirmRestore, setConfirmRestore] = useState<boolean>(false);
  const [imageProgress, setImageProgress] = useState<ImageProgressEvent | null>(
    null,
  );
  const [imageReport, setImageReport] = useState<ImageReport | null>(null);

  // Shared operation state
  const [isRunning, setIsRunning] = useState<boolean>(false);
  const [isCancelling, setIsCancelling] = useState<boolean>(false);
  const [error, setError] = useState<string | null>(null);

  const mountedRef = useRef<boolean>(true);
  const activeRunIdRef = useRef<number>(0);
  const jobIdRef = useRef<string | null>(null);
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

  const deviceKey = selectedDevice
    ? deviceIdentityKey(selectedDevice)
    : null;

  useEffect(() => {
    // Results survive the disk being unplugged; picking another one clears them.
    if (!isRunningRef.current && deviceKey !== null) {
      setFileProgress(null);
      setFileReport(null);
      setImageProgress(null);
      setImageReport(null);
      setError(null);
      setIsCancelling(false);
    }
  }, [deviceKey]);

  // Confirmation never carries over to another disk, even while a job runs.
  useEffect(() => {
    setConfirmRestore(false);
  }, [deviceKey]);

  useEffect(() => {
    if (!isTargetArmed) {
      setConfirmRestore(false);
    }
  }, [isTargetArmed]);

  const handleScopeChange = (nextScope: BackupScope) => {
    if (isRunning || nextScope === scope) {
      return;
    }
    setScope(nextScope);
    setFileProgress(null);
    setFileReport(null);
    setImageProgress(null);
    setImageReport(null);
    setError(null);
    setConfirmRestore(false);
  };

  const handleImageModeChange = (nextMode: ImageMode) => {
    if (isRunning || nextMode === imageMode) {
      return;
    }
    setImageMode(nextMode);
    setImageProgress(null);
    setImageReport(null);
    setError(null);
    setConfirmRestore(false);
  };

  const handleFileModeChange = (nextMode: FileBackupMode) => {
    if (isRunning || nextMode === fileMode) {
      return;
    }
    setFileMode(nextMode);
    setFileProgress(null);
    setFileReport(null);
    setError(null);
  };

  const trimmedSourceDir = sourceDir.trim();
  const trimmedDestinationDir = destinationDir.trim();
  const trimmedBackupDir = backupDir.trim();
  const trimmedTargetDir = targetDir.trim();

  const trimmedOutputPath = outputPath.trim();
  const trimmedInputPath = inputPath.trim();
  const trimmedExpectedSha256 = expectedSha256.trim();

  const canStartFileBackup =
    trimmedSourceDir.length > 0 &&
    trimmedDestinationDir.length > 0 &&
    !isRunning;

  const canStartFileRestore =
    trimmedBackupDir.length > 0 && trimmedTargetDir.length > 0 && !isRunning;

  const canStartImageBackup =
    Boolean(selectedDevice) && trimmedOutputPath.length > 0 && !isRunning;

  const canStartImageRestore =
    Boolean(selectedDevice) &&
    selectedDevice?.isSystemDisk === false &&
    isTargetArmed === true &&
    trimmedInputPath.length > 0 &&
    confirmRestore === true &&
    !isRunning;

  const canStart =
    scope === "files"
      ? fileMode === "backup"
        ? canStartFileBackup
        : canStartFileRestore
      : imageMode === "backup"
        ? canStartImageBackup
        : canStartImageRestore;

  const disabledReason = isRunning
    ? null
    : scope === "files"
      ? fileMode === "backup"
        ? getFileBackupDisabledReason(sourceDir, destinationDir)
        : getFileRestoreDisabledReason(backupDir, targetDir)
      : imageMode === "backup"
        ? getBackupDisabledReason(selectedDevice, outputPath)
        : getRestoreDisabledReason(
            selectedDevice,
            isTargetArmed,
            inputPath,
            confirmRestore,
          );

  const handleStartFolderBackup = async () => {
    if (!canStartFileBackup) {
      return;
    }

    const runId = ++activeRunIdRef.current;
    const jobId = crypto.randomUUID();
    jobIdRef.current = jobId;
    isRunningRef.current = true;
    setIsRunning(true);
    setIsCancelling(false);
    setError(null);
    setFileReport(null);
    setFileProgress({
      phase: "scanning",
      percent: 0,
      filesProcessed: 0,
      totalFiles: 0,
      bytesProcessed: 0,
      totalBytes: 0,
      currentPath: "",
    });

    const channel = new Channel<FileBackupProgressEvent>();
    channel.onmessage = (event) => {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setFileProgress(event);
    };

    try {
      const result = await invoke<FileBackupReport>("start_folder_backup", {
        jobId,
        sourceDir: trimmedSourceDir,
        destinationDir: trimmedDestinationDir,
        verifyChecksums: verifyFileBackupChecksums,
        onEvent: channel,
      });
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setFileReport(result);
    } catch (err) {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setError(
        formatErrorMessage(
          err,
          "Folder backup failed. Check source and destination paths and permissions.",
        ),
      );
    } finally {
      if (activeRunIdRef.current === runId) {
        isRunningRef.current = false;
        jobIdRef.current = null;
        setError(clearCancelNotice);
        if (mountedRef.current) {
          setIsRunning(false);
          setIsCancelling(false);
        }
      }
    }
  };

  const handleStartFolderRestore = async () => {
    if (!canStartFileRestore) {
      return;
    }

    const runId = ++activeRunIdRef.current;
    const jobId = crypto.randomUUID();
    jobIdRef.current = jobId;
    isRunningRef.current = true;
    setIsRunning(true);
    setIsCancelling(false);
    setError(null);
    setFileReport(null);
    setFileProgress({
      phase: "scanning",
      percent: 0,
      filesProcessed: 0,
      totalFiles: 0,
      bytesProcessed: 0,
      totalBytes: 0,
      currentPath: "",
    });

    const channel = new Channel<FileBackupProgressEvent>();
    channel.onmessage = (event) => {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setFileProgress(event);
    };

    try {
      const result = await invoke<FileBackupReport>("start_folder_restore", {
        jobId,
        backupDir: trimmedBackupDir,
        targetDir: trimmedTargetDir,
        overwriteExisting,
        verifyChecksums: verifyFileRestoreChecksums,
        onEvent: channel,
      });
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setFileReport(result);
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
          "Folder restore failed. Check backup folder, manifest, and target permissions.",
        ),
      );
    } finally {
      if (activeRunIdRef.current === runId) {
        isRunningRef.current = false;
        jobIdRef.current = null;
        setError(clearCancelNotice);
        if (mountedRef.current) {
          setIsRunning(false);
          setIsCancelling(false);
        }
      }
    }
  };

  const handleStartImageBackup = async () => {
    if (!selectedDevice || isRunning || trimmedOutputPath.length === 0) {
      return;
    }

    const runId = ++activeRunIdRef.current;
    const jobId = crypto.randomUUID();
    jobIdRef.current = jobId;
    isRunningRef.current = true;
    setIsRunning(true);
    setIsCancelling(false);
    setError(null);
    setImageReport(null);
    setImageProgress({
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
      setImageProgress(event);
    };

    try {
      const result = await invoke<ImageReport>("start_disk_backup", {
        jobId,
        device: selectedDevice,
        outputPath: trimmedOutputPath,
        verifyChecksum,
        onEvent: channel,
      });
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setImageReport(result);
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
        jobIdRef.current = null;
        setError(clearCancelNotice);
        if (mountedRef.current) {
          setIsRunning(false);
          setIsCancelling(false);
        }
      }
    }
  };

  const handleStartImageRestore = async () => {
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
    const jobId = crypto.randomUUID();
    jobIdRef.current = jobId;
    isRunningRef.current = true;
    setIsRunning(true);
    setIsCancelling(false);
    setError(null);
    setImageReport(null);
    setImageProgress({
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
      setImageProgress(event);
    };

    try {
      const result = await invoke<ImageReport>("start_disk_restore", {
        jobId,
        device: selectedDevice,
        inputPath: trimmedInputPath,
        expectedSha256: trimmedExpectedSha256 || null,
        onEvent: channel,
      });
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setImageReport(result);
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
        jobIdRef.current = null;
        setError(clearCancelNotice);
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
    const jobId = jobIdRef.current;
    if (!jobId) {
      return;
    }
    setIsCancelling(true);
    setError(clearCancelNotice);
    let accepted = false;
    try {
      accepted = await invoke<boolean>("cancel_job", { jobId });
    } catch {
      accepted = false;
    }
    // Only report a refusal while this run is still the one on screen.
    if (!accepted && mountedRef.current && jobIdRef.current === jobId) {
      setIsCancelling(false);
      setError(CANCEL_NOT_ACCEPTED_MESSAGE);
    }
  };

  const handlePrimaryAction = () => {
    if (scope === "files") {
      if (fileMode === "backup") {
        void handleStartFolderBackup();
      } else {
        void handleStartFolderRestore();
      }
      return;
    }
    if (imageMode === "backup") {
      void handleStartImageBackup();
    } else {
      void handleStartImageRestore();
    }
  };

  const availableMountPoints = (selectedDevice?.mountPoints ?? []).filter(
    (mount) => mount.trim().length > 0,
  );

  const activeFilePhase: FileBackupPhase | null = fileReport
    ? fileReport.cancelled
      ? "cancelled"
      : "complete"
    : (fileProgress?.phase ?? null);

  const activeImagePhase: ImagePhase | null = imageReport
    ? imageReport.cancelled
      ? "cancelled"
      : "complete"
    : (imageProgress?.phase ?? null);

  const fileDisplayPercent = fileReport
    ? fileReport.cancelled
      ? clampPercent(fileProgress?.percent ?? 0)
      : 100
    : clampPercent(fileProgress?.percent ?? 0);

  const imageDisplayPercent = imageReport
    ? imageReport.cancelled
      ? clampPercent(imageProgress?.percent ?? 0)
      : 100
    : clampPercent(imageProgress?.percent ?? 0);

  const showFileTelemetry =
    scope === "files" &&
    (isRunning || fileProgress !== null || fileReport !== null);

  const showImageTelemetry =
    scope === "image" &&
    (isRunning || imageProgress !== null || imageReport !== null);

  const primaryButtonLabel =
    scope === "files"
      ? isRunning
        ? fileMode === "backup"
          ? "Backing Up..."
          : "Restoring..."
        : fileMode === "backup"
          ? "Start Folder Backup"
          : "Restore Files & Folders"
      : isRunning
        ? imageMode === "backup"
          ? "Backing Up..."
          : "Restoring..."
        : imageMode === "backup"
          ? "Start Backup"
          : "Restore Image";

  const primaryButtonClass =
    scope === "files"
      ? fileMode === "restore" && overwriteExisting
        ? "btn-danger"
        : "btn-primary"
      : imageMode === "backup"
        ? "btn-primary"
        : "btn-danger";

  const activeModeForError = scope === "files" ? fileMode : imageMode;

  return (
    <section className="panel" aria-label="Backup & Restore">
      <div className="panel-header">
        <div className="panel-title-group">
          <h3>
            {scope === "files"
              ? "Files & Folders Backup / Restore"
              : "Disk Image Operations"}
          </h3>
          {scope === "files" && activeFilePhase && (
            <span
              className={`badge ${FILE_PHASE_BADGE_CLASSES[activeFilePhase]}`}
              data-phase={activeFilePhase}
            >
              {FILE_PHASE_LABELS[activeFilePhase]}
            </span>
          )}
          {scope === "image" && activeImagePhase && (
            <span
              className={`badge ${IMAGE_PHASE_BADGE_CLASSES[activeImagePhase]}`}
              data-phase={activeImagePhase}
            >
              {IMAGE_PHASE_LABELS[activeImagePhase]}
            </span>
          )}
        </div>

      </div>

      <div
        className="backup-scope-tabs"
        role="tablist"
        aria-label="Backup type"
      >
        <button
          type="button"
          role="tab"
          aria-selected={scope === "files"}
          className={`backup-scope-tab ${scope === "files" ? "active" : ""}`}
          disabled={isRunning}
          onClick={() => handleScopeChange("files")}
        >
          <strong>Files &amp; Folders</strong>
          <span className="muted">
            All files + subfolders + SHA-256 manifest. Easy drive/folder copy
            and restore.
          </span>
        </button>

        <button
          type="button"
          role="tab"
          aria-selected={scope === "image"}
          className={`backup-scope-tab ${scope === "image" ? "active" : ""}`}
          disabled={isRunning}
          onClick={() => handleScopeChange("image")}
        >
          <strong>Raw Disk Image (.img)</strong>
          <span className="muted">
            Block-level .img backup and restore with SHA-256 verification.
          </span>
        </button>
      </div>

      {scope === "files" ? (
        <>
          <div
            className="mode-tabs"
            role="tablist"
            aria-label="Files and folders mode"
          >
            <button
              type="button"
              role="tab"
              aria-selected={fileMode === "backup"}
              className={`mode-tab ${fileMode === "backup" ? "active" : ""}`}
              disabled={isRunning}
              onClick={() => handleFileModeChange("backup")}
            >
              <strong>Backup Files &amp; Folders</strong>
              <span className="muted">
                Copy all files and subfolders to a backup folder with a SHA-256
                manifest.
              </span>
            </button>

            <button
              type="button"
              role="tab"
              aria-selected={fileMode === "restore"}
              className={`mode-tab ${fileMode === "restore" ? "active" : ""}`}
              disabled={isRunning}
              onClick={() => handleFileModeChange("restore")}
            >
              <strong>Restore Files &amp; Folders</strong>
              <span className="muted">
                Restore files and subfolders from a backup directory and verify
                against its manifest.
              </span>
            </button>
          </div>

          {fileMode === "backup" ? (
            <div className="form-section">
              <div className="format-controls-grid">
                <div className="preset-group">
                  <label className="preset-label" htmlFor="folder-source-dir">
                    Source folder / drive path
                  </label>
                  <PathField
                    id="folder-source-dir"
                    kind="directory"
                    browseLabel="Browse for source folder"
                    placeholder="e.g. E:\ or /media/user/USB_DRIVE"
                    value={sourceDir}
                    disabled={isRunning}
                    onChange={setSourceDir}
                  />
                  {availableMountPoints.length > 0 && (
                    <div className="quick-fill-row">
                      <span className="quick-fill-label">
                        Quick-fill mount point:
                      </span>
                      {availableMountPoints.map((mount) => (
                        <button
                          key={mount}
                          type="button"
                          className={`preset-btn mono ${
                            trimmedSourceDir === mount ? "active" : ""
                          }`}
                          disabled={isRunning}
                          onClick={() => setSourceDir(mount)}
                        >
                          {mount}
                        </button>
                      ))}
                    </div>
                  )}
                  <span className="muted field-help">
                    All files and nested subfolders inside this folder or drive
                    mount point will be backed up.
                  </span>
                </div>

                <div className="preset-group">
                  <label
                    className="preset-label"
                    htmlFor="folder-destination-dir"
                  >
                    Destination backup folder
                  </label>
                  <PathField
                    id="folder-destination-dir"
                    kind="directory"
                    browseLabel="Browse for destination backup folder"
                    placeholder="e.g. D:\backups\usb-drive-2026 or /mnt/backups/usb"
                    value={destinationDir}
                    disabled={isRunning}
                    onChange={setDestinationDir}
                  />
                  <span className="muted field-help">
                    Choose a folder on a separate drive with enough free space
                    for the copied files and manifest.
                  </span>
                </div>
              </div>

              <label className="checkbox-row">
                <input
                  type="checkbox"
                  checked={verifyFileBackupChecksums}
                  disabled={isRunning}
                  onChange={(e) =>
                    setVerifyFileBackupChecksums(e.target.checked)
                  }
                />
                <span>
                  <strong>Verify SHA-256 checksums</strong>{" "}
                  <span className="muted">
                    — compute and verify SHA-256 digests for every backed-up
                    file in the backup manifest
                  </span>
                </span>
              </label>
            </div>
          ) : (
            <div className="form-section">
              <div className="format-controls-grid">
                <div className="preset-group">
                  <label className="preset-label" htmlFor="folder-backup-dir">
                    Backup folder path
                  </label>
                  <PathField
                    id="folder-backup-dir"
                    kind="directory"
                    browseLabel="Browse for backup folder to restore"
                    placeholder="e.g. D:\backups\usb-drive-2026 or /mnt/backups/usb"
                    value={backupDir}
                    disabled={isRunning}
                    onChange={setBackupDir}
                  />
                  <span className="muted field-help">
                    Folder created by a previous Files &amp; Folders backup.
                  </span>
                </div>

                <div className="preset-group">
                  <label className="preset-label" htmlFor="folder-target-dir">
                    Target restore folder
                  </label>
                  <PathField
                    id="folder-target-dir"
                    kind="directory"
                    browseLabel="Browse for target restore folder"
                    placeholder="e.g. E:\ or /media/user/USB_DRIVE"
                    value={targetDir}
                    disabled={isRunning}
                    onChange={setTargetDir}
                  />
                  {availableMountPoints.length > 0 && (
                    <div className="quick-fill-row">
                      <span className="quick-fill-label">
                        Quick-fill mount point:
                      </span>
                      {availableMountPoints.map((mount) => (
                        <button
                          key={mount}
                          type="button"
                          className={`preset-btn mono ${
                            trimmedTargetDir === mount ? "active" : ""
                          }`}
                          disabled={isRunning}
                          onClick={() => setTargetDir(mount)}
                        >
                          {mount}
                        </button>
                      ))}
                    </div>
                  )}
                  <span className="muted field-help">
                    Destination drive mount point or folder where files and
                    subfolders will be restored.
                  </span>
                </div>
              </div>

              <div className="format-checks">
                <label className="checkbox-row">
                  <input
                    type="checkbox"
                    checked={overwriteExisting}
                    disabled={isRunning}
                    onChange={(e) => setOverwriteExisting(e.target.checked)}
                  />
                  <span>
                    <strong>Overwrite existing files</strong>{" "}
                    <span className="muted">
                      — replace files in the target folder when paths collide
                      (otherwise existing files are skipped)
                    </span>
                  </span>
                </label>

                <label className="checkbox-row">
                  <input
                    type="checkbox"
                    checked={verifyFileRestoreChecksums}
                    disabled={isRunning}
                    onChange={(e) =>
                      setVerifyFileRestoreChecksums(e.target.checked)
                    }
                  />
                  <span>
                    <strong>Verify SHA-256 manifest</strong>{" "}
                    <span className="muted">
                      — validate restored files against the backup SHA-256
                      manifest
                    </span>
                  </span>
                </label>
              </div>
            </div>
          )}
        </>
      ) : (
        <>
          <div className="mode-tabs" role="tablist" aria-label="Image mode">
            <button
              type="button"
              role="tab"
              aria-selected={imageMode === "backup"}
              className={`mode-tab ${imageMode === "backup" ? "active" : ""}`}
              disabled={isRunning}
              onClick={() => handleImageModeChange("backup")}
            >
              <strong>Backup to .img (Read-Only)</strong>
              <span className="muted">
                Stream raw blocks to an image file with SHA-256 checksum. Safe
                on system disks.
              </span>
            </button>

            <button
              type="button"
              role="tab"
              aria-selected={imageMode === "restore"}
              className={`mode-tab mode-tab-destructive ${
                imageMode === "restore" ? "active" : ""
              }`}
              disabled={isRunning}
              onClick={() => handleImageModeChange("restore")}
            >
              <strong>Restore from .img (Destructive)</strong>
              <span className="muted">
                Overwrite target sectors from a .img file. Requires unlocked
                non-system disk.
              </span>
            </button>
          </div>

          {imageMode === "backup" ? (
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
                <PathField
                  id="backup-output-path"
                  kind="saveFile"
                  browseLabel="Browse for destination image file"
                  filters={IMAGE_FILTERS}
                  defaultName="disk-backup.img"
                  placeholder="e.g. D:\images\disk-backup.img or /mnt/backups/disk.img"
                  value={outputPath}
                  disabled={isRunning}
                  onChange={setOutputPath}
                />
                <span className="muted field-help">
                  Save the image file on a different volume with enough free
                  space for the source drive.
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
                  <PathField
                    id="restore-input-path"
                    kind="openFile"
                    browseLabel="Browse for source image file"
                    filters={IMAGE_FILTERS}
                    placeholder="e.g. D:\images\disk-backup.img or /mnt/backups/disk.img"
                    value={inputPath}
                    disabled={isRunning}
                    onChange={setInputPath}
                  />
                  <span className="muted field-help">
                    Raw disk image file to write block-for-block onto the target
                    device.
                  </span>
                </div>

                <div className="preset-group">
                  <label
                    className="preset-label"
                    htmlFor="restore-expected-sha256"
                  >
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
                    When provided, the image is verified against this digest
                    before or during restore.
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
                  I understand restoring this image overwrites all partitions
                  and data on{" "}
                  <strong>
                    {selectedDevice?.name || "the selected device"}
                  </strong>
                </span>
              </label>
            </div>
          )}
        </>
      )}

      <div className="action-bar">
        {isRunning && (
          <button
            type="button"
            className="btn-secondary"
            onClick={() => void handleCancel()}
            disabled={isCancelling}
          >
            {isCancelling ? "Cancelling..." : "Cancel"}
          </button>
        )}
        <button
          type="button"
          className={primaryButtonClass}
          disabled={!canStart}
          onClick={handlePrimaryAction}
        >
          {primaryButtonLabel}
        </button>
        {disabledReason && (
          <p className="muted verify-hint" role="status">
            {disabledReason}
          </p>
        )}
      </div>

      {error && (
        <div className="banner banner-error" role="alert">
          <div className="banner-body">
            <strong>
              {activeModeForError === "backup" ? "Backup error" : "Restore error"}
            </strong>
            <p>{error}</p>
          </div>
        </div>
      )}

      {scope === "files" && fileReport && (
        <FileBackupReportBanner report={fileReport} />
      )}

      {scope === "image" && imageReport && (
        <ImageReportBanner report={imageReport} />
      )}

      {showFileTelemetry && (
        <div className="verify-telemetry" aria-live="polite">
          <div className="progress-block">
            <div className="progress-header">
              <span className="progress-label">
                {activeFilePhase
                  ? `${FILE_PHASE_LABELS[activeFilePhase]} progress`
                  : "Progress"}
              </span>
              <ProgressPercent value={fileDisplayPercent} running={isRunning} />
            </div>
            <div
              className="progress-track"
              role="progressbar"
              aria-valuemin={0}
              aria-valuemax={100}
              aria-valuenow={Math.round(fileDisplayPercent)}
              aria-label="Files and folders operation progress"
            >
              <div
                className={`progress-fill ${
                  fileReport?.cancelled
                    ? "progress-fill-cancelled"
                    : "progress-fill-active"
                }`}
                style={{ width: `${fileDisplayPercent}%` }}
              />
            </div>
          </div>

          <dl className="telemetry-grid">
            <div className="summary-item">
              <dt>Files Processed / Total</dt>
              <dd className="tabular-nums">
                {(
                  fileProgress?.filesProcessed ??
                  fileReport?.filesProcessed ??
                  0
                ).toLocaleString()}{" "}
                /{" "}
                {(
                  fileProgress?.totalFiles ??
                  fileReport?.filesProcessed ??
                  0
                ).toLocaleString()}
              </dd>
            </div>
            <div className="summary-item">
              <dt>Bytes Processed / Total</dt>
              <dd className="tabular-nums">
                {formatBytes(
                  fileProgress?.bytesProcessed ??
                    fileReport?.bytesTransferred ??
                    0,
                )}{" "}
                /{" "}
                {formatBytes(
                  fileProgress?.totalBytes ??
                    fileReport?.bytesTransferred ??
                    0,
                )}
              </dd>
            </div>
            <div className="summary-item">
              <dt>Operation Mode</dt>
              <dd>
                {(fileReport?.mode ?? fileMode) === "backup"
                  ? "Folder Backup"
                  : "Folder Restore"}
              </dd>
            </div>
          </dl>

          {fileProgress?.currentPath && (
            <div className="telemetry-current-path">
              <span className="telemetry-current-path-label">Current File</span>
              <span className="mono mono-break">
                {fileProgress.currentPath}
              </span>
            </div>
          )}
        </div>
      )}

      {showImageTelemetry && (
        <div className="verify-telemetry" aria-live="polite">
          <div className="progress-block">
            <div className="progress-header">
              <span className="progress-label">
                {activeImagePhase
                  ? `${IMAGE_PHASE_LABELS[activeImagePhase]} progress`
                  : "Progress"}
              </span>
              <ProgressPercent value={imageDisplayPercent} running={isRunning} />
            </div>
            <div
              className="progress-track"
              role="progressbar"
              aria-valuemin={0}
              aria-valuemax={100}
              aria-valuenow={Math.round(imageDisplayPercent)}
              aria-label="Disk image operation progress"
            >
              <div
                className={`progress-fill ${
                  imageReport?.cancelled
                    ? "progress-fill-cancelled"
                    : "progress-fill-active"
                }`}
                style={{ width: `${imageDisplayPercent}%` }}
              />
            </div>
          </div>

          <dl className="telemetry-grid">
            <div className="summary-item">
              <dt>Transferred / Total</dt>
              <dd className="tabular-nums">
                {formatBytes(
                  imageProgress?.processedBytes ??
                    (imageReport ? imageReport.bytesTransferred : 0),
                )}{" "}
                /{" "}
                {formatBytes(
                  imageProgress?.totalBytes ??
                    (imageReport
                      ? imageReport.bytesTransferred
                      : (selectedDevice?.reportedBytes ?? 0)),
                )}
              </dd>
            </div>
            <div className="summary-item">
              <dt>Throughput</dt>
              <dd className="tabular-nums">
                {(imageProgress?.throughputMbPerSec ?? 0).toFixed(1)} MB/s
              </dd>
            </div>
            <div className="summary-item">
              <dt>Operation Mode</dt>
              <dd>
                {(imageReport?.mode ?? imageMode) === "backup"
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

function FileBackupReportBanner({ report }: { report: FileBackupReport }) {
  const bannerClass = report.cancelled ? "banner-caution" : "banner-success";
  const title = report.cancelled
    ? report.mode === "backup"
      ? "Folder Backup Cancelled"
      : "Folder Restore Cancelled"
    : report.mode === "backup"
      ? "Folder Backup Complete"
      : "Folder Restore Complete";

  return (
    <div className={`banner ${bannerClass} verdict-banner`} role="status">
      <div className="banner-body">
        <div className="result-banner-title">
          <strong>{title}</strong>
          <span
            className={`badge ${
              report.checksumsVerified ? "badge-readonly" : "badge-neutral"
            }`}
          >
            {report.checksumsVerified
              ? "SHA-256 Verified"
              : "Checksums Not Verified"}
          </span>
        </div>
        {report.summary && <p>{report.summary}</p>}
        <div className="verdict-metrics">
          <span>
            Mode: <b>{report.mode === "backup" ? "Backup" : "Restore"}</b>
          </span>
          <span>
            Files Processed: <b>{report.filesProcessed.toLocaleString()}</b>
          </span>
          <span>
            Folders Created:{" "}
            <b>{report.directoriesCreated.toLocaleString()}</b>
          </span>
          <span>
            Skipped: <b>{report.filesSkipped.toLocaleString()}</b>
          </span>
          <span>
            Transferred: <b>{formatBytes(report.bytesTransferred)}</b>
          </span>
          <span>
            Elapsed: <b>{formatDuration(report.elapsedMs)}</b>
          </span>
        </div>
        <div className="hash-detail">
          <span className="muted">Source: </span>
          <span className="mono mono-break">{report.sourceDir}</span>
        </div>
        <div className="hash-detail">
          <span className="muted">Destination: </span>
          <span className="mono mono-break">{report.destinationDir}</span>
        </div>
        <div className="hash-detail">
          <span className="muted">Manifest: </span>
          <span className="mono mono-break">
            {report.manifestPath ?? "None"}
          </span>
        </div>
      </div>
    </div>
  );
}

function ImageReportBanner({ report }: { report: ImageReport }) {
  const bannerClass =
    report.cancelled || report.unreadableBytes > 0
      ? "banner-caution"
      : "banner-success";
  const title = report.cancelled
    ? report.mode === "backup"
      ? "Backup Cancelled"
      : "Restore Cancelled"
    : report.mode === "backup"
      ? report.unreadableBytes > 0
        ? "Backup finished, but part of the disk could not be read"
        : "Backup Complete"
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
