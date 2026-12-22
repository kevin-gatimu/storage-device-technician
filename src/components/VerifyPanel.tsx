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
import { verifyReportModel, type ReportModel } from "../utils/reportExport";
import { ReportExport } from "./ReportExport";

export type VerifyMode = "fastProbe" | "fullSurface";

export type VerifyPhase =
  | "probing"
  | "writing"
  | "verifying"
  | "complete"
  | "cancelled";

export type SectorHealth =
  | "untested"
  | "written"
  | "healthy"
  | "slow"
  | "corrupted"
  | "wraparound";

export interface VerifyProgressEvent {
  phase: VerifyPhase;
  percent: number;
  processedBytes: number;
  totalBytes: number;
  throughputMbPerSec: number;
  usableBytesEstimate: number;
  corruptedBlocks: number;
  heatmap: SectorHealth[];
}

export interface VerifyReport {
  deviceId: string;
  mode: VerifyMode;
  reportedBytes: number;
  usableBytes: number;
  isFakeOrFaulty: boolean;
  wraparoundDetected: boolean;
  corruptedBlocks: number;
  slowBlocks: number;
  avgWriteMbPerSec: number;
  avgReadMbPerSec: number;
  elapsedMs: number;
  cancelled: boolean;
  summary: string;
  heatmap: SectorHealth[];
}

interface VerifyPanelProps {
  selectedDevice: StorageDevice | null;
  isTargetArmed: boolean;
  onRunningChange?: (running: boolean) => void;
}

const DEFAULT_HEATMAP_CELLS = 64;
const IDLE_HEATMAP: readonly SectorHealth[] = Array.from(
  { length: DEFAULT_HEATMAP_CELLS },
  () => "untested",
);

const PHASE_LABELS: Record<VerifyPhase, string> = {
  probing: "Probing",
  writing: "Writing",
  verifying: "Verifying",
  complete: "Complete",
  cancelled: "Cancelled",
};

const SECTOR_HEALTH_META: Record<
  SectorHealth,
  { label: string; className: string }
> = {
  untested: { label: "Untested", className: "heatmap-cell-untested" },
  written: { label: "Written", className: "heatmap-cell-written" },
  healthy: { label: "Healthy", className: "heatmap-cell-healthy" },
  slow: { label: "Slow", className: "heatmap-cell-slow" },
  corrupted: { label: "Corrupted", className: "heatmap-cell-corrupted" },
  wraparound: { label: "Wrap-around", className: "heatmap-cell-wraparound" },
};

const LEGEND_ORDER: readonly SectorHealth[] = [
  "untested",
  "written",
  "healthy",
  "slow",
  "corrupted",
  "wraparound",
];

function clampPercent(value: number): number {
  if (!Number.isFinite(value)) {
    return 0;
  }
  return Math.min(100, Math.max(0, value));
}

function getDisabledReason(
  selectedDevice: StorageDevice | null,
  isTargetArmed: boolean,
): string | null {
  if (!selectedDevice) {
    return "Select a target device above to run capacity verification.";
  }
  if (selectedDevice.isSystemDisk) {
    return "Blocked: verification writes test patterns and cannot run on a system disk.";
  }
  if (!isTargetArmed) {
    return "Unlock the disk above before starting destructive write verification.";
  }
  return null;
}

