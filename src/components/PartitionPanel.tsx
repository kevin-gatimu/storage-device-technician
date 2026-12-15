import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { StorageDevice } from "../App";
import type { OperationResult, PartitionScheme } from "./FormatPanel";
import { formatBytes, formatErrorMessage } from "../utils/format";

export type PartitionSchemeInfo = "gpt" | "mbr" | "raw";

export interface PartitionEntry {
  index: number;
  name: string;
  typeLabel: string;
  startLba: number;
  sizeBytes: number;
  isAligned4k: boolean;
  isAligned1m: boolean;
}

export interface PartitionTableInfo {
  deviceId: string;
  scheme: PartitionSchemeInfo;
  sectorSize: number;
  totalBytes: number;
  partitions: PartitionEntry[];
}

interface PartitionPanelProps {
  selectedDevice: StorageDevice | null;
  isTargetArmed: boolean;
  onRunningChange?: (running: boolean) => void;
  onOperationComplete?: () => void;
}

interface MapSegment {
  key: string;
  kind: "partition" | "unallocated";
  label: string;
  sizeBytes: number;
  colorIndex: number;
  percent: number;
}

const SEGMENT_COLORS = 6;

function buildMapSegments(info: PartitionTableInfo): MapSegment[] {
  const totalBytes = Math.max(info.totalBytes, 1);
  if (info.partitions.length === 0) {
    return [
      {
        key: "unallocated-all",
        kind: "unallocated",
        label:
          info.scheme === "raw"
            ? "Raw / Unpartitioned"
            : "Unallocated Space",
        sizeBytes: totalBytes,
        colorIndex: 0,
        percent: 100,
      },
    ];
  }

  const sorted = [...info.partitions].sort((a, b) => a.startLba - b.startLba);
  const sectorSize = info.sectorSize > 0 ? info.sectorSize : 512;
  const minGapThreshold = Math.max(4 * 1024 * 1024, totalBytes * 0.01);

  const segments: MapSegment[] = [];
  let cursorBytes = 0;

  for (let i = 0; i < sorted.length; i += 1) {
    const part = sorted[i];
    const partStartBytes = Math.max(0, part.startLba * sectorSize);
    const gapBytes = partStartBytes - cursorBytes;

    if (gapBytes >= minGapThreshold) {
      segments.push({
        key: `gap-${i}`,
        kind: "unallocated",
        label: "Unallocated",
        sizeBytes: gapBytes,
        colorIndex: 0,
        percent: (gapBytes / totalBytes) * 100,
      });
    }

    const partBytes = Math.max(0, part.sizeBytes);
    const displayName = part.name || part.typeLabel || `Partition ${part.index}`;
    segments.push({
      key: `part-${part.index}-${part.startLba}`,
      kind: "partition",
      label: `#${part.index} ${displayName}`,
      sizeBytes: partBytes,
      colorIndex: i % SEGMENT_COLORS,
      percent: (partBytes / totalBytes) * 100,
    });

    cursorBytes = Math.max(cursorBytes, partStartBytes + partBytes);
  }

  const trailingBytes = totalBytes - cursorBytes;
  if (trailingBytes >= minGapThreshold) {
    segments.push({
      key: "gap-trailing",
      kind: "unallocated",
      label: "Unallocated",
      sizeBytes: trailingBytes,
      colorIndex: 0,
      percent: (trailingBytes / totalBytes) * 100,
    });
  }

  return segments;
}

function getInitDisabledReason(
  selectedDevice: StorageDevice | null,
  isTargetArmed: boolean,
  confirmInit: boolean,
): string | null {
  if (!selectedDevice) {
    return "Select a target device above to initialize its partition table.";
  }
  if (selectedDevice.isSystemDisk) {
    return "Blocked: partition table initialization is destructive and cannot run on a system disk.";
  }
  if (!isTargetArmed) {
    return "Arm the target device above before initializing a new partition table.";
  }
  if (!confirmInit) {
    return "Confirm that you understand initializing a partition table erases all existing partitions and data.";
  }
  return null;
}

