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
import { benchmarkReportModel, type ReportModel } from "../utils/reportExport";
import { ReportExport } from "./ReportExport";

export interface BenchmarkConfig {
  includeWrites: boolean;
  seqTestBytes: number;
  rand4kOps: number;
}

export type BenchmarkPhase =
  | "seq1mRead"
  | "seq1mWrite"
  | "rand4kRead"
  | "rand4kWrite"
  | "complete"
  | "cancelled";

export interface BenchmarkMetric {
  throughputMbPerSec: number;
  iops: number;
  latencyP50Ms: number;
  latencyP95Ms: number;
  latencyP99Ms: number;
  bytesTransferred: number;
  opsCompleted: number;
  elapsedMs: number;
}

export interface BenchmarkProgressEvent {
  phase: BenchmarkPhase;
  percent: number;
  currentMbPerSec: number;
  currentIops: number;
}

export interface BenchmarkReport {
  deviceId: string;
  includeWrites: boolean;
  seq1mRead: BenchmarkMetric | null;
  seq1mWrite: BenchmarkMetric | null;
  rand4kRead: BenchmarkMetric | null;
  rand4kWrite: BenchmarkMetric | null;
  elapsedMs: number;
  cancelled: boolean;
  summary: string;
}

interface BenchmarkPanelProps {
  selectedDevice: StorageDevice | null;
  isTargetArmed: boolean;
  onRunningChange?: (running: boolean) => void;
}

const SEQ_SIZE_PRESETS: readonly { label: string; bytes: number }[] = [
  { label: "64 MiB", bytes: 64 * 1024 * 1024 },
  { label: "256 MiB", bytes: 256 * 1024 * 1024 },
  { label: "1 GiB", bytes: 1024 * 1024 * 1024 },
];

const RAND_OPS_PRESETS: readonly number[] = [256, 512, 1024];

const PHASE_LABELS: Record<BenchmarkPhase, string> = {
  seq1mRead: "Seq 1 MiB Read",
  seq1mWrite: "Seq 1 MiB Write",
  rand4kRead: "Random 4K Read",
  rand4kWrite: "Random 4K Write",
  complete: "Complete",
  cancelled: "Cancelled",
};

const PHASE_BADGE_CLASSES: Record<BenchmarkPhase, string> = {
  seq1mRead: "phase-badge-seq-read",
  seq1mWrite: "phase-badge-seq-write",
  rand4kRead: "phase-badge-rand-read",
  rand4kWrite: "phase-badge-rand-write",
  complete: "phase-badge-complete",
  cancelled: "phase-badge-cancelled",
};

interface WorkloadRowMeta {
  key: "seq1mRead" | "seq1mWrite" | "rand4kRead" | "rand4kWrite";
  label: string;
  isWrite: boolean;
  barClass: string;
}

const WORKLOAD_ROWS: readonly WorkloadRowMeta[] = [
  {
    key: "seq1mRead",
    label: "Sequential 1 MiB Read",
    isWrite: false,
    barClass: "bench-bar-seq-read",
  },
  {
    key: "seq1mWrite",
    label: "Sequential 1 MiB Write",
    isWrite: true,
    barClass: "bench-bar-seq-write",
  },
  {
    key: "rand4kRead",
    label: "Random 4K Read",
    isWrite: false,
    barClass: "bench-bar-rand-read",
  },
  {
    key: "rand4kWrite",
    label: "Random 4K Write",
    isWrite: true,
    barClass: "bench-bar-rand-write",
  },
];

function clampPercent(value: number): number {
  if (!Number.isFinite(value)) {
    return 0;
  }
  return Math.min(100, Math.max(0, value));
}

function formatIops(iops: number): string {
  if (!Number.isFinite(iops) || iops < 0) {
    return "0";
  }
  if (iops >= 100) {
    return Math.round(iops).toLocaleString();
  }
  return iops.toFixed(1);
}

function getDisabledReason(
  selectedDevice: StorageDevice | null,
  includeWrites: boolean,
  isTargetArmed: boolean,
): string | null {
  if (!selectedDevice) {
    return "Select a target device above to run a speed benchmark.";
  }
  if (includeWrites && !selectedDevice.isSystemDisk && !isTargetArmed) {
    return "Unlock the disk above before starting a destructive Read + Write benchmark.";
  }
  return null;
}

