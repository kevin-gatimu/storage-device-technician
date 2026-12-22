import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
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
import { deviceIdentityKey } from "./utils/deviceIdentity";
import { formatBytes, formatErrorMessage } from "./utils/format";
import { signalJobFinished } from "./utils/window";
import "./App.css";

export interface PlatformCapabilities {
  os: string;
  arch: string;
  rawIoBackend: string;
  requiresElevationForRawWrite: boolean;
  elevated: boolean;
  features: string[];
  wsl2Available: boolean;
  supportedFilesystems: string[];
}

export interface StorageDevice {
  id: string;
  name: string;
  busType: string;
  stableId: string | null;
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

const TOOL_GROUPS: readonly { name: string; toolIds: readonly string[] }[] = [
  { name: "Check a disk", toolIds: ["verify", "benchmark", "health"] },
  { name: "Set up a disk", toolIds: ["format", "partition", "bootable"] },
  { name: "Save your files", toolIds: ["recovery", "backup"] },
  { name: "Remove data", toolIds: ["wipe"] },
];

const TOOL_MODULES: readonly ToolModule[] = [
  {
    id: "verify",
    name: "Real capacity check",
    summary: "Find out whether a drive really holds what it claims, and whether any part of it is bad.",
    safetyMode: "destructive",
  },
  {
    id: "benchmark",
    name: "Speed test",
    summary: "Measure how fast a disk reads and writes large files and small ones.",
    safetyMode: "mixed",
  },
  {
    id: "format",
    name: "Format",
    summary: "Erase a disk and prepare it for use with FAT32, exFAT, NTFS or a Linux file system.",
    safetyMode: "destructive",
  },
  {
    id: "partition",
    name: "Partitions",
    summary: "See how a disk is divided, and create, resize, repair or copy its partitions.",
    safetyMode: "destructive",
  },
  {
    id: "backup",
    name: "Backup and restore",
    summary: "Copy folders or a whole disk to a safe place, and put them back later.",
    safetyMode: "mixed",
  },
  {
    id: "recovery",
    name: "Recover files",
    summary: "Get back deleted files, lost partitions and damaged documents.",
    safetyMode: "read-only",
  },
  {
    id: "wipe",
    name: "Erase a disk",
    summary: "Permanently remove everything, or do a quick clean that can be undone.",
    safetyMode: "destructive",
  },
  {
    id: "bootable",
    name: "Bootable Windows disk",
    summary: "Make a disk that installs Windows, or one that runs Windows by itself.",
    safetyMode: "destructive",
  },
  {
    id: "health",
    name: "Disk health",
    summary: "Read a drive's own report on its wear, temperature and errors.",
    safetyMode: "read-only",
  },
];

const DEVICE_POLL_MS = 2000;
// Windows can report a new disk before its drive letter is assigned, and the
// change token does not cover letters, so each change is listed once more.
const DEVICE_FOLLOW_UP_MS = 3000;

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
  const [selectedDeviceKey, setSelectedDeviceKey] = useState<string | null>(
    null,
  );
  const [activeTool, setActiveTool] = useState<string>(TOOL_MODULES[0].id);
  // Keyed by disk identity, so a different disk under the same id is disarmed.
  const [armedDeviceKeys, setArmedDeviceKeys] = useState<
    Record<string, boolean>
  >({});
  const [runningByTool, setRunningByTool] = useState<Record<string, boolean>>(
    {},
  );

  const [isEjecting, setIsEjecting] = useState<boolean>(false);
  const [ejectNotice, setEjectNotice] = useState<{
    ok: boolean;
    message: string;
  } | null>(null);
  const closeDialogRef = useRef<HTMLDialogElement | null>(null);

  const deviceRequestSeq = useRef(0);
  const foregroundRefreshRef = useRef(false);

  const setToolRunning = useCallback((toolId: string, running: boolean) => {
    setRunningByTool((prev) => {
      if (Boolean(prev[toolId]) === running) {
        return prev;
      }
      return { ...prev, [toolId]: running };
    });
  }, []);

  const toolRunningHandlers = useMemo(
    () => ({
      verify: (running: boolean) => setToolRunning("verify", running),
      benchmark: (running: boolean) => setToolRunning("benchmark", running),
      format: (running: boolean) => setToolRunning("format", running),
      partition: (running: boolean) => setToolRunning("partition", running),
      backup: (running: boolean) => setToolRunning("backup", running),
      recovery: (running: boolean) => setToolRunning("recovery", running),
      wipe: (running: boolean) => setToolRunning("wipe", running),
      bootable: (running: boolean) => setToolRunning("bootable", running),
    }),
    [setToolRunning],
  );

