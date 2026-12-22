import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { StorageDevice } from "../App";
import { deviceIdentityKey } from "../utils/deviceIdentity";
import { formatErrorMessage } from "../utils/format";
import { healthReportModel, type ReportModel } from "../utils/reportExport";
import { ReportExport } from "./ReportExport";

export type HealthStatus = "healthy" | "warning" | "critical" | "unknown";

export interface SmartAttribute {
  name: string;
  value: string;
  status: HealthStatus;
}

export interface UsbControllerInfo {
  vendorId: string | null;
  productId: string | null;
  usbSpeed: string | null;
  manufacturer: string | null;
  serialNumber: string | null;
}

export interface DeviceHealthReport {
  deviceId: string;
  overallStatus: HealthStatus;
  source: string;
  temperatureC: number | null;
  wearPercent: number | null;
  powerOnHours: number | null;
  readErrors: number | null;
  writeErrors: number | null;
  firmwareVersion: string | null;
  serialNumber: string | null;
  smartSupported: boolean;
  smartctlAvailable: boolean;
  attributes: SmartAttribute[];
  usbInfo: UsbControllerInfo | null;
  summary: string;
}

interface HealthPanelProps {
  selectedDevice: StorageDevice | null;
}

const STATUS_LABELS: Record<HealthStatus, string> = {
  healthy: "Healthy",
  warning: "Warning",
  critical: "Critical",
  unknown: "Unknown",
};

const STATUS_PILL_CLASSES: Record<HealthStatus, string> = {
  healthy: "health-pill-healthy",
  warning: "health-pill-warning",
  critical: "health-pill-critical",
  unknown: "badge-neutral",
};

const STATUS_BANNER_CLASSES: Record<HealthStatus, string> = {
  healthy: "banner-success",
  warning: "banner-caution",
  critical: "banner-error",
  unknown: "banner-info",
};

function clampPercent(value: number): number {
  if (!Number.isFinite(value)) {
    return 0;
  }
  return Math.min(100, Math.max(0, value));
}

function getWearFillClass(wearPercent: number): string {
  if (wearPercent >= 80) {
    return "progress-fill-error";
  }
  if (wearPercent >= 50) {
    return "progress-fill-cancelled";
  }
  return "health-wear-fill-healthy";
}

function formatMetricCount(value: number | null, suffix = ""): string {
  if (value === null || !Number.isFinite(value)) {
    return "N/A";
  }
  return `${value.toLocaleString()}${suffix}`;
}

