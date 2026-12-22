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
import { PathField } from "./PathField";

export type BootableMode = "windowsToGo" | "windowsInstaller";

export type FirmwareTarget = "uefiGpt" | "biosMbr";

export type BootablePhase =
  | "validating"
  | "mountingIso"
  | "partitioning"
  | "applyingImage"
  | "installingBootloader"
  | "cleanup"
  | "complete"
  | "cancelled";

export interface WindowsEdition {
  index: number;
  name: string;
  description: string;
  sizeBytes: number;
}

export interface WindowsImageInfo {
  imagePath: string;
  wimType: string;
  editions: WindowsEdition[];
}

export interface BootableWindowsRequest {
  mode: BootableMode;
  imagePath: string;
  editionIndex: number;
  firmware: FirmwareTarget;
  label: string;
  portableOsFlag: boolean;
}

export interface BootableProgressEvent {
  phase: BootablePhase;
  percent: number;
  message: string;
}

export interface BootableWindowsReport {
  deviceId: string;
  mode: BootableMode;
  firmware: FirmwareTarget;
  editionName: string | null;
  efiPartitionLabel: string;
  osPartitionLabel: string;
  elapsedMs: number;
  cancelled: boolean;
  summary: string;
}

interface BootablePanelProps {
  selectedDevice: StorageDevice | null;
  isTargetArmed: boolean;
  onRunningChange?: (running: boolean) => void;
  onOperationComplete?: () => void;
}

interface BootableModeMeta {
  id: BootableMode;
  title: string;
  pill: string;
  description: string;
}

const BOOTABLE_MODES: readonly BootableModeMeta[] = [
  {
    id: "windowsToGo",
    title: "Windows To Go (Bootable Windows OS on USB / SSD / HDD)",
    pill: "Live OS",
    description:
      "Applies a full portable Windows installation directly onto the target drive with EFI and OS partitions.",
  },
  {
    id: "windowsInstaller",
    title: "Bootable Windows Installer (Setup Drive)",
    pill: "Setup Media",
    description:
      "Prepares a bootable Windows Setup drive from an ISO, WIM, or ESD source image.",
  },
];

const FIRMWARE_OPTIONS: readonly {
  id: FirmwareTarget;
  label: string;
  description: string;
}[] = [
  {
    id: "uefiGpt",
    label: "UEFI (GPT) · Recommended",
    description:
      "Modern UEFI firmware with GPT partition table, EFI System Partition, and >2 TiB support.",
  },
  {
    id: "biosMbr",
    label: "Legacy BIOS (MBR)",
    description:
      "Legacy BIOS compatibility using an active MBR partition layout.",
  },
];

const PHASE_LABELS: Record<BootablePhase, string> = {
  validating: "Validating",
  mountingIso: "Mounting ISO",
  partitioning: "Partitioning",
  applyingImage: "Applying Image",
  installingBootloader: "Installing Bootloader",
  cleanup: "Cleanup",
  complete: "Complete",
  cancelled: "Cancelled",
};

const PHASE_BADGE_CLASSES: Record<BootablePhase, string> = {
  validating: "phase-badge-validating",
  mountingIso: "phase-badge-mountingIso",
  partitioning: "phase-badge-partitioning",
  applyingImage: "phase-badge-applyingImage",
  installingBootloader: "phase-badge-installingBootloader",
  cleanup: "phase-badge-cleanup",
  complete: "phase-badge-complete",
  cancelled: "phase-badge-cancelled",
};

const MAX_LABEL_LENGTH = 32;
const LABEL_ALLOWED_PATTERN = /^[A-Za-z0-9 _-]*$/;

function clampPercent(value: number): number {
  if (!Number.isFinite(value)) {
    return 0;
  }
  return Math.min(100, Math.max(0, value));
}

function validateVolumeLabel(label: string): string | null {
  if (!LABEL_ALLOWED_PATTERN.test(label)) {
    return "Volume label may only contain letters, numbers, spaces, '-', and '_'.";
  }
  if (label.length > MAX_LABEL_LENGTH) {
    return `Volume label cannot exceed ${MAX_LABEL_LENGTH} characters.`;
  }
  return null;
}

function getModeShortLabel(mode: BootableMode): string {
  return mode === "windowsToGo" ? "Windows To Go" : "Windows Installer";
}