  // Selection and arming follow disk identity, so a removed disk loses both.
  const applyDeviceList = useCallback((list: StorageDevice[]) => {
    setDevices((prev) => {
      // Unchanged disks keep their object, so panels do not reload for them.
      const next = list.map(
        (dev) =>
          prev.find((old) => JSON.stringify(old) === JSON.stringify(dev)) ?? dev,
      );
      return next.length === prev.length &&
        next.every((dev, index) => dev === prev[index])
        ? prev
        : next;
    });
    setSelectedDeviceKey((prev) =>
      prev && list.some((dev) => deviceIdentityKey(dev) === prev) ? prev : null,
    );
    setArmedDeviceKeys((prev) => {
      const next: Record<string, boolean> = {};
      for (const dev of list) {
        const key = deviceIdentityKey(dev);
        if (!dev.isSystemDisk && prev[key]) {
          next[key] = true;
        }
      }
      return next;
    });
  }, []);

  const refreshDevices = useCallback(async () => {
    const requestId = ++deviceRequestSeq.current;
    foregroundRefreshRef.current = true;
    setLoadingDevices(true);
    setDevicesError(null);

    try {
      const list = await invoke<StorageDevice[]>("list_storage_devices");
      if (requestId !== deviceRequestSeq.current) {
        return;
      }
      applyDeviceList(list);
    } catch (err) {
      if (requestId !== deviceRequestSeq.current) {
        return;
      }
      setDevices([]);
      setSelectedDeviceKey(null);
      setArmedDeviceKeys({});
      setDevicesError(
        formatErrorMessage(
          err,
          "Unable to enumerate connected storage devices.",
        ),
      );
    } finally {
      if (requestId === deviceRequestSeq.current) {
        foregroundRefreshRef.current = false;
        setLoadingDevices(false);
      }
    }
  }, [applyDeviceList]);

  // Quiet refresh for hotplug: no loading state and no error. Returns false
  // when nothing was applied, so the caller can try again.
  const refreshDevicesInBackground = useCallback(async () => {
    if (foregroundRefreshRef.current) {
      return false;
    }
    const startSeq = deviceRequestSeq.current;
    try {
      const list = await invoke<StorageDevice[]>("list_storage_devices");
      // A manual refresh started meanwhile and is newer than this list.
      if (startSeq !== deviceRequestSeq.current) {
        return false;
      }
      setDevicesError(null);
      applyDeviceList(list);
      return true;
    } catch {
      return false;
    }
  }, [applyDeviceList]);

  useEffect(() => {
    let stopped = false;
    let inFlight = false;
    let timer: number | undefined;
    let knownToken: string | null = null;
    let followUpAt: number | null = null;

    // One self-rescheduling loop, so polls and refreshes never overlap.
    const poll = async () => {
      window.clearTimeout(timer);
      if (stopped || inFlight || document.hidden) {
        return;
      }
      inFlight = true;
      try {
        const token = await invoke<string>("get_device_change_token");
        if (stopped) {
          return;
        }
        if (knownToken === null) {
          knownToken = token;
        } else if (token !== knownToken) {
          followUpAt = null;
          if (await refreshDevicesInBackground()) {
            knownToken = token;
            followUpAt = Date.now() + DEVICE_FOLLOW_UP_MS;
          }
        } else if (followUpAt !== null && Date.now() >= followUpAt) {
          followUpAt = null;
          await refreshDevicesInBackground();
        }
      } catch {
        // Token errors stay silent; the next poll retries.
      } finally {
        inFlight = false;
        if (!stopped) {
          const delay =
            followUpAt === null
              ? DEVICE_POLL_MS
              : Math.min(DEVICE_POLL_MS, Math.max(0, followUpAt - Date.now()));
          timer = window.setTimeout(() => void poll(), delay);
        }
      }
    };

    const handleVisibilityChange = () => void poll();
    document.addEventListener("visibilitychange", handleVisibilityChange);
    void poll();

    return () => {
      stopped = true;
      window.clearTimeout(timer);
      document.removeEventListener("visibilitychange", handleVisibilityChange);
    };
  }, [refreshDevicesInBackground]);

  const handleOperationComplete = useCallback(() => {
    void refreshDevices();
  }, [refreshDevices]);

