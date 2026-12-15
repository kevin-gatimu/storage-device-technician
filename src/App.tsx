import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { VerifyPanel } from "./components/VerifyPanel";
import { BenchmarkPanel } from "./components/BenchmarkPanel";
import { FormatPanel } from "./components/FormatPanel";
import { PartitionPanel } from "./components/PartitionPanel";
import { BackupPanel } from "./components/BackupPanel";
import { RecoveryPanel } from "./components/RecoveryPanel";
import { WipePanel } from "./components/WipePanel";
import { BootablePanel } from "./components/BootablePanel";
import { HealthPanel } from "./components/HealthPanel";
import { UpdateChecker } from "./components/UpdateChecker";
import { formatBytes, formatErrorMessage } from "./utils/format";
import "./App.css";

export interface PlatformCapabilities {
  os: string;
  arch: string;
  rawIoBackend: string;
  requiresElevationForRawWrite: boolean;
  features: string[];
  wsl2Available: boolean;
  supportedFilesystems: string[];
}

export interface StorageDevice {
  id: string;
  name: string;
  busType: string;
  reportedBytes: number;
  logicalSectorSize: number;
  removable: boolean;
  isSystemDisk: boolean;
  mountPoints: string[];
}

type ToolSafetyMode = "read-only" | "mixed" | "destructive";

interface ToolModule {
  id: string;
  name: string;
  summary: string;
  safetyMode: ToolSafetyMode;
}

const TOOL_MODULES: readonly ToolModule[] = [
  {
    id: "verify",
    name: "Fake Capacity & Surface Verify",
    summary: "Fast binary-search probe and full unbuffered write/read verification.",
    safetyMode: "destructive",
  },
  {
    id: "benchmark",
    name: "Read / Write Speed Test",
    summary: "Sequential 1 MiB and Random 4K throughput, IOPS, and latency percentiles.",
    safetyMode: "mixed",
  },
  {
    id: "format",
    name: "Format Device",
    summary: "FAT32 (>32 GB), exFAT, NTFS, and ext4 with cluster alignment.",
    safetyMode: "destructive",
  },
  {
    id: "partition",
    name: "Partition Manager",
    summary: "Inspect, create, resize, and repair GPT and MBR partition tables.",
    safetyMode: "destructive",
  },
  {
    id: "backup",
    name: "Backup & Restore Image",
    summary: "Block-level .img backup/restore with zstd compression and checksums.",
    safetyMode: "mixed",
  },
  {
    id: "recovery",
    name: "Retrieve Deleted Items",
    summary: "Signature carving and filesystem-aware recovery to a separate target.",
    safetyMode: "read-only",
  },
  {
    id: "wipe",
    name: "Low-Level Wipe & Soft Clean",
    summary: "Irreversible NIST/zero/random wipe or reversible metadata clean.",
    safetyMode: "destructive",
  },
  {
    id: "bootable",
    name: "Bootable Windows Disk",
    summary: "Create Windows To Go (live OS) or Bootable Windows Installer on USB, SSD, or HDD.",
    safetyMode: "destructive",
  },
  {
    id: "health",
    name: "S.M.A.R.T. & USB Inspector",
    summary: "Drive health, wear level, temperature, and controller VID/PID checks.",
    safetyMode: "read-only",
  },
];

function formatSectorSize(sectorSize: number): string {
  if (!Number.isFinite(sectorSize) || sectorSize <= 0) {
    return "Unknown";
  }
  return `${sectorSize} B`;
}

function formatMountPoints(mountPoints: string[]): string {
  return mountPoints.length > 0 ? mountPoints.join(", ") : "Unmounted";
}

