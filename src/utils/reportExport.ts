// Builds one plain data model per finished run and renders it as JSON or HTML.
import type { StorageDevice } from "../App";
import type {
  BenchmarkConfig,
  BenchmarkMetric,
  BenchmarkReport,
} from "../components/BenchmarkPanel";
import type { DeviceHealthReport } from "../components/HealthPanel";
import type { VerifyMode, VerifyReport } from "../components/VerifyPanel";
import type { WipeMode, WipeReport } from "../components/WipePanel";
import { formatBytes, formatDuration } from "./format";

export type OutcomeTone = "pass" | "fail" | "warning" | "neutral";

export interface ReportSection {
  title: string;
  rows: [string, string][];
}

export interface ReportModel {
  reportType: string;
  // Short name used in the suggested file name.
  slug: string;
  outcome: { tone: OutcomeTone; label: string };
  summary: string;
  error: string | null;
  notes: string[];
  device: {
    name: string;
    id: string;
    stableId: string | null;
    busType: string;
    capacityBytes: number;
    logicalSectorSize: number;
  };
  startedAt: string;
  finishedAt: string;
  sections: ReportSection[];
  // The unformatted backend report, for machine reading.
  data: unknown;
}

// The disk and start time captured when the run began.
export interface RunContext {
  device: StorageDevice;
  startedAt: Date;
}

export function isoWithOffset(date: Date): string {
  const pad = (value: number) => String(value).padStart(2, "0");
  const offset = -date.getTimezoneOffset();
  const sign = offset >= 0 ? "+" : "-";
  const abs = Math.abs(offset);
  return (
    `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}` +
    `T${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}` +
    `${sign}${pad(Math.floor(abs / 60))}:${pad(abs % 60)}`
  );
}

function baseModel(
  run: RunContext,
  fields: Omit<ReportModel, "device" | "startedAt" | "finishedAt">,
): ReportModel {
  const { device } = run;
  return {
    ...fields,
    device: {
      name: device.name,
      id: device.id,
      stableId: device.stableId,
      busType: device.busType,
      capacityBytes: device.reportedBytes,
      logicalSectorSize: device.logicalSectorSize,
    },
    startedAt: isoWithOffset(run.startedAt),
    finishedAt: isoWithOffset(new Date()),
  };
}

const FAILED_SUMMARY = "The run failed before producing a result.";

function yesNo(value: boolean): string {
  return value ? "Yes" : "No";
}

function bytes(value: number): string {
  return `${formatBytes(value)} (${value.toLocaleString("en-US")} bytes)`;
}

function speed(value: number): string {
  return `${value.toFixed(1)} MB/s`;
}

function optional(value: number | string | null, suffix = ""): string {
  return value === null || value === "" ? "Not available" : `${value}${suffix}`;
}

