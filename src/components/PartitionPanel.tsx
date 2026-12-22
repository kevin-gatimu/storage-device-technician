import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import type { StorageDevice } from "../App";
import type { ImageProgressEvent } from "./BackupPanel";
import type { OperationResult, PartitionScheme } from "./FormatPanel";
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

export type PartitionSchemeInfo = "gpt" | "mbr" | "raw";
export type PartitionFilesystem = "ntfs" | "exfat" | "fat32" | "ext4";
export type ConvertAction = "toGpt" | "toMbr" | "rebuildMbr" | "fat32ToNtfs";
export type BitlockerAction = "status" | "disable";

type WorkspaceTab =
  | "resize"
  | "create-delete-merge"
  | "quick-convert"
  | "properties-health"
  | "clone";

type SizeUnit = "GB" | "MB";

export interface PartitionEntry {
  index: number;
  name: string;
  typeLabel: string;
  startLba: number;
  sizeBytes: number;
  isAligned4k: boolean;
  isAligned1m: boolean;
  driveLetter?: string | null;
  filesystem?: string | null;
  usedBytes?: number | null;
  freeBytes?: number | null;
  isHidden?: boolean;
  bitlockerStatus?: string | null;
}

export interface SmartSpaceSuggestion {
  partitionIndex: number;
  currentBytes: number;
  suggestedBytes: number;
  reclaimableBytes: number;
  reason: string;
}

export interface PartitionTableInfo {
  deviceId: string;
  scheme: PartitionSchemeInfo;
  sectorSize: number;
  totalBytes: number;
  partitions: PartitionEntry[];
  unallocatedBytes: number;
  smartSuggestions: SmartSpaceSuggestion[];
}

interface PartitionPanelProps {
  selectedDevice: StorageDevice | null;
  devices?: StorageDevice[];
  isTargetArmed: boolean;
  onRunningChange?: (running: boolean) => void;
  onOperationComplete?: () => void;
}

interface CloneOperationReport {
  summary: string;
  details?: string;
  success?: boolean;
  bytesTransferred?: number;
  elapsedMs?: number;
  cancelled?: boolean;
}

interface MapSegment {
  key: string;
  kind: "partition" | "unallocated";
  partitionIndex: number | null;
  label: string;
  driveLetter: string | null;
  filesystem: string | null;
  sizeBytes: number;
  usedBytes: number | null;
  isHidden: boolean;
  bitlockerStatus: string | null;
  colorIndex: number;
  percent: number;
}

interface WorkspaceTabMeta {
  id: WorkspaceTab;
  title: string;
  subtitle: string;
}

const SEGMENT_COLORS = 6;
const MIB_BYTES = 1024 * 1024;
const GIB_BYTES = 1024 * 1024 * 1024;
const MIN_PARTITION_BYTES = 64 * MIB_BYTES;

const WORKSPACE_TABS: readonly WorkspaceTabMeta[] = [
  {
    id: "resize",
    title: "Resize / Extend",
    subtitle: "Extend C: or resize partitions",
  },
  {
    id: "create-delete-merge",
    title: "Create / Delete / Merge",
    subtitle: "Allocate, remove, or merge",
  },
  {
    id: "quick-convert",
    title: "Quick Partition & Convert",
    subtitle: "1-8 parts, MBR/GPT, FAT32->NTFS",
  },
  {
    id: "properties-health",
    title: "Properties, FS & BitLocker",
    subtitle: "Letter, label, hide, chkdsk, BDE",
  },
  {
    id: "clone",
    title: "Clone Disk / Migrate OS",
    subtitle: "Copy disk to another SSD/HDD",
  },
];

const FILESYSTEM_CHOICES: readonly { id: PartitionFilesystem; label: string }[] = [
  { id: "ntfs", label: "NTFS" },
  { id: "exfat", label: "exFAT" },
  { id: "fat32", label: "FAT32" },
  { id: "ext4", label: "ext4" },
];

const CONVERT_ACTIONS: readonly {
  id: ConvertAction;
  title: string;
  description: string;
  needsDriveLetter: boolean;
  erasesDisk?: boolean;
}[] = [
  {
    id: "toGpt",
    title: "Erase and initialize as GPT",
    description:
      "All partitions and data on this disk are lost. Leaves an empty GPT partition table.",
    needsDriveLetter: false,
    erasesDisk: true,
  },
  {
    id: "toMbr",
    title: "Erase and initialize as MBR",
    description:
      "All partitions and data on this disk are lost. Leaves an empty legacy MBR partition table (<=2 TiB).",
    needsDriveLetter: false,
    erasesDisk: true,
  },
  {
    id: "rebuildMbr",
    title: "Rebuild MBR",
    description: "Repair corrupted Master Boot Record boot code.",
    needsDriveLetter: false,
  },
  {
    id: "fat32ToNtfs",
    title: "FAT32 -> NTFS (Non-Destructive)",
    description: "Convert a FAT32 volume to NTFS in-place without formatting.",
    needsDriveLetter: true,
  },
];

const DRIVE_LETTERS = "DEFGHIJKLMNOPQRSTUVWXYZ".split("").map((l) => `${l}:`);

const CLONE_PHASE_LABELS: Record<ImageProgressEvent["phase"], string> = {
  reading: "Reading Source",
  writing: "Cloning Disk",
  verifying: "Verifying",
  complete: "Complete",
  cancelled: "Cancelled",
};

const CLONE_PHASE_BADGE_CLASSES: Record<ImageProgressEvent["phase"], string> = {
  reading: "phase-badge-reading",
  writing: "phase-badge-writing",
  verifying: "phase-badge-verifying",
  complete: "phase-badge-complete",
  cancelled: "phase-badge-cancelled",
};

function normalizeDriveLetter(raw?: string | null): string | null {
  if (!raw) {
    return null;
  }
  const match = raw.trim().match(/^([A-Za-z])(?::\\?)?$/);
  if (!match) {
    return null;
  }
  return `${match[1].toUpperCase()}:`;
}

function isBitlockerProtected(status?: string | null): boolean {
  if (!status) {
    return false;
  }
  const lower = status.trim().toLowerCase();
  return (
    lower.length > 0 &&
    lower !== "off" &&
    lower !== "disabled" &&
    lower !== "unencrypted" &&
    lower !== "none" &&
    lower !== "not encrypted"
  );
}

function clampNumber(value: number, min: number, max: number): number {
  if (!Number.isFinite(value)) {
    return min;
  }
  return Math.min(max, Math.max(min, value));
}

function unitBytes(unit: SizeUnit): number {
  // Decimal, to match the sizes formatBytes shows beside these fields.
  return unit === "GB" ? 1_000_000_000 : 1_000_000;
}

function formatUnitValue(bytes: number, unit: SizeUnit): string {
  const val = bytes / unitBytes(unit);
  // Rounded down so a prefilled maximum never exceeds the space available.
  return unit === "GB"
    ? (Math.floor(val * 100) / 100).toFixed(2)
    : Math.floor(val).toString();
}

function buildMapSegments(info: PartitionTableInfo): MapSegment[] {
  const totalBytes = Math.max(info.totalBytes, 1);
  if (info.partitions.length === 0) {
    const unalloc = info.unallocatedBytes > 0 ? info.unallocatedBytes : totalBytes;
    return [
      {
        key: "unallocated-all",
        kind: "unallocated",
        partitionIndex: null,
        label:
          info.scheme === "raw"
            ? "Raw / Unpartitioned"
            : "Unallocated Space",
        driveLetter: null,
        filesystem: null,
        sizeBytes: unalloc,
        usedBytes: null,
        isHidden: false,
        bitlockerStatus: null,
        colorIndex: 0,
        percent: 100,
      },
    ];
  }

  const sorted = [...info.partitions].sort((a, b) => a.startLba - b.startLba);
  const sectorSize = info.sectorSize > 0 ? info.sectorSize : 512;
  const minGapThreshold = Math.max(4 * MIB_BYTES, totalBytes * 0.005);

  const segments: MapSegment[] = [];
  let cursorBytes = 0;
  let accountedGapBytes = 0;

  for (let i = 0; i < sorted.length; i += 1) {
    const part = sorted[i];
    const partStartBytes = Math.max(0, part.startLba * sectorSize);
    const gapBytes = partStartBytes - cursorBytes;

    if (gapBytes >= minGapThreshold) {
      accountedGapBytes += gapBytes;
      segments.push({
        key: `gap-${i}`,
        kind: "unallocated",
        partitionIndex: null,
        label: "Unallocated",
        driveLetter: null,
        filesystem: null,
        sizeBytes: gapBytes,
        usedBytes: null,
        isHidden: false,
        bitlockerStatus: null,
        colorIndex: 0,
        percent: (gapBytes / totalBytes) * 100,
      });
    }

    const partBytes = Math.max(0, part.sizeBytes);
    const drive = normalizeDriveLetter(part.driveLetter);
    const rawName = part.name || part.typeLabel || `Partition ${part.index}`;
    const displayLabel = drive ? `${drive} ${rawName}` : `#${part.index} ${rawName}`;
    segments.push({
      key: `part-${part.index}-${part.startLba}`,
      kind: "partition",
      partitionIndex: part.index,
      label: displayLabel,
      driveLetter: drive,
      filesystem: part.filesystem ?? null,
      sizeBytes: partBytes,
      usedBytes: part.usedBytes ?? null,
      isHidden: Boolean(part.isHidden),
      bitlockerStatus: part.bitlockerStatus ?? null,
      colorIndex: i % SEGMENT_COLORS,
      percent: (partBytes / totalBytes) * 100,
    });

    cursorBytes = Math.max(cursorBytes, partStartBytes + partBytes);
  }

  const trailingBytes = totalBytes - cursorBytes;
  if (trailingBytes >= minGapThreshold) {
    accountedGapBytes += trailingBytes;
    segments.push({
      key: "gap-trailing",
      kind: "unallocated",
      partitionIndex: null,
      label: "Unallocated",
      driveLetter: null,
      filesystem: null,
      sizeBytes: trailingBytes,
      usedBytes: null,
      isHidden: false,
      bitlockerStatus: null,
      colorIndex: 0,
      percent: (trailingBytes / totalBytes) * 100,
    });
  } else if (info.unallocatedBytes > accountedGapBytes && info.unallocatedBytes >= minGapThreshold) {
    const remainingUnallocated = info.unallocatedBytes - accountedGapBytes;
    segments.push({
      key: "gap-reported",
      kind: "unallocated",
      partitionIndex: null,
      label: "Unallocated",
      driveLetter: null,
      filesystem: null,
      sizeBytes: remainingUnallocated,
      usedBytes: null,
      isHidden: false,
      bitlockerStatus: null,
      colorIndex: 0,
      percent: (remainingUnallocated / totalBytes) * 100,
    });
  }

  return segments;
}

function getArmedDestructiveReason(
  selectedDevice: StorageDevice | null,
  isTargetArmed: boolean,
  confirmed: boolean,
  actionLabel: string,
  confirmPrompt: string,
): string | null {
  if (!selectedDevice) {
    return `Select a target device above to ${actionLabel}.`;
  }
  if (selectedDevice.isSystemDisk) {
    return `Blocked: ${actionLabel} is destructive and cannot run on a system disk.`;
  }
  if (!isTargetArmed) {
    return `Unlock the disk above to ${actionLabel}.`;
  }
  if (!confirmed) {
    return confirmPrompt;
  }
  return null;
}