export function HealthPanel({ selectedDevice }: HealthPanelProps) {
  const [report, setReport] = useState<DeviceHealthReport | null>(null);
  const [isInspecting, setIsInspecting] = useState<boolean>(false);
  const [error, setError] = useState<string | null>(null);

  const [exportModel, setExportModel] = useState<ReportModel | null>(null);

  const mountedRef = useRef<boolean>(true);
  const inspectSeqRef = useRef<number>(0);
  const deviceKey = selectedDevice
    ? deviceIdentityKey(selectedDevice)
    : null;
  const selectedDeviceKeyRef = useRef<string | null>(deviceKey);

  selectedDeviceKeyRef.current = deviceKey;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const inspectDeviceHealth = useCallback(async (device: StorageDevice) => {
    const seq = ++inspectSeqRef.current;
    setIsInspecting(true);
    setError(null);
    setExportModel(null);
    const run = { device, startedAt: new Date() };

    try {
      const result = await invoke<DeviceHealthReport>("inspect_device_health", {
        device,
      });
      if (
        !mountedRef.current ||
        inspectSeqRef.current !== seq ||
        selectedDeviceKeyRef.current !== deviceIdentityKey(device)
      ) {
        return;
      }
      setReport(result);
      setExportModel(healthReportModel(run, result, null));
    } catch (err) {
      if (
        !mountedRef.current ||
        inspectSeqRef.current !== seq ||
        selectedDeviceKeyRef.current !== deviceIdentityKey(device)
      ) {
        return;
      }
      setReport(null);
      const message = formatErrorMessage(
        err,
        "Unable to inspect S.M.A.R.T. health or USB controller telemetry.",
      );
      setError(message);
      setExportModel(healthReportModel(run, null, message));
    } finally {
      if (mountedRef.current && inspectSeqRef.current === seq) {
        setIsInspecting(false);
      }
    }
  }, []);

  useEffect(() => {
    setReport(null);
    setError(null);

    if (selectedDevice) {
      void inspectDeviceHealth(selectedDevice);
    } else {
      inspectSeqRef.current += 1;
      setIsInspecting(false);
    }
  }, [deviceKey, inspectDeviceHealth]);

  const wearClamped =
    report && report.wearPercent !== null
      ? clampPercent(report.wearPercent)
      : null;

  return (
    <div className="partition-stack">
      <section className="panel" aria-label="S.M.A.R.T. & USB Inspector">
        <div className="panel-header">
          <div className="panel-title-group">
            <h3>Health report</h3>
            {report && (
              <>
                <span
                  className={`badge ${STATUS_PILL_CLASSES[report.overallStatus]}`}
                  data-health-status={report.overallStatus}
                >
                  {STATUS_LABELS[report.overallStatus]}
                </span>
                <span className="count-pill">{report.source}</span>
                <span
                  className={`badge ${
                    report.smartSupported ? "badge-readonly" : "badge-neutral"
                  }`}
                >
                  {report.smartSupported
                    ? "S.M.A.R.T. Supported"
                    : "S.M.A.R.T. Unavailable"}
                </span>
              </>
            )}
          </div>

          <button
            type="button"
            className="btn-secondary"
            disabled={!selectedDevice || isInspecting}
            onClick={() =>
              selectedDevice && void inspectDeviceHealth(selectedDevice)
            }
          >
            {isInspecting ? "Inspecting..." : "Refresh Health"}
          </button>
        </div>

        {!selectedDevice ? (
          <div className="state-box state-empty">
            <p>No device selected.</p>
            <p className="muted">
              Select any connected storage device above (including system disks)
              to inspect S.M.A.R.T. health, wear level, temperature, and USB
              controller details.
            </p>
          </div>
        ) : (
          <>
            {selectedDevice.isSystemDisk && (
              <div className="banner banner-info" role="status">
                <div className="banner-body">
                  <strong>Read-only health inspection</strong>
                  <p>
                    Inspecting S.M.A.R.T. counters and controller descriptors is
                    read-only and safe on protected system disks.
                  </p>
                </div>
              </div>
            )}

            {error && (
              <div className="banner banner-error" role="alert">
                <div className="banner-body">
                  <strong>Health inspection failed</strong>
                  <p>{error}</p>
                </div>
              </div>
            )}

            {exportModel && !isInspecting && (
              <ReportExport model={exportModel} />
            )}

            {report && !report.smartctlAvailable && (
              <div className="banner banner-info" role="status">
                <div className="banner-body">
                  <strong>smartctl isn't installed</strong>
                  <p>
                    Detailed SMART attributes may be missing. Basic data from
                    the operating system is shown.
                  </p>
                </div>
              </div>
            )}

            {isInspecting && !report ? (
              <div className="state-box" role="status" aria-live="polite">
                <span className="spinner" aria-hidden="true" />
                <span>Querying S.M.A.R.T. counters and USB descriptors...</span>
              </div>
            ) : report ? (
              <div className="health-body">
                {report.summary && (
                  <div
                    className={`banner ${
                      STATUS_BANNER_CLASSES[report.overallStatus]
                    }`}
                    role="status"
                  >
                    <div className="banner-body">
                      <strong>
                        Overall Health: {STATUS_LABELS[report.overallStatus]}
                      </strong>
                      <p>{report.summary}</p>
                    </div>
                  </div>
                )}

                <dl className="summary-grid">
                  <div className="summary-item">
                    <dt>Temperature</dt>
                    <dd className="tabular-nums">
                      {report.temperatureC !== null
                        ? `${report.temperatureC} °C`
                        : "N/A"}
                    </dd>
                  </div>

                  <div className="summary-item">
                    <dt>Wear Level</dt>
                    <dd className="health-wear-metric">
                      <span className="tabular-nums">
                        {wearClamped !== null ? `${wearClamped}%` : "N/A"}
                      </span>
                      {wearClamped !== null && (
                        <div
                          className="progress-track health-wear-track"
                          role="progressbar"
                          aria-valuemin={0}
                          aria-valuemax={100}
                          aria-valuenow={Math.round(wearClamped)}
                          aria-label="Drive wear level"
                        >
                          <div
                            className={`progress-fill ${getWearFillClass(
                              wearClamped,
                            )}`}
                            style={{ width: `${wearClamped}%` }}
                          />
                        </div>
                      )}
                    </dd>
                  </div>

                  <div className="summary-item">
                    <dt>Power-On Hours</dt>
                    <dd className="tabular-nums">
                      {formatMetricCount(report.powerOnHours, " hrs")}
                    </dd>
                  </div>

                  <div className="summary-item">
                    <dt>Read / Write Errors</dt>
                    <dd className="tabular-nums">
                      Read: {formatMetricCount(report.readErrors)} · Write:{" "}
                      {formatMetricCount(report.writeErrors)}
                    </dd>
                  </div>

                  <div className="summary-item">
                    <dt>Firmware Version</dt>
                    <dd className="mono">{report.firmwareVersion || "N/A"}</dd>
                  </div>

                  <div className="summary-item">
                    <dt>Serial Number</dt>
                    <dd className="mono mono-break">
                      {report.serialNumber || "N/A"}
                    </dd>
                  </div>
                </dl>

                <div className="form-section">
                  <div className="field-label-row">
                    <span className="preset-label">S.M.A.R.T. Attributes</span>
                    <span className="muted">
                      {report.attributes.length} reported
                    </span>
                  </div>

                  {report.attributes.length === 0 ? (
                    <div className="state-box state-empty">
                      <p>No individual S.M.A.R.T. attributes reported.</p>
                      <p className="muted">
                        This device or USB bridge may only expose basic storage
                        health counters.
                      </p>
                    </div>
                  ) : (
                    <div className="bench-table-wrap">
                      <table className="bench-table">
                        <thead>
                          <tr>
                            <th scope="col">Attribute</th>
                            <th scope="col">Value</th>
                            <th scope="col">Status</th>
                          </tr>
                        </thead>
                        <tbody>
                          {report.attributes.map((attr, idx) => (
                            <tr key={`${attr.name}-${idx}`}>
                              <td>{attr.name}</td>
                              <td className="mono tabular-nums">
                                {attr.value}
                              </td>
                              <td>
                                <span
                                  className={`badge ${
                                    STATUS_PILL_CLASSES[attr.status]
                                  }`}
                                >
                                  {STATUS_LABELS[attr.status]}
                                </span>
                              </td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                  )}
                </div>
              </div>
            ) : null}
          </>
        )}
      </section>

      {selectedDevice && report?.usbInfo && (
        <section className="panel" aria-label="USB Controller Inspector">
          <div className="panel-header">
            <div className="panel-title-group">
              <h3>USB controller</h3>
              {report.usbInfo.usbSpeed && (
                <span className="badge badge-removable">
                  {report.usbInfo.usbSpeed}
                </span>
              )}
            </div>
          </div>

          <dl className="summary-grid">
            <div className="summary-item">
              <dt>Vendor ID (VID)</dt>
              <dd className="mono">{report.usbInfo.vendorId || "N/A"}</dd>
            </div>
            <div className="summary-item">
              <dt>Product ID (PID)</dt>
              <dd className="mono">{report.usbInfo.productId || "N/A"}</dd>
            </div>
            <div className="summary-item">
              <dt>USB Speed</dt>
              <dd>{report.usbInfo.usbSpeed || "N/A"}</dd>
            </div>
            <div className="summary-item">
              <dt>Manufacturer</dt>
              <dd>{report.usbInfo.manufacturer || "N/A"}</dd>
            </div>
            <div className="summary-item">
              <dt>USB Serial Number</dt>
              <dd className="mono mono-break">
                {report.usbInfo.serialNumber || "N/A"}
              </dd>
            </div>
          </dl>
        </section>
      )}
    </div>
  );
}