export function PartitionPanel({
  selectedDevice,
  isTargetArmed,
  onRunningChange,
  onOperationComplete,
}: PartitionPanelProps) {
  const [tableInfo, setTableInfo] = useState<PartitionTableInfo | null>(null);
  const [isInspecting, setIsInspecting] = useState<boolean>(false);
  const [inspectError, setInspectError] = useState<string | null>(null);

  const [initScheme, setInitScheme] = useState<PartitionScheme>("gpt");
  const [confirmInit, setConfirmInit] = useState<boolean>(false);
  const [isInitializing, setIsInitializing] = useState<boolean>(false);
  const [initResult, setInitResult] = useState<OperationResult | null>(null);
  const [initError, setInitError] = useState<string | null>(null);

  const mountedRef = useRef<boolean>(true);
  const inspectSeqRef = useRef<number>(0);
  const initRunIdRef = useRef<number>(0);
  const isInitializingRef = useRef<boolean>(false);
  const selectedDeviceIdRef = useRef<string | null>(
    selectedDevice?.id ?? null,
  );

  selectedDeviceIdRef.current = selectedDevice?.id ?? null;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      onRunningChange?.(false);
    };
  }, [onRunningChange]);

  useEffect(() => {
    onRunningChange?.(isInitializing);
  }, [isInitializing, onRunningChange]);

  useEffect(() => {
    if (!isTargetArmed) {
      setConfirmInit(false);
    }
  }, [isTargetArmed]);

  const inspectDevice = useCallback(async (device: StorageDevice) => {
    const seq = ++inspectSeqRef.current;
    setIsInspecting(true);
    setInspectError(null);

    try {
      const info = await invoke<PartitionTableInfo>("inspect_partition_table", {
        device,
      });
      if (
        !mountedRef.current ||
        inspectSeqRef.current !== seq ||
        selectedDeviceIdRef.current !== device.id
      ) {
        return;
      }
      setTableInfo(info);
    } catch (err) {
      if (
        !mountedRef.current ||
        inspectSeqRef.current !== seq ||
        selectedDeviceIdRef.current !== device.id
      ) {
        return;
      }
      setTableInfo(null);
      setInspectError(
        formatErrorMessage(err, "Unable to inspect partition table."),
      );
    } finally {
      if (mountedRef.current && inspectSeqRef.current === seq) {
        setIsInspecting(false);
      }
    }
  }, []);

  useEffect(() => {
    if (!isInitializingRef.current) {
      setTableInfo(null);
      setInspectError(null);
      setInitResult(null);
      setInitError(null);
      setConfirmInit(false);
    }

    if (selectedDevice) {
      void inspectDevice(selectedDevice);
    } else {
      inspectSeqRef.current += 1;
      setIsInspecting(false);
    }
  }, [selectedDevice?.id, inspectDevice]);

  const mapSegments = useMemo(
    () => (tableInfo ? buildMapSegments(tableInfo) : []),
    [tableInfo],
  );

  const canInitialize =
    Boolean(selectedDevice) &&
    selectedDevice?.isSystemDisk === false &&
    isTargetArmed === true &&
    confirmInit === true &&
    !isInitializing &&
    !isInspecting;

  const initDisabledReason = isInitializing
    ? null
    : getInitDisabledReason(selectedDevice, isTargetArmed, confirmInit);

  const handleInitialize = async () => {
    if (!selectedDevice || !canInitialize) {
      return;
    }

    const runId = ++initRunIdRef.current;
    isInitializingRef.current = true;
    setIsInitializing(true);
    setInitError(null);
    setInitResult(null);

    try {
      const result = await invoke<OperationResult>(
        "initialize_partition_table",
        {
          device: selectedDevice,
          scheme: initScheme,
        },
      );
      if (!mountedRef.current || initRunIdRef.current !== runId) {
        return;
      }
      setInitResult(result);
      setConfirmInit(false);
      onOperationComplete?.();
      await inspectDevice(selectedDevice);
    } catch (err) {
      if (!mountedRef.current || initRunIdRef.current !== runId) {
        return;
      }
      setInitError(
        formatErrorMessage(
          err,
          "Partition table initialization failed. Check device lock state and elevation status.",
        ),
      );
    } finally {
      if (initRunIdRef.current === runId) {
        isInitializingRef.current = false;
        if (mountedRef.current) {
          setIsInitializing(false);
        }
      }
    }
  };

  return (
    <div className="partition-stack">
      <section className="panel" aria-label="Partition Table Inspector">
        <div className="panel-header">
          <div className="panel-title-group">
            <h3>Partition Table Inspection</h3>
            {tableInfo && (
              <span className="badge badge-readonly">
                {tableInfo.scheme.toUpperCase()}
              </span>
            )}
          </div>

          <button
            type="button"
            className="btn-secondary"
            disabled={!selectedDevice || isInspecting || isInitializing}
            onClick={() => {
              if (selectedDevice) {
                void inspectDevice(selectedDevice);
              }
            }}
          >
            {isInspecting ? "Inspecting..." : "Inspect Partition Table"}
          </button>
        </div>

        {!selectedDevice ? (
          <div className="state-box state-empty">
            <p>No device selected.</p>
            <p className="muted">
              Select any storage device above (including system disks for
              read-only inspection) to inspect its partition layout and 4K / 1 MiB
              alignment.
            </p>
          </div>
        ) : (
          <>
            {selectedDevice.isSystemDisk && (
              <div className="banner banner-info" role="status">
                <div className="banner-body">
                  <strong>Read-only inspection enabled</strong>
                  <p>
                    System disks can be inspected safely in read-only mode.
                    Destructive partition table initialization remains blocked.
                  </p>
                </div>
              </div>
            )}

            {inspectError && (
              <div className="banner banner-error" role="alert">
                <div className="banner-body">
                  <strong>Partition inspection failed</strong>
                  <p>{inspectError}</p>
                </div>
              </div>
            )}

            {isInspecting && !tableInfo ? (
              <div className="state-box" role="status" aria-live="polite">
                <span className="spinner" aria-hidden="true" />
                <span>Reading partition table headers...</span>
              </div>
            ) : tableInfo ? (
              <div className="partition-inspect-body">
                <dl className="summary-grid">
                  <div className="summary-item">
                    <dt>Scheme</dt>
                    <dd>{tableInfo.scheme.toUpperCase()}</dd>
                  </div>
                  <div className="summary-item">
                    <dt>Sector Size</dt>
                    <dd className="tabular-nums">{tableInfo.sectorSize} B</dd>
                  </div>
                  <div className="summary-item">
                    <dt>Total Disk Capacity</dt>
                    <dd className="tabular-nums">
                      {formatBytes(tableInfo.totalBytes)}
                    </dd>
                  </div>
                  <div className="summary-item">
                    <dt>Partitions</dt>
                    <dd className="tabular-nums">
                      {tableInfo.partitions.length}
                    </dd>
                  </div>
                </dl>

                <div className="partition-map-section">
                  <div className="field-label-row">
                    <span className="preset-label">Partition Map</span>
                    <span className="muted">
                      Proportional layout across{" "}
                      {formatBytes(tableInfo.totalBytes)}
                    </span>
                  </div>
                  <div
                    className="partition-map-bar"
                    role="img"
                    aria-label={`Partition layout map with ${tableInfo.partitions.length} partitions`}
                  >
                    {mapSegments.map((seg) => {
                      const title = `${seg.label} — ${formatBytes(
                        seg.sizeBytes,
                      )} (${seg.percent.toFixed(1)}%)`;
                      const segClass =
                        seg.kind === "unallocated"
                          ? "partition-map-segment partition-map-unallocated"
                          : `partition-map-segment partition-map-color-${seg.colorIndex}`;
                      return (
                        <div
                          key={seg.key}
                          className={segClass}
                          style={{
                            flexGrow: Math.max(
                              seg.sizeBytes,
                              tableInfo.totalBytes * 0.02,
                            ),
                            flexBasis: 0,
                          }}
                          title={title}
                        >
                          <span className="partition-map-label">
                            {seg.label}
                          </span>
                          <span className="partition-map-size tabular-nums">
                            {formatBytes(seg.sizeBytes)}
                          </span>
                        </div>
                      );
                    })}
                  </div>
                </div>

                {tableInfo.partitions.length === 0 ? (
                  <div className="state-box state-empty">
                    <p>No partitions found.</p>
                    <p className="muted">
                      This disk appears unpartitioned ({tableInfo.scheme.toUpperCase()}).
                    </p>
                  </div>
                ) : (
                  <div className="bench-table-wrap">
                    <table className="bench-table">
                      <thead>
                        <tr>
                          <th scope="col">#</th>
                          <th scope="col">Name</th>
                          <th scope="col">Type</th>
                          <th scope="col">Start LBA</th>
                          <th scope="col">Size</th>
                          <th scope="col">4K / 1 MiB Alignment</th>
                        </tr>
                      </thead>
                      <tbody>
                        {tableInfo.partitions.map((part) => (
                          <tr key={`${part.index}-${part.startLba}`}>
                            <td className="tabular-nums">{part.index}</td>
                            <td>{part.name || "—"}</td>
                            <td>{part.typeLabel || "Unknown"}</td>
                            <td className="mono tabular-nums">
                              {part.startLba.toLocaleString()}
                            </td>
                            <td className="tabular-nums">
                              {formatBytes(part.sizeBytes)}
                            </td>
                            <td>
                              <div className="align-badges">
                                <span
                                  className={`badge ${
                                    part.isAligned4k
                                      ? "badge-aligned"
                                      : "badge-unaligned"
                                  }`}
                                >
                                  4K:{" "}
                                  {part.isAligned4k ? "Aligned" : "Unaligned"}
                                </span>
                                <span
                                  className={`badge ${
                                    part.isAligned1m
                                      ? "badge-aligned"
                                      : "badge-unaligned"
                                  }`}
                                >
                                  1 MiB:{" "}
                                  {part.isAligned1m ? "Aligned" : "Unaligned"}
                                </span>
                              </div>
                            </td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                )}
              </div>
            ) : null}
          </>
        )}
      </section>

      <section className="panel" aria-label="Initialize Partition Table">
        <div className="panel-header">
          <div className="panel-title-group">
            <h3>Initialize Partition Table</h3>
            <span className="badge badge-neutral">
              {initScheme.toUpperCase()}
            </span>
          </div>

          <button
            type="button"
            className="btn-danger"
            disabled={!canInitialize}
            onClick={() => void handleInitialize()}
          >
            {isInitializing
              ? "Initializing..."
              : `Initialize as ${initScheme.toUpperCase()}`}
          </button>
        </div>

        <fieldset
          className="mode-selector"
          disabled={
            isInitializing || !selectedDevice || selectedDevice.isSystemDisk
          }
        >
          <legend className="sr-only">Partition table scheme</legend>
          <label
            className={`mode-option ${initScheme === "gpt" ? "selected" : ""}`}
          >
            <input
              type="radio"
              name="init-partition-scheme"
              value="gpt"
              checked={initScheme === "gpt"}
              onChange={() => setInitScheme("gpt")}
              disabled={
                isInitializing || !selectedDevice || selectedDevice.isSystemDisk
              }
            />
            <div className="mode-option-content">
              <strong>GPT (GUID Partition Table)</strong>
              <span className="muted">
                Recommended modern layout supporting disks &gt;2 TiB and up to
                128 primary partitions.
              </span>
            </div>
          </label>

          <label
            className={`mode-option ${initScheme === "mbr" ? "selected" : ""}`}
          >
            <input
              type="radio"
              name="init-partition-scheme"
              value="mbr"
              checked={initScheme === "mbr"}
              onChange={() => setInitScheme("mbr")}
              disabled={
                isInitializing || !selectedDevice || selectedDevice.isSystemDisk
              }
            />
            <div className="mode-option-content">
              <strong>MBR (Master Boot Record)</strong>
              <span className="muted">
                Legacy partition table for BIOS systems and devices &le;2 TiB.
              </span>
            </div>
          </label>
        </fieldset>

        <label
          className={`checkbox-row checkbox-destructive ${
            !selectedDevice || selectedDevice.isSystemDisk || !isTargetArmed
              ? "checkbox-disabled"
              : ""
          }`}
        >
          <input
            type="checkbox"
            checked={confirmInit}
            disabled={
              isInitializing ||
              !selectedDevice ||
              selectedDevice.isSystemDisk ||
              !isTargetArmed
            }
            onChange={(e) => setConfirmInit(e.target.checked)}
          />
          <span>
            I understand initializing a new partition table erases all existing
            partitions and data on{" "}
            <strong>{selectedDevice?.name || "the selected device"}</strong>
          </span>
        </label>

        {initDisabledReason && (
          <p className="muted verify-hint" role="status">
            {initDisabledReason}
          </p>
        )}

        {initError && (
          <div className="banner banner-error" role="alert">
            <div className="banner-body">
              <strong>Initialization error</strong>
              <p>{initError}</p>
            </div>
          </div>
        )}

        {initResult && (
          <div
            className={`banner ${
              initResult.success ? "banner-success" : "banner-error"
            } verdict-banner`}
            role={initResult.success ? "status" : "alert"}
          >
            <div className="banner-body">
              <strong>
                {initResult.success
                  ? "Partition Table Initialized"
                  : "Initialization Failed"}
              </strong>
              <p>{initResult.summary}</p>
              {initResult.details && (
                <p className="mono">{initResult.details}</p>
              )}
            </div>
          </div>
        )}
      </section>
    </div>
  );
}