export function verifyReportModel(
  run: RunContext,
  mode: VerifyMode,
  report: VerifyReport | null,
  error: string | null,
): ReportModel {
  const isQuick = mode === "fastProbe";
  const modeLabel = isQuick
    ? "Fast Probe (quick probe, not a full surface check)"
    : "Full Surface Verify";

  let outcome: ReportModel["outcome"];
  if (!report) {
    outcome = { tone: "fail", label: "FAILED - verification did not finish" };
  } else if (report.isFakeOrFaulty || report.corruptedBlocks > 0) {
    outcome = {
      tone: "fail",
      label: report.cancelled
        ? "FAILED - fake or faulty drive (run was also cancelled)"
        : "FAILED - fake or faulty drive",
    };
  } else if (report.cancelled) {
    outcome = { tone: "warning", label: "CANCELLED - not a pass" };
  } else {
    outcome = {
      tone: "pass",
      label: isQuick
        ? "Passed quick probe (not a full surface check)"
        : "Passed full surface verification",
    };
  }

  const sections: ReportSection[] = [
    { title: "Settings", rows: [["Mode", modeLabel]] },
  ];
  if (report) {
    const counts = new Map<string, number>();
    for (const cell of report.heatmap) {
      counts.set(cell, (counts.get(cell) ?? 0) + 1);
    }
    sections.push(
      {
        title: "Results",
        rows: [
          ["Reported capacity", bytes(report.reportedBytes)],
          ["Usable capacity", bytes(report.usableBytes)],
          ["Fake or faulty", yesNo(report.isFakeOrFaulty)],
          ["Wrap-around detected", yesNo(report.wraparoundDetected)],
          ["Corrupted blocks", report.corruptedBlocks.toLocaleString("en-US")],
          ["Slow blocks", report.slowBlocks.toLocaleString("en-US")],
          ["Average write speed", speed(report.avgWriteMbPerSec)],
          ["Average read speed", speed(report.avgReadMbPerSec)],
          ["Elapsed", formatDuration(report.elapsedMs)],
          ["Cancelled", yesNo(report.cancelled)],
        ],
      },
      {
        title: "Sector health map",
        rows: [
          ...[...counts].map(
            ([state, count]): [string, string] => [
              `Regions ${state}`,
              `${count} of ${report.heatmap.length}`,
            ],
          ),
          ["Regions in disk order", report.heatmap.join(", ")],
        ],
      },
    );
  }

  return baseModel(run, {
    reportType: "Capacity and surface verification",
    slug: "verify",
    outcome,
    summary: report?.summary ?? FAILED_SUMMARY,
    error,
    notes: isQuick
      ? ["A fast probe samples the drive. It does not check every sector."]
      : [],
    sections,
    data: { mode, report },
  });
}

function metricSection(
  title: string,
  metric: BenchmarkMetric | null,
): ReportSection {
  return {
    title,
    rows: metric
      ? [
          ["Throughput", speed(metric.throughputMbPerSec)],
          ["IOPS", metric.iops.toFixed(1)],
          ["Latency P50", `${metric.latencyP50Ms.toFixed(3)} ms`],
          ["Latency P95", `${metric.latencyP95Ms.toFixed(3)} ms`],
          ["Latency P99", `${metric.latencyP99Ms.toFixed(3)} ms`],
          ["Data transferred", bytes(metric.bytesTransferred)],
          ["Operations", metric.opsCompleted.toLocaleString("en-US")],
          ["Elapsed", formatDuration(metric.elapsedMs)],
        ]
      : [["Result", "Not measured"]],
  };
}

export function benchmarkReportModel(
  run: RunContext,
  config: BenchmarkConfig,
  report: BenchmarkReport | null,
  error: string | null,
): ReportModel {
  const sections: ReportSection[] = [
    {
      title: "Settings",
      rows: [
        ["Mode", config.includeWrites ? "Read + Write" : "Read-only"],
        ["Sequential test size", bytes(config.seqTestBytes)],
        ["Random 4K operations", config.rand4kOps.toLocaleString("en-US")],
      ],
    },
  ];
  if (report) {
    sections.push(
      metricSection("Sequential 1 MiB read", report.seq1mRead),
      metricSection("Sequential 1 MiB write", report.seq1mWrite),
      metricSection("Random 4K read", report.rand4kRead),
      metricSection("Random 4K write", report.rand4kWrite),
      {
        title: "Run",
        rows: [
          ["Elapsed", formatDuration(report.elapsedMs)],
          ["Cancelled", yesNo(report.cancelled)],
        ],
      },
    );
  }

  return baseModel(run, {
    reportType: "Speed benchmark",
    slug: "benchmark",
    outcome: !report
      ? { tone: "fail", label: "FAILED - benchmark did not finish" }
      : report.cancelled
        ? { tone: "warning", label: "CANCELLED - results are incomplete" }
        : { tone: "neutral", label: "Completed (speed measurement only)" },
    summary: report?.summary ?? FAILED_SUMMARY,
    error,
    notes: [],
    sections,
    data: { config, report },
  });
}

const WIPE_LABELS: Record<WipeMode, string> = {
  zeroFill: "Zero Fill",
  randomFill: "Random Fill",
  nistClear: "NIST 800-88 Clear",
  softClean: "Reversible Soft Clean",
};