function getFirmwareShortLabel(firmware: FirmwareTarget): string {
  return firmware === "uefiGpt" ? "UEFI (GPT)" : "Legacy BIOS (MBR)";
}

function getDisabledReason(
  selectedDevice: StorageDevice | null,
  isTargetArmed: boolean,
  trimmedImagePath: string,
  isEditionValid: boolean,
  labelError: string | null,
  confirmDestructive: boolean,
  isInspecting: boolean,
): string | null {
  if (!selectedDevice) {
    return "Select a target device above to create a bootable Windows disk.";
  }
  if (selectedDevice.isSystemDisk) {
    return "Blocked: creating a bootable disk erases all partitions and cannot run on a system disk.";
  }
  if (!isTargetArmed) {
    return "Unlock the disk above before creating a bootable Windows disk.";
  }
  if (trimmedImagePath.length === 0) {
    return "Enter the path to a Windows .iso, .wim, or .esd image.";
  }
  if (!isEditionValid) {
    return "Specify a valid Windows edition index (1 or greater).";
  }
  if (labelError !== null) {
    return labelError;
  }
  if (!confirmDestructive) {
    return "Confirm that you understand this operation erases all partitions on the target device.";
  }
  if (isInspecting) {
    return "Wait for image inspection to finish before starting.";
  }
  return null;
}

