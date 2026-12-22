import { useEffect, useMemo, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import type { PlatformCapabilities, StorageDevice } from "../App";
import { deviceIdentityKey } from "../utils/deviceIdentity";
import {
  formatBytes,
  formatDuration,
  formatErrorMessage,
} from "../utils/format";
import { ProgressPercent } from "./ProgressPercent";

export type FilesystemType =
  | "fat32"
  | "exfat"
  | "ntfs"
  | "ext4"
  | "btrfs"
  | "xfs";

export type PartitionScheme = "gpt" | "mbr";

export interface FormatRequest {
  filesystem: FilesystemType;
  label: string;
  quickFormat: boolean;
  clusterSizeBytes: number | null;
  partitionScheme: PartitionScheme;
}

export interface OperationResult {
  success: boolean;
  deviceId: string;
  summary: string;
  details: string;
  usedWslBridge: boolean;
}

export interface FormatProgressEvent {
  phase: "partitioning" | "formatting";
  // Null when there is nothing to measure, as in a quick format.
  percent: number | null;
  processedBytes: number;
  totalBytes: number;
  throughputMbPerSec: number;
}

interface FormatPanelProps {
  selectedDevice: StorageDevice | null;
  isTargetArmed: boolean;
  caps: PlatformCapabilities | null;
  onRunningChange?: (running: boolean) => void;
  onOperationComplete?: () => void;
}

interface FilesystemOptionMeta {
  id: FilesystemType;
  label: string;
  maxLabelLength: number;
  isLinuxFs: boolean;
  description: string;
}

const FILESYSTEM_OPTIONS: readonly FilesystemOptionMeta[] = [
  {
    id: "fat32",
    label: "FAT32",
    maxLabelLength: 11,
    isLinuxFs: false,
    description: "Universal compatibility (supports >32 GB volumes)",
  },
  {
    id: "exfat",
    label: "exFAT",
    maxLabelLength: 15,
    isLinuxFs: false,
    description: "Cross-platform flash storage with >4 GB file support",
  },
  {
    id: "ntfs",
    label: "NTFS",
    maxLabelLength: 32,
    isLinuxFs: false,
    description: "Windows native journaling filesystem",
  },
  {
    id: "ext4",
    label: "ext4",
    maxLabelLength: 16,
    isLinuxFs: true,
    description: "Linux standard journaling filesystem",
  },
  {
    id: "btrfs",
    label: "btrfs",
    maxLabelLength: 16,
    isLinuxFs: true,
    description: "Linux Copy-on-Write filesystem with snapshots",
  },
  {
    id: "xfs",
    label: "xfs",
    maxLabelLength: 12,
    isLinuxFs: true,
    description: "Linux high-performance journaling filesystem",
  },
];

const CLUSTER_SIZE_OPTIONS: readonly { label: string; value: number | null }[] =
  [
    { label: "Default", value: null },
    { label: "4 KB", value: 4096 },
    { label: "16 KB", value: 16384 },
    { label: "32 KB", value: 32768 },
    { label: "64 KB", value: 65536 },
  ];

const LABEL_ALLOWED_PATTERN = /^[A-Za-z0-9 _-]*$/;

function validateVolumeLabel(
  label: string,
  meta: FilesystemOptionMeta,
): string | null {
  if (!LABEL_ALLOWED_PATTERN.test(label)) {
    return "Volume label may only contain letters, numbers, spaces, '-', and '_'.";
  }
  if (label.length > meta.maxLabelLength) {
    return `Volume label for ${meta.label} cannot exceed ${meta.maxLabelLength} characters.`;
  }
  return null;
}

function getDisabledReason(
  selectedDevice: StorageDevice | null,
  isTargetArmed: boolean,
  isFsSupported: boolean,
  labelError: string | null,
  confirmFormat: boolean,
): string | null {
  if (!selectedDevice) {
    return "Select a target device above to format.";
  }
  if (selectedDevice.isSystemDisk) {
    return "Blocked: formatting erases all data and cannot run on a system disk.";
  }
  if (!isTargetArmed) {
    return "Unlock the disk above before formatting.";
  }
  if (!isFsSupported) {
    return "Selected filesystem is not supported on this host.";
  }
  if (labelError !== null) {
    return labelError;
  }
  if (!confirmFormat) {
    return "Confirm that you understand formatting erases all data on the target device.";
  }
  return null;
}

export function FormatPanel({
  selectedDevice,
  isTargetArmed,
  caps,
  onRunningChange,
  onOperationComplete,
}: FormatPanelProps) {
  const [filesystem, setFilesystem] = useState<FilesystemType>("exfat");
  const [label, setLabel] = useState<string>("");
  const [partitionScheme, setPartitionScheme] =
    useState<PartitionScheme>("gpt");
  const [quickFormat, setQuickFormat] = useState<boolean>(true);
  const [clusterSizeBytes, setClusterSizeBytes] = useState<number | null>(null);
  const [confirmFormat, setConfirmFormat] = useState<boolean>(false);
  const [isRunning, setIsRunning] = useState<boolean>(false);
  const [result, setResult] = useState<OperationResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [progress, setProgress] = useState<FormatProgressEvent | null>(null);
  const [elapsedSeconds, setElapsedSeconds] = useState<number>(0);

  const mountedRef = useRef<boolean>(true);
  const isRunningRef = useRef<boolean>(false);
  const progressRef = useRef<HTMLDivElement>(null);
  const activeRunIdRef = useRef<number>(0);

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
    if (!isRunning) {
      return;
    }
    progressRef.current?.scrollIntoView({ block: "nearest" });
    const startedAt = Date.now();
    setElapsedSeconds(0);
    const timer = window.setInterval(
      () => setElapsedSeconds(Math.floor((Date.now() - startedAt) / 1000)),
      1000,
    );
    return () => window.clearInterval(timer);
  }, [isRunning]);

  const deviceKey = selectedDevice
    ? deviceIdentityKey(selectedDevice)
    : null;

  useEffect(() => {
    // Results survive the disk being unplugged; picking another one clears them.
    if (!isRunningRef.current && deviceKey !== null) {
      setResult(null);
      setError(null);
    }
  }, [deviceKey]);

  // Confirmation never carries over to another disk, even while a job runs.
  useEffect(() => {
    setConfirmFormat(false);
  }, [deviceKey]);

  useEffect(() => {
    if (!isTargetArmed) {
      setConfirmFormat(false);
    }
  }, [isTargetArmed]);

  const supportedSet = useMemo(() => {
    if (!caps) {
      return null;
    }
    return new Set(caps.supportedFilesystems.map((fs) => fs.toLowerCase()));
  }, [caps]);

  const isFsSupported = (fs: FilesystemType): boolean => {
    if (!supportedSet) {
      return true;
    }
    return supportedSet.has(fs);
  };

  useEffect(() => {
    if (supportedSet && !supportedSet.has(filesystem)) {
      const firstSupported = FILESYSTEM_OPTIONS.find((opt) =>
        supportedSet.has(opt.id),
      );
      if (firstSupported) {
        setFilesystem(firstSupported.id);
      }
    }
  }, [supportedSet, filesystem]);

  const isWindows = caps?.os === "windows";
  const hasDisabledLinuxFsOnWindows =
    isWindows &&
    FILESYSTEM_OPTIONS.some((opt) => opt.isLinuxFs && !isFsSupported(opt.id));

  const selectedFsMeta =
    FILESYSTEM_OPTIONS.find((opt) => opt.id === filesystem) ??
    FILESYSTEM_OPTIONS[0];
  const labelError = validateVolumeLabel(label, selectedFsMeta);
  const selectedFsSupported = isFsSupported(filesystem);

  const canFormat =
    Boolean(selectedDevice) &&
    selectedDevice?.isSystemDisk === false &&
    isTargetArmed === true &&
    confirmFormat === true &&
    selectedFsSupported &&
    labelError === null &&
    !isRunning;

  const disabledReason = isRunning
    ? null
    : getDisabledReason(
        selectedDevice,
        isTargetArmed,
        selectedFsSupported,
        labelError,
        confirmFormat,
      );

  const handleFormat = async () => {
    if (!selectedDevice || !canFormat) {
      return;
    }

    const runId = ++activeRunIdRef.current;
    isRunningRef.current = true;
    setIsRunning(true);
    setError(null);
    setResult(null);
    setProgress(null);

    const onEvent = new Channel<FormatProgressEvent>();
    onEvent.onmessage = (event) => {
      if (mountedRef.current && activeRunIdRef.current === runId) {
        setProgress(event);
      }
    };

    const request: FormatRequest = {
      filesystem,
      label,
      quickFormat,
      clusterSizeBytes,
      partitionScheme,
    };

    try {
      const opResult = await invoke<OperationResult>("format_storage_device", {
        device: selectedDevice,
        request,
        onEvent,
      });
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setResult(opResult);
      setConfirmFormat(false);
      onOperationComplete?.();
    } catch (err) {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setError(
        formatErrorMessage(
          err,
          "Format operation failed. Check device lock state and elevation status.",
        ),
      );
    } finally {
      if (activeRunIdRef.current === runId) {
        isRunningRef.current = false;
        if (mountedRef.current) {
          setIsRunning(false);
        }
      }
    }
  };

  const percent = progress?.percent ?? null;

  return (
    <section className="panel" aria-label="Format Device">
      <div className="panel-header">
        <div className="panel-title-group">
          <h3>Format settings</h3>
          <span className="badge badge-neutral">
            {selectedFsMeta.label} · {partitionScheme.toUpperCase()}
          </span>
        </div>

      </div>

      <div className="form-section">
        <span className="preset-label" id="fs-grid-label">
          Target Filesystem
        </span>
        <div
          className="fs-grid"
          role="radiogroup"
          aria-labelledby="fs-grid-label"
        >
          {FILESYSTEM_OPTIONS.map((opt) => {
            const supported = isFsSupported(opt.id);
            const isSelected = filesystem === opt.id;
            const classes = [
              "fs-option",
              isSelected ? "selected" : "",
              !supported ? "fs-option-disabled" : "",
            ]
              .filter(Boolean)
              .join(" ");

            return (
              <button
                key={opt.id}
                type="button"
                role="radio"
                aria-checked={isSelected}
                className={classes}
                disabled={isRunning || !supported}
                title={
                  !supported && isWindows && opt.isLinuxFs
                    ? "Install WSL 2 to format Linux filesystems on Windows"
                    : !supported
                      ? `${opt.label} is unavailable on this host`
                      : opt.description
                }
                onClick={() => {
                  if (supported && !isRunning) {
                    setFilesystem(opt.id);
                  }
                }}
              >
                <div className="fs-option-top">
                  <strong>{opt.label}</strong>
                  <div className="fs-option-pills">
                    {isWindows && opt.isLinuxFs && (
                      <span className="pill-wsl">via WSL 2</span>
                    )}
                    {!supported && (
                      <span className="pill-unavailable">Unavailable</span>
                    )}
                  </div>
                </div>
                <span className="muted">{opt.description}</span>
                <span className="fs-option-limit muted">
                  Max label: {opt.maxLabelLength} chars
                </span>
              </button>
            );
          })}
        </div>

        {hasDisabledLinuxFsOnWindows && (
          <p className="muted verify-hint" role="status">
            Install WSL 2 to format Linux filesystems on Windows.
          </p>
        )}
      </div>

      <div className="format-controls-grid">
        <div className="preset-group">
          <div className="field-label-row">
            <label className="preset-label" htmlFor="format-volume-label">
              Volume Label
            </label>
            <span
              className={`field-counter tabular-nums ${
                label.length > selectedFsMeta.maxLabelLength
                  ? "field-counter-error"
                  : "muted"
              }`}
            >
              {label.length} / {selectedFsMeta.maxLabelLength}
            </span>
          </div>
          <input
            id="format-volume-label"
            type="text"
            className={`text-input ${labelError ? "text-input-error" : ""}`}
            placeholder={`Optional (max ${selectedFsMeta.maxLabelLength} chars)`}
            value={label}
            disabled={isRunning}
            onChange={(e) => setLabel(e.target.value)}
            aria-invalid={labelError !== null}
            aria-describedby="format-label-help"
          />
          <span
            id="format-label-help"
            className={labelError ? "field-error" : "muted field-help"}
          >
            {labelError ??
              "Allowed: letters, numbers, spaces, '-', and '_'."}
          </span>
        </div>

        <div className="preset-group">
          <span className="preset-label" id="scheme-label">
            Partition Scheme
          </span>
          <div
            className="preset-options"
            role="group"
            aria-labelledby="scheme-label"
          >
            {(["gpt", "mbr"] as const).map((scheme) => (
              <button
                key={scheme}
                type="button"
                className={
                  partitionScheme === scheme
                    ? "preset-btn active"
                    : "preset-btn"
                }
                aria-pressed={partitionScheme === scheme}
                disabled={isRunning}
                onClick={() => setPartitionScheme(scheme)}
              >
                {scheme.toUpperCase()}
              </button>
            ))}
          </div>
          <span className="muted field-help">
            {partitionScheme === "gpt"
              ? "GUID Partition Table — modern standard (>2 TB support)."
              : "Master Boot Record — legacy BIOS & older media compatibility."}
          </span>
        </div>

        <div className="preset-group">
          <label className="preset-label" htmlFor="format-cluster-size">
            Cluster / Allocation Unit Size
          </label>
          <select
            id="format-cluster-size"
            className="select-input"
            value={clusterSizeBytes === null ? "" : String(clusterSizeBytes)}
            disabled={isRunning}
            onChange={(e) => {
              const raw = e.target.value;
              setClusterSizeBytes(raw === "" ? null : Number(raw));
            }}
          >
            {CLUSTER_SIZE_OPTIONS.map((opt) => (
              <option
                key={opt.label}
                value={opt.value === null ? "" : String(opt.value)}
              >
                {opt.label}
              </option>
            ))}
          </select>
          <span className="muted field-help">
            Default lets the formatter choose an aligned allocation unit size.
          </span>
        </div>
      </div>

      <div className="format-checks">
        <label className="checkbox-row">
          <input
            type="checkbox"
            checked={quickFormat}
            disabled={isRunning}
            onChange={(e) => setQuickFormat(e.target.checked)}
          />
          <span>
            <strong>Quick Format</strong>{" "}
            <span className="muted">
              — write new filesystem structures without zero-filling all sectors
            </span>
          </span>
        </label>

        <label
          className={`checkbox-row checkbox-destructive ${
            !selectedDevice || selectedDevice.isSystemDisk || !isTargetArmed
              ? "checkbox-disabled"
              : ""
          }`}
        >
          <input
            type="checkbox"
            checked={confirmFormat}
            disabled={
              isRunning ||
              !selectedDevice ||
              selectedDevice.isSystemDisk ||
              !isTargetArmed
            }
            onChange={(e) => setConfirmFormat(e.target.checked)}
          />
          <span>
            I understand formatting erases all data on{" "}
            <strong>{selectedDevice?.name || "the selected device"}</strong>
          </span>
        </label>
      </div>

      <div className="action-bar">
        <button
          type="button"
          className="btn-danger"
          disabled={!canFormat}
          onClick={() => void handleFormat()}
        >
          {isRunning ? "Formatting..." : "Format Device"}
        </button>
        {disabledReason && (
          <p className="muted verify-hint" role="status">
            {disabledReason}
          </p>
        )}
      </div>

      {isRunning && (
        <div className="verify-telemetry" ref={progressRef}>
          <div className="progress-block">
            <div className="progress-header">
              <span className="progress-label" role="status">
                {progress?.phase === "formatting"
                  ? "Formatting the disk"
                  : "Preparing the disk"}
              </span>
              {percent !== null && <ProgressPercent value={percent} running />}
            </div>
            <div
              className="progress-track"
              role="progressbar"
              aria-valuemin={0}
              aria-valuemax={100}
              aria-valuenow={percent === null ? undefined : Math.round(percent)}
              aria-label="Format progress"
            >
              <div
                className={`progress-fill progress-fill-active ${
                  percent === null ? "progress-fill-waiting" : ""
                }`}
                style={percent === null ? undefined : { width: `${percent}%` }}
              />
            </div>
          </div>
          <dl className="telemetry-grid">
            {progress !== null && percent !== null && (
              <>
                <div className="summary-item">
                  <dt>Processed / Total</dt>
                  <dd className="tabular-nums">
                    {formatBytes(progress.processedBytes)} /{" "}
                    {formatBytes(progress.totalBytes)}
                  </dd>
                </div>
                <div className="summary-item">
                  <dt>Speed</dt>
                  <dd className="tabular-nums">
                    {progress.throughputMbPerSec.toFixed(1)} MB/s
                  </dd>
                </div>
              </>
            )}
            <div className="summary-item">
              <dt>Time elapsed</dt>
              <dd className="tabular-nums">
                {elapsedSeconds < 60
                  ? `${elapsedSeconds} s`
                  : formatDuration(elapsedSeconds * 1000)}
              </dd>
            </div>
          </dl>
          <p className="muted verify-hint">
            Keep the disk plugged in until this finishes. Formatting can't be
            cancelled.
          </p>
        </div>
      )}

      {error && (
        <div className="banner banner-error" role="alert">
          <div className="banner-body">
            <strong>Format error</strong>
            <p>{error}</p>
          </div>
        </div>
      )}

      {result && (
        <div
          className={`banner ${
            result.success ? "banner-success" : "banner-error"
          } verdict-banner`}
          role={result.success ? "status" : "alert"}
        >
          <div className="banner-body">
            <div className="result-banner-title">
              <strong>
                {result.success ? "Format Complete" : "Format Failed"}
              </strong>
              <span
                className={`badge ${
                  result.usedWslBridge ? "badge-wsl-available" : "badge-neutral"
                }`}
              >
                {result.usedWslBridge
                  ? "WSL 2 Bridge Used"
                  : "Native Host Formatter"}
              </span>
            </div>
            <p>{result.summary}</p>
            {result.details && <p className="mono">{result.details}</p>}
          </div>
        </div>
      )}
    </section>
  );
}