export function BenchmarkPanel({
  selectedDevice,
  isTargetArmed,
  onRunningChange,
}: BenchmarkPanelProps) {
  const [includeWrites, setIncludeWrites] = useState<boolean>(false);
  const [seqTestBytes, setSeqTestBytes] = useState<number>(
    SEQ_SIZE_PRESETS[1].bytes,
  );
  const [rand4kOps, setRand4kOps] = useState<number>(RAND_OPS_PRESETS[1]);
  const [isRunning, setIsRunning] = useState<boolean>(false);
  const [isCancelling, setIsCancelling] = useState<boolean>(false);
  const [progress, setProgress] = useState<BenchmarkProgressEvent | null>(null);
  const [report, setReport] = useState<BenchmarkReport | null>(null);
  const [error, setError] = useState<string | null>(null);

  const [exportModel, setExportModel] = useState<ReportModel | null>(null);

  const mountedRef = useRef<boolean>(true);
  const activeRunIdRef = useRef<number>(0);
  const jobIdRef = useRef<string | null>(null);
  const isRunningRef = useRef<boolean>(false);

  const isSystemDisk = selectedDevice?.isSystemDisk === true;
  const effectiveIncludeWrites = isSystemDisk ? false : includeWrites;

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
      if (selectedDevice?.isSystemDisk) {
        setIncludeWrites(false);
      }
    }
  }, [deviceKey, selectedDevice?.isSystemDisk]);

  const canStart =
    Boolean(selectedDevice) &&
    !isRunning &&
    (!effectiveIncludeWrites || (!isSystemDisk && isTargetArmed));

  const disabledReason = isRunning
    ? null
    : getDisabledReason(selectedDevice, effectiveIncludeWrites, isTargetArmed);

  const handleStart = async () => {
    if (
      !selectedDevice ||
      isRunning ||
      (effectiveIncludeWrites && (selectedDevice.isSystemDisk || !isTargetArmed))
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
    setReport(null);
    setExportModel(null);
    const run = { device: selectedDevice, startedAt: new Date() };
    setProgress({
      phase: "seq1mRead",
      percent: 0,
      currentMbPerSec: 0,
      currentIops: 0,
    });

    const config: BenchmarkConfig = {
      includeWrites: effectiveIncludeWrites,
      seqTestBytes,
      rand4kOps,
    };

    const channel = new Channel<BenchmarkProgressEvent>();
    channel.onmessage = (event) => {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setProgress(event);
    };

    try {
      const result = await invoke<BenchmarkReport>("start_speed_benchmark", {
        jobId,
        device: selectedDevice,
        config,
        onEvent: channel,
      });
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setReport(result);
      setExportModel(benchmarkReportModel(run, config, result, null));
    } catch (err) {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      const message = formatErrorMessage(
        err,
        "Benchmark failed. Check device permissions and elevation status.",
      );
      setError(message);
      setExportModel(benchmarkReportModel(run, config, null, message));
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

  const displayPhase: BenchmarkPhase | null = report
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
    <section className="panel" aria-label="Read / Write Speed Benchmark">
      <div className="panel-header">
        <div className="panel-title-group">
          <h3>Speed test settings</h3>
          {displayPhase && (
            <span
              className={`badge phase-badge ${PHASE_BADGE_CLASSES[displayPhase]}`}
              data-phase={displayPhase}
            >
              {PHASE_LABELS[displayPhase]}
            </span>
          )}
        </div>

      </div>

      <fieldset className="mode-selector" disabled={isRunning}>
        <legend className="sr-only">Benchmark mode</legend>
        <label
          className={`mode-option ${!effectiveIncludeWrites ? "selected" : ""}`}
        >
          <input
            type="radio"
            name="benchmark-mode"
            value="readOnly"
            checked={!effectiveIncludeWrites}
            onChange={() => setIncludeWrites(false)}
            disabled={isRunning}
          />
          <div className="mode-option-content">
            <strong>Read-Only (Safe)</strong>
            <span className="muted">
              Runs Sequential 1 MiB and Random 4K reads only. Safe on any
              selected drive, including system disks and locked disks.
            </span>
          </div>
        </label>

        <label
          className={`mode-option ${effectiveIncludeWrites ? "selected" : ""} ${
            isSystemDisk ? "mode-option-disabled" : ""
          }`}
        >
          <input
            type="radio"
            name="benchmark-mode"
            value="readWrite"
            checked={effectiveIncludeWrites}
            onChange={() => {
              if (!isSystemDisk) {
                setIncludeWrites(true);
              }
            }}
            disabled={isRunning || isSystemDisk}
          />
          <div className="mode-option-content">
            <strong>Read + Write (Destructive)</strong>
            <span className="muted">
              Measures both read and write throughput, IOPS, and latency by
              writing test data directly to the target device.
            </span>
          </div>
        </label>
      </fieldset>

      {isSystemDisk && (
        <div className="banner banner-info" role="status">
          <div className="banner-body">
            <strong>Mode locked to Read-Only (Safe)</strong>
            <p>
              The selected device is a system disk. Read + Write (Destructive)
              is disabled to prevent data loss; Read-Only benchmarking remains
              available.
            </p>
          </div>
        </div>
      )}

      <div className="preset-grid">
        <div className="preset-group">
          <span className="preset-label" id="seq-size-label">
            Sequential 1 MiB Test Size
          </span>
          <div
            className="preset-options"
            role="group"
            aria-labelledby="seq-size-label"
          >
            {SEQ_SIZE_PRESETS.map((preset) => (
              <button
                key={preset.bytes}
                type="button"
                className={
                  seqTestBytes === preset.bytes
                    ? "preset-btn active"
                    : "preset-btn"
                }
                aria-pressed={seqTestBytes === preset.bytes}
                disabled={isRunning}
                onClick={() => setSeqTestBytes(preset.bytes)}
              >
                {preset.label}
              </button>
            ))}
          </div>
        </div>

        <div className="preset-group">
          <span className="preset-label" id="rand-ops-label">
            Random 4K Operations
          </span>
          <div
            className="preset-options"
            role="group"
            aria-labelledby="rand-ops-label"
          >
            {RAND_OPS_PRESETS.map((ops) => (
              <button
                key={ops}
                type="button"
                className={
                  rand4kOps === ops ? "preset-btn active" : "preset-btn"
                }
                aria-pressed={rand4kOps === ops}
                disabled={isRunning}
                onClick={() => setRand4kOps(ops)}
              >
                {ops.toLocaleString()} ops
              </button>
            ))}
          </div>
        </div>
      </div>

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
          className={effectiveIncludeWrites ? "btn-danger" : "btn-primary"}
          onClick={() => void handleStart()}
          disabled={!canStart}
        >
          {isRunning ? "Running..." : "Start Benchmark"}
        </button>
        {disabledReason && (
          <p className="muted verify-hint" role="status">
            {disabledReason}
          </p>
        )}
      </div>

      {exportModel && !isRunning && <ReportExport model={exportModel} />}

      {error && (
        <div className="banner banner-error" role="alert">
          <div className="banner-body">
            <strong>Benchmark error</strong>
            <p>{error}</p>
          </div>
        </div>
      )}

      {report && <BenchmarkSummaryBanner report={report} />}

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
              aria-label="Benchmark progress"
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
              <dt>Active Phase</dt>
              <dd>{displayPhase ? PHASE_LABELS[displayPhase] : "Idle"}</dd>
            </div>
            <div className="summary-item">
              <dt>Current Throughput</dt>
              <dd className="tabular-nums">
                {(progress?.currentMbPerSec ?? 0).toFixed(1)} MB/s
              </dd>
            </div>
            <div className="summary-item">
              <dt>Current IOPS</dt>
              <dd className="tabular-nums">
                {formatIops(progress?.currentIops ?? 0)} IOPS
              </dd>
            </div>
            <div className="summary-item">
              <dt>{report ? "Total Elapsed" : "Benchmark Mode"}</dt>
              <dd className="tabular-nums">
                {report
                  ? formatDuration(report.elapsedMs)
                  : effectiveIncludeWrites
                    ? "Read + Write"
                    : "Read-Only"}
              </dd>
            </div>
          </dl>
        </div>
      )}

      {report && <BenchmarkResults report={report} />}
    </section>
  );
}