function formatPartitionOption(part: PartitionEntry): string {
  const drive = normalizeDriveLetter(part.driveLetter);
  const prefix = drive ? `${drive} ` : "";
  const label = part.name || part.typeLabel || `Partition ${part.index}`;
  const fs = part.filesystem ? ` · ${part.filesystem.toUpperCase()}` : "";
  return `#${part.index} ${prefix}${label}${fs} (${formatBytes(part.sizeBytes)})`;
}

export function PartitionPanel({
  selectedDevice,
  devices = [],
  isTargetArmed,
  onRunningChange,
  onOperationComplete,
}: PartitionPanelProps) {
  const [tableInfo, setTableInfo] = useState<PartitionTableInfo | null>(null);
  const [isInspecting, setIsInspecting] = useState<boolean>(false);
  const [inspectError, setInspectError] = useState<string | null>(null);

  const [selectedPartitionIndex, setSelectedPartitionIndex] = useState<
    number | null
  >(null);
  const [activeTab, setActiveTab] = useState<WorkspaceTab>("resize");

  // Shared operation feedback
  const [isBusy, setIsBusy] = useState<boolean>(false);
  const [busyLabel, setBusyLabel] = useState<string | null>(null);
  const [opError, setOpError] = useState<string | null>(null);
  const [opResult, setOpResult] = useState<OperationResult | null>(null);

  // Tab 1: Resize / Extend / Shrink
  const [resizeUnit, setResizeUnit] = useState<SizeUnit>("GB");
  const [resizeTargetBytes, setResizeTargetBytes] = useState<number>(0);
  const [resizeNumericInput, setResizeNumericInput] = useState<string>("");

  // Tab 2: Create / Delete / Merge
  const [createUnit, setCreateUnit] = useState<SizeUnit>("GB");
  const [createSizeInput, setCreateSizeInput] = useState<string>("");
  const [createFilesystem, setCreateFilesystem] =
    useState<PartitionFilesystem>("ntfs");
  const [createLabel, setCreateLabel] = useState<string>("");
  const [createDriveLetter, setCreateDriveLetter] = useState<string>("");
  const [confirmDelete, setConfirmDelete] = useState<boolean>(false);
  const [mergePrimaryIndex, setMergePrimaryIndex] = useState<number | null>(
    null,
  );
  const [mergeSecondaryIndex, setMergeSecondaryIndex] = useState<number | null>(
    null,
  );
  const [confirmMerge, setConfirmMerge] = useState<boolean>(false);

  // Tab 3: Quick Partition, Initialize & Convert
  const [quickScheme, setQuickScheme] = useState<PartitionScheme>("gpt");
  const [quickCount, setQuickCount] = useState<number>(2);
  const [quickFilesystem, setQuickFilesystem] =
    useState<PartitionFilesystem>("ntfs");
  const [quickLabelPrefix, setQuickLabelPrefix] = useState<string>("Volume");
  const [confirmQuickPartition, setConfirmQuickPartition] =
    useState<boolean>(false);

  const [initScheme, setInitScheme] = useState<PartitionScheme>("gpt");
  const [confirmInit, setConfirmInit] = useState<boolean>(false);

  const [convertAction, setConvertAction] = useState<ConvertAction>("toGpt");
  const [convertDriveLetter, setConvertDriveLetter] = useState<string>("");
  const [confirmConvert, setConfirmConvert] = useState<boolean>(false);

  // Tab 4: Properties, Check FS & BitLocker
  const [metaDriveLetter, setMetaDriveLetter] = useState<string>("");
  const [metaLabel, setMetaLabel] = useState<string>("");
  const [metaHidden, setMetaHidden] = useState<boolean>(false);
  const [checkRepair, setCheckRepair] = useState<boolean>(false);
  const [bitlockerDriveLetter, setBitlockerDriveLetter] = useState<string>("");
  const [confirmDisableBitlocker, setConfirmDisableBitlocker] =
    useState<boolean>(false);

  // Tab 5: Clone Disk / Migrate OS
  const [cloneTargetKey, setCloneTargetKey] = useState<string>("");
  const [confirmClone, setConfirmClone] = useState<boolean>(false);
  const [isCloning, setIsCloning] = useState<boolean>(false);
  const [isCancellingClone, setIsCancellingClone] = useState<boolean>(false);
  const [cloneProgress, setCloneProgress] = useState<ImageProgressEvent | null>(
    null,
  );
  const [cloneReport, setCloneReport] = useState<CloneOperationReport | null>(
    null,
  );

  const mountedRef = useRef<boolean>(true);
  const inspectSeqRef = useRef<number>(0);
  const opRunIdRef = useRef<number>(0);
  const cloneJobIdRef = useRef<string | null>(null);
  const isRunningRef = useRef<boolean>(false);
  const deviceKey = selectedDevice
    ? deviceIdentityKey(selectedDevice)
    : null;
  const selectedDeviceKeyRef = useRef<string | null>(deviceKey);

  selectedDeviceKeyRef.current = deviceKey;
  const anyRunning = isBusy || isCloning;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      onRunningChange?.(false);
    };
  }, [onRunningChange]);

  useEffect(() => {
    onRunningChange?.(anyRunning);
  }, [anyRunning, onRunningChange]);

  useEffect(() => {
    if (!isTargetArmed) {
      setConfirmInit(false);
      setConfirmDelete(false);
      setConfirmMerge(false);
      setConfirmQuickPartition(false);
      setConfirmConvert(false);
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
        selectedDeviceKeyRef.current !== deviceIdentityKey(device)
      ) {
        return;
      }
      setTableInfo({
        ...info,
        unallocatedBytes: info.unallocatedBytes ?? 0,
        smartSuggestions: info.smartSuggestions ?? [],
      });
    } catch (err) {
      if (
        !mountedRef.current ||
        inspectSeqRef.current !== seq ||
        selectedDeviceKeyRef.current !== deviceIdentityKey(device)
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
    // Table data and confirmations belong to one disk, so they are dropped even
    // while a job is running; job progress and results are kept until it ends.
    setTableInfo(null);
    setInspectError(null);
    setSelectedPartitionIndex(null);
    setConvertDriveLetter("");
    setBitlockerDriveLetter("");
    setConfirmInit(false);
    setConfirmDelete(false);
    setConfirmMerge(false);
    setConfirmQuickPartition(false);
    setConfirmConvert(false);
    setConfirmDisableBitlocker(false);
    setConfirmClone(false);

    // Results survive the disk being unplugged; picking another one clears them.
    if (!isRunningRef.current && deviceKey !== null) {
      setOpError(null);
      setOpResult(null);
      setCloneProgress(null);
      setCloneReport(null);
      setCloneTargetKey("");
    }

    if (selectedDevice) {
      void inspectDevice(selectedDevice);
    } else {
      inspectSeqRef.current += 1;
      setIsInspecting(false);
    }
  }, [deviceKey, inspectDevice]);

  const sortedPartitions = useMemo(() => {
    if (!tableInfo) {
      return [];
    }
    return [...tableInfo.partitions].sort((a, b) => a.startLba - b.startLba);
  }, [tableInfo]);

  // Keep selected partition synchronized when tableInfo refreshes
  useEffect(() => {
    if (!tableInfo || tableInfo.partitions.length === 0) {
      setSelectedPartitionIndex(null);
      return;
    }

    setSelectedPartitionIndex((prev) => {
      if (
        prev !== null &&
        tableInfo.partitions.some((part) => part.index === prev)
      ) {
        return prev;
      }
      const cDrive = tableInfo.partitions.find(
        (part) => normalizeDriveLetter(part.driveLetter) === "C:",
      );
      if (cDrive) {
        return cDrive.index;
      }
      const withLetter = tableInfo.partitions.find(
        (part) => normalizeDriveLetter(part.driveLetter) !== null,
      );
      return withLetter ? withLetter.index : tableInfo.partitions[0].index;
    });
  }, [tableInfo]);

  const selectedPartition = useMemo(
    () =>
      tableInfo?.partitions.find(
        (part) => part.index === selectedPartitionIndex,
      ) ?? null,
    [tableInfo, selectedPartitionIndex],
  );

  // Sync tab form fields when selected partition or unallocated space changes
  useEffect(() => {
    if (!selectedPartition) {
      setResizeTargetBytes(0);
      setResizeNumericInput("");
      setMetaDriveLetter("");
      setMetaLabel("");
      setMetaHidden(false);
      return;
    }

    const unit: SizeUnit =
      selectedPartition.sizeBytes >= GIB_BYTES ? "GB" : "MB";
    setResizeUnit(unit);
    setResizeTargetBytes(selectedPartition.sizeBytes);
    setResizeNumericInput(formatUnitValue(selectedPartition.sizeBytes, unit));

    const drive = normalizeDriveLetter(selectedPartition.driveLetter) ?? "";
    setMetaDriveLetter(drive);
    setMetaLabel(selectedPartition.name || "");
    setMetaHidden(Boolean(selectedPartition.isHidden));
    setBitlockerDriveLetter(drive);
    setConfirmDelete(false);
    setConfirmDisableBitlocker(false);

    if (
      selectedPartition.filesystem?.toLowerCase() === "fat32" &&
      drive.length > 0
    ) {
      setConvertDriveLetter(drive);
    }
  }, [
    selectedPartition?.index,
    selectedPartition?.sizeBytes,
    selectedPartition?.driveLetter,
    selectedPartition?.name,
    selectedPartition?.isHidden,
    selectedPartition?.filesystem,
  ]);

  useEffect(() => {
    if (!tableInfo) {
      return;
    }
    const unalloc = Math.max(0, tableInfo.unallocatedBytes);
    if (unalloc > 0) {
      const unit: SizeUnit = unalloc >= GIB_BYTES ? "GB" : "MB";
      setCreateUnit(unit);
      setCreateSizeInput(formatUnitValue(unalloc, unit));
    } else {
      setCreateSizeInput("");
    }
  }, [tableInfo?.deviceId, tableInfo?.unallocatedBytes]);

  useEffect(() => {
    if (sortedPartitions.length < 2) {
      setMergePrimaryIndex(null);
      setMergeSecondaryIndex(null);
      return;
    }
    const primaryIdx =
      selectedPartition &&
      sortedPartitions.some((p) => p.index === selectedPartition.index)
        ? selectedPartition.index
        : sortedPartitions[0].index;
    const pos = sortedPartitions.findIndex((p) => p.index === primaryIdx);
    const neighbor =
      pos >= 0 && pos + 1 < sortedPartitions.length
        ? sortedPartitions[pos + 1]
        : sortedPartitions[Math.max(0, pos - 1)];
    setMergePrimaryIndex(primaryIdx);
    setMergeSecondaryIndex(neighbor ? neighbor.index : null);
    setConfirmMerge(false);
  }, [sortedPartitions, selectedPartition?.index]);

  const mapSegments = useMemo(
    () => (tableInfo ? buildMapSegments(tableInfo) : []),
    [tableInfo],
  );

  const partitionByIndex = useMemo(() => {
    const map = new Map<number, PartitionEntry>();
    if (tableInfo) {
      for (const p of tableInfo.partitions) {
        map.set(p.index, p);
      }
    }
    return map;
  }, [tableInfo]);

  const eligibleCloneTargets = useMemo(() => {
    if (!selectedDevice) {
      return [];
    }
    return devices.filter(
      (dev) => dev.id !== selectedDevice.id && !dev.isSystemDisk,
    );
  }, [devices, selectedDevice]);

  useEffect(() => {
    // A running clone keeps its target, even if that disk is unplugged.
    if (isCloning) {
      return;
    }
    if (
      cloneTargetKey &&
      eligibleCloneTargets.some(
        (dev) => deviceIdentityKey(dev) === cloneTargetKey,
      )
    ) {
      return;
    }
    const [first] = eligibleCloneTargets;
    setCloneTargetKey(first ? deviceIdentityKey(first) : "");
    setConfirmClone(false);
  }, [eligibleCloneTargets, cloneTargetKey, isCloning]);

  const cloneTargetDevice =
    eligibleCloneTargets.find(
      (dev) => deviceIdentityKey(dev) === cloneTargetKey,
    ) ?? null;

  const runPartitionCommand = useCallback(
    async (
      label: string,
      command: string,
      args: Record<string, unknown>,
      options?: { refreshAfter?: boolean; resetConfirm?: () => void },
    ) => {
      if (isRunningRef.current) {
        return;
      }
      const runId = ++opRunIdRef.current;
      isRunningRef.current = true;
      setIsBusy(true);
      setBusyLabel(label);
      setOpError(null);
      setOpResult(null);

      try {
        const result = await invoke<OperationResult>(command, args);
        if (!mountedRef.current || opRunIdRef.current !== runId) {
          return;
        }
        setOpResult(result);
        options?.resetConfirm?.();
        if (options?.refreshAfter !== false && selectedDevice) {
          onOperationComplete?.();
          if (
            selectedDeviceKeyRef.current === deviceIdentityKey(selectedDevice)
          ) {
            await inspectDevice(selectedDevice);
          }
        }
      } catch (err) {
        if (!mountedRef.current || opRunIdRef.current !== runId) {
          return;
        }
        setOpError(formatErrorMessage(err, `${label} failed.`));
      } finally {
        if (opRunIdRef.current === runId) {
          isRunningRef.current = false;
          if (mountedRef.current) {
            setIsBusy(false);
            setBusyLabel(null);
          }
        }
      }
    },
    [inspectDevice, onOperationComplete, selectedDevice],
  );

  // Resize calculations
  const resizeBounds = useMemo(() => {
    if (!selectedPartition || !tableInfo) {
      return { minBytes: 0, maxBytes: 0, stepBytes: MIB_BYTES };
    }
    const usedFloor =
      selectedPartition.usedBytes !== null &&
      selectedPartition.usedBytes !== undefined
        ? selectedPartition.usedBytes + MIN_PARTITION_BYTES
        : MIN_PARTITION_BYTES;
    const minBytes = Math.min(selectedPartition.sizeBytes, usedFloor);
    const maxBytes =
      selectedPartition.sizeBytes + Math.max(0, tableInfo.unallocatedBytes);
    return {
      minBytes,
      maxBytes: Math.max(minBytes, maxBytes),
      stepBytes: MIB_BYTES,
    };
  }, [selectedPartition, tableInfo]);

  const handleResizeSliderChange = (nextBytes: number) => {
    const clamped = clampNumber(
      Math.round(nextBytes),
      resizeBounds.minBytes,
      resizeBounds.maxBytes,
    );
    setResizeTargetBytes(clamped);
    setResizeNumericInput(formatUnitValue(clamped, resizeUnit));
  };

  const handleResizeNumericChange = (raw: string) => {
    setResizeNumericInput(raw);
    const parsed = Number(raw);
    if (!Number.isFinite(parsed) || parsed <= 0) {
      return;
    }
    const rawBytes = Math.round(parsed * unitBytes(resizeUnit));
    const clamped = clampNumber(
      rawBytes,
      resizeBounds.minBytes,
      resizeBounds.maxBytes,
    );
    setResizeTargetBytes(clamped);
  };

  const handleResizeUnitChange = (nextUnit: SizeUnit) => {
    setResizeUnit(nextUnit);
    if (resizeTargetBytes > 0) {
      setResizeNumericInput(formatUnitValue(resizeTargetBytes, nextUnit));
    }
  };

  const resizeDeltaBytes = selectedPartition
    ? resizeTargetBytes - selectedPartition.sizeBytes
    : 0;

  const canApplyResize =
    Boolean(selectedDevice) &&
    Boolean(selectedPartition) &&
    !anyRunning &&
    !isInspecting &&
    resizeTargetBytes >= resizeBounds.minBytes &&
    resizeTargetBytes <= resizeBounds.maxBytes &&
    resizeDeltaBytes !== 0;

  const resizeDisabledReason =
    canApplyResize || anyRunning || isInspecting
      ? null
      : !selectedPartition
        ? "Select a partition to resize."
        : resizeDeltaBytes === 0
          ? "Enter a new size or move the slider to resize this partition."
          : "Choose a size between the minimum and maximum shown above.";

  // Create partition calculations
  const parsedCreateSizeBytes = useMemo(() => {
    const val = Number(createSizeInput);
    if (!Number.isFinite(val) || val <= 0) {
      return 0;
    }
    return Math.round(val * unitBytes(createUnit));
  }, [createSizeInput, createUnit]);

  const availableUnallocated = Math.max(0, tableInfo?.unallocatedBytes ?? 0);
  const createExceedsUnallocated =
    parsedCreateSizeBytes > availableUnallocated && availableUnallocated > 0;

  const canCreatePartition =
    Boolean(selectedDevice) &&
    Boolean(tableInfo) &&
    tableInfo?.scheme !== "raw" &&
    availableUnallocated >= MIN_PARTITION_BYTES &&
    parsedCreateSizeBytes >= MIN_PARTITION_BYTES &&
    !createExceedsUnallocated &&
    !anyRunning &&
    !isInspecting;

  const createDisabledReason =
    canCreatePartition || anyRunning || isInspecting
      ? null
      : tableInfo?.scheme === "raw"
        ? "Initialize this disk with a partition table first."
        : availableUnallocated < MIN_PARTITION_BYTES
          ? "This disk has no unallocated space for a new partition."
          : createExceedsUnallocated
            ? "Enter a size that fits in the available space."
            : "Enter a size for the new partition.";

  // Delete & Merge guards (Armed + Confirm + non-system)
  const deleteDisabledReason = anyRunning
    ? null
    : !selectedPartition
      ? "Select a partition from the map or table above to delete it."
      : getArmedDestructiveReason(
          selectedDevice,
          isTargetArmed,
          confirmDelete,
          "delete a partition",
          "Confirm that you understand deleting this partition destroys its filesystem and data.",
        );

  const canDeletePartition =
    deleteDisabledReason === null && !anyRunning && !isInspecting;

  const adjacentMergeTargets = useMemo(() => {
    if (mergePrimaryIndex === null) {
      return [];
    }
    const pos = sortedPartitions.findIndex(
      (p) => p.index === mergePrimaryIndex,
    );
    if (pos < 0) {
      return [];
    }
    const candidates: PartitionEntry[] = [];
    if (pos > 0) {
      candidates.push(sortedPartitions[pos - 1]);
    }
    if (pos + 1 < sortedPartitions.length) {
      candidates.push(sortedPartitions[pos + 1]);
    }
    return candidates;
  }, [sortedPartitions, mergePrimaryIndex]);

  const isMergeAdjacent =
    mergeSecondaryIndex !== null &&
    adjacentMergeTargets.some((p) => p.index === mergeSecondaryIndex);

  const mergeDisabledReason = anyRunning
    ? null
    : sortedPartitions.length < 2
      ? "At least two adjacent partitions are required to merge."
      : !isMergeAdjacent
        ? "Select two adjacent partitions to merge."
        : getArmedDestructiveReason(
            selectedDevice,
            isTargetArmed,
            confirmMerge,
            "merge partitions",
            "Confirm that you understand merging consolidates the secondary partition into the primary partition.",
          );

  const canMergePartitions =
    mergeDisabledReason === null && !anyRunning && !isInspecting;

  // Quick Partition & Initialize guards
  const quickPartitionDisabledReason = anyRunning
    ? null
    : quickCount < 1 || quickCount > 8
      ? "Partition count must be between 1 and 8."
      : getArmedDestructiveReason(
          selectedDevice,
          isTargetArmed,
          confirmQuickPartition,
          "quick-partition the disk",
          "Confirm that you understand quick partitioning erases all existing partitions and data on this device.",
        );

  const canQuickPartition =
    quickPartitionDisabledReason === null && !anyRunning && !isInspecting;

  const initDisabledReason = anyRunning
    ? null
    : getArmedDestructiveReason(
        selectedDevice,
        isTargetArmed,
        confirmInit,
        "initialize a new partition table",
        "Confirm that you understand initializing a partition table erases all existing partitions and data.",
      );

  const canInitialize =
    initDisabledReason === null && !anyRunning && !isInspecting;

  // Convert guard
  const selectedConvertMeta =
    CONVERT_ACTIONS.find((a) => a.id === convertAction) ?? CONVERT_ACTIONS[0];
  const normalizedConvertDrive = normalizeDriveLetter(convertDriveLetter);
  const convertEraseDisabledReason =
    anyRunning || !selectedConvertMeta.erasesDisk
      ? null
      : getArmedDestructiveReason(
          selectedDevice,
          isTargetArmed,
          confirmConvert,
          "erase and initialize the disk",
          "Confirm that you understand all partitions and data on this disk will be lost.",
        );
  const canConvert =
    Boolean(selectedDevice) &&
    convertEraseDisabledReason === null &&
    confirmConvert &&
    (!selectedConvertMeta.needsDriveLetter || normalizedConvertDrive !== null) &&
    !anyRunning &&
    !isInspecting;

  const convertDisabledReason =
    canConvert || anyRunning || isInspecting
      ? null
      : (convertEraseDisabledReason ??
        (selectedConvertMeta.needsDriveLetter && normalizedConvertDrive === null
          ? "Enter the drive letter of the volume to convert."
          : "Tick the confirmation above to continue."));

  // BitLocker guard
  const normalizedBitlockerDrive = normalizeDriveLetter(bitlockerDriveLetter);

  // Clone handler
  const handleStartClone = async () => {
    if (
      !selectedDevice ||
      !cloneTargetDevice ||
      cloneTargetDevice.isSystemDisk ||
      !confirmClone ||
      anyRunning
    ) {
      return;
    }

    const runId = ++opRunIdRef.current;
    const jobId = crypto.randomUUID();
    cloneJobIdRef.current = jobId;
    isRunningRef.current = true;
    setIsCloning(true);
    setIsCancellingClone(false);
    setOpError(null);
    setOpResult(null);
    setCloneReport(null);
    setCloneProgress({
      phase: "reading",
      percent: 0,
      processedBytes: 0,
      totalBytes: selectedDevice.reportedBytes,
      throughputMbPerSec: 0,
    });

    const channel = new Channel<ImageProgressEvent>();
    channel.onmessage = (evt) => {
      if (!mountedRef.current || opRunIdRef.current !== runId) {
        return;
      }
      setCloneProgress(evt);
    };

    try {
      const report = await invoke<CloneOperationReport>(
        "clone_disk_or_partition",
        {
          jobId,
          source: selectedDevice,
          target: cloneTargetDevice,
          onEvent: channel,
        },
      );
      if (!mountedRef.current || opRunIdRef.current !== runId) {
        return;
      }
      setCloneReport(report);
      setConfirmClone(false);
      onOperationComplete?.();
      if (selectedDeviceKeyRef.current === deviceIdentityKey(selectedDevice)) {
        await inspectDevice(selectedDevice);
      }
    } catch (err) {
      if (!mountedRef.current || opRunIdRef.current !== runId) {
        return;
      }
      setOpError(formatErrorMessage(err, "Disk clone operation failed."));
    } finally {
      if (opRunIdRef.current === runId) {
        isRunningRef.current = false;
        cloneJobIdRef.current = null;
        setOpError(clearCancelNotice);
        if (mountedRef.current) {
          setIsCloning(false);
          setIsCancellingClone(false);
        }
      }
    }
  };

  const handleCancelClone = async () => {
    if (!isCloning || isCancellingClone) {
      return;
    }
    const jobId = cloneJobIdRef.current;
    if (!jobId) {
      return;
    }
    setIsCancellingClone(true);
    setOpError(clearCancelNotice);
    let accepted = false;
    try {
      accepted = await invoke<boolean>("cancel_job", { jobId });
    } catch {
      accepted = false;
    }
    // Only report a refusal while this run is still the one on screen.
    if (!accepted && mountedRef.current && cloneJobIdRef.current === jobId) {
      setIsCancellingClone(false);
      setOpError(CANCEL_NOT_ACCEPTED_MESSAGE);
    }
  };

  const clonePercent = clampNumber(cloneProgress?.percent ?? 0, 0, 100);

  const operationBanners = (
    <>
      {opError && (
        <div className="banner banner-error" role="alert">
          <div className="banner-body">
            <strong>Operation failed</strong>
            <p>{opError}</p>
          </div>
        </div>
      )}

      {opResult && (
        <div
          className={`banner ${
            opResult.success ? "banner-success" : "banner-error"
          } verdict-banner`}
          role={opResult.success ? "status" : "alert"}
        >
          <div className="banner-body">
            <strong>
              {opResult.success ? "Operation Complete" : "Operation Failed"}
            </strong>
            <p>{opResult.summary}</p>
            {opResult.details && (
              <p className="mono">{opResult.details}</p>
            )}
          </div>
        </div>
      )}
    </>
  );

  const cloneTelemetry = (
    <>
      {cloneProgress && (
        <div className="verify-telemetry">
          <div className="progress-block">
            <div className="progress-header">
              <span className="progress-label">
                <span
                  className={`badge ${
                    CLONE_PHASE_BADGE_CLASSES[cloneProgress.phase]
                  }`}
                >
                  {CLONE_PHASE_LABELS[cloneProgress.phase]}
                </span>
              </span>
              <ProgressPercent value={clonePercent} running={isCloning} />
            </div>
            <div className="progress-track">
              <div
                className={`progress-fill ${
                  cloneProgress.phase === "cancelled"
                    ? "progress-fill-cancelled"
                    : "progress-fill-active"
                }`}
                style={{ width: `${clonePercent}%` }}
              />
            </div>
          </div>

          <dl className="telemetry-grid">
            <div className="summary-item">
              <dt>Transferred</dt>
              <dd className="tabular-nums">
                {formatBytes(cloneProgress.processedBytes)} /{" "}
                {formatBytes(cloneProgress.totalBytes)}
              </dd>
            </div>
            <div className="summary-item">
              <dt>Throughput</dt>
              <dd className="tabular-nums">
                {cloneProgress.throughputMbPerSec.toFixed(1)} MB/s
              </dd>
            </div>
          </dl>
        </div>
      )}

      {cloneReport && (
        <div
          className={`banner ${
            cloneReport.cancelled || cloneReport.success === false
              ? "banner-caution"
              : "banner-success"
          } verdict-banner`}
          role="status"
        >
          <div className="banner-body">
            <strong>
              {cloneReport.cancelled
                ? "Disk Clone Cancelled"
                : "Disk Clone Complete"}
            </strong>
            <p>{cloneReport.summary}</p>
            <div className="verdict-metrics">
              {cloneReport.bytesTransferred !== undefined && (
                <span>
                  Transferred:{" "}
                  <b>{formatBytes(cloneReport.bytesTransferred)}</b>
                </span>
              )}
              {cloneReport.elapsedMs !== undefined && (
                <span>
                  Elapsed:{" "}
                  <b>{formatDuration(cloneReport.elapsedMs)}</b>
                </span>
              )}
            </div>
            {cloneReport.details && (
              <p className="mono">{cloneReport.details}</p>
            )}
          </div>
        </div>
      )}
    </>
  );

  const hasJobState =
    anyRunning ||
    opError !== null ||
    opResult !== null ||
    cloneProgress !== null ||
    cloneReport !== null;

  return (
    <div className="partition-stack">
      <section className="panel" aria-label="Partition Table Inspector">
        <div className="panel-header">
          <div className="panel-title-group">
            <h3>Disk map</h3>
            {tableInfo && (
              <span className="badge badge-readonly">
                {tableInfo.scheme.toUpperCase()}
              </span>
            )}
            {tableInfo && tableInfo.unallocatedBytes > 0 && (
              <span className="badge badge-neutral">
                {formatBytes(tableInfo.unallocatedBytes)} Unallocated
              </span>
            )}
          </div>

          <button
            type="button"
            className="btn-secondary"
            disabled={!selectedDevice || isInspecting || anyRunning}
            onClick={() => {
              if (selectedDevice) {
                void inspectDevice(selectedDevice);
              }
            }}
          >
            {isInspecting ? "Inspecting..." : "Refresh Layout"}
          </button>
        </div>

        {!selectedDevice ? (
          <div className="state-box state-empty">
            <p>No device selected.</p>
            <p className="muted">
              Select any storage device above (including system disks for
              inspection, extending C:, or OS migration cloning).
            </p>
          </div>
        ) : (
          <>
            {selectedDevice.isSystemDisk && (
              <div className="banner banner-info" role="status">
                <div className="banner-body">
                  <strong>System Disk Safeguards Active</strong>
                  <p>
                    Read-only inspection, Smart Space Extend (C:), File System
                    Check, BitLocker status, and Clone OS to a secondary drive
                    are enabled. Delete, Merge, Quick Partition, and Initialize
                    remain blocked on system disks.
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
                <span>Reading partition table and volume usage...</span>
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
                    <dt>Total Capacity</dt>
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
                  <div className="summary-item">
                    <dt>Unallocated</dt>
                    <dd className="tabular-nums">
                      {formatBytes(tableInfo.unallocatedBytes)}
                    </dd>
                  </div>
                </dl>

                {tableInfo.smartSuggestions.length > 0 && (
                  <div className="smart-space-list">
                    {tableInfo.smartSuggestions.map((suggestion) => {
                      const targetPart = partitionByIndex.get(
                        suggestion.partitionIndex,
                      );
                      const drive = normalizeDriveLetter(
                        targetPart?.driveLetter,
                      );
                      const targetTitle = drive
                        ? `Partition #${suggestion.partitionIndex} (${drive})`
                        : `Partition #${suggestion.partitionIndex}`;

                      return (
                        <div
                          key={`${suggestion.partitionIndex}-${suggestion.suggestedBytes}`}
                          className="smart-space-banner"
                          role="region"
                          aria-label="Smart Space Adjustment"
                        >
                          <div className="banner-body">
                            <div className="result-banner-title">
                              <strong>Smart Space Adjustment</strong>
                              <span className="badge badge-aligned">
                                +{formatBytes(suggestion.reclaimableBytes)}{" "}
                                Reclaimable
                              </span>
                            </div>
                            <p>
                              <strong>{targetTitle}:</strong> {suggestion.reason}{" "}
                              ({formatBytes(suggestion.currentBytes)} &rarr;{" "}
                              {formatBytes(suggestion.suggestedBytes)})
                            </p>
                          </div>
                          <button
                            type="button"
                            className="btn-primary"
                            disabled={anyRunning || isInspecting}
                            onClick={() =>
                              void runPartitionCommand(
                                `Smart Extend ${targetTitle}`,
                                "resize_partition",
                                {
                                  device: selectedDevice,
                                  partitionIndex: suggestion.partitionIndex,
                                  newSizeBytes: suggestion.suggestedBytes,
                                },
                              )
                            }
                          >
                            {isBusy &&
                            busyLabel === `Smart Extend ${targetTitle}`
                              ? "Extending..."
                              : "1-Click Extend"}
                          </button>
                        </div>
                      );
                    })}
                  </div>
                )}

                <div className="partition-map-section">
                  <div className="field-label-row">
                    <span className="preset-label">
                      Interactive Disk Map (Click a partition to manage)
                    </span>
                    <span className="muted">
                      Proportional layout across{" "}
                      {formatBytes(tableInfo.totalBytes)}
                    </span>
                  </div>
                  <div
                    className="partition-map-bar"
                    role="group"
                    aria-label={`Interactive partition layout map with ${tableInfo.partitions.length} partitions`}
                  >
                    {mapSegments.map((seg) => {
                      const isSelected =
                        seg.kind === "partition" &&
                        seg.partitionIndex === selectedPartitionIndex;
                      const usedPct =
                        seg.usedBytes !== null && seg.sizeBytes > 0
                          ? clampNumber(
                              (seg.usedBytes / seg.sizeBytes) * 100,
                              0,
                              100,
                            )
                          : null;
                      const bitlockerActive = isBitlockerProtected(
                        seg.bitlockerStatus,
                      );
                      const tooltip =
                        seg.kind === "unallocated"
                          ? `${seg.label} — ${formatBytes(seg.sizeBytes)} (${seg.percent.toFixed(1)}%) — Click to create partition`
                          : `${seg.label}${seg.filesystem ? ` [${seg.filesystem.toUpperCase()}]` : ""} — ${formatBytes(seg.sizeBytes)}${usedPct !== null ? ` (${usedPct.toFixed(0)}% used)` : ""}`;

                      const segClass = [
                        "partition-map-segment",
                        seg.kind === "unallocated"
                          ? "partition-map-unallocated"
                          : `partition-map-color-${seg.colorIndex}`,
                        isSelected ? "selected" : "",
                      ]
                        .filter(Boolean)
                        .join(" ");

                      return (
                        <button
                          key={seg.key}
                          type="button"
                          className={segClass}
                          aria-pressed={isSelected}
                          style={{
                            flexGrow: Math.max(
                              seg.sizeBytes,
                              tableInfo.totalBytes * 0.03,
                            ),
                            flexBasis: 0,
                          }}
                          title={tooltip}
                          onClick={() => {
                            if (
                              seg.kind === "partition" &&
                              seg.partitionIndex !== null
                            ) {
                              setSelectedPartitionIndex(seg.partitionIndex);
                            } else if (seg.kind === "unallocated") {
                              setActiveTab("create-delete-merge");
                            }
                          }}
                        >
                          <div className="partition-map-top">
                            <span className="partition-map-label">
                              {seg.label}
                            </span>
                            {(seg.isHidden || bitlockerActive) && (
                              <span className="partition-map-flags">
                                {seg.isHidden && (
                                  <span className="map-flag-pill">Hidden</span>
                                )}
                                {bitlockerActive && (
                                  <span className="map-flag-pill map-flag-lock">
                                    BL
                                  </span>
                                )}
                              </span>
                            )}
                          </div>
                          <div className="partition-map-meta">
                            <span className="partition-map-size tabular-nums">
                              {formatBytes(seg.sizeBytes)}
                            </span>
                            {seg.filesystem && (
                              <span className="partition-map-fs">
                                {seg.filesystem.toUpperCase()}
                              </span>
                            )}
                          </div>
                          {usedPct !== null && (
                            <div
                              className="partition-used-track"
                              title={`Used: ${formatBytes(seg.usedBytes ?? 0)} / ${formatBytes(seg.sizeBytes)}`}
                            >
                              <div
                                className="partition-used-fill"
                                style={{ width: `${usedPct}%` }}
                              />
                            </div>
                          )}
                        </button>
                      );
                    })}
                  </div>
                </div>

                {tableInfo.partitions.length === 0 ? (
                  <div className="state-box state-empty">
                    <p>No partitions found.</p>
                    <p className="muted">
                      This disk appears unpartitioned (
                      {tableInfo.scheme.toUpperCase()}). Use Quick Partition &
                      Convert or Create Partition below.
                    </p>
                  </div>
                ) : (
                  <div className="bench-table-wrap">
                    <table className="bench-table partition-table">
                      <thead>
                        <tr>
                          <th scope="col">#</th>
                          <th scope="col">Drive</th>
                          <th scope="col">Name / Type</th>
                          <th scope="col">FS</th>
                          <th scope="col">Size</th>
                          <th scope="col">Used / Free</th>
                          <th scope="col">Flags</th>
                          <th scope="col">Alignment</th>
                        </tr>
                      </thead>
                      <tbody>
                        {sortedPartitions.map((part) => {
                          const isSelected =
                            part.index === selectedPartitionIndex;
                          const drive = normalizeDriveLetter(part.driveLetter);
                          const hasUsage =
                            part.usedBytes !== null &&
                            part.usedBytes !== undefined &&
                            part.sizeBytes > 0;
                          const usedPct = hasUsage
                            ? clampNumber(
                                ((part.usedBytes ?? 0) / part.sizeBytes) * 100,
                                0,
                                100,
                              )
                            : 0;
                          const bitlockerActive = isBitlockerProtected(
                            part.bitlockerStatus,
                          );

                          return (
                            <tr
                              key={`${part.index}-${part.startLba}`}
                              className={
                                isSelected ? "partition-row-selected" : ""
                              }
                              onClick={() =>
                                setSelectedPartitionIndex(part.index)
                              }
                            >
                              <td className="tabular-nums">{part.index}</td>
                              <td>
                                {drive ? (
                                  <span className="badge badge-removable">
                                    {drive}
                                  </span>
                                ) : (
                                  <span className="muted">—</span>
                                )}
                              </td>
                              <td>
                                <div className="partition-name-cell">
                                  <strong>{part.name || "—"}</strong>
                                  <span className="muted">
                                    {part.typeLabel || "Unknown"}
                                  </span>
                                </div>
                              </td>
                              <td>
                                {part.filesystem ? (
                                  part.filesystem.toUpperCase()
                                ) : (
                                  <span className="muted">—</span>
                                )}
                              </td>
                              <td className="tabular-nums">
                                {formatBytes(part.sizeBytes)}
                              </td>
                              <td>
                                {hasUsage ? (
                                  <div className="partition-usage-cell">
                                    <span className="tabular-nums">
                                      {formatBytes(part.usedBytes ?? 0)} /{" "}
                                      {formatBytes(
                                        part.freeBytes ??
                                          Math.max(
                                            0,
                                            part.sizeBytes -
                                              (part.usedBytes ?? 0),
                                          ),
                                      )}
                                    </span>
                                    <div className="partition-usage-mini-track">
                                      <div
                                        className="partition-usage-mini-fill"
                                        style={{ width: `${usedPct}%` }}
                                      />
                                    </div>
                                  </div>
                                ) : (
                                  <span className="muted">—</span>
                                )}
                              </td>
                              <td>
                                <div className="align-badges">
                                  {part.isHidden && (
                                    <span className="badge badge-neutral">
                                      Hidden
                                    </span>
                                  )}
                                  {bitlockerActive ? (
                                    <span className="badge badge-armed">
                                      BitLocker: {part.bitlockerStatus}
                                    </span>
                                  ) : part.bitlockerStatus ? (
                                    <span className="badge badge-neutral">
                                      {part.bitlockerStatus}
                                    </span>
                                  ) : null}
                                  {!part.isHidden && !part.bitlockerStatus && (
                                    <span className="muted">—</span>
                                  )}
                                </div>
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
                                    4K
                                  </span>
                                  <span
                                    className={`badge ${
                                      part.isAligned1m
                                        ? "badge-aligned"
                                        : "badge-unaligned"
                                    }`}
                                  >
                                    1 MiB
                                  </span>
                                </div>
                              </td>
                            </tr>
                          );
                        })}
                      </tbody>
                    </table>
                  </div>
                )}
              </div>
            ) : null}
          </>
        )}
      </section>

      {!selectedDevice && hasJobState && (
        <section className="panel" aria-label="Partition job status">
          <div className="panel-header">
            <div className="panel-title-group">
              <h3>Current task</h3>
              {isBusy && busyLabel && (
                <span className="badge badge-armed">Running: {busyLabel}</span>
              )}
            </div>
            {isCloning && (
              <button
                type="button"
                className="btn-secondary"
                disabled={isCancellingClone}
                onClick={() => void handleCancelClone()}
              >
                {isCancellingClone ? "Cancelling..." : "Cancel Clone"}
              </button>
            )}
          </div>
          {operationBanners}
          {cloneTelemetry}
        </section>
      )}

      {selectedDevice && (
        <section className="panel" aria-label="Partition Master Operations">
          <div className="panel-header">
            <div className="panel-title-group">
              <h3>Change partitions</h3>
              {selectedPartition && (
                <span className="badge badge-removable">
                  Selected: {formatPartitionOption(selectedPartition)}
                </span>
              )}
            </div>
            {isBusy && busyLabel && (
              <span className="badge badge-armed">Running: {busyLabel}</span>
            )}
          </div>

          <div
            className="partition-tabs"
            role="tablist"
            aria-label="Partition Master operation categories"
          >
            {WORKSPACE_TABS.map((tab) => (
              <button
                key={tab.id}
                type="button"
                role="tab"
                aria-selected={activeTab === tab.id}
                className={`partition-tab ${activeTab === tab.id ? "active" : ""}`}
                disabled={anyRunning}
                onClick={() => setActiveTab(tab.id)}
              >
                <strong>{tab.title}</strong>
                <span className="muted">{tab.subtitle}</span>
              </button>
            ))}
          </div>

          {operationBanners}

          {activeTab === "resize" && (
            <div className="partition-workspace" role="tabpanel">
              <div className="partition-subcard">
                <div className="panel-header">
                  <div className="panel-title-group">
                    <h4>Resize / Extend / Shrink Partition</h4>
                    {selectedPartition && (
                      <span className="badge badge-neutral">
                        {normalizeDriveLetter(selectedPartition.driveLetter) ??
                          `#${selectedPartition.index}`}
                      </span>
                    )}
                  </div>
                </div>

                {!selectedPartition || !tableInfo ? (
                  <div className="state-box state-empty">
                    <p>No partition selected to resize.</p>
                    <p className="muted">
                      Click a partition in the disk map or table above to extend
                      or shrink it.
                    </p>
                  </div>
                ) : (
                  <>
                    <div className="format-controls-grid">
                      <div className="form-section">
                        <label
                          htmlFor="resize-part-select"
                          className="preset-label"
                        >
                          Target Partition
                        </label>
                        <select
                          id="resize-part-select"
                          className="select-input"
                          value={selectedPartition.index}
                          disabled={anyRunning}
                          onChange={(e) =>
                            setSelectedPartitionIndex(Number(e.target.value))
                          }
                        >
                          {sortedPartitions.map((part) => (
                            <option key={part.index} value={part.index}>
                              {formatPartitionOption(part)}
                            </option>
                          ))}
                        </select>
                      </div>

                      <div className="form-section">
                        <div className="field-label-row">
                          <label
                            htmlFor="resize-numeric-input"
                            className="preset-label"
                          >
                            New Size ({resizeUnit})
                          </label>
                          <div className="unit-toggle">
                            <button
                              type="button"
                              className={`preset-btn ${resizeUnit === "GB" ? "active" : ""}`}
                              disabled={anyRunning}
                              onClick={() => handleResizeUnitChange("GB")}
                            >
                              GB
                            </button>
                            <button
                              type="button"
                              className={`preset-btn ${resizeUnit === "MB" ? "active" : ""}`}
                              disabled={anyRunning}
                              onClick={() => handleResizeUnitChange("MB")}
                            >
                              MB
                            </button>
                          </div>
                        </div>
                        <input
                          id="resize-numeric-input"
                          type="number"
                          step={resizeUnit === "GB" ? "0.1" : "1"}
                          className="text-input tabular-nums"
                          value={resizeNumericInput}
                          disabled={anyRunning}
                          onChange={(e) =>
                            handleResizeNumericChange(e.target.value)
                          }
                        />
                      </div>
                    </div>

                    <div className="resize-slider-block">
                      <div className="field-label-row">
                        <span className="muted">
                          Min: {formatBytes(resizeBounds.minBytes)}
                        </span>
                        <strong className="tabular-nums">
                          Preview: {formatBytes(resizeTargetBytes)} (
                          {resizeDeltaBytes >= 0 ? "+" : "-"}
                          {formatBytes(Math.abs(resizeDeltaBytes))})
                        </strong>
                        <span className="muted">
                          Max: {formatBytes(resizeBounds.maxBytes)}
                        </span>
                      </div>

                      <input
                        type="range"
                        aria-label="Partition new size slider"
                        className="partition-range-slider"
                        min={resizeBounds.minBytes}
                        max={resizeBounds.maxBytes}
                        step={resizeBounds.stepBytes}
                        value={resizeTargetBytes}
                        disabled={
                          anyRunning ||
                          resizeBounds.maxBytes <= resizeBounds.minBytes
                        }
                        onChange={(e) =>
                          handleResizeSliderChange(Number(e.target.value))
                        }
                      />

                      <div className="quick-fill-row">
                        <span className="quick-fill-label">Quick presets:</span>
                        <button
                          type="button"
                          className="btn-secondary btn-small"
                          disabled={anyRunning}
                          onClick={() =>
                            handleResizeSliderChange(
                              selectedPartition.sizeBytes,
                            )
                          }
                        >
                          Current ({formatBytes(selectedPartition.sizeBytes)})
                        </button>
                        {tableInfo.unallocatedBytes > 0 && (
                          <button
                            type="button"
                            className="btn-secondary btn-small"
                            disabled={anyRunning}
                            onClick={() =>
                              handleResizeSliderChange(resizeBounds.maxBytes)
                            }
                          >
                            Max Extend ({formatBytes(resizeBounds.maxBytes)})
                          </button>
                        )}
                      </div>
                    </div>

                    {resizeDeltaBytes < 0 && (
                      <div className="banner banner-caution" role="status">
                        <div className="banner-body">
                          <strong>Shrinking partition</strong>
                          <p>
                            Reducing size by{" "}
                            {formatBytes(Math.abs(resizeDeltaBytes))} frees
                            unallocated space after this partition. Ensure no
                            unmovable system files block the tail blocks.
                          </p>
                        </div>
                      </div>
                    )}
                  </>
                )}
                <div className="action-bar">
                  <button
                    type="button"
                    className="btn-primary"
                    disabled={!canApplyResize}
                    onClick={() => {
                      if (!selectedPartition) {
                        return;
                      }
                      void runPartitionCommand(
                        `Resize Partition #${selectedPartition.index}`,
                        "resize_partition",
                        {
                          device: selectedDevice,
                          partitionIndex: selectedPartition.index,
                          newSizeBytes: resizeTargetBytes,
                        },
                      );
                    }}
                  >
                    {isBusy ? "Resizing..." : "Apply Resize"}
                  </button>
                  {resizeDisabledReason && (
                    <p className="muted verify-hint" role="status">
                      {resizeDisabledReason}
                    </p>
                  )}
                </div>
              </div>
            </div>
          )}

          {activeTab === "create-delete-merge" && (
            <div className="partition-workspace" role="tabpanel">
              <div className="partition-subcard">
                <div className="panel-header">
                  <div className="panel-title-group">
                    <h4>Create Partition from Unallocated Space</h4>
                    <span className="badge badge-neutral">
                      Available: {formatBytes(availableUnallocated)}
                    </span>
                  </div>
                </div>

                {tableInfo?.scheme === "raw" ? (
                  <p className="muted">
                    Initialize this RAW disk as GPT or MBR in the Quick
                    Partition &amp; Convert tab before creating partitions.
                  </p>
                ) : availableUnallocated < MIN_PARTITION_BYTES ? (
                  <p className="muted">
                    No sufficient unallocated space available (minimum{" "}
                    {formatBytes(MIN_PARTITION_BYTES)} required). Shrink or
                    delete an existing partition first.
                  </p>
                ) : (
                  <div className="format-controls-grid">
                    <div className="form-section">
                      <div className="field-label-row">
                        <label
                          htmlFor="create-size-input"
                          className="preset-label"
                        >
                          Partition Size ({createUnit})
                        </label>
                        <div className="unit-toggle">
                          <button
                            type="button"
                            className={`preset-btn ${createUnit === "GB" ? "active" : ""}`}
                            disabled={anyRunning}
                            onClick={() => {
                              setCreateUnit("GB");
                              setCreateSizeInput(
                                formatUnitValue(
                                  parsedCreateSizeBytes || availableUnallocated,
                                  "GB",
                                ),
                              );
                            }}
                          >
                            GB
                          </button>
                          <button
                            type="button"
                            className={`preset-btn ${createUnit === "MB" ? "active" : ""}`}
                            disabled={anyRunning}
                            onClick={() => {
                              setCreateUnit("MB");
                              setCreateSizeInput(
                                formatUnitValue(
                                  parsedCreateSizeBytes || availableUnallocated,
                                  "MB",
                                ),
                              );
                            }}
                          >
                            MB
                          </button>
                        </div>
                      </div>
                      <input
                        id="create-size-input"
                        type="number"
                        step={createUnit === "GB" ? "0.1" : "1"}
                        className={`text-input tabular-nums ${createExceedsUnallocated ? "text-input-error" : ""}`}
                        value={createSizeInput}
                        disabled={anyRunning}
                        onChange={(e) => setCreateSizeInput(e.target.value)}
                      />
                      {createExceedsUnallocated && (
                        <span className="field-error">
                          Requested size exceeds available unallocated space (
                          {formatBytes(availableUnallocated)}).
                        </span>
                      )}
                    </div>

                    <div className="form-section">
                      <label htmlFor="create-fs-select" className="preset-label">
                        Filesystem
                      </label>
                      <select
                        id="create-fs-select"
                        className="select-input"
                        value={createFilesystem}
                        disabled={anyRunning}
                        onChange={(e) =>
                          setCreateFilesystem(
                            e.target.value as PartitionFilesystem,
                          )
                        }
                      >
                        {FILESYSTEM_CHOICES.map((fs) => (
                          <option key={fs.id} value={fs.id}>
                            {fs.label}
                          </option>
                        ))}
                      </select>
                    </div>

                    <div className="form-section">
                      <label
                        htmlFor="create-label-input"
                        className="preset-label"
                      >
                        Volume Label
                      </label>
                      <input
                        id="create-label-input"
                        type="text"
                        maxLength={32}
                        placeholder="e.g. Data"
                        className="text-input"
                        value={createLabel}
                        disabled={anyRunning}
                        onChange={(e) => setCreateLabel(e.target.value)}
                      />
                    </div>

                    <div className="form-section">
                      <label
                        htmlFor="create-drive-select"
                        className="preset-label"
                      >
                        Drive Letter (Optional)
                      </label>
                      <select
                        id="create-drive-select"
                        className="select-input"
                        value={createDriveLetter}
                        disabled={anyRunning}
                        onChange={(e) => setCreateDriveLetter(e.target.value)}
                      >
                        <option value="">Auto-assign</option>
                        {DRIVE_LETTERS.map((dl) => (
                          <option key={dl} value={dl}>
                            {dl}
                          </option>
                        ))}
                      </select>
                    </div>
                  </div>
                )}
                <div className="action-bar">
                  <button
                    type="button"
                    className="btn-primary"
                    disabled={!canCreatePartition}
                    onClick={() =>
                      void runPartitionCommand(
                        "Create Partition",
                        "create_partition",
                        {
                          device: selectedDevice,
                          request: {
                            sizeBytes: parsedCreateSizeBytes,
                            filesystem: createFilesystem,
                            label: createLabel.trim(),
                            driveLetter:
                              normalizeDriveLetter(createDriveLetter) ?? null,
                          },
                        },
                      )
                    }
                  >
                    {isBusy && busyLabel === "Create Partition"
                      ? "Creating..."
                      : "Create Partition"}
                  </button>
                  {createDisabledReason && (
                    <p className="muted verify-hint" role="status">
                      {createDisabledReason}
                    </p>
                  )}
                </div>
              </div>

              <div className="partition-two-col">
                <div className="partition-subcard">
                  <div className="panel-header">
                    <h4>Delete Selected Partition</h4>
                  </div>

                  {selectedPartition && (
                    <p className="muted">
                      Target:{" "}
                      <strong>
                        {formatPartitionOption(selectedPartition)}
                      </strong>
                    </p>
                  )}

                  <label
                    className={`checkbox-row checkbox-destructive ${
                      !selectedPartition ||
                      selectedDevice.isSystemDisk ||
                      !isTargetArmed
                        ? "checkbox-disabled"
                        : ""
                    }`}
                  >
                    <input
                      type="checkbox"
                      checked={confirmDelete}
                      disabled={
                        anyRunning ||
                        !selectedPartition ||
                        selectedDevice.isSystemDisk ||
                        !isTargetArmed
                      }
                      onChange={(e) => setConfirmDelete(e.target.checked)}
                    />
                    <span>
                      I understand deleting partition{" "}
                      <strong>
                        {selectedPartition
                          ? `#${selectedPartition.index}`
                          : "—"}
                      </strong>{" "}
                      permanently erases all files inside it.
                    </span>
                  </label>

                  <div className="action-bar">
                    <button
                      type="button"
                      className="btn-danger"
                      disabled={!canDeletePartition}
                      onClick={() => {
                        if (!selectedPartition) {
                          return;
                        }
                        void runPartitionCommand(
                          `Delete Partition #${selectedPartition.index}`,
                          "delete_partition",
                          {
                            device: selectedDevice,
                            partitionIndex: selectedPartition.index,
                          },
                          { resetConfirm: () => setConfirmDelete(false) },
                        );
                      }}
                    >
                      {isBusy &&
                      selectedPartition &&
                      busyLabel ===
                        `Delete Partition #${selectedPartition.index}`
                        ? "Deleting..."
                        : "Delete Partition"}
                    </button>
                    {deleteDisabledReason && (
                      <p className="muted verify-hint" role="status">
                        {deleteDisabledReason}
                      </p>
                    )}
                  </div>
                </div>

                <div className="partition-subcard">
                  <div className="panel-header">
                    <h4>Merge Adjacent Partitions</h4>
                  </div>

                  <div className="format-controls-grid">
                    <div className="form-section">
                      <label
                        htmlFor="merge-primary-select"
                        className="preset-label"
                      >
                        Primary (Kept)
                      </label>
                      <select
                        id="merge-primary-select"
                        className="select-input"
                        value={mergePrimaryIndex ?? ""}
                        disabled={anyRunning || sortedPartitions.length < 2}
                        onChange={(e) => {
                          const next = Number(e.target.value);
                          setMergePrimaryIndex(next);
                          const pos = sortedPartitions.findIndex(
                            (p) => p.index === next,
                          );
                          const neighbor =
                            pos >= 0 && pos + 1 < sortedPartitions.length
                              ? sortedPartitions[pos + 1]
                              : sortedPartitions[Math.max(0, pos - 1)];
                          setMergeSecondaryIndex(
                            neighbor ? neighbor.index : null,
                          );
                        }}
                      >
                        {sortedPartitions.map((part) => (
                          <option key={part.index} value={part.index}>
                            {formatPartitionOption(part)}
                          </option>
                        ))}
                      </select>
                    </div>

                    <div className="form-section">
                      <label
                        htmlFor="merge-secondary-select"
                        className="preset-label"
                      >
                        Adjacent Secondary
                      </label>
                      <select
                        id="merge-secondary-select"
                        className="select-input"
                        value={mergeSecondaryIndex ?? ""}
                        disabled={anyRunning || adjacentMergeTargets.length === 0}
                        onChange={(e) =>
                          setMergeSecondaryIndex(Number(e.target.value))
                        }
                      >
                        {adjacentMergeTargets.map((part) => (
                          <option key={part.index} value={part.index}>
                            {formatPartitionOption(part)}
                          </option>
                        ))}
                      </select>
                    </div>
                  </div>

                  <label
                    className={`checkbox-row checkbox-destructive ${
                      sortedPartitions.length < 2 ||
                      selectedDevice.isSystemDisk ||
                      !isTargetArmed
                        ? "checkbox-disabled"
                        : ""
                    }`}
                  >
                    <input
                      type="checkbox"
                      checked={confirmMerge}
                      disabled={
                        anyRunning ||
                        sortedPartitions.length < 2 ||
                        selectedDevice.isSystemDisk ||
                        !isTargetArmed
                      }
                      onChange={(e) => setConfirmMerge(e.target.checked)}
                    />
                    <span>
                      I understand merging combines the adjacent partition into
                      the primary partition and modifies the partition table.
                    </span>
                  </label>

                  <div className="action-bar">
                    <button
                      type="button"
                      className="btn-danger"
                      disabled={!canMergePartitions}
                      onClick={() => {
                        if (
                          mergePrimaryIndex === null ||
                          mergeSecondaryIndex === null
                        ) {
                          return;
                        }
                        void runPartitionCommand(
                          `Merge Partitions #${mergePrimaryIndex} & #${mergeSecondaryIndex}`,
                          "merge_partitions",
                          {
                            device: selectedDevice,
                            primaryIndex: mergePrimaryIndex,
                            secondaryIndex: mergeSecondaryIndex,
                          },
                          { resetConfirm: () => setConfirmMerge(false) },
                        );
                      }}
                    >
                      {isBusy && busyLabel?.startsWith("Merge Partitions")
                        ? "Merging..."
                        : "Merge Partitions"}
                    </button>
                    {mergeDisabledReason && (
                      <p className="muted verify-hint" role="status">
                        {mergeDisabledReason}
                      </p>
                    )}
                  </div>
                </div>
              </div>
            </div>
          )}

          {activeTab === "quick-convert" && (
            <div className="partition-workspace" role="tabpanel">
              <div className="partition-subcard">
                <div className="panel-header">
                  <div className="panel-title-group">
                    <h4>Quick Partition New Disk</h4>
                    <span className="badge badge-neutral">
                      {quickCount} {quickCount === 1 ? "Partition" : "Partitions"}{" "}
                      · {quickScheme.toUpperCase()}
                    </span>
                  </div>
                </div>

                <div className="format-controls-grid">
                  <div className="form-section">
                    <span className="preset-label">Partition Count (1–8)</span>
                    <div className="preset-options">
                      {[1, 2, 3, 4, 5, 6, 7, 8].map((n) => (
                        <button
                          key={n}
                          type="button"
                          className={`preset-btn ${quickCount === n ? "active" : ""}`}
                          disabled={
                            anyRunning ||
                            selectedDevice.isSystemDisk ||
                            !isTargetArmed
                          }
                          onClick={() => setQuickCount(n)}
                        >
                          {n}
                        </button>
                      ))}
                    </div>
                  </div>

                  <div className="form-section">
                    <label htmlFor="quick-scheme-select" className="preset-label">
                      Scheme
                    </label>
                    <select
                      id="quick-scheme-select"
                      className="select-input"
                      value={quickScheme}
                      disabled={
                        anyRunning ||
                        selectedDevice.isSystemDisk ||
                        !isTargetArmed
                      }
                      onChange={(e) =>
                        setQuickScheme(e.target.value as PartitionScheme)
                      }
                    >
                      <option value="gpt">GPT (GUID Partition Table)</option>
                      <option value="mbr">MBR (Master Boot Record)</option>
                    </select>
                  </div>

                  <div className="form-section">
                    <label htmlFor="quick-fs-select" className="preset-label">
                      Filesystem
                    </label>
                    <select
                      id="quick-fs-select"
                      className="select-input"
                      value={quickFilesystem}
                      disabled={
                        anyRunning ||
                        selectedDevice.isSystemDisk ||
                        !isTargetArmed
                      }
                      onChange={(e) =>
                        setQuickFilesystem(
                          e.target.value as PartitionFilesystem,
                        )
                      }
                    >
                      {FILESYSTEM_CHOICES.map((fs) => (
                        <option key={fs.id} value={fs.id}>
                          {fs.label}
                        </option>
                      ))}
                    </select>
                  </div>

                  <div className="form-section">
                    <label htmlFor="quick-prefix-input" className="preset-label">
                      Label Prefix
                    </label>
                    <input
                      id="quick-prefix-input"
                      type="text"
                      maxLength={24}
                      className="text-input"
                      value={quickLabelPrefix}
                      disabled={
                        anyRunning ||
                        selectedDevice.isSystemDisk ||
                        !isTargetArmed
                      }
                      onChange={(e) => setQuickLabelPrefix(e.target.value)}
                    />
                  </div>
                </div>

                <label
                  className={`checkbox-row checkbox-destructive ${
                    selectedDevice.isSystemDisk || !isTargetArmed
                      ? "checkbox-disabled"
                      : ""
                  }`}
                >
                  <input
                    type="checkbox"
                    checked={confirmQuickPartition}
                    disabled={
                      anyRunning ||
                      selectedDevice.isSystemDisk ||
                      !isTargetArmed
                    }
                    onChange={(e) => setConfirmQuickPartition(e.target.checked)}
                  />
                  <span>
                    I understand quick partitioning wipes and recreates all{" "}
                    {quickCount} partitions on{" "}
                    <strong>{selectedDevice.name}</strong>.
                  </span>
                </label>

                <div className="action-bar">
                  <button
                    type="button"
                    className="btn-danger"
                    disabled={!canQuickPartition}
                    onClick={() =>
                      void runPartitionCommand(
                        "Quick Partition Disk",
                        "quick_partition_disk",
                        {
                          device: selectedDevice,
                          request: {
                            scheme: quickScheme,
                            count: quickCount,
                            filesystem: quickFilesystem,
                            labelPrefix: quickLabelPrefix.trim() || "Volume",
                          },
                        },
                        { resetConfirm: () => setConfirmQuickPartition(false) },
                      )
                    }
                  >
                    {isBusy && busyLabel === "Quick Partition Disk"
                      ? "Partitioning..."
                      : `Quick Partition (${quickCount})`}
                  </button>
                  {quickPartitionDisabledReason && (
                    <p className="muted verify-hint" role="status">
                      {quickPartitionDisabledReason}
                    </p>
                  )}
                </div>
              </div>

              <div className="partition-subcard">
                <div className="panel-header">
                  <div className="panel-title-group">
                    <h4>Erase Disk or Convert Partition</h4>
                    <span className="badge badge-neutral">
                      {selectedConvertMeta.title}
                    </span>
                  </div>
                </div>

                <div className="mode-selector">
                  {CONVERT_ACTIONS.map((item) => (
                    <label
                      key={item.id}
                      className={`mode-option ${convertAction === item.id ? "selected" : ""}`}
                    >
                      <input
                        type="radio"
                        name="convert-action"
                        value={item.id}
                        checked={convertAction === item.id}
                        disabled={anyRunning}
                        onChange={() => {
                          setConvertAction(item.id);
                          setConfirmConvert(false);
                        }}
                      />
                      <div className="mode-option-content">
                        <strong>{item.title}</strong>
                        <span className="muted">{item.description}</span>
                      </div>
                    </label>
                  ))}
                </div>

                {selectedConvertMeta.needsDriveLetter && (
                  <div className="form-section">
                    <label
                      htmlFor="convert-drive-input"
                      className="preset-label"
                    >
                      FAT32 Drive Letter to Convert to NTFS
                    </label>
                    <input
                      id="convert-drive-input"
                      type="text"
                      maxLength={3}
                      placeholder="e.g. E:"
                      className="text-input"
                      value={convertDriveLetter}
                      disabled={anyRunning}
                      onChange={(e) => setConvertDriveLetter(e.target.value)}
                    />
                  </div>
                )}

                <label
                  className={`checkbox-row ${
                    selectedConvertMeta.erasesDisk ? "checkbox-destructive" : ""
                  }`}
                >
                  <input
                    type="checkbox"
                    checked={confirmConvert}
                    disabled={anyRunning}
                    onChange={(e) => setConfirmConvert(e.target.checked)}
                  />
                  {selectedConvertMeta.erasesDisk ? (
                    <span>
                      I understand all partitions and data on{" "}
                      <strong>{selectedDevice.name}</strong> will be lost.
                    </span>
                  ) : (
                    <span>
                      Confirm running{" "}
                      <strong>{selectedConvertMeta.title}</strong> on{" "}
                      <strong>{selectedDevice.name}</strong>.
                    </span>
                  )}
                </label>

                <div className="action-bar">
                  <button
                    type="button"
                    className={
                      selectedConvertMeta.erasesDisk
                        ? "btn-danger"
                        : "btn-primary"
                    }
                    disabled={!canConvert}
                    onClick={() =>
                      void runPartitionCommand(
                        selectedConvertMeta.title,
                        "convert_partition_or_disk",
                        {
                          device: selectedDevice,
                          action: convertAction,
                          driveLetter: selectedConvertMeta.needsDriveLetter
                            ? normalizedConvertDrive
                            : null,
                        },
                        { resetConfirm: () => setConfirmConvert(false) },
                      )
                    }
                  >
                    {isBusy && busyLabel === selectedConvertMeta.title
                      ? selectedConvertMeta.erasesDisk
                        ? "Erasing..."
                        : "Converting..."
                      : selectedConvertMeta.erasesDisk
                        ? selectedConvertMeta.title
                        : `Run ${selectedConvertMeta.title}`}
                  </button>
                  {convertDisabledReason && (
                    <p className="muted verify-hint" role="status">
                      {convertDisabledReason}
                    </p>
                  )}
                </div>
              </div>

              <div className="partition-subcard">
                <div className="panel-header">
                  <div className="panel-title-group">
                    <h4>Initialize Partition Table</h4>
                    <span className="badge badge-neutral">
                      {initScheme.toUpperCase()}
                    </span>
                  </div>
                </div>

                <fieldset
                  className="mode-selector"
                  disabled={anyRunning || selectedDevice.isSystemDisk}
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
                      disabled={anyRunning || selectedDevice.isSystemDisk}
                    />
                    <div className="mode-option-content">
                      <strong>GPT (GUID Partition Table)</strong>
                      <span className="muted">
                        Recommended modern layout supporting disks &gt;2 TiB and
                        up to 128 primary partitions.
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
                      disabled={anyRunning || selectedDevice.isSystemDisk}
                    />
                    <div className="mode-option-content">
                      <strong>MBR (Master Boot Record)</strong>
                      <span className="muted">
                        Legacy partition table for BIOS systems and devices
                        &le;2 TiB.
                      </span>
                    </div>
                  </label>
                </fieldset>

                <label
                  className={`checkbox-row checkbox-destructive ${
                    selectedDevice.isSystemDisk || !isTargetArmed
                      ? "checkbox-disabled"
                      : ""
                  }`}
                >
                  <input
                    type="checkbox"
                    checked={confirmInit}
                    disabled={
                      anyRunning ||
                      selectedDevice.isSystemDisk ||
                      !isTargetArmed
                    }
                    onChange={(e) => setConfirmInit(e.target.checked)}
                  />
                  <span>
                    I understand initializing a new partition table erases all
                    existing partitions and data on{" "}
                    <strong>{selectedDevice.name}</strong>.
                  </span>
                </label>

                <div className="action-bar">
                  <button
                    type="button"
                    className="btn-danger"
                    disabled={!canInitialize}
                    onClick={() =>
                      void runPartitionCommand(
                        `Initialize as ${initScheme.toUpperCase()}`,
                        "initialize_partition_table",
                        {
                          device: selectedDevice,
                          scheme: initScheme,
                        },
                        { resetConfirm: () => setConfirmInit(false) },
                      )
                    }
                  >
                    {isBusy &&
                    busyLabel === `Initialize as ${initScheme.toUpperCase()}`
                      ? "Initializing..."
                      : `Initialize as ${initScheme.toUpperCase()}`}
                  </button>
                  {initDisabledReason && (
                    <p className="muted verify-hint" role="status">
                      {initDisabledReason}
                    </p>
                  )}
                </div>
              </div>
            </div>
          )}

          {activeTab === "properties-health" && (
            <div className="partition-workspace" role="tabpanel">
              <div className="partition-two-col">
                <div className="partition-subcard">
                  <div className="panel-header">
                    <h4>Partition Properties &amp; Visibility</h4>
                  </div>

                  {!selectedPartition ? (
                    <p className="muted">
                      Select a partition above to change its drive letter,
                      label, or hidden attribute.
                    </p>
                  ) : (
                    <>
                      <div className="format-controls-grid">
                        <div className="form-section">
                          <label
                            htmlFor="meta-drive-input"
                            className="preset-label"
                          >
                            Drive Letter
                          </label>
                          <input
                            id="meta-drive-input"
                            type="text"
                            maxLength={3}
                            placeholder="None or E:"
                            className="text-input"
                            value={metaDriveLetter}
                            disabled={anyRunning}
                            onChange={(e) => setMetaDriveLetter(e.target.value)}
                          />
                        </div>

                        <div className="form-section">
                          <label
                            htmlFor="meta-label-input"
                            className="preset-label"
                          >
                            Partition Label
                          </label>
                          <input
                            id="meta-label-input"
                            type="text"
                            maxLength={32}
                            placeholder="Volume label"
                            className="text-input"
                            value={metaLabel}
                            disabled={anyRunning}
                            onChange={(e) => setMetaLabel(e.target.value)}
                          />
                        </div>
                      </div>

                      <label className="checkbox-row">
                        <input
                          type="checkbox"
                          checked={metaHidden}
                          disabled={anyRunning}
                          onChange={(e) => setMetaHidden(e.target.checked)}
                        />
                        <span>
                          Hide Partition (sets hidden attribute / removes
                          automatic mount visibility)
                        </span>
                      </label>
                    </>
                  )}
                  <div className="action-bar">
                    <button
                      type="button"
                      className="btn-primary"
                      disabled={!selectedPartition || anyRunning}
                      onClick={() => {
                        if (!selectedPartition) {
                          return;
                        }
                        void runPartitionCommand(
                          `Update Partition #${selectedPartition.index}`,
                          "update_partition_metadata",
                          {
                            device: selectedDevice,
                            request: {
                              partitionIndex: selectedPartition.index,
                              driveLetter:
                                normalizeDriveLetter(metaDriveLetter) ?? null,
                              label: metaLabel.trim() || null,
                              hidden: metaHidden,
                            },
                          },
                        );
                      }}
                    >
                      {isBusy && busyLabel?.startsWith("Update Partition")
                        ? "Saving..."
                        : "Apply Properties"}
                    </button>
                  </div>
                </div>

                <div className="partition-subcard">
                  <div className="panel-header">
                    <h4>Check / Repair File System</h4>
                  </div>

                  {!selectedPartition ? (
                    <p className="muted">
                      Select a partition above to run chkdsk / fsck integrity
                      verification.
                    </p>
                  ) : (
                    <>
                      <p className="muted">
                        Runs OS-native filesystem verification (<code>chkdsk</code>{" "}
                        on Windows, <code>fsck</code> on Linux/macOS) for{" "}
                        <strong>
                          {formatPartitionOption(selectedPartition)}
                        </strong>
                        .
                      </p>
                      <label className="checkbox-row">
                        <input
                          type="checkbox"
                          checked={checkRepair}
                          disabled={anyRunning}
                          onChange={(e) => setCheckRepair(e.target.checked)}
                        />
                        <span>
                          Attempt automatic filesystem error repair (
                          <code>/f</code> / <code>-y</code>)
                        </span>
                      </label>
                    </>
                  )}
                  <div className="action-bar">
                    <button
                      type="button"
                      className="btn-secondary"
                      disabled={!selectedPartition || anyRunning}
                      onClick={() => {
                        if (!selectedPartition) {
                          return;
                        }
                        void runPartitionCommand(
                          checkRepair
                            ? `Repair FS #${selectedPartition.index}`
                            : `Check FS #${selectedPartition.index}`,
                          "check_partition_filesystem",
                          {
                            device: selectedDevice,
                            partitionIndex: selectedPartition.index,
                            repair: checkRepair,
                          },
                          { refreshAfter: checkRepair },
                        );
                      }}
                    >
                      {isBusy &&
                      (busyLabel?.startsWith("Check FS") ||
                        busyLabel?.startsWith("Repair FS"))
                        ? "Running..."
                        : checkRepair
                          ? "Check & Repair FS"
                          : "Check File System"}
                    </button>
                  </div>
                </div>
              </div>

              <div className="partition-subcard">
                <div className="panel-header">
                  <div className="panel-title-group">
                    <h4>BitLocker Management (Windows)</h4>
                    {selectedPartition?.bitlockerStatus && (
                      <span
                        className={`badge ${
                          isBitlockerProtected(
                            selectedPartition.bitlockerStatus,
                          )
                            ? "badge-armed"
                            : "badge-neutral"
                        }`}
                      >
                        {selectedPartition.bitlockerStatus}
                      </span>
                    )}
                  </div>
                </div>

                <div className="format-controls-grid">
                  <div className="form-section">
                    <label
                      htmlFor="bitlocker-drive-input"
                      className="preset-label"
                    >
                      Volume Drive Letter
                    </label>
                    <input
                      id="bitlocker-drive-input"
                      type="text"
                      maxLength={3}
                      placeholder="e.g. C: or E:"
                      className="text-input"
                      value={bitlockerDriveLetter}
                      disabled={anyRunning}
                      onChange={(e) => setBitlockerDriveLetter(e.target.value)}
                    />
                  </div>
                </div>

                <label className="checkbox-row checkbox-destructive">
                  <input
                    type="checkbox"
                    checked={confirmDisableBitlocker}
                    disabled={anyRunning || !normalizedBitlockerDrive}
                    onChange={(e) =>
                      setConfirmDisableBitlocker(e.target.checked)
                    }
                  />
                  <span>
                    I understand turning off BitLocker begins decrypting volume{" "}
                    <strong>{normalizedBitlockerDrive ?? "—"}</strong>.
                  </span>
                </label>
                <div className="action-bar">
                  <button
                    type="button"
                    className="btn-secondary"
                    disabled={!normalizedBitlockerDrive || anyRunning}
                    onClick={() => {
                      if (!normalizedBitlockerDrive) {
                        return;
                      }
                      void runPartitionCommand(
                        `BitLocker Status (${normalizedBitlockerDrive})`,
                        "manage_bitlocker",
                        {
                          driveLetter: normalizedBitlockerDrive,
                          action: "status" satisfies BitlockerAction,
                        },
                        { refreshAfter: false },
                      );
                    }}
                  >
                    Check Status
                  </button>
                  <button
                    type="button"
                    className="btn-danger"
                    disabled={
                      !normalizedBitlockerDrive ||
                      !confirmDisableBitlocker ||
                      anyRunning
                    }
                    onClick={() => {
                      if (!normalizedBitlockerDrive) {
                        return;
                      }
                      void runPartitionCommand(
                        `Turn Off BitLocker (${normalizedBitlockerDrive})`,
                        "manage_bitlocker",
                        {
                          driveLetter: normalizedBitlockerDrive,
                          action: "disable" satisfies BitlockerAction,
                        },
                        {
                          resetConfirm: () =>
                            setConfirmDisableBitlocker(false),
                        },
                      );
                    }}
                  >
                    Turn Off BitLocker
                  </button>
                  {!anyRunning &&
                    (!normalizedBitlockerDrive || !confirmDisableBitlocker) && (
                      <p className="muted verify-hint" role="status">
                        {normalizedBitlockerDrive
                          ? "Tick the confirmation above to turn off BitLocker."
                          : "Enter the volume's drive letter first."}
                      </p>
                    )}
                </div>
              </div>
            </div>
          )}

          {activeTab === "clone" && (
            <div className="partition-workspace" role="tabpanel">
              <div className="partition-subcard">
                <div className="panel-header">
                  <div className="panel-title-group">
                    <h4>Clone Disk / Migrate OS</h4>
                    {selectedDevice.isSystemDisk && (
                      <span className="badge badge-info-pill">
                        OS Migration Source
                      </span>
                    )}
                  </div>
                </div>

                <dl className="summary-grid">
                  <div className="summary-item">
                    <dt>Source Disk</dt>
                    <dd>
                      {selectedDevice.name} (
                      {formatBytes(selectedDevice.reportedBytes)})
                    </dd>
                  </div>
                  <div className="summary-item">
                    <dt>Source Device ID</dt>
                    <dd className="mono">{selectedDevice.id}</dd>
                  </div>
                </dl>

                {eligibleCloneTargets.length === 0 ? (
                  <div className="state-box state-empty">
                    <p>No eligible target SSD/HDD found.</p>
                    <p className="muted">
                      Connect a non-system target drive (excluding{" "}
                      {selectedDevice.name} and any system disk) and click
                      Refresh above to clone or migrate OS.
                    </p>
                  </div>
                ) : (
                  <>
                    <div className="form-section">
                      <label
                        htmlFor="clone-target-select"
                        className="preset-label"
                      >
                        Target SSD / HDD (Non-System Drives Only)
                      </label>
                      <select
                        id="clone-target-select"
                        className="select-input"
                        value={cloneTargetKey}
                        disabled={anyRunning}
                        onChange={(e) => {
                          setCloneTargetKey(e.target.value);
                          setConfirmClone(false);
                        }}
                      >
                        {isCloning && !cloneTargetDevice && (
                          <option value={cloneTargetKey}>
                            Target disk disconnected
                          </option>
                        )}
                        {eligibleCloneTargets.map((dev) => (
                          <option key={dev.id} value={deviceIdentityKey(dev)}>
                            {dev.name} — {formatBytes(dev.reportedBytes)} (
                            {dev.busType || "Unknown"} · {dev.id})
                          </option>
                        ))}
                      </select>
                    </div>

                    {cloneTargetDevice &&
                      cloneTargetDevice.reportedBytes <
                        selectedDevice.reportedBytes && (
                        <div className="banner banner-caution" role="status">
                          <div className="banner-body">
                            <strong>Target drive is smaller than source</strong>
                            <p>
                              Target ({formatBytes(cloneTargetDevice.reportedBytes)})
                              is smaller than source (
                              {formatBytes(selectedDevice.reportedBytes)}).
                              Ensure used data fits or shrink source partitions
                              before cloning.
                            </p>
                          </div>
                        </div>
                      )}

                    <label className="checkbox-row checkbox-destructive">
                      <input
                        type="checkbox"
                        checked={confirmClone}
                        disabled={anyRunning || !cloneTargetDevice}
                        onChange={(e) => setConfirmClone(e.target.checked)}
                      />
                      <span>
                        I understand cloning overwrites ALL partitions and data
                        on target drive{" "}
                        <strong>
                          {cloneTargetDevice?.name || "selected target"}
                        </strong>{" "}
                        (
                        <span className="mono">
                          {cloneTargetDevice?.id || "—"}
                        </span>
                        ).
                      </span>
                    </label>
                  </>
                )}

                <div className="action-bar">
                  {isCloning ? (
                    <button
                      type="button"
                      className="btn-secondary"
                      disabled={isCancellingClone}
                      onClick={() => void handleCancelClone()}
                    >
                      {isCancellingClone ? "Cancelling..." : "Cancel Clone"}
                    </button>
                  ) : (
                    <button
                      type="button"
                      className="btn-danger"
                      disabled={
                        !cloneTargetDevice ||
                        cloneTargetDevice.isSystemDisk ||
                        !confirmClone ||
                        anyRunning
                      }
                      onClick={() => void handleStartClone()}
                    >
                      Start Clone / Migrate
                    </button>
                  )}
                  {!anyRunning &&
                    (!cloneTargetDevice || cloneTargetDevice.isSystemDisk ? (
                      <p className="muted verify-hint" role="status">
                        Choose a target disk to clone onto.
                      </p>
                    ) : (
                      !confirmClone && (
                        <p className="muted verify-hint" role="status">
                          Tick the confirmation above to continue.
                        </p>
                      )
                    ))}
                </div>

                {cloneTelemetry}
              </div>
            </div>
          )}
        </section>
      )}
    </div>
  );
}