export function VerifyPanel({
  selectedDevice,
  isTargetArmed,
  onRunningChange,
}: VerifyPanelProps) {
  const [mode, setMode] = useState<VerifyMode>("fastProbe");
  const [isRunning, setIsRunning] = useState<boolean>(false);
  const [isCancelling, setIsCancelling] = useState<boolean>(false);
  const [progress, setProgress] = useState<VerifyProgressEvent | null>(null);
  const [report, setReport] = useState<VerifyReport | null>(null);
  const [error, setError] = useState<string | null>(null);

  const [exportModel, setExportModel] = useState<ReportModel | null>(null);

  const mountedRef = useRef<boolean>(true);
  const activeRunIdRef = useRef<number>(0);
  const jobIdRef = useRef<string | null>(null);
  const isRunningRef = useRef<boolean>(false);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    onRunningChange?.(isRunning);
  }, [isRunning, onRunningChange]);

  const deviceKey = selectedDevice
    ? deviceIdentityKey(selectedDevice)
    : null;

  useEffect(() => {
    // Results survive the disk being unplugged; picking another one clears them.
    if (!isRunningRef.current && deviceKey !== null) {
      setExportModel(null);
      setProgress(null);
      setReport(null);
      setError(null);
      setIsCancelling(false);
    }
  }, [deviceKey]);

  const canStart =
    Boolean(selectedDevice) &&
    selectedDevice?.isSystemDisk === false &&
    isTargetArmed === true &&
    !isRunning;

  const disabledReason = isRunning
    ? null
    : getDisabledReason(selectedDevice, isTargetArmed);

  const handleStart = async () => {
    if (!selectedDevice || selectedDevice.isSystemDisk || !isTargetArmed || isRunning) {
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
    setExportModel(null);
    const run = { device: selectedDevice, startedAt: new Date() };
    setProgress({
      phase: mode === "fastProbe" ? "probing" : "writing",
      percent: 0,
      processedBytes: 0,
      totalBytes: selectedDevice.reportedBytes,
      throughputMbPerSec: 0,
      usableBytesEstimate: selectedDevice.reportedBytes,
      corruptedBlocks: 0,
      heatmap: [...IDLE_HEATMAP],
    });

    const channel = new Channel<VerifyProgressEvent>();
    channel.onmessage = (event) => {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setProgress(event);
    };

    try {
      const result = await invoke<VerifyReport>("start_verify_device", {
        jobId,
        device: selectedDevice,
        mode,
        onEvent: channel,
      });
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setReport(result);
      setExportModel(verifyReportModel(run, mode, result, null));
    } catch (err) {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      const message = formatErrorMessage(
        err,
        "Verification failed. Check device permissions and elevation status.",
      );
      setError(message);
      setExportModel(verifyReportModel(run, mode, null, message));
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

  const displayHeatmap: readonly SectorHealth[] =
    report?.heatmap && report.heatmap.length > 0
      ? report.heatmap
      : progress?.heatmap && progress.heatmap.length > 0
        ? progress.heatmap
        : IDLE_HEATMAP;

  const displayPhase: VerifyPhase | null = report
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
    <section className="panel" aria-label="Fake Capacity & Surface Verify">
      <div className="panel-header">
        <div className="panel-title-group">
          <h3>Check settings</h3>
          {displayPhase && (
            <span
              className={`badge phase-badge phase-badge-${displayPhase}`}
              data-phase={displayPhase}
            >
              {PHASE_LABELS[displayPhase]}
            </span>
          )}
        </div>

      </div>

      <fieldset className="mode-selector" disabled={isRunning}>
        <legend className="sr-only">Verification mode</legend>
        <label
          className={`mode-option ${mode === "fastProbe" ? "selected" : ""}`}
        >
          <input
            type="radio"
            name="verify-mode"
            value="fastProbe"
            checked={mode === "fastProbe"}
            onChange={() => setMode("fastProbe")}
            disabled={isRunning}
          />
          <div className="mode-option-content">
            <strong>Fast Probe</strong>
            <span className="muted">
              Completes in seconds — detects fake capacity wrap-around or drops
              via binary search.
            </span>
          </div>
        </label>

        <label
          className={`mode-option ${mode === "fullSurface" ? "selected" : ""}`}
        >
          <input
            type="radio"
            name="verify-mode"
            value="fullSurface"
            checked={mode === "fullSurface"}
            onChange={() => setMode("fullSurface")}
            disabled={isRunning}
          />
          <div className="mode-option-content">
            <strong>Full Surface Verify</strong>
            <span className="muted">
              Writes and verifies every sector across the full reported
              capacity.
            </span>
          </div>
        </label>
      </fieldset>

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
          className="btn-danger"
          onClick={() => void handleStart()}
          disabled={!canStart}
        >
          {isRunning ? "Verifying..." : "Start Verification"}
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
            <strong>Verification error</strong>
            <p>{error}</p>
          </div>
        </div>
      )}

      {report && (
        <VerdictBanner report={report} />
      )}

      {exportModel && !isRunning && <ReportExport model={exportModel} />}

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
              aria-label="Verification progress"
            >
              <div
                className={`progress-fill ${
                  report?.isFakeOrFaulty
                    ? "progress-fill-error"
                    : report?.cancelled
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
                  report && !isRunning
                    ? report.reportedBytes
                    : (progress?.processedBytes ?? 0),
                )}{" "}
                /{" "}
                {formatBytes(
                  report && !isRunning
                    ? report.reportedBytes
                    : (progress?.totalBytes ?? 0),
                )}
              </dd>
            </div>
            <div className="summary-item">
              <dt>Live Throughput</dt>
              <dd className="tabular-nums">
                {(report && !isRunning
                  ? Math.max(report.avgReadMbPerSec, report.avgWriteMbPerSec)
                  : (progress?.throughputMbPerSec ?? 0)
                ).toFixed(1)}{" "}
                MB/s
              </dd>
            </div>
            <div className="summary-item">
              <dt>Est. Usable Capacity</dt>
              <dd className="tabular-nums">
                {formatBytes(
                  report?.usableBytes ?? progress?.usableBytesEstimate ?? 0,
                )}
              </dd>
            </div>
            <div className="summary-item">
              <dt>Corrupted Blocks</dt>
              <dd className="tabular-nums">
                {(
                  report?.corruptedBlocks ??
                  progress?.corruptedBlocks ??
                  0
                ).toLocaleString()}
              </dd>
            </div>
          </dl>
        </div>
      )}

      <div className="heatmap-section">
        <div className="heatmap-header">
          <h4>Sector Health Heatmap</h4>
          <ul className="heatmap-legend" aria-label="Sector health legend">
            {LEGEND_ORDER.map((state) => (
              <li key={state} className="heatmap-legend-item">
                <span
                  className={`heatmap-swatch ${SECTOR_HEALTH_META[state].className}`}
                  aria-hidden="true"
                />
                <span>{SECTOR_HEALTH_META[state].label}</span>
              </li>
            ))}
          </ul>
        </div>

        <div
          className="heatmap-grid"
          role="img"
          aria-label={`Sector health heatmap across ${displayHeatmap.length} regions`}
        >
          {displayHeatmap.map((cell, index) => {
            const meta =
              SECTOR_HEALTH_META[cell] ?? SECTOR_HEALTH_META.untested;
            const title = `Region ${index + 1}/${displayHeatmap.length}: ${meta.label}`;
            return (
              <span
                key={index}
                className={`heatmap-cell ${meta.className}`}
                title={title}
                aria-label={title}
              />
            );
          })}
        </div>
      </div>
    </section>
  );
}

function VerdictBanner({ report }: { report: VerifyReport }) {
  if (report.isFakeOrFaulty) {
    return (
      <div className="banner banner-error verdict-banner" role="alert">
        <div className="banner-body">
          <strong>Fake or Faulty Drive Detected</strong>
          <p>{report.summary}</p>
          <div className="verdict-metrics">
            <span>
              Reported: <b>{formatBytes(report.reportedBytes)}</b>
            </span>
            <span>
              Real Usable: <b>{formatBytes(report.usableBytes)}</b>
            </span>
            <span>
              Wrap-around: <b>{report.wraparoundDetected ? "Yes" : "No"}</b>
            </span>
            <span>
              Corrupted Blocks: <b>{report.corruptedBlocks.toLocaleString()}</b>
            </span>
            <span>
              Slow Blocks: <b>{report.slowBlocks.toLocaleString()}</b>
            </span>
            <span>
              Elapsed: <b>{formatDuration(report.elapsedMs)}</b>
            </span>
          </div>
        </div>
      </div>
    );
  }

  if (report.cancelled) {
    return (
      <div className="banner banner-caution verdict-banner" role="status">
        <div className="banner-body">
          <strong>Verification Cancelled</strong>
          <p>
            {report.summary ||
              "Verification was cancelled before scanning the full target range."}
          </p>
          <div className="verdict-metrics">
            <span>
              Reported: <b>{formatBytes(report.reportedBytes)}</b>
            </span>
            <span>
              Verified So Far: <b>{formatBytes(report.usableBytes)}</b>
            </span>
            <span>
              Elapsed: <b>{formatDuration(report.elapsedMs)}</b>
            </span>
          </div>
        </div>
      </div>
    );
  }

  return (
    <div className="banner banner-success verdict-banner" role="status">
      <div className="banner-body">
        <strong>
          {report.mode === "fastProbe"
            ? "Quick Probe Passed (Not a Full Surface Check)"
            : "Genuine Drive Verified"}
        </strong>
        {report.summary && <p>{report.summary}</p>}
        <div className="verdict-metrics">
          <span>
            Reported: <b>{formatBytes(report.reportedBytes)}</b>
          </span>
          <span>
            Verified Usable: <b>{formatBytes(report.usableBytes)}</b>
          </span>
          <span>
            Avg Write: <b>{report.avgWriteMbPerSec.toFixed(1)} MB/s</b>
          </span>
          <span>
            Avg Read: <b>{report.avgReadMbPerSec.toFixed(1)} MB/s</b>
          </span>
          <span>
            Elapsed: <b>{formatDuration(report.elapsedMs)}</b>
          </span>
        </div>
      </div>
    </div>
  );
}