  useEffect(() => {
    void invoke<PlatformCapabilities>("get_platform_capabilities")
      .then(setCaps)
      .catch(() => setCaps(null));
    void refreshDevices();
  }, [refreshDevices]);

  const currentModule =
    TOOL_MODULES.find((item) => item.id === activeTool) ?? TOOL_MODULES[0];

  const selectedDevice =
    devices.find((dev) => deviceIdentityKey(dev) === selectedDeviceKey) ?? null;

  const isSelectedSystemDisk = selectedDevice?.isSystemDisk === true;
  const isTargetArmed =
    Boolean(selectedDevice) &&
    !isSelectedSystemDisk &&
    currentModule.safetyMode !== "read-only" &&
    Boolean(selectedDeviceKey && armedDeviceKeys[selectedDeviceKey]);

  const runningTools = TOOL_MODULES.filter(
    (mod) => runningByTool[mod.id] === true,
  );
  const anyRunning = runningTools.length > 0;

  const runningCountRef = useRef(0);
  useEffect(() => {
    if (runningTools.length < runningCountRef.current) {
      signalJobFinished();
    }
    runningCountRef.current = runningTools.length;
    if (runningTools.length === 0) {
      closeDialogRef.current?.close();
    }
  }, [runningTools.length]);

  // The backend holds the window open while a job runs and asks here instead.
  useEffect(() => {
    const unlisten = listen("close-blocked", () => {
      if (!closeDialogRef.current?.open) {
        closeDialogRef.current?.showModal();
      }
    });
    return () => {
      void unlisten.then((stop) => stop());
    };
  }, []);

  const canEject =
    selectedDevice !== null &&
    !selectedDevice.isSystemDisk &&
    (selectedDevice.removable ||
      selectedDevice.busType.toLowerCase() === "usb");

  const handleEject = async () => {
    if (!selectedDevice || isEjecting) {
      return;
    }
    const name = selectedDevice.name || "The disk";
    setIsEjecting(true);
    setEjectNotice(null);
    try {
      await invoke("eject_device", { device: selectedDevice });
      setSelectedDeviceKey(null);
      setEjectNotice({ ok: true, message: `${name} can now be unplugged.` });
    } catch (err) {
      setEjectNotice({
        ok: false,
        message: formatErrorMessage(err, "The disk could not be ejected."),
      });
    } finally {
      setIsEjecting(false);
    }
  };

  const handleSelectTool = (toolId: string) => {
    setActiveTool(toolId);
  };

  const handleSelectDevice = (device: StorageDevice) => {
    setSelectedDeviceKey(deviceIdentityKey(device));
    setEjectNotice(null);
  };

  const handleToggleArm = () => {
    if (!selectedDevice || selectedDevice.isSystemDisk) {
      return;
    }
    const devKey = deviceIdentityKey(selectedDevice);
    setArmedDeviceKeys((prev) => ({
      ...prev,
      [devKey]: !prev[devKey],
    }));
  };