function App() {
  const [caps, setCaps] = useState<PlatformCapabilities | null>(null);
  const [devices, setDevices] = useState<StorageDevice[]>([]);
  const [loadingDevices, setLoadingDevices] = useState<boolean>(true);
  const [devicesError, setDevicesError] = useState<string | null>(null);
  const [selectedDeviceId, setSelectedDeviceId] = useState<string | null>(null);
  const [activeTool, setActiveTool] = useState<string>(TOOL_MODULES[0].id);
  const [targetArmed, setTargetArmed] = useState<boolean>(false);
  const [isOperationRunning, setIsOperationRunning] = useState<boolean>(false);

  const deviceRequestSeq = useRef(0);

  const refreshDevices = useCallback(async () => {
    const requestId = ++deviceRequestSeq.current;
    setLoadingDevices(true);
    setDevicesError(null);

    try {
      const list = await invoke<StorageDevice[]>("list_storage_devices");
      if (requestId !== deviceRequestSeq.current) {
        return;
      }
      setDevices(list);
      setSelectedDeviceId((prev) =>
        prev && list.some((dev) => dev.id === prev) ? prev : null,
      );
    } catch (err) {
      if (requestId !== deviceRequestSeq.current) {
        return;
      }
      setDevices([]);
      setSelectedDeviceId(null);
      setTargetArmed(false);
      setDevicesError(
        formatErrorMessage(
          err,
          "Unable to enumerate connected storage devices.",
        ),
      );
    } finally {
      if (requestId === deviceRequestSeq.current) {
        setLoadingDevices(false);
      }
    }
  }, []);

  useEffect(() => {
    void invoke<PlatformCapabilities>("get_platform_capabilities")
      .then(setCaps)
      .catch(() => setCaps(null));
    void refreshDevices();
  }, [refreshDevices]);

  const currentModule =
    TOOL_MODULES.find((item) => item.id === activeTool) ?? TOOL_MODULES[0];

  const selectedDevice =
    devices.find((dev) => dev.id === selectedDeviceId) ?? null;

  const isSelectedSystemDisk = selectedDevice?.isSystemDisk === true;
  const isTargetArmed =
    Boolean(selectedDevice) &&
    !isSelectedSystemDisk &&
    currentModule.safetyMode !== "read-only" &&
    targetArmed;

  const handleSelectTool = (toolId: string) => {
    if (isOperationRunning) {
      return;
    }
    setActiveTool(toolId);
    setTargetArmed(false);
  };

  const handleSelectDevice = (device: StorageDevice) => {
    if (isOperationRunning) {
      return;
    }
    setSelectedDeviceId(device.id);
    setTargetArmed(false);
  };

  const handleToggleArm = () => {
    if (isOperationRunning || !selectedDevice || selectedDevice.isSystemDisk) {
      if (!isOperationRunning) {
        setTargetArmed(false);
      }
      return;
    }
    setTargetArmed((prev) => !prev);
  };

  return (
    <div className="shell">
      <aside className="sidebar">
        <div className="brand">
          <span className="brand-mark">SDT</span>
          <div>
            <h1>Storage Technician</h1>
            <p className="muted">
              {caps ? `${caps.os} · ${caps.arch}` : "Detecting platform..."}
            </p>
          </div>
        </div>
        <nav className="nav" aria-label="Storage tools">
          {TOOL_MODULES.map((mod) => (
            <button
              key={mod.id}
              type="button"
              className={mod.id === activeTool ? "nav-item active" : "nav-item"}
              disabled={isOperationRunning && mod.id !== activeTool}
              onClick={() => handleSelectTool(mod.id)}
            >
              {mod.name}
            </button>
          ))}
        </nav>
        <UpdateChecker disabled={isOperationRunning} />
      </aside>

      <main className="main">
        <header className="header">
          <div>
            <h2>{currentModule.name}</h2>
            <p className="muted">{currentModule.summary}</p>
          </div>
          <span className="badge badge-protected-pill">
            System Disk Protection Active
          </span>
        </header>

        <section className="panel" aria-label="Device Discovery">
          <div className="panel-header">
            <div className="panel-title-group">
              <h3>Connected Storage Devices</h3>
              {!loadingDevices && !devicesError && (
                <span className="count-pill">{devices.length} detected</span>
              )}
            </div>
            <button
              type="button"
              className="btn-secondary"
              onClick={() => void refreshDevices()}
              disabled={loadingDevices || isOperationRunning}
            >
              {loadingDevices ? "Refreshing..." : "Refresh"}
            </button>
          </div>

          {devicesError && (
            <div className="banner banner-error" role="alert">
              <div className="banner-body">
                <strong>Device enumeration failed</strong>
                <p>{devicesError}</p>
              </div>
              <button
                type="button"
                className="btn-secondary"
                onClick={() => void refreshDevices()}
                disabled={loadingDevices}
              >
                Retry
              </button>
            </div>
          )}

          {loadingDevices && devices.length === 0 ? (
            <div className="state-box" role="status" aria-live="polite">
              <span className="spinner" aria-hidden="true" />
              <span>Scanning connected storage devices...</span>
            </div>
          ) : !devicesError && devices.length === 0 ? (
            <div className="state-box state-empty">
              <p>No storage devices found.</p>
              <p className="muted">
                Connect a drive or click Refresh to re-scan attached physical
                disks.
              </p>
            </div>
          ) : (
            <ul
              className="device-list"
              aria-busy={loadingDevices}
              aria-label="Storage device list"
            >
              {devices.map((dev) => {
                const isSelected = dev.id === selectedDeviceId;
                const rowClasses = [
                  "device-card",
                  isSelected ? "selected" : "",
                  dev.isSystemDisk ? "system-disk" : "",
                ]
                  .filter(Boolean)
                  .join(" ");

                return (
                  <li key={dev.id}>
                    <button
                      type="button"
                      className={rowClasses}
                      aria-pressed={isSelected}
                      disabled={isOperationRunning}
                      onClick={() => handleSelectDevice(dev)}
                    >
                      <div className="device-card-top">
                        <div className="device-title-row">
                          <span className="device-name">
                            {dev.name || "Unnamed Storage Device"}
                          </span>
                          {dev.removable && (
                            <span className="badge badge-removable">
                              Removable
                            </span>
                          )}
                          {dev.isSystemDisk && (
                            <span className="badge badge-protected">
                              System Disk (Protected)
                            </span>
                          )}
                        </div>
                        <span className="device-capacity">
                          {formatBytes(dev.reportedBytes)}
                        </span>
                      </div>

                      <div className="device-meta">
                        <span className="mono" title="Device identifier">
                          {dev.id}
                        </span>
                        <span>Bus: {dev.busType || "Unknown"}</span>
                        <span>
                          Sector: {formatSectorSize(dev.logicalSectorSize)}
                        </span>
                        <span>
                          Mounts: {formatMountPoints(dev.mountPoints)}
                        </span>
                      </div>
                    </button>
                  </li>
                );
              })}
            </ul>
          )}
        </section>

        <section className="panel" aria-label="Active Tool Workspace">
          <div className="panel-header">
            <h3>Target Device — {currentModule.name}</h3>
            {selectedDevice && (
              <span
                className={
                  selectedDevice.isSystemDisk
                    ? "badge badge-blocked"
                    : currentModule.safetyMode === "read-only"
                      ? "badge badge-readonly"
                      : isTargetArmed
                        ? "badge badge-armed"
                        : "badge badge-neutral"
                }
              >
                {selectedDevice.isSystemDisk
                  ? "Read-only / Destructive Actions Blocked"
                  : currentModule.safetyMode === "read-only"
                    ? "Read-Only Operation"
                    : isTargetArmed
                      ? "Target Armed"
                      : "Target Not Armed"}
              </span>
            )}
          </div>

          {!selectedDevice ? (
            <div className="state-box state-empty">
              <p>No target device selected.</p>
              <p className="muted">
                Select a device from Connected Storage Devices above to view its
                summary and configure {currentModule.name}.
              </p>
            </div>
          ) : (
            <div className="workspace-body">
              <div className="workspace-summary-header">
                <div className="device-title-row">
                  <strong>
                    {selectedDevice.name || "Unnamed Storage Device"}
                  </strong>
                  {selectedDevice.removable && (
                    <span className="badge badge-removable">Removable</span>
                  )}
                  {selectedDevice.isSystemDisk && (
                    <span className="badge badge-protected">
                      System Disk (Protected)
                    </span>
                  )}
                </div>
                <span className="device-capacity">
                  {formatBytes(selectedDevice.reportedBytes)}
                </span>
              </div>

              <dl className="summary-grid">
                <div className="summary-item">
                  <dt>Device ID</dt>
                  <dd className="mono">{selectedDevice.id}</dd>
                </div>
                <div className="summary-item">
                  <dt>Capacity</dt>
                  <dd>
                    {formatBytes(selectedDevice.reportedBytes)}{" "}
                    <span className="muted">
                      ({selectedDevice.reportedBytes.toLocaleString()} bytes)
                    </span>
                  </dd>
                </div>
                <div className="summary-item">
                  <dt>Bus Type</dt>
                  <dd>{selectedDevice.busType || "Unknown"}</dd>
                </div>
                <div className="summary-item">
                  <dt>Logical Sector Size</dt>
                  <dd>{formatSectorSize(selectedDevice.logicalSectorSize)}</dd>
                </div>
                <div className="summary-item">
                  <dt>Mount Points</dt>
                  <dd>{formatMountPoints(selectedDevice.mountPoints)}</dd>
                </div>
                <div className="summary-item">
                  <dt>Removable Media</dt>
                  <dd>{selectedDevice.removable ? "Yes" : "No (Fixed)"}</dd>
                </div>
              </dl>

              {selectedDevice.isSystemDisk ? (
                <div className="banner banner-blocked" role="status">
                  <div className="banner-body">
                    <strong>Read-only / destructive actions blocked</strong>
                    <p>
                      {selectedDevice.name} (<span className="mono">{selectedDevice.id}</span>) is
                      marked as a system disk. Write-verify, format, partition,
                      wipe, and image restore actions are blocked and cannot be
                      armed on this device.
                    </p>
                  </div>
                  <button
                    type="button"
                    className="btn-blocked"
                    disabled
                    aria-disabled="true"
                  >
                    Destructive Actions Blocked
                  </button>
                </div>
              ) : currentModule.safetyMode === "read-only" ? (
                <div className="banner banner-info">
                  <div className="banner-body">
                    <strong>Non-destructive target ready</strong>
                    <p>
                      {currentModule.name} does not overwrite data on the
                      selected source device.
                    </p>
                  </div>
                </div>
              ) : (
                <div className="banner banner-caution">
                  <div className="banner-body">
                    <strong>
                      {isTargetArmed
                        ? "Target armed for this session"
                        : "Target disarmed (safe default)"}
                    </strong>
                    <p>
                      {currentModule.safetyMode === "mixed"
                        ? "This tool includes destructive write operations. Explicitly arm the target before running write or restore actions."
                        : "This tool performs destructive disk writes. Explicitly arm the target before executing any operation."}
                    </p>
                  </div>
                  <button
                    type="button"
                    className={isTargetArmed ? "btn-armed" : "btn-secondary"}
                    disabled={isOperationRunning}
                    onClick={handleToggleArm}
                  >
                    {isTargetArmed ? "Disarm Target" : "Arm Target"}
                  </button>
                </div>
              )}
            </div>
          )}
        </section>

        {activeTool === "verify" && (
          <VerifyPanel
            selectedDevice={selectedDevice}
            isTargetArmed={isTargetArmed}
            onRunningChange={setIsOperationRunning}
          />
        )}

        {activeTool === "benchmark" && (
          <BenchmarkPanel
            selectedDevice={selectedDevice}
            isTargetArmed={isTargetArmed}
            onRunningChange={setIsOperationRunning}
          />
        )}

        {activeTool === "format" && (
          <FormatPanel
            selectedDevice={selectedDevice}
            isTargetArmed={isTargetArmed}
            caps={caps}
            onRunningChange={setIsOperationRunning}
            onOperationComplete={() => void refreshDevices()}
          />
        )}

        {activeTool === "partition" && (
          <PartitionPanel
            selectedDevice={selectedDevice}
            devices={devices}
            isTargetArmed={isTargetArmed}
            onRunningChange={setIsOperationRunning}
            onOperationComplete={() => void refreshDevices()}
          />
        )}

        {activeTool === "backup" && (
          <BackupPanel
            selectedDevice={selectedDevice}
            isTargetArmed={isTargetArmed}
            onRunningChange={setIsOperationRunning}
            onOperationComplete={() => void refreshDevices()}
          />
        )}

        {activeTool === "recovery" && (
          <RecoveryPanel
            selectedDevice={selectedDevice}
            onRunningChange={setIsOperationRunning}
          />
        )}

        {activeTool === "wipe" && (
          <WipePanel
            selectedDevice={selectedDevice}
            isTargetArmed={isTargetArmed}
            onRunningChange={setIsOperationRunning}
            onOperationComplete={() => void refreshDevices()}
          />
        )}

        {activeTool === "bootable" && (
          <BootablePanel
            selectedDevice={selectedDevice}
            isTargetArmed={isTargetArmed}
            onRunningChange={setIsOperationRunning}
            onOperationComplete={() => void refreshDevices()}
          />
        )}

        {activeTool === "health" && (
          <HealthPanel selectedDevice={selectedDevice} />
        )}

        {caps && (
          <section className="panel" aria-label="Runtime Backend">
            <div className="panel-header">
              <h3>Runtime Backend</h3>
              {caps.os === "windows" && (
                <span
                  className={`badge ${
                    caps.wsl2Available ? "badge-wsl-available" : "badge-neutral"
                  }`}
                >
                  WSL 2 Linux FS Bridge:{" "}
                  {caps.wsl2Available ? "Available" : "Not detected"}
                </span>
              )}
            </div>
            <p className="mono">{caps.rawIoBackend}</p>
          </section>
        )}
      </main>
    </div>
  );
}

export default App;
