import { useEffect, useMemo, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import type { StorageDevice } from "../App";
import {
  formatBytes,
  formatDuration,
  formatErrorMessage,
} from "../utils/format";

export type RecoveryPhase = "scanning" | "complete" | "cancelled";

export interface RecoverableFile {
  id: string;
  fileType: string;
  extension: string;
  offsetBytes: number;
  sizeBytes: number;
  confidence: string;
}

export interface RecoveryProgressEvent {
  phase: RecoveryPhase;
  percent: number;
  scannedBytes: number;
  totalBytes: number;
  filesFound: number;
}

export interface RecoveryScanReport {
  deviceId: string;
  scannedBytes: number;
  files: RecoverableFile[];
  elapsedMs: number;
  cancelled: boolean;
  summary: string;
}

export interface RecoveryExtractReport {
  outputDir: string;
  recoveredCount: number;
  totalBytesRecovered: number;
  savedPaths: string[];
  summary: string;
}

interface RecoveryPanelProps {
  selectedDevice: StorageDevice | null;
  onRunningChange?: (running: boolean) => void;
}

const FILE_TYPE_OPTIONS = [
  { id: "jpeg", label: "JPEG", ext: ".jpg" },
  { id: "png", label: "PNG", ext: ".png" },
  { id: "pdf", label: "PDF", ext: ".pdf" },
  { id: "zip", label: "ZIP", ext: ".zip" },
  { id: "mp4", label: "MP4", ext: ".mp4" },
  { id: "sqlite", label: "SQLite", ext: ".sqlite" },
] as const;

const MAX_RESULTS_OPTIONS = [100, 250, 500, 1000] as const;

const PHASE_LABELS: Record<RecoveryPhase, string> = {
  scanning: "Scanning",
  complete: "Complete",
  cancelled: "Cancelled",
};

const PHASE_BADGE_CLASSES: Record<RecoveryPhase, string> = {
  scanning: "phase-badge-reading",
  complete: "phase-badge-complete",
  cancelled: "phase-badge-cancelled",
};

function clampPercent(value: number): number {
  if (!Number.isFinite(value)) {
    return 0;
  }
  return Math.min(100, Math.max(0, value));
}

function formatOffsetHex(offsetBytes: number): string {
  if (!Number.isFinite(offsetBytes) || offsetBytes < 0) {
    return "0x00000000";
  }
  return `0x${Math.trunc(offsetBytes).toString(16).toUpperCase().padStart(8, "0")}`;
}

function getConfidenceBadgeClass(confidence: string): string {
  const normalized = confidence.trim().toLowerCase();
  if (normalized === "high") {
    return "health-pill-healthy";
  }
  if (normalized === "medium") {
    return "health-pill-warning";
  }
  if (normalized === "low") {
    return "health-pill-critical";
  }
  return "badge-neutral";
}

function formatConfidenceLabel(confidence: string): string {
  const trimmed = confidence.trim();
  if (!trimmed) {
    return "Unknown";
  }
  return trimmed.charAt(0).toUpperCase() + trimmed.slice(1).toLowerCase();
}

export function RecoveryPanel({
  selectedDevice,
  onRunningChange,
}: RecoveryPanelProps) {
  const [selectedTypes, setSelectedTypes] = useState<string[]>(() =>
    FILE_TYPE_OPTIONS.map((opt) => opt.id),
  );
  const [maxResults, setMaxResults] = useState<number>(500);
  const [outputDir, setOutputDir] = useState<string>("");

  const [isScanning, setIsScanning] = useState<boolean>(false);
  const [isCancelling, setIsCancelling] = useState<boolean>(false);
  const [isExtracting, setIsExtracting] = useState<boolean>(false);

  const [progress, setProgress] = useState<RecoveryProgressEvent | null>(null);
  const [scanReport, setScanReport] = useState<RecoveryScanReport | null>(null);
  const [extractReport, setExtractReport] =
    useState<RecoveryExtractReport | null>(null);
  const [selectedFileIds, setSelectedFileIds] = useState<Set<string>>(
    () => new Set(),
  );
  const [scanError, setScanError] = useState<string | null>(null);
  const [extractError, setExtractError] = useState<string | null>(null);

  const mountedRef = useRef<boolean>(true);
  const activeRunIdRef = useRef<number>(0);
  const isBusyRef = useRef<boolean>(false);
  const selectAllRef = useRef<HTMLInputElement | null>(null);

  const isBusy = isScanning || isExtracting;
  isBusyRef.current = isBusy;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      onRunningChange?.(false);
    };
  }, [onRunningChange]);

  useEffect(() => {
    onRunningChange?.(isBusy);
  }, [isBusy, onRunningChange]);

  useEffect(() => {
    if (!isBusyRef.current) {
      setProgress(null);
      setScanReport(null);
      setExtractReport(null);
      setSelectedFileIds(new Set());
      setScanError(null);
      setExtractError(null);
      setIsCancelling(false);
    }
  }, [selectedDevice?.id]);

  const carvedFiles = scanReport?.files ?? [];

  const allFilesSelected =
    carvedFiles.length > 0 &&
    carvedFiles.every((file) => selectedFileIds.has(file.id));
  const someFilesSelected =
    carvedFiles.length > 0 &&
    carvedFiles.some((file) => selectedFileIds.has(file.id)) &&
    !allFilesSelected;

  useEffect(() => {
    if (selectAllRef.current) {
      selectAllRef.current.indeterminate = someFilesSelected;
    }
  }, [someFilesSelected]);

  const selectedItems = useMemo(
    () => carvedFiles.filter((file) => selectedFileIds.has(file.id)),
    [carvedFiles, selectedFileIds],
  );

  const toggleFileType = (typeId: string) => {
    if (isBusy) {
      return;
    }
    setSelectedTypes((prev) =>
      prev.includes(typeId)
        ? prev.filter((item) => item !== typeId)
        : [...prev, typeId],
    );
  };

  const toggleSelectAllFiles = () => {
    if (isBusy || carvedFiles.length === 0) {
      return;
    }
    if (allFilesSelected) {
      setSelectedFileIds(new Set());
    } else {
      setSelectedFileIds(new Set(carvedFiles.map((file) => file.id)));
    }
  };

  const toggleFileSelection = (fileId: string) => {
    if (isBusy) {
      return;
    }
    setSelectedFileIds((prev) => {
      const next = new Set(prev);
      if (next.has(fileId)) {
        next.delete(fileId);
      } else {
        next.add(fileId);
      }
      return next;
    });
  };

  const handleStartScan = async () => {
    if (!selectedDevice || isBusy || selectedTypes.length === 0) {
      return;
    }

    const runId = ++activeRunIdRef.current;
    isBusyRef.current = true;
    setIsScanning(true);
    setIsCancelling(false);
    setScanError(null);
    setExtractError(null);
    setScanReport(null);
    setExtractReport(null);
    setSelectedFileIds(new Set());
    setProgress({
      phase: "scanning",
      percent: 0,
      scannedBytes: 0,
      totalBytes: selectedDevice.reportedBytes,
      filesFound: 0,
    });

    const channel = new Channel<RecoveryProgressEvent>();
    channel.onmessage = (event) => {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setProgress(event);
    };

    try {
      const report = await invoke<RecoveryScanReport>("scan_deleted_files", {
        device: selectedDevice,
        fileTypes: selectedTypes,
        maxResults,
        onEvent: channel,
      });
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setScanReport(report);
    } catch (err) {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setScanError(
        formatErrorMessage(
          err,
          "Deleted-file scan failed. Check read permissions and elevation status.",
        ),
      );
    } finally {
      if (activeRunIdRef.current === runId) {
        isBusyRef.current = false;
        if (mountedRef.current) {
          setIsScanning(false);
          setIsCancelling(false);
        }
      }
    }
  };

  const handleCancelScan = async () => {
    if (!isScanning || isCancelling) {
      return;
    }
    setIsCancelling(true);
    try {
      await invoke<boolean>("cancel_recovery_operation");
    } catch (err) {
      if (mountedRef.current) {
        setIsCancelling(false);
        setScanError(
          formatErrorMessage(err, "Unable to cancel recovery scan."),
        );
      }
    }
  };

  const trimmedOutputDir = outputDir.trim();

  const handleRecoverSelected = async () => {
    if (
      !selectedDevice ||
      isBusy ||
      selectedItems.length === 0 ||
      trimmedOutputDir.length === 0
    ) {
      return;
    }

    const runId = ++activeRunIdRef.current;
    isBusyRef.current = true;
    setIsExtracting(true);
    setExtractError(null);
    setExtractReport(null);

    try {
      const report = await invoke<RecoveryExtractReport>(
        "recover_carved_files",
        {
          device: selectedDevice,
          items: selectedItems,
          outputDir: trimmedOutputDir,
        },
      );
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setExtractReport(report);
    } catch (err) {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setExtractError(
        formatErrorMessage(
          err,
          "File recovery failed. Ensure the output directory is writable and on a different drive than the source device.",
        ),
      );
    } finally {
      if (activeRunIdRef.current === runId) {
        isBusyRef.current = false;
        if (mountedRef.current) {
          setIsExtracting(false);
        }
      }
    }
  };

  const canScan =
    Boolean(selectedDevice) && selectedTypes.length > 0 && !isBusy;
  const canRecover =
    Boolean(selectedDevice) &&
    selectedItems.length > 0 &&
    trimmedOutputDir.length > 0 &&
    !isBusy;

  const scanDisabledReason = isBusy
    ? null
    : !selectedDevice
      ? "Select a source device above to scan for recoverable deleted files."
      : selectedTypes.length === 0
        ? "Select at least one file signature type to scan."
        : null;

  const displayPhase: RecoveryPhase | null = scanReport
    ? scanReport.cancelled
      ? "cancelled"
      : "complete"
    : (progress?.phase ?? null);

  const displayPercent = scanReport
    ? scanReport.cancelled
      ? clampPercent(progress?.percent ?? 0)
      : 100
    : clampPercent(progress?.percent ?? 0);

  const showTelemetry = isScanning || progress !== null || scanReport !== null;

  return (
    <div className="partition-stack">
      <section className="panel" aria-label="Retrieve Deleted Items">
        <div className="panel-header">
          <div className="panel-title-group">
            <h3>Signature Carving Scan</h3>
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
            {isScanning && (
              <button
                type="button"
                className="btn-danger"
                onClick={() => void handleCancelScan()}
                disabled={isCancelling}
              >
                {isCancelling ? "Cancelling..." : "Cancel"}
              </button>
            )}
            <button
              type="button"
              className="btn-primary"
              disabled={!canScan}
              onClick={() => void handleStartScan()}
            >
              {isScanning ? "Scanning..." : "Scan for Deleted Files"}
            </button>
          </div>
        </div>

        {selectedDevice?.isSystemDisk && (
          <div className="banner banner-info" role="status">
            <div className="banner-body">
              <strong>Read-only scan allowed on system disk</strong>
              <p>
                Scanning {selectedDevice.name} only reads raw sectors and does
                not modify the drive. Any recovered files must still be written
                to a separate physical drive.
              </p>
            </div>
          </div>
        )}

        <div className="form-section">
          <div className="field-label-row">
            <span className="preset-label">File Signature Filters</span>
            <span className="muted">
              {selectedTypes.length} of {FILE_TYPE_OPTIONS.length} selected
            </span>
          </div>

          <div className="recovery-type-grid">
            {FILE_TYPE_OPTIONS.map((option) => {
              const checked = selectedTypes.includes(option.id);
              return (
                <label
                  key={option.id}
                  className={`checkbox-row recovery-type-chip ${
                    checked ? "selected" : ""
                  } ${isBusy ? "checkbox-disabled" : ""}`}
                >
                  <input
                    type="checkbox"
                    checked={checked}
                    disabled={isBusy}
                    onChange={() => toggleFileType(option.id)}
                  />
                  <span>
                    <strong>{option.label}</strong>{" "}
                    <span className="muted mono">{option.ext}</span>
                  </span>
                </label>
              );
            })}
          </div>

          <div className="preset-group">
            <span className="preset-label">Max Carved Results</span>
            <div className="preset-options">
              {MAX_RESULTS_OPTIONS.map((limit) => (
                <button
                  key={limit}
                  type="button"
                  className={`preset-btn ${maxResults === limit ? "active" : ""}`}
                  disabled={isBusy}
                  onClick={() => setMaxResults(limit)}
                >
                  {limit}
                </button>
              ))}
            </div>
          </div>
        </div>

        {scanDisabledReason && (
          <p className="muted verify-hint" role="status">
            {scanDisabledReason}
          </p>
        )}

        {scanError && (
          <div className="banner banner-error" role="alert">
            <div className="banner-body">
              <strong>Scan failed</strong>
              <p>{scanError}</p>
            </div>
          </div>
        )}

        {scanReport && (
          <div
            className={`banner ${
              scanReport.cancelled ? "banner-caution" : "banner-success"
            } verdict-banner`}
            role="status"
          >
            <div className="banner-body">
              <strong>
                {scanReport.cancelled ? "Scan Cancelled" : "Scan Complete"}
              </strong>
              {scanReport.summary && <p>{scanReport.summary}</p>}
              <div className="verdict-metrics">
                <span>
                  Scanned: <b>{formatBytes(scanReport.scannedBytes)}</b>
                </span>
                <span>
                  Carved Candidates:{" "}
                  <b>{scanReport.files.length.toLocaleString()}</b>
                </span>
                <span>
                  Elapsed: <b>{formatDuration(scanReport.elapsedMs)}</b>
                </span>
              </div>
            </div>
          </div>
        )}

        {showTelemetry && (
          <div className="verify-telemetry" aria-live="polite">
            <div className="progress-block">
              <div className="progress-header">
                <span className="progress-label">
                  {displayPhase
                    ? `${PHASE_LABELS[displayPhase]} progress`
                    : "Scan progress"}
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
                aria-label="Deleted file scan progress"
              >
                <div
                  className={`progress-fill ${
                    scanReport?.cancelled
                      ? "progress-fill-cancelled"
                      : "progress-fill-active"
                  }`}
                  style={{ width: `${displayPercent}%` }}
                />
              </div>
            </div>

            <dl className="telemetry-grid">
              <div className="summary-item">
                <dt>Scanned / Total</dt>
                <dd className="tabular-nums">
                  {formatBytes(
                    progress?.scannedBytes ?? scanReport?.scannedBytes ?? 0,
                  )}{" "}
                  /{" "}
                  {formatBytes(
                    progress?.totalBytes ??
                      selectedDevice?.reportedBytes ??
                      scanReport?.scannedBytes ??
                      0,
                  )}
                </dd>
              </div>
              <div className="summary-item">
                <dt>Files Found</dt>
                <dd className="tabular-nums">
                  {(
                    progress?.filesFound ??
                    scanReport?.files.length ??
                    0
                  ).toLocaleString()}
                </dd>
              </div>
            </dl>
          </div>
        )}
      </section>

      {scanReport && (
        <section className="panel" aria-label="Carved Files">
          <div className="panel-header">
            <div className="panel-title-group">
              <h3>Carved Files</h3>
              <span className="count-pill">
                {selectedItems.length} of {carvedFiles.length} selected
              </span>
            </div>
          </div>

          {carvedFiles.length === 0 ? (
            <div className="state-box state-empty">
              <p>No recoverable files found.</p>
              <p className="muted">
                Try enabling additional signature filters or verify the source
                device is not freshly zero-wiped.
              </p>
            </div>
          ) : (
            <>
              <div className="bench-table-wrap recovery-table-wrap">
                <table className="bench-table">
                  <thead>
                    <tr>
                      <th scope="col" className="recovery-check-col">
                        <input
                          ref={selectAllRef}
                          type="checkbox"
                          aria-label="Select all carved files"
                          checked={allFilesSelected}
                          disabled={isBusy}
                          onChange={toggleSelectAllFiles}
                        />
                      </th>
                      <th scope="col">Type</th>
                      <th scope="col">Extension</th>
                      <th scope="col">Offset</th>
                      <th scope="col">Size</th>
                      <th scope="col">Confidence</th>
                    </tr>
                  </thead>
                  <tbody>
                    {carvedFiles.map((file) => {
                      const isChecked = selectedFileIds.has(file.id);
                      return (
                        <tr key={file.id}>
                          <td className="recovery-check-col">
                            <input
                              type="checkbox"
                              aria-label={`Select ${file.fileType} at ${formatOffsetHex(file.offsetBytes)}`}
                              checked={isChecked}
                              disabled={isBusy}
                              onChange={() => toggleFileSelection(file.id)}
                            />
                          </td>
                          <td>
                            <span className="badge badge-removable">
                              {file.fileType.toUpperCase()}
                            </span>
                          </td>
                          <td className="mono">{file.extension}</td>
                          <td className="mono tabular-nums">
                            {formatOffsetHex(file.offsetBytes)}
                          </td>
                          <td className="tabular-nums">
                            {formatBytes(file.sizeBytes)}
                          </td>
                          <td>
                            <span
                              className={`badge ${getConfidenceBadgeClass(
                                file.confidence,
                              )}`}
                            >
                              {formatConfidenceLabel(file.confidence)}
                            </span>
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>

              <div className="form-section">
                <div className="banner banner-caution" role="note">
                  <div className="banner-body">
                    <strong>Output drive safety requirement</strong>
                    <p>
                      Must be on a different drive than the scanned source
                      device. Writing recovered files back onto the scanned
                      source can overwrite unrecovered clusters and is rejected.
                    </p>
                  </div>
                </div>

                <div className="recovery-extract-row">
                  <div className="preset-group recovery-output-group">
                    <label
                      className="preset-label"
                      htmlFor="recovery-output-dir"
                    >
                      Output Directory (Different Drive)
                    </label>
                    <input
                      id="recovery-output-dir"
                      type="text"
                      className="text-input mono"
                      placeholder="e.g. D:\recovered\session-01 or /mnt/backup/recovered"
                      value={outputDir}
                      disabled={isBusy}
                      onChange={(e) => setOutputDir(e.target.value)}
                    />
                    <span className="muted field-help">
                      Must be on a different drive than the scanned source
                      device.
                    </span>
                  </div>

                  <button
                    type="button"
                    className="btn-primary recovery-extract-btn"
                    disabled={!canRecover}
                    onClick={() => void handleRecoverSelected()}
                  >
                    {isExtracting
                      ? "Recovering..."
                      : `Recover Selected (${selectedItems.length})`}
                  </button>
                </div>

                {extractError && (
                  <div className="banner banner-error" role="alert">
                    <div className="banner-body">
                      <strong>Recovery failed</strong>
                      <p>{extractError}</p>
                    </div>
                  </div>
                )}

                {extractReport && (
                  <div
                    className="banner banner-success verdict-banner"
                    role="status"
                  >
                    <div className="banner-body">
                      <strong>Recovery Complete</strong>
                      {extractReport.summary && <p>{extractReport.summary}</p>}
                      <div className="verdict-metrics">
                        <span>
                          Files Recovered:{" "}
                          <b>{extractReport.recoveredCount.toLocaleString()}</b>
                        </span>
                        <span>
                          Total Written:{" "}
                          <b>{formatBytes(extractReport.totalBytesRecovered)}</b>
                        </span>
                      </div>
                      <div className="hash-detail">
                        <span className="muted">Output Directory: </span>
                        <span className="mono mono-break">
                          {extractReport.outputDir}
                        </span>
                      </div>
                      {extractReport.savedPaths.length > 0 && (
                        <ul className="recovery-saved-list mono mono-break">
                          {extractReport.savedPaths.map((savedPath) => (
                            <li key={savedPath}>{savedPath}</li>
                          ))}
                        </ul>
                      )}
                    </div>
                  </div>
                )}
              </div>
            </>
          )}
        </section>
      )}
    </div>
  );
}
