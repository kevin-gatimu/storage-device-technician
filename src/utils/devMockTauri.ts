// Dev-only Tauri IPC mock (tree-shaken out of production builds via import.meta.env.DEV).
// Activated only when visiting `http://localhost:1420/?mock=1` for safe browser UI regression testing.

const MOCK_DEVICES = [
  {
    id: "\\\\.\\PhysicalDrive0",
    name: "SAMSUNG MZAL81T0HFLB-00BL2",
    busType: "NVMe",
    stableId: "MOCK-NVME-0001",
    reportedBytes: 1_024_209_543_168,
    logicalSectorSize: 512,
    removable: false,
    isSystemDisk: true,
    mountPoints: ["C:\\", "D:\\"],
  },
  {
    id: "\\\\.\\PhysicalDrive1",
    name: "SanDisk Ultra USB 3.0",
    busType: "USB",
    stableId: "MOCK-USB-0001",
    reportedBytes: 64_023_257_088,
    logicalSectorSize: 512,
    removable: true,
    isSystemDisk: false,
    mountPoints: ["E:\\"],
  },
];

// 1x1 blue PNG for inline preview testing.
const TINY_PNG_BASE64 =
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

type TauriChannelLike = { id?: number; onmessage?: (msg: unknown) => void };
const channels = new Map<number, (msg: unknown) => void>();
const channelIndexes = new Map<number, number>();
let nextCallbackId = 1;