function wipeNote(operation: "wipe" | "restore", mode: WipeMode): string {
  if (operation === "restore") {
    return "This run restored saved partition and boot sectors. It did not erase data.";
  }
  if (mode === "softClean") {
    return "Soft Clean is reversible and is not a data erasure. File data remains on the drive.";
  }
  // Only NIST Clear reads the drive back (run_nist_clear in storage/wipe).
  return mode === "nistClear"
    ? "This mode reads the drive back after the final zero pass and fails the run on any non-zero byte. Only a completed run has passed that check."
    : "This app does not independently verify that the data was erased.";
}

export function wipeReportModel(
  run: RunContext,
  operation: "wipe" | "restore",
  mode: WipeMode,
  backupPath: string | null,
  report: WipeReport | null,
  error: string | null,
): ReportModel {
  const action =
    operation === "restore" ? "Soft-Clean restore" : WIPE_LABELS[mode];
  const isErase = operation === "wipe" && mode !== "softClean";

  const rows: [string, string][] = [["Operation", action]];
  const path = report?.backupPath ?? backupPath;
  if (path) {
    rows.push(["Backup file", path]);
  }
  if (report) {
    rows.push(
      ["Backup SHA-256", optional(report.backupSha256)],
      ["Data processed", bytes(report.bytesProcessed)],
      ["Reversible", yesNo(report.reversible)],
      ["Elapsed", formatDuration(report.elapsedMs)],
      ["Cancelled", yesNo(report.cancelled)],
    );
  }

  return baseModel(run, {
    reportType:
      operation === "restore" ? "Soft-Clean restore" : "Wipe and sanitize",
    slug: operation === "restore" ? "restore" : "wipe",
    outcome: !report
      ? { tone: "fail", label: `FAILED - ${action} did not finish` }
      : report.cancelled
        ? {
            tone: "warning",
            label: isErase
              ? `CANCELLED - ${action} incomplete, data not fully erased`
              : `CANCELLED - ${action} incomplete`,
          }
        : { tone: "neutral", label: `Completed: ${action}` },
    summary: report?.summary ?? FAILED_SUMMARY,
    error,
    notes: [wipeNote(operation, mode)],
    sections: [{ title: "Results", rows }],
    data: { operation, mode, report },
  });
}

export function healthReportModel(
  run: RunContext,
  report: DeviceHealthReport | null,
  error: string | null,
): ReportModel {
  const outcomes: Record<
    DeviceHealthReport["overallStatus"],
    ReportModel["outcome"]
  > = {
    healthy: { tone: "pass", label: "Health status: Healthy" },
    warning: { tone: "warning", label: "Health status: WARNING" },
    critical: { tone: "fail", label: "Health status: CRITICAL" },
    unknown: { tone: "neutral", label: "Health status: Unknown" },
  };

  const sections: ReportSection[] = [];
  const notes: string[] = [];
  if (report) {
    if (!report.smartctlAvailable) {
      notes.push(
        "smartctl was not available, so detailed SMART attributes may be missing.",
      );
    }
    sections.push({
      title: "Results",
      rows: [
        ["Data source", report.source],
        ["smartctl available", yesNo(report.smartctlAvailable)],
        ["SMART supported", yesNo(report.smartSupported)],
        ["Temperature", optional(report.temperatureC, " °C")],
        ["Wear", optional(report.wearPercent, "%")],
        ["Power-on hours", optional(report.powerOnHours)],
        ["Read errors", optional(report.readErrors)],
        ["Write errors", optional(report.writeErrors)],
        ["Firmware version", optional(report.firmwareVersion)],
        ["Serial number", optional(report.serialNumber)],
      ],
    });
    if (report.attributes.length > 0) {
      sections.push({
        title: "Attributes",
        rows: report.attributes.map((attr) => [
          attr.name,
          `${attr.value} (${attr.status})`,
        ]),
      });
    }
    if (report.usbInfo) {
      sections.push({
        title: "USB controller",
        rows: [
          ["Vendor ID", optional(report.usbInfo.vendorId)],
          ["Product ID", optional(report.usbInfo.productId)],
          ["USB speed", optional(report.usbInfo.usbSpeed)],
          ["Manufacturer", optional(report.usbInfo.manufacturer)],
          ["Serial number", optional(report.usbInfo.serialNumber)],
        ],
      });
    }
  }

  return baseModel(run, {
    reportType: "Drive health",
    slug: "health",
    outcome: report
      ? outcomes[report.overallStatus]
      : { tone: "fail", label: "FAILED - health inspection did not finish" },
    summary: report?.summary ?? FAILED_SUMMARY,
    error,
    notes,
    sections,
    data: { report },
  });
}