  return (
    <div className="shell">
      <aside className="sidebar">
        <div className="brand">
          <img className="brand-mark" src="/icon.svg" alt="" />
          <div>
            <h1>Storage Technician</h1>
            <p className="muted">
              {caps ? `${caps.os} · ${caps.arch}` : "Detecting platform..."}
            </p>
          </div>
        </div>
        <nav className="nav" aria-label="Storage tools">
          {TOOL_GROUPS.map((group) => (
            <div key={group.name} className="nav-group">
              <p className="nav-group-name">{group.name}</p>
              {TOOL_MODULES.filter((mod) =>
                group.toolIds.includes(mod.id),
              ).map((mod) => (
            <button
              key={mod.id}
              type="button"
              className={mod.id === activeTool ? "nav-item active" : "nav-item"}
              onClick={() => handleSelectTool(mod.id)}
            >
              <span className="nav-item-label">{mod.name}</span>
              {runningByTool[mod.id] === true && (
                <span
                  className="running-dot"
                  title="Running in background"
                  aria-label="Running"
                >
                  ●
                </span>
              )}
            </button>
              ))}
            </div>
          ))}
        </nav>
        {caps && (
          <details className="system-details">
            <summary>System details</summary>
            <p>Disk access: {caps.rawIoBackend}</p>
            {caps.os === "windows" && (
              <p>WSL 2: {caps.wsl2Available ? "Available" : "Not detected"}</p>
            )}
          </details>
        )}
        <UpdateChecker disabled={anyRunning} />
      </aside>

      <main className="main">
        <header className="header">
          <div>
            <h2>{currentModule.name}</h2>
            <p className="muted">{currentModule.summary}</p>
          </div>
        </header>

        {caps && caps.requiresElevationForRawWrite && !caps.elevated && (
          <div className="banner banner-caution" role="status">
            <div className="banner-body">
              <strong>Administrator access is needed</strong>
              <p>
                Most tools here cannot open a disk without it.{" "}
                {caps.os === "windows"
                  ? "Close the app, right-click it and choose Run as administrator."
                  : "Close the app and start it again with sudo."}
              </p>
            </div>
          </div>
        )}

        {ejectNotice && (
          <div
            className={`banner ${ejectNotice.ok ? "banner-success" : "banner-error"}`}
            role={ejectNotice.ok ? "status" : "alert"}
          >
            <div className="banner-body">
              <strong>
                {ejectNotice.ok ? "Safe to remove" : "Could not eject the disk"}
              </strong>
              <p>{ejectNotice.message}</p>
            </div>
          </div>
        )}

        <section className="panel" aria-label="Device Discovery">
          <div className="panel-header">
            <div className="panel-title-group">
              <h3>Choose a disk</h3>
              {!loadingDevices && !devicesError && (
                <span className="count-pill">{devices.length} connected</span>
              )}
            </div>
            <button
              type="button"
              className="btn-secondary"
              onClick={() => void refreshDevices()}
              disabled={loadingDevices}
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
                const devKey = deviceIdentityKey(dev);
                const isSelected = devKey === selectedDeviceKey;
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
                          {dev.isSystemDisk ? (
                            <span className="badge badge-protected">
                              System disk, protected
                            </span>
                          ) : (
                            armedDeviceKeys[devKey] && (
                              <span className="badge badge-armed">
                                Unlocked
                              </span>
                            )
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

        {anyRunning && (
          <section
            className="active-tasks-bar"
            aria-label="Running tasks"
          >
            <span className="active-tasks-label">Running now</span>
            <div className="active-tasks-pills">
              {runningTools.map((mod) => (
                <button
                  key={mod.id}
                  type="button"
                  className={
                    mod.id === activeTool ? "task-pill active" : "task-pill"
                  }
                  onClick={() => handleSelectTool(mod.id)}
                >
                  <span className="running-dot" aria-hidden="true">
                    ●
                  </span>
                  <span>{mod.name}</span>
                  <span className="task-pill-action">
                    {mod.id === activeTool ? "Viewing" : "View"}
                  </span>
                </button>
              ))}
            </div>
          </section>
        )}

        <section
          className={isTargetArmed ? "disk-strip unlocked" : "disk-strip"}
          aria-label="Selected disk"
        >
          {!selectedDevice ? (
            <div className="disk-strip-text">
              <strong>No disk selected</strong>
              <p className="muted">
                Choose a disk above to use {currentModule.name}.
              </p>
            </div>
          ) : (
            <>
              <div className="disk-strip-text">
                <strong>
                  {selectedDevice.name || "Unnamed Storage Device"}{" "}
                  <span className="mono">{selectedDevice.id}</span>
                </strong>
                <p className="muted" role="status">
                  {selectedDevice.isSystemDisk
                    ? "This is your system disk, so actions that erase or overwrite it are blocked. Resizing a partition is still allowed."
                    : currentModule.safetyMode === "read-only"
                      ? "This tool only reads from the disk. Nothing on it will be changed."
                      : isTargetArmed
                        ? "Unlocked. Actions below can erase or overwrite this disk."
                        : currentModule.safetyMode === "mixed"
                          ? "Locked. You can read from this disk, but must unlock it before anything can overwrite it."
                          : "Locked. Unlock this disk before using actions that erase or overwrite it."}
                </p>
              </div>
              <div className="disk-strip-actions">
              {canEject && (
                <button
                  type="button"
                  className="btn-secondary"
                  onClick={() => void handleEject()}
                  disabled={isEjecting || anyRunning}
                >
                  {isEjecting ? "Ejecting..." : "Eject"}
                </button>
              )}
              {!selectedDevice.isSystemDisk &&
                currentModule.safetyMode !== "read-only" && (
                  <button
                    type="button"
                    className={isTargetArmed ? "btn-secondary" : "btn-unlock"}
                    onClick={handleToggleArm}
                  >
                    {isTargetArmed ? "Lock disk" : "Unlock disk"}
                  </button>
                )}
              </div>
            </>
          )}
        </section>

        <div
          className={
            activeTool === "verify" ? "tool-slot" : "tool-slot tool-slot-hidden"
          }
          aria-hidden={activeTool !== "verify"}
        >
          <VerifyPanel
            selectedDevice={selectedDevice}
            isTargetArmed={isTargetArmed}
            onRunningChange={toolRunningHandlers.verify}
          />
        </div>

        <div
          className={
            activeTool === "benchmark"
              ? "tool-slot"
              : "tool-slot tool-slot-hidden"
          }
          aria-hidden={activeTool !== "benchmark"}
        >
          <BenchmarkPanel
            selectedDevice={selectedDevice}
            isTargetArmed={isTargetArmed}
            onRunningChange={toolRunningHandlers.benchmark}
          />
        </div>

        <div
          className={
            activeTool === "format" ? "tool-slot" : "tool-slot tool-slot-hidden"
          }
          aria-hidden={activeTool !== "format"}
        >
          <FormatPanel
            selectedDevice={selectedDevice}
            isTargetArmed={isTargetArmed}
            caps={caps}
            onRunningChange={toolRunningHandlers.format}
            onOperationComplete={handleOperationComplete}
          />
        </div>

        <div
          className={
            activeTool === "partition"
              ? "tool-slot"
              : "tool-slot tool-slot-hidden"
          }
          aria-hidden={activeTool !== "partition"}
        >
          <PartitionPanel
            selectedDevice={selectedDevice}
            devices={devices}
            isTargetArmed={isTargetArmed}
            onRunningChange={toolRunningHandlers.partition}
            onOperationComplete={handleOperationComplete}
          />
        </div>

        <div
          className={
            activeTool === "backup" ? "tool-slot" : "tool-slot tool-slot-hidden"
          }
          aria-hidden={activeTool !== "backup"}
        >
          <BackupPanel
            selectedDevice={selectedDevice}
            isTargetArmed={isTargetArmed}
            onRunningChange={toolRunningHandlers.backup}
            onOperationComplete={handleOperationComplete}
          />
        </div>

        <div
          className={
            activeTool === "recovery"
              ? "tool-slot"
              : "tool-slot tool-slot-hidden"
          }
          aria-hidden={activeTool !== "recovery"}
        >
          <RecoveryPanel
            selectedDevice={selectedDevice}
            onRunningChange={toolRunningHandlers.recovery}
          />
        </div>

        <div
          className={
            activeTool === "wipe" ? "tool-slot" : "tool-slot tool-slot-hidden"
          }
          aria-hidden={activeTool !== "wipe"}
        >
          <WipePanel
            selectedDevice={selectedDevice}
            isTargetArmed={isTargetArmed}
            onRunningChange={toolRunningHandlers.wipe}
            onOperationComplete={handleOperationComplete}
          />
        </div>

        <div
          className={
            activeTool === "bootable"
              ? "tool-slot"
              : "tool-slot tool-slot-hidden"
          }
          aria-hidden={activeTool !== "bootable"}
        >
          <BootablePanel
            selectedDevice={selectedDevice}
            isTargetArmed={isTargetArmed}
            onRunningChange={toolRunningHandlers.bootable}
            onOperationComplete={handleOperationComplete}
          />
        </div>

        <div
          className={
            activeTool === "health" ? "tool-slot" : "tool-slot tool-slot-hidden"
          }
          aria-hidden={activeTool !== "health"}
        >
          <HealthPanel selectedDevice={selectedDevice} />
        </div>
      </main>

      <dialog
        ref={closeDialogRef}
        className="close-dialog"
        aria-labelledby="close-dialog-title"
      >
        <h3 id="close-dialog-title">A task is still running</h3>
        <p>
          {runningTools.map((mod) => mod.name).join(", ") || "A task"} will stop
          if you close now. A disk that is being changed may be left unusable
          until you format it again.
        </p>
        <div className="close-dialog-actions">
          <button
            type="button"
            className="btn-primary"
            autoFocus
            onClick={() => closeDialogRef.current?.close()}
          >
            Keep running
          </button>
          <button
            type="button"
            className="btn-danger"
            onClick={() => void invoke("quit_app")}
          >
            Stop and close
          </button>
        </div>
      </dialog>
    </div>
  );
}

export default App;