export function installDevMockTauri(): void {
  const win = window as unknown as Record<string, unknown>;
  if (win.__TAURI_INTERNALS__) {
    return;
  }

  win.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} };
  win.__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
    transformCallback(cb: (msg: unknown) => void) {
      const id = nextCallbackId++;
      channels.set(id, cb);
      return id;
    },
    unregisterCallback(id: number) {
      channels.delete(id);
    },
    async invoke(cmd: string, args: Record<string, unknown> = {}) {
      const emitChannel = (key: string, payload: unknown) => {
        const ch = args[key] as TauriChannelLike | string | undefined;
        const id =
          typeof ch === "string" && ch.startsWith("__CHANNEL__:")
            ? Number(ch.slice("__CHANNEL__:".length))
            : typeof ch === "object"
              ? ch.id
              : undefined;
        if (id === undefined) {
          return;
        }
        // Tauri channels expect an ordered envelope and ignore bare payloads.
        const index = channelIndexes.get(id) ?? 0;
        channelIndexes.set(id, index + 1);
        channels.get(id)?.({ index, message: payload });
      };

      switch (cmd) {
        case "plugin:app|version":
          return "0.1.0-mock";
        case "get_platform_capabilities":
          return {
            os: "windows",
            arch: "x86_64",
            rawIoBackend: "Win32 CreateFileW / DeviceIoControl (Mock Mode)",
            requiresElevationForRawWrite: true,
            elevated: true,
            wsl2Available: true,
            supportedFilesystems: ["fat32", "exfat", "ntfs", "ext4", "btrfs", "xfs"],
            features: ["fake-capacity-verify", "bootable-windows-disk"],
          };
        case "list_storage_devices":
          return MOCK_DEVICES;
        case "get_device_change_token":
          return "mock-devices-1";
        case "save_report":
          return null;
        case "plugin:dialog|open": {
          const options = args.options as { directory?: boolean };
          return options.directory
            ? "D:\\mock\\folder"
            : "D:\\mock\\selected-file.iso";
        }
        case "plugin:dialog|save": {
          const options = args.options as { defaultPath?: string };
          const name = options.defaultPath ?? "output.bin";
          return /[\\/]/.test(name) ? name : `D:\\mock\\${name}`;
        }
        case "inspect_partition_table": {
          const dev = args.device as { id?: string; reportedBytes?: number } | undefined;
          const total = dev?.reportedBytes ?? 64_023_257_088;
          return {
            deviceId: dev?.id ?? "\\\\.\\PhysicalDrive1",
            scheme: "gpt",
            sectorSize: 512,
            totalBytes: total,
            unallocatedBytes: 10_737_418_240,
            partitions: [
              {
                index: 1,
                name: "USB_DATA",
                typeLabel: "Microsoft Basic Data",
                startLba: 2048,
                sizeBytes: total - 10_737_418_240,
                isAligned4k: true,
                isAligned1m: true,
                driveLetter: "E",
                filesystem: "NTFS",
                usedBytes: 12_000_000_000,
                freeBytes: total - 10_737_418_240 - 12_000_000_000,
                isHidden: false,
                bitlockerStatus: "Off",
              },
            ],
            smartSuggestions: [
              {
                partitionIndex: 1,
                currentBytes: total - 10_737_418_240,
                suggestedBytes: total,
                reclaimableBytes: 10_737_418_240,
                reason: "10.7 GB unallocated space immediately follows partition #1",
              },
            ],
          };
        }
        case "inspect_device_health": {
          const dev = args.device as { id?: string } | undefined;
          return {
            deviceId: dev?.id ?? "\\\\.\\PhysicalDrive1",
            overallStatus: "healthy",
            source: "Windows Storage Counter (Mock)",
            temperatureC: 34,
            wearPercent: 8,
            powerOnHours: 142,
            readErrors: 0,
            writeErrors: 0,
            firmwareVersion: "1.00",
            serialNumber: "SD123456",
            smartSupported: true,
            smartctlAvailable: false,
            attributes: [
              { name: "Temperature", value: "34 °C", status: "healthy" },
              { name: "Media Wear", value: "8%", status: "healthy" },
            ],
            usbInfo: {
              vendorId: "0781",
              productId: "5581",
              usbSpeed: "USB 3.0",
              manufacturer: "SanDisk",
              serialNumber: "SD123456",
            },
            summary: "Drive is healthy with zero read/write errors.",
          };
        }
        case "start_verify_device": {
          const heatmap = Array.from({ length: 64 }, (_, i) =>
            i < 16 ? "healthy" : "wraparound",
          );
          emitChannel("onEvent", {
            phase: "complete",
            percent: 100,
            processedBytes: 64_023_257_088,
            totalBytes: 64_023_257_088,
            throughputMbPerSec: 118.4,
            usableBytesEstimate: 16_005_814_272,
            corruptedBlocks: 48,
            heatmap,
          });
          return {
            deviceId: "\\\\.\\PhysicalDrive1",
            mode: args.mode ?? "fastProbe",
            reportedBytes: 64_023_257_088,
            usableBytes: 16_005_814_272,
            isFakeOrFaulty: true,
            wraparoundDetected: true,
            corruptedBlocks: 48,
            slowBlocks: 0,
            avgWriteMbPerSec: 94.2,
            avgReadMbPerSec: 118.4,
            elapsedMs: 1240,
            cancelled: false,
            summary: "Fake capacity detected: reports 64.0 GB but wraps around at 16.0 GB.",
            heatmap,
          };
        }
        case "scan_deleted_files": {
          emitChannel("onEvent", {
            phase: "complete",
            percent: 100,
            scannedBytes: 64_023_257_088,
            totalBytes: 64_023_257_088,
            filesFound: 1,
          });
          return {
            deviceId: "\\\\.\\PhysicalDrive1",
            scannedBytes: 64_023_257_088,
            files: [
              {
                id: "carved-0001",
                fileType: "png",
                extension: "png",
                category: "photo",
                offsetBytes: 1_048_576,
                sizeBytes: 24_576,
                confidence: "high",
              },
              ...(args.byName
                ? Array.from({ length: 450 }, (_, i) => ({
                    id: `deleted-${i}`,
                    fileType: "docx",
                    extension: "docx",
                    category: "document",
                    offsetBytes: 2_097_152 + i * 65_536,
                    sizeBytes: 48_000 + i,
                    confidence: ["high", "medium", "low"][i % 3],
                    name: `Report ${i + 1}.docx`,
                    folder: "Documents\\Work",
                  }))
                : []),
            ],
            limitReached: false,
            unreadableBytes: 0,
            elapsedMs: 420,
            cancelled: false,
            summary: "Found 1 recoverable file.",
          };
        }
        case "preview_carved_file":
          return {
            previewKind: "image",
            mimeType: "image/png",
            dataBase64: TINY_PNG_BASE64,
            textContent: null,
            hexDump: "89 50 4E 47 0D 0A 1A 0A 00 00 00 0D 49 48 44 52",
            truncated: false,
          };
        case "format_storage_device": {
          const quick = (args.request as { quickFormat: boolean }).quickFormat;
          const total = 64_023_257_088;
          const step = (phase: string, percent: number | null) =>
            emitChannel("onEvent", {
              phase,
              percent,
              processedBytes: (total * (percent ?? 0)) / 100,
              totalBytes: total,
              throughputMbPerSec: percent === null ? 0 : 92.5,
            });
          step("partitioning", null);
          await new Promise((resolve) => setTimeout(resolve, 600));
          for (const percent of quick ? [null] : [0, 20, 40, 60, 80, 99]) {
            step("formatting", percent);
            await new Promise((resolve) => setTimeout(resolve, 600));
          }
          return {
            success: true,
            deviceId: "\\\\.\\PhysicalDrive1",
            summary: "Formatted SanDisk Ultra USB 3.0 as exFAT (GPT)",
            details: "",
            usedWslBridge: false,
          };
        }
        case "cancel_job":
          // Mock jobs finish immediately, so there is never one left to cancel.
          return false;
        case "recover_carved_files": {
          const outputDir = `${String(args.outputDir)}\\recovered-mock`;
          return {
            outputDir,
            recoveredCount: 1,
            totalBytesRecovered: 24_576,
            savedPaths: [`${outputDir}\\carved-0001.png`],
            failed: [],
            unreadableBytes: 0,
            cancelled: false,
            summary: "Recovered 1 file.",
          };
        }
        default:
          return {
            success: true,
            deviceId: "\\\\.\\PhysicalDrive1",
            summary: `Mock executed '${cmd}' successfully.`,
            details: "Simulated in ?mock=1 dev mode.",
            usedWslBridge: false,
          };
      }
    },
  };
}