function BenchmarkSummaryBanner({ report }: { report: BenchmarkReport }) {
  if (report.cancelled) {
    return (
      <div className="banner banner-caution verdict-banner" role="status">
        <div className="banner-body">
          <strong>Benchmark Cancelled</strong>
          <p>
            {report.summary ||
              "Benchmark was cancelled before all workload phases completed."}
          </p>
          <div className="verdict-metrics">
            <span>
              Mode:{" "}
              <b>
                {report.includeWrites ? "Read + Write" : "Read-Only (Safe)"}
              </b>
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
        <strong>Benchmark Complete</strong>
        {report.summary && <p>{report.summary}</p>}
        <div className="verdict-metrics">
          <span>
            Mode:{" "}
            <b>{report.includeWrites ? "Read + Write" : "Read-Only (Safe)"}</b>
          </span>
          {report.seq1mRead && (
            <span>
              Seq Read:{" "}
              <b>{report.seq1mRead.throughputMbPerSec.toFixed(1)} MB/s</b>
            </span>
          )}
          {report.seq1mWrite && (
            <span>
              Seq Write:{" "}
              <b>{report.seq1mWrite.throughputMbPerSec.toFixed(1)} MB/s</b>
            </span>
          )}
          {report.rand4kRead && (
            <span>
              4K Read: <b>{formatIops(report.rand4kRead.iops)} IOPS</b>
            </span>
          )}
          {report.rand4kWrite && (
            <span>
              4K Write: <b>{formatIops(report.rand4kWrite.iops)} IOPS</b>
            </span>
          )}
          <span>
            Elapsed: <b>{formatDuration(report.elapsedMs)}</b>
          </span>
        </div>
      </div>
    </div>
  );
}

function BenchmarkResults({ report }: { report: BenchmarkReport }) {
  const completedMetrics = WORKLOAD_ROWS.map((row) => report[row.key]).filter(
    (metric): metric is BenchmarkMetric => metric !== null,
  );

  const maxMbPerSec = Math.max(
    ...completedMetrics.map((m) =>
      Number.isFinite(m.throughputMbPerSec) ? m.throughputMbPerSec : 0,
    ),
    1,
  );

  const maxIops = Math.max(
    ...completedMetrics.map((m) => (Number.isFinite(m.iops) ? m.iops : 0)),
    1,
  );

  return (
    <div className="bench-results">
      <div className="bench-charts-grid">
        <div className="bench-chart-card">
          <h4>Throughput Comparison (MB/s)</h4>
          <ul className="bench-bar-list" aria-label="Throughput bar chart">
            {WORKLOAD_ROWS.map((row) => {
              const metric = report[row.key];
              const value =
                metric && Number.isFinite(metric.throughputMbPerSec)
                  ? Math.max(0, metric.throughputMbPerSec)
                  : 0;
              const widthPct = metric
                ? Math.min(100, Math.max(value > 0 ? 2 : 0, (value / maxMbPerSec) * 100))
                : 0;

              return (
                <li key={row.key} className="bench-bar-row">
                  <div className="bench-bar-meta">
                    <span className="bench-bar-label">{row.label}</span>
                    <span className="bench-bar-value tabular-nums">
                      {metric
                        ? `${value.toFixed(1)} MB/s`
                        : row.isWrite && !report.includeWrites
                          ? "Skipped"
                          : "—"}
                    </span>
                  </div>
                  <div className="bench-bar-track">
                    <div
                      className={`bench-bar-fill ${row.barClass}`}
                      style={{ width: `${widthPct}%` }}
                    />
                  </div>
                </li>
              );
            })}
          </ul>
        </div>

        <div className="bench-chart-card">
          <h4>IOPS Comparison</h4>
          <ul className="bench-bar-list" aria-label="IOPS bar chart">
            {WORKLOAD_ROWS.map((row) => {
              const metric = report[row.key];
              const value =
                metric && Number.isFinite(metric.iops)
                  ? Math.max(0, metric.iops)
                  : 0;
              const widthPct = metric
                ? Math.min(100, Math.max(value > 0 ? 2 : 0, (value / maxIops) * 100))
                : 0;

              return (
                <li key={row.key} className="bench-bar-row">
                  <div className="bench-bar-meta">
                    <span className="bench-bar-label">{row.label}</span>
                    <span className="bench-bar-value tabular-nums">
                      {metric
                        ? `${formatIops(value)} IOPS`
                        : row.isWrite && !report.includeWrites
                          ? "Skipped"
                          : "—"}
                    </span>
                  </div>
                  <div className="bench-bar-track">
                    <div
                      className={`bench-bar-fill ${row.barClass}`}
                      style={{ width: `${widthPct}%` }}
                    />
                  </div>
                </li>
              );
            })}
          </ul>
        </div>
      </div>

      <div className="bench-table-wrap">
        <table className="bench-table">
          <thead>
            <tr>
              <th scope="col">Workload</th>
              <th scope="col">Throughput</th>
              <th scope="col">IOPS</th>
              <th scope="col">Latency (p50 / p95 / p99)</th>
              <th scope="col">Transferred / Ops</th>
              <th scope="col">Elapsed</th>
            </tr>
          </thead>
          <tbody>
            {WORKLOAD_ROWS.map((row) => {
              const metric = report[row.key];
              if (!metric) {
                return (
                  <tr key={row.key} className="bench-row-empty">
                    <td>{row.label}</td>
                    <td colSpan={5} className="muted">
                      {row.isWrite && !report.includeWrites
                        ? "Skipped (Read-Only mode)"
                        : "Not completed"}
                    </td>
                  </tr>
                );
              }

              return (
                <tr key={row.key}>
                  <td>{row.label}</td>
                  <td className="tabular-nums">
                    {metric.throughputMbPerSec.toFixed(1)} MB/s
                  </td>
                  <td className="tabular-nums">
                    {formatIops(metric.iops)} IOPS
                  </td>
                  <td className="tabular-nums">
                    {metric.latencyP50Ms.toFixed(2)} /{" "}
                    {metric.latencyP95Ms.toFixed(2)} /{" "}
                    {metric.latencyP99Ms.toFixed(2)} ms
                  </td>
                  <td className="tabular-nums">
                    {formatBytes(metric.bytesTransferred)} (
                    {metric.opsCompleted.toLocaleString()} ops)
                  </td>
                  <td className="tabular-nums">
                    {formatDuration(metric.elapsedMs)}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
    </div>
  );
}