export function defaultReportName(
  model: ReportModel,
  extension: "html" | "json",
): string {
  const device =
    model.device.name.replace(/[^A-Za-z0-9]+/g, "-").replace(/^-|-$/g, "") ||
    "device";
  const stamp = model.finishedAt.slice(0, 19).replace(/[-:]/g, "");
  return `sdt-${model.slug}-${device}-${stamp}.${extension}`;
}

export function renderReportJson(
  model: ReportModel,
  appVersion: string,
): string {
  const { slug: _slug, ...rest } = model;
  return `${JSON.stringify({ appVersion, ...rest }, null, 2)}\n`;
}

// Device names, serials, and paths are untrusted, so every value goes through here.
function escapeHtml(value: string): string {
  return value
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

const HTML_STYLE = `
body{font:14px/1.5 system-ui,sans-serif;color:#111;background:#fff;max-width:760px;margin:24px auto;padding:0 16px}
h1{font-size:20px}h2{font-size:15px;margin-top:24px}
table{width:100%;border-collapse:collapse}
th,td{border:1px solid #bbb;padding:5px 8px;text-align:left;vertical-align:top;overflow-wrap:anywhere}
th{width:34%;background:#f2f2f2}
tr{break-inside:avoid}
.outcome{border:3px solid;padding:10px 14px;font-size:18px;font-weight:700}
.pass{border-color:#1a7f37;color:#116329}
.fail{border-color:#b42318;color:#8a1c12}
.warning{border-color:#9a6700;color:#7a5200}
.neutral{border-color:#57606a;color:#24292f}
@media print{body{margin:0;max-width:none}}
`;

function htmlTable(rows: [string, string][]): string {
  const body = rows
    .map(
      ([label, value]) =>
        `<tr><th scope="row">${escapeHtml(label)}</th><td>${escapeHtml(value)}</td></tr>`,
    )
    .join("\n");
  return `<table>\n${body}\n</table>`;
}

export function renderReportHtml(
  model: ReportModel,
  appVersion: string,
): string {
  const { device } = model;
  const title = `${model.reportType} report - ${device.name}`;
  const sections: ReportSection[] = [
    {
      title: "Device",
      rows: [
        ["Name", device.name],
        ["Device ID", device.id],
        ["Stable ID", optional(device.stableId)],
        ["Bus", device.busType || "Unknown"],
        ["Capacity", bytes(device.capacityBytes)],
        ["Logical sector size", `${device.logicalSectorSize} B`],
      ],
    },
    {
      title: "Run",
      rows: [
        ["Report type", model.reportType],
        ["App version", appVersion],
        ["Started", model.startedAt],
        ["Finished", model.finishedAt],
        ["Summary", model.summary],
        ...(model.error ? [["Error", model.error] as [string, string]] : []),
      ],
    },
    ...model.sections,
  ];

  return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'">
<title>${escapeHtml(title)}</title>
<style>${HTML_STYLE}</style>
</head>
<body>
<h1>${escapeHtml(title)}</h1>
<p class="outcome ${escapeHtml(model.outcome.tone)}">${escapeHtml(model.outcome.label)}</p>
${model.notes.map((note) => `<p>${escapeHtml(note)}</p>`).join("\n")}
${sections
  .map(
    (section) =>
      `<h2>${escapeHtml(section.title)}</h2>\n${htmlTable(section.rows)}`,
  )
  .join("\n")}
</body>
</html>
`;
}