export function BootablePanel({
  selectedDevice,
  isTargetArmed,
  onRunningChange,
  onOperationComplete,
}: BootablePanelProps) {
  const [mode, setMode] = useState<BootableMode>("windowsToGo");
  const [imagePath, setImagePath] = useState<string>("");
  const [imageInfo, setImageInfo] = useState<WindowsImageInfo | null>(null);
  const [isInspecting, setIsInspecting] = useState<boolean>(false);
  const [inspectError, setInspectError] = useState<string | null>(null);
  const [editionIndexInput, setEditionIndexInput] = useState<string>("1");

  const [firmware, setFirmware] = useState<FirmwareTarget>("uefiGpt");
  const [label, setLabel] = useState<string>("");
  const [portableOsFlag, setPortableOsFlag] = useState<boolean>(true);
  const [confirmDestructive, setConfirmDestructive] = useState<boolean>(false);

  const [isRunning, setIsRunning] = useState<boolean>(false);
  const [isCancelling, setIsCancelling] = useState<boolean>(false);
  const [progress, setProgress] = useState<BootableProgressEvent | null>(null);
  const [report, setReport] = useState<BootableWindowsReport | null>(null);
  const [error, setError] = useState<string | null>(null);

  const mountedRef = useRef<boolean>(true);
  const activeRunIdRef = useRef<number>(0);
  const jobIdRef = useRef<string | null>(null);
  const activeInspectIdRef = useRef<number>(0);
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
      setProgress(null);
      setReport(null);
      setError(null);
      setIsCancelling(false);
    }
  }, [deviceKey]);

  // Confirmation never carries over to another disk, even while a job runs.
  useEffect(() => {
    setConfirmDestructive(false);
  }, [deviceKey]);

  useEffect(() => {
    if (!isTargetArmed) {
      setConfirmDestructive(false);
    }
  }, [isTargetArmed]);

  const trimmedImagePath = imagePath.trim();
  const parsedEditionIndex = Number(editionIndexInput);
  const isEditionValid =
    Number.isInteger(parsedEditionIndex) && parsedEditionIndex >= 1;
  const labelError = validateVolumeLabel(label);

  const hasInspectedEditions =
    imageInfo !== null && imageInfo.editions.length > 0;
  const selectedEdition = hasInspectedEditions
    ? (imageInfo.editions.find((ed) => ed.index === parsedEditionIndex) ??
      imageInfo.editions[0])
    : null;

  const isTargetGuarded =
    !selectedDevice || selectedDevice.isSystemDisk || !isTargetArmed;

  const canCreate =
    Boolean(selectedDevice) &&
    selectedDevice?.isSystemDisk === false &&
    isTargetArmed === true &&
    confirmDestructive === true &&
    trimmedImagePath.length > 0 &&
    isEditionValid &&
    labelError === null &&
    !isInspecting &&
    !isRunning;

  const disabledReason = isRunning
    ? null
    : getDisabledReason(
        selectedDevice,
        isTargetArmed,
        trimmedImagePath,
        isEditionValid,
        labelError,
        confirmDestructive,
        isInspecting,
      );

  const handleImagePathChange = (nextValue: string) => {
    setImagePath(nextValue);
    setInspectError(null);
    if (imageInfo && imageInfo.imagePath !== nextValue.trim()) {
      setImageInfo(null);
    }
  };

  const handleInspectEditions = async () => {
    if (trimmedImagePath.length === 0 || isInspecting || isRunning) {
      return;
    }

    const inspectId = ++activeInspectIdRef.current;
    setIsInspecting(true);
    setInspectError(null);

    try {
      const info = await invoke<WindowsImageInfo>("inspect_windows_image", {
        imagePath: trimmedImagePath,
      });
      if (!mountedRef.current || activeInspectIdRef.current !== inspectId) {
        return;
      }
      setImageInfo(info);
      if (info.editions.length > 0) {
        const matchesCurrent = info.editions.some(
          (ed) => ed.index === parsedEditionIndex,
        );
        if (!matchesCurrent) {
          setEditionIndexInput(String(info.editions[0].index));
        }
      }
    } catch (err) {
      if (!mountedRef.current || activeInspectIdRef.current !== inspectId) {
        return;
      }
      setImageInfo(null);
      setInspectError(
        formatErrorMessage(
          err,
          "Unable to inspect Windows image. Check the path and ensure it is a valid .iso, .wim, or .esd file.",
        ),
      );
    } finally {
      if (mountedRef.current && activeInspectIdRef.current === inspectId) {
        setIsInspecting(false);
      }
    }
  };

  const handleCreateBootableDisk = async () => {
    if (!selectedDevice || !canCreate) {
      return;
    }

    const runId = ++activeRunIdRef.current;
    const jobId = crypto.randomUUID();
    jobIdRef.current = jobId;
    isRunningRef.current = true;
    setIsRunning(true);
    setIsCancelling(false);
    setError(null);
    setReport(null);
    setProgress({
      phase: "validating",
      percent: 0,
      message: "Validating target device and Windows image...",
    });

    const channel = new Channel<BootableProgressEvent>();
    channel.onmessage = (event) => {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setProgress(event);
    };

    const request: BootableWindowsRequest = {
      mode,
      imagePath: trimmedImagePath,
      editionIndex: selectedEdition ? selectedEdition.index : parsedEditionIndex,
      firmware,
      label: label.trim(),
      portableOsFlag: mode === "windowsToGo" ? portableOsFlag : false,
    };

    try {
      const opReport = await invoke<BootableWindowsReport>(
        "create_bootable_windows_disk",
        {
          jobId,
          device: selectedDevice,
          request,
          onEvent: channel,
        },
      );
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setReport(opReport);
      setConfirmDestructive(false);
      if (!opReport.cancelled) {
        onOperationComplete?.();
      }
    } catch (err) {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setError(
        formatErrorMessage(
          err,
          "Bootable Windows disk creation failed. Check elevation, source image, and target device state.",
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

  const displayPhase: BootablePhase | null = report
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
    <section className="panel" aria-label="Bootable Windows Disk">
      <div className="panel-header">
        <div className="panel-title-group">
          <h3>Bootable disk settings</h3>
          <span className="badge badge-neutral">
            {getModeShortLabel(mode)} · {getFirmwareShortLabel(firmware)}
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

      </div>

      <div className="form-section">
        <span className="preset-label" id="bootable-mode-label">
          Target Mode
        </span>
        <div
          className="fs-grid"
          role="radiogroup"
          aria-labelledby="bootable-mode-label"
        >
          {BOOTABLE_MODES.map((opt) => {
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
                  <strong>{opt.title}</strong>
                  <span className="badge badge-removable">{opt.pill}</span>
                </div>
                <span className="muted">{opt.description}</span>
              </button>
            );
          })}
        </div>
      </div>

      <div className="preset-group">
        <label className="preset-label" htmlFor="bootable-image-path">
          Windows Image Path (.iso, .wim, .esd)
        </label>
        <PathField
          id="bootable-image-path"
          kind="openFile"
          browseLabel="Browse for Windows image"
          filters={[
            {
              name: "Windows image",
              // Installer mode only accepts .iso.
              extensions:
                mode === "windowsInstaller" ? ["iso"] : ["iso", "wim", "esd"],
            },
          ]}
          placeholder="e.g. D:\ISOs\Windows11_x64.iso or D:\sources\install.wim"
          value={imagePath}
          disabled={isRunning}
          onChange={handleImagePathChange}
        >
          <button
            type="button"
            className="btn-secondary"
            disabled={
              isRunning || isInspecting || trimmedImagePath.length === 0
            }
            onClick={() => void handleInspectEditions()}
          >
            {isInspecting ? "Inspecting..." : "Inspect Editions"}
          </button>
        </PathField>
        <span className="muted field-help">
          Select a local Windows ISO, WIM, or ESD file, then click Inspect
          Editions to list available SKUs.
        </span>
      </div>

      {inspectError && (
        <div className="banner banner-error" role="alert">
          <div className="banner-body">
            <strong>Image inspection failed</strong>
            <p>{inspectError}</p>
          </div>
        </div>
      )}

      <div className="format-controls-grid">
        <div className="preset-group">
          <div className="field-label-row">
            <label
              className="preset-label"
              htmlFor={
                hasInspectedEditions
                  ? "bootable-edition-select"
                  : "bootable-edition-index"
              }
            >
              Windows Edition
            </label>
            {imageInfo && (
              <span className="badge badge-neutral">
                {imageInfo.wimType || "WIM"} · {imageInfo.editions.length}{" "}
                {imageInfo.editions.length === 1 ? "edition" : "editions"}
              </span>
            )}
          </div>

          {hasInspectedEditions ? (
            <>
              <select
                id="bootable-edition-select"
                className="select-input"
                value={String(selectedEdition?.index ?? parsedEditionIndex)}
                disabled={isRunning}
                onChange={(e) => setEditionIndexInput(e.target.value)}
              >
                {imageInfo.editions.map((ed) => (
                  <option key={ed.index} value={String(ed.index)}>
                    {ed.index} — {ed.name} ({formatBytes(ed.sizeBytes)})
                  </option>
                ))}
              </select>
              {selectedEdition && (
                <span className="muted field-help">
                  {selectedEdition.description
                    ? `${selectedEdition.description} (${formatBytes(selectedEdition.sizeBytes)})`
                    : `Installed image size: ${formatBytes(selectedEdition.sizeBytes)}`}
                </span>
              )}
            </>
          ) : (
            <>
              <input
                id="bootable-edition-index"
                type="number"
                min={1}
                step={1}
                className={`text-input tabular-nums ${
                  !isEditionValid ? "text-input-error" : ""
                }`}
                value={editionIndexInput}
                disabled={isRunning}
                onChange={(e) => setEditionIndexInput(e.target.value)}
                aria-invalid={!isEditionValid}
              />
              <span
                className={!isEditionValid ? "field-error" : "muted field-help"}
              >
                {!isEditionValid
                  ? "Edition index must be a whole number of 1 or greater."
                  : imageInfo && imageInfo.editions.length === 0
                    ? "No editions returned from inspection; enter the edition index manually."
                    : "Manual index fallback (default: 1). Click Inspect Editions above to populate a dropdown."}
              </span>
            </>
          )}
        </div>

        <div className="preset-group">
          <span className="preset-label" id="bootable-firmware-label">
            Firmware Target
          </span>
          <div
            className="preset-options"
            role="group"
            aria-labelledby="bootable-firmware-label"
          >
            {FIRMWARE_OPTIONS.map((opt) => (
              <button
                key={opt.id}
                type="button"
                className={
                  firmware === opt.id ? "preset-btn active" : "preset-btn"
                }
                aria-pressed={firmware === opt.id}
                disabled={isRunning}
                onClick={() => setFirmware(opt.id)}
              >
                {opt.label}
              </button>
            ))}
          </div>
          <span className="muted field-help">
            {
              (
                FIRMWARE_OPTIONS.find((opt) => opt.id === firmware) ??
                FIRMWARE_OPTIONS[0]
              ).description
            }
          </span>
        </div>

        <div className="preset-group">
          <div className="field-label-row">
            <label className="preset-label" htmlFor="bootable-volume-label">
              Volume Label
            </label>
            <span
              className={`field-counter tabular-nums ${
                label.length > MAX_LABEL_LENGTH
                  ? "field-counter-error"
                  : "muted"
              }`}
            >
              {label.length} / {MAX_LABEL_LENGTH}
            </span>
          </div>
          <input
            id="bootable-volume-label"
            type="text"
            className={`text-input ${labelError ? "text-input-error" : ""}`}
            placeholder={
              mode === "windowsToGo"
                ? "Optional (e.g. WINTOGO)"
                : "Optional (e.g. WINSETUP)"
            }
            value={label}
            disabled={isRunning}
            onChange={(e) => setLabel(e.target.value)}
            aria-invalid={labelError !== null}
            aria-describedby="bootable-label-help"
          />
          <span
            id="bootable-label-help"
            className={labelError ? "field-error" : "muted field-help"}
          >
            {labelError ??
              "Allowed: letters, numbers, spaces, '-', and '_' (leave blank for default)."}
          </span>
        </div>
      </div>

      <div className="format-checks">
        {mode === "windowsToGo" && (
          <label className="checkbox-row">
            <input
              type="checkbox"
              checked={portableOsFlag}
              disabled={isRunning}
              onChange={(e) => setPortableOsFlag(e.target.checked)}
            />
            <span>
              <strong>Set Portable OS Flag (Windows To Go)</strong>{" "}
              <span className="muted">
                — marks the Windows installation as a portable OS for booting
                across host hardware
              </span>
            </span>
          </label>
        )}

        <label
          className={`checkbox-row checkbox-destructive ${
            isTargetGuarded ? "checkbox-disabled" : ""
          }`}
        >
          <input
            type="checkbox"
            checked={confirmDestructive}
            disabled={isRunning || isTargetGuarded}
            onChange={(e) => setConfirmDestructive(e.target.checked)}
          />
          <span>
            I understand this erases all partitions on{" "}
            <strong>{selectedDevice?.name || "the selected device"}</strong>
          </span>
        </label>
      </div>

      <div className="action-bar">
        {isRunning && (
          <button
            type="button"
            className="btn-secondary"
            disabled={isCancelling}
            onClick={() => void handleCancel()}
          >
            {isCancelling ? "Cancelling..." : "Cancel"}
          </button>
        )}
        <button
          type="button"
          className="btn-danger"
          disabled={!canCreate}
          onClick={() => void handleCreateBootableDisk()}
        >
          {isRunning
            ? "Creating Bootable Disk..."
            : "Create Bootable Disk"}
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
            <strong>Bootable disk creation failed</strong>
            <p>{error}</p>
          </div>
        </div>
      )}

      {report && (
        <div
          className={`banner ${
            report.cancelled ? "banner-caution" : "banner-success"
          } verdict-banner`}
          role="status"
        >
          <div className="banner-body">
            <div className="result-banner-title">
              <strong>
                {report.cancelled
                  ? "Bootable Disk Creation Cancelled"
                  : "Bootable Windows Disk Ready"}
              </strong>
              <span className="badge badge-neutral">
                {getModeShortLabel(report.mode)}
              </span>
              <span className="badge badge-neutral">
                {getFirmwareShortLabel(report.firmware)}
              </span>
            </div>
            {report.summary && <p>{report.summary}</p>}
            <div className="verdict-metrics">
              <span>
                Device: <b className="mono">{report.deviceId}</b>
              </span>
              {report.editionName && (
                <span>
                  Edition: <b>{report.editionName}</b>
                </span>
              )}
              <span>
                EFI Partition: <b>{report.efiPartitionLabel || "—"}</b>
              </span>
              <span>
                OS Partition: <b>{report.osPartitionLabel || "—"}</b>
              </span>
              <span>
                Elapsed: <b>{formatDuration(report.elapsedMs)}</b>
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
                  : "Progress"}
              </span>
              <ProgressPercent value={displayPercent} running={isRunning} />
            </div>
            <div
              className="progress-track"
              role="progressbar"
              aria-valuemin={0}
              aria-valuemax={100}
              aria-valuenow={Math.round(displayPercent)}
              aria-label="Bootable Windows disk creation progress"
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

          {(progress?.message || report?.summary) && (
            <div className="telemetry-current-path">
              <span className="telemetry-current-path-label">Status</span>
              <span className="bootable-status-message">
                {progress?.message || report?.summary}
              </span>
            </div>
          )}
        </div>
      )}
    </section>
  );
}
