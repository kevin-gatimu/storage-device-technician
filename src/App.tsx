import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import "./App.css";

interface PlatformCapabilities {
  os: string;
  arch: string;
  rawIoBackend: string;
  requiresElevationForRawWrite: boolean;
  features: string[];
}

interface StorageDevice {
  id: string;
  name: string;
  busType: string;
  reportedBytes: number;
  logicalSectorSize: number;
  removable: boolean;
  isSystemDisk: boolean;
  mountPoints: string[];
}

const TOOL_MODULES = [
  {
    id: "verify",
    name: "Fake Capacity & Surface Verify",
    summary: "Fast binary-search probe and full unbuffered write/read verification.",
  },
  {
    id: "benchmark",
    name: "Read / Write Speed Test",
    summary: "Sequential 1 MiB and Random 4K throughput, IOPS, and latency percentiles.",
  },
  {
    id: "format",
    name: "Format Device",
    summary: "FAT32 (>32 GB), exFAT, NTFS, and ext4 with cluster alignment.",
  },
  {
    id: "partition",
    name: "Partition Manager",
    summary: "Inspect, create, resize, and repair GPT and MBR partition tables.",
  },
  {
    id: "backup",
    name: "Backup & Restore Image",
    summary: "Block-level .img backup/restore with zstd compression and checksums.",
  },
  {
    id: "recovery",
    name: "Retrieve Deleted Items",
    summary: "Signature carving and filesystem-aware recovery to a separate target.",
  },
  {
    id: "wipe",
    name: "Low-Level Wipe & Soft Clean",
    summary: "Irreversible NIST/zero/random wipe or reversible metadata clean.",
  },
  {
    id: "health",
    name: "S.M.A.R.T. & USB Inspector",
    summary: "Drive health, wear level, temperature, and controller VID/PID checks.",
  },
] as const;

function App() {
  const [caps, setCaps] = useState<PlatformCapabilities | null>(null);
  const [devices, setDevices] = useState<StorageDevice[]>([]);
  const [activeTool, setActiveTool] = useState<string>(TOOL_MODULES[0].id);

  useEffect(() => {
    void invoke<PlatformCapabilities>("get_platform_capabilities")
      .then(setCaps)
      .catch(() => setCaps(null));
    void invoke<StorageDevice[]>("list_storage_devices")
      .then(setDevices)
      .catch(() => setDevices([]));
  }, []);

  const currentModule =
    TOOL_MODULES.find((item) => item.id === activeTool) ?? TOOL_MODULES[0];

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
              onClick={() => setActiveTool(mod.id)}
            >
              {mod.name}
            </button>
          ))}
        </nav>
      </aside>

      <main className="main">
        <header className="header">
          <div>
            <h2>{currentModule.name}</h2>
            <p className="muted">{currentModule.summary}</p>
          </div>
          <span className="badge">System Disk Protected</span>
        </header>

        <section className="panel">
          <h3>Connected Storage Devices</h3>
          {devices.length === 0 ? (
            <p className="muted">
              No devices enumerated yet — cross-platform discovery module is ready
              to be implemented in <code>src-tauri/src/storage/</code>.
            </p>
          ) : (
            <ul className="device-list">
              {devices.map((dev) => (
                <li key={dev.id} className="device-row">
                  <span>{dev.name}</span>
                  <span className="muted">{dev.id}</span>
                </li>
              ))}
            </ul>
          )}
        </section>

        {caps && (
          <section className="panel">
            <h3>Runtime Backend</h3>
            <p className="mono">{caps.rawIoBackend}</p>
          </section>
        )}
      </main>
    </div>
  );
}

export default App;
