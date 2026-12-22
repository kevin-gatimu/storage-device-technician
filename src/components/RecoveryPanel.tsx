import { useEffect, useMemo, useRef, useState } from "react";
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
import { ALL_FILES, PathField } from "./PathField";

const REPAIR_EXTENSIONS = [
  "jpg",
  "jpeg",
  "png",
  "gif",
  "mp4",
  "mov",
  "pdf",
  "zip",
  "docx",
  "xlsx",
  "pptx",
];

const REPAIR_FILTERS = [
  { name: "Repairable files", extensions: REPAIR_EXTENSIONS },
  ALL_FILES,
];

// Offers the input file's own type first for the repaired copy.
function repairOutputFilters(inputPath: string) {
  const extension = /\.([A-Za-z0-9]+)$/.exec(inputPath)?.[1];
  return extension
    ? [
        { name: `${extension.toUpperCase()} file`, extensions: [extension] },
        ALL_FILES,
      ]
    : REPAIR_FILTERS;
}

export type RecoveryPhase =
  | "scanning"
  | "extracting"
  | "complete"
  | "cancelled";

export type RecoveryCategoryId =
  | "all"
  | "photo"
  | "video"
  | "audio"
  | "document"
  | "archive"
  | "database"
  | "other";

export type RecoveryStudioTab =
  | "deep-scan"
  | "recycle-bin"
  | "lost-partitions"
  | "file-repair";

export interface RecoverableFile {
  id: string;
  fileType: string;
  extension: string;
  category: string;
  offsetBytes: number;
  sizeBytes: number;
  confidence: string;
  name?: string;
  folder?: string;
  // Where the contents lie. Passed back unchanged when previewing or recovering.
  extents?: { offsetBytes: number | null; lengthBytes: number }[];
  inlineData?: number[];
}

export interface RecycleBinItem {
  id: string;
  originalPath: string;
  fileName: string;
  deletedTimestamp: string | null;
  sizeBytes: number;
  dataPath: string;
  isDirectory: boolean;
}

export interface LostPartitionCandidate {
  offsetBytes: number;
  startLba: number;
  filesystem: string;
  label: string | null;
  estimatedSizeBytes: number;
  signature: string;
}

export interface FilePreview {
  previewKind: "image" | "text" | "hex";
  mimeType: string;
  dataBase64: string | null;
  textContent: string | null;
  hexDump: string;
  truncated: boolean;
}

export interface FileRepairReport {
  inputPath: string;
  outputPath: string;
  fileType: string;
  repaired: boolean;
  issuesFound: string[];
  actionsTaken: string[];
  originalBytes: number;
  repairedBytes: number;
  summary: string;
}

export interface RecoveryProgressEvent {
  phase: RecoveryPhase;
  percent: number;
  scannedBytes: number;
  totalBytes: number;
  filesFound: number;
}

export interface RecoveryScanReport {
  deviceId: string;
  scannedBytes: number;
  files: RecoverableFile[];
  elapsedMs: number;
  cancelled: boolean;
  limitReached: boolean;
  unreadableBytes: number;
  summary: string;
}

export interface RecoveryExtractReport {
  outputDir: string;
  recoveredCount: number;
  totalBytesRecovered: number;
  savedPaths: string[];
  // The remaining fields are only reported for files recovered from a disk.
  failed?: string[];
  unreadableBytes?: number;
  cancelled?: boolean;
  summary: string;
}

interface RecoveryPanelProps {
  selectedDevice: StorageDevice | null;
  onRunningChange?: (running: boolean) => void;
}

interface FileFormatOption {
  id: string;
  label: string;
  ext: string;
  category: Exclude<RecoveryCategoryId, "all" | "other">;
}

interface CategoryPillMeta {
  id: RecoveryCategoryId;
  label: string;
}

interface StudioTabMeta {
  id: RecoveryStudioTab;
  title: string;
  subtitle: string;
}

type LostPartitionProgressPayload = RecoveryProgressEvent & {
  candidatesFound?: number;
};

type RecycleBinScanPayload =
  | RecycleBinItem[]
  | {
      items?: RecycleBinItem[];
      summary?: string;
    };

type RecycleRestorePayload =
  | RecoveryExtractReport
  | {
      outputDir?: string;
      restoredCount?: number;
      recoveredCount?: number;
      totalBytesRestored?: number;
      totalBytesRecovered?: number;
      savedPaths?: string[];
      summary?: string;
    }
  | string[];

type LostPartitionScanPayload =
  | LostPartitionCandidate[]
  | {
      candidates?: LostPartitionCandidate[];
      partitions?: LostPartitionCandidate[];
      scannedBytes?: number;
      elapsedMs?: number;
      cancelled?: boolean;
      summary?: string;
    };

interface NormalizedLostPartitionResult {
  candidates: LostPartitionCandidate[];
  scannedBytes: number | null;
  elapsedMs: number | null;
  cancelled: boolean;
  summary: string | null;
}

const STUDIO_TABS: readonly StudioTabMeta[] = [
  {
    id: "deep-scan",
    title: "Deleted files",
    subtitle: "Find and recover files from a disk",
  },
  {
    id: "recycle-bin",
    title: "Recycle Bin",
    subtitle: "Restore items still in the bin",
  },
  {
    id: "lost-partitions",
    title: "Lost partitions",
    subtitle: "Find partitions that disappeared",
  },
  {
    id: "file-repair",
    title: "Repair a file",
    subtitle: "Fix damaged photos, videos and documents",
  },
];

const CATEGORY_PILLS: readonly CategoryPillMeta[] = [
  { id: "all", label: "All" },
  { id: "photo", label: "Photos" },
  { id: "video", label: "Videos" },
  { id: "audio", label: "Audio" },
  { id: "document", label: "Documents" },
  { id: "archive", label: "Archives" },
  { id: "database", label: "Database" },
];

// Only files found by name can be of a type the app does not know.
const RESULT_CATEGORY_PILLS: readonly CategoryPillMeta[] = [
  ...CATEGORY_PILLS,
  { id: "other", label: "Other" },
];

const FILE_TYPE_OPTIONS: readonly FileFormatOption[] = [
  { id: "jpeg", label: "JPEG", ext: ".jpg", category: "photo" },
  { id: "png", label: "PNG", ext: ".png", category: "photo" },
  { id: "gif", label: "GIF", ext: ".gif", category: "photo" },
  { id: "webp", label: "WebP", ext: ".webp", category: "photo" },
  { id: "bmp", label: "BMP", ext: ".bmp", category: "photo" },
  { id: "tiff", label: "TIFF", ext: ".tiff", category: "photo" },
  { id: "heic", label: "HEIC", ext: ".heic", category: "photo" },
  { id: "mp4", label: "MP4", ext: ".mp4", category: "video" },
  { id: "mov", label: "MOV", ext: ".mov", category: "video" },
  { id: "avi", label: "AVI", ext: ".avi", category: "video" },
  { id: "mkv", label: "MKV", ext: ".mkv", category: "video" },
  { id: "mp3", label: "MP3", ext: ".mp3", category: "audio" },
  { id: "wav", label: "WAV", ext: ".wav", category: "audio" },
  { id: "flac", label: "FLAC", ext: ".flac", category: "audio" },
  { id: "m4a", label: "M4A", ext: ".m4a", category: "audio" },
  { id: "pdf", label: "PDF", ext: ".pdf", category: "document" },
  { id: "docx", label: "DOCX", ext: ".docx", category: "document" },
  { id: "xlsx", label: "XLSX", ext: ".xlsx", category: "document" },
  { id: "pptx", label: "PPTX", ext: ".pptx", category: "document" },
  { id: "zip", label: "ZIP", ext: ".zip", category: "archive" },
  { id: "7z", label: "7-Zip", ext: ".7z", category: "archive" },
  { id: "rar", label: "RAR", ext: ".rar", category: "archive" },
  { id: "sqlite", label: "SQLite", ext: ".sqlite", category: "database" },
];

const FORMAT_CATEGORY_MAP: Record<string, Exclude<RecoveryCategoryId, "all">> =
  Object.fromEntries(
    FILE_TYPE_OPTIONS.map((option) => [option.id, option.category]),
  );

const MAX_RESULTS_OPTIONS = [1000, 10_000, 50_000] as const;

// Rows drawn at a time; a table with thousands of rows makes the window slow.
const ROWS_PER_PAGE = 200;
const MAX_LISTED_PATHS = 100;

const PHASE_LABELS: Record<RecoveryPhase, string> = {
  scanning: "Scanning",
  extracting: "Recovering",
  complete: "Complete",
  cancelled: "Cancelled",
};

const PHASE_BADGE_CLASSES: Record<RecoveryPhase, string> = {
  scanning: "phase-badge-reading",
  extracting: "phase-badge-reading",
  complete: "phase-badge-complete",
  cancelled: "phase-badge-cancelled",
};

const REPAIR_SUPPORTED_CARDS = [
  {
    title: "Photos",
    formats: ["JPEG", "PNG", "GIF"],
    detail:
      "Reconstructs truncated headers, missing EOI/IEND/trailer markers, and corrupted image chunk lengths.",
  },
  {
    title: "Videos",
    formats: ["MP4", "MOV"],
    detail:
      "Repairs container box/atom headers, moov/mdat boundary framing, and truncated media stream metadata.",
  },
  {
    title: "Documents & Archives",
    formats: ["PDF", "ZIP", "DOCX", "XLSX", "PPTX"],
    detail:
      "Restores %%EOF footers, cross-reference tables, ZIP central directory records, and OOXML package structure.",
  },
] as const;

function clampPercent(value: number): number {
  if (!Number.isFinite(value)) {
    return 0;
  }
  return Math.min(100, Math.max(0, value));
}

function formatOffsetHex(offsetBytes: number): string {
  if (!Number.isFinite(offsetBytes) || offsetBytes < 0) {
    return "0x00000000";
  }
  return `0x${Math.trunc(offsetBytes).toString(16).toUpperCase().padStart(8, "0")}`;
}

function getConfidenceBadgeClass(confidence: string): string {
  const normalized = confidence.trim().toLowerCase();
  if (normalized === "high") {
    return "health-pill-healthy";
  }
  if (normalized === "medium") {
    return "health-pill-warning";
  }
  if (normalized === "low") {
    return "health-pill-critical";
  }
  return "badge-neutral";
}

function formatConfidenceLabel(confidence: string): string {
  switch (confidence.trim().toLowerCase()) {
    case "high":
      return "Good";
    case "medium":
      return "May be damaged";
    case "low":
      return "Probably damaged";
    default:
      return "Unknown";
  }
}

function getFileLabel(file: RecoverableFile): string {
  return (
    file.name ??
    `${file.fileType.toUpperCase()} at ${formatOffsetHex(file.offsetBytes)}`
  );
}

function normalizeCategory(
  rawCategory: string | undefined,
  fileType: string,
): Exclude<RecoveryCategoryId, "all"> {
  const cat = (rawCategory ?? "").trim().toLowerCase();
  if (cat === "photo" || cat === "photos" || cat === "image") {
    return "photo";
  }
  if (cat === "video" || cat === "videos") {
    return "video";
  }
  if (cat === "audio") {
    return "audio";
  }
  if (cat === "document" || cat === "documents") {
    return "document";
  }
  if (cat === "archive" || cat === "archives") {
    return "archive";
  }
  if (cat === "database" || cat === "db") {
    return "database";
  }
  if (cat === "other") {
    return "other";
  }
  return FORMAT_CATEGORY_MAP[fileType.trim().toLowerCase()] ?? "document";
}

function getCategoryLabel(cat: Exclude<RecoveryCategoryId, "all">): string {
  const match = RESULT_CATEGORY_PILLS.find((pill) => pill.id === cat);
  return match ? match.label : cat;
}

function getFilesystemBadgeClass(filesystem: string): string {
  const norm = filesystem.trim().toLowerCase();
  if (norm.includes("ntfs")) {
    return "badge-removable";
  }
  if (norm.includes("fat") || norm.includes("exfat")) {
    return "health-pill-warning";
  }
  if (norm.includes("ext")) {
    return "health-pill-healthy";
  }
  return "badge-neutral";
}

function isPathLikelyOnDevice(
  targetPath: string,
  mountPoints: string[],
): boolean {
  const normalizedTarget = targetPath.trim().replace(/\//g, "\\").toLowerCase();
  if (!normalizedTarget || mountPoints.length === 0) {
    return false;
  }
  return mountPoints.some((mount) => {
    const normalizedMount = mount.trim().replace(/\//g, "\\").toLowerCase();
    if (!normalizedMount) {
      return false;
    }
    const mountClean = normalizedMount.endsWith("\\")
      ? normalizedMount
      : `${normalizedMount}\\`;
    const targetWithSlash = normalizedTarget.endsWith("\\")
      ? normalizedTarget
      : `${normalizedTarget}\\`;
    return (
      normalizedTarget === normalizedMount.replace(/\\+$/, "") ||
      targetWithSlash.startsWith(mountClean)
    );
  });
}

function suggestRepairedOutputPath(inputPath: string): string {
  const trimmed = inputPath.trim();
  if (!trimmed) {
    return "";
  }
  const lastSlash = Math.max(trimmed.lastIndexOf("\\"), trimmed.lastIndexOf("/"));
  const dir = lastSlash >= 0 ? trimmed.slice(0, lastSlash + 1) : "";
  const fileName = lastSlash >= 0 ? trimmed.slice(lastSlash + 1) : trimmed;
  const dotIdx = fileName.lastIndexOf(".");
  if (dotIdx > 0) {
    const stem = fileName.slice(0, dotIdx);
    const ext = fileName.slice(dotIdx);
    return `${dir}${stem}_repaired${ext}`;
  }
  return `${dir}${fileName}_repaired`;
}

function normalizeRecycleScanResponse(payload: RecycleBinScanPayload): {
  items: RecycleBinItem[];
  summary: string | null;
} {
  if (Array.isArray(payload)) {
    return { items: payload, summary: null };
  }
  return {
    items: Array.isArray(payload.items) ? payload.items : [],
    summary: typeof payload.summary === "string" ? payload.summary : null,
  };
}

function normalizeRecycleRestoreResponse(
  payload: RecycleRestorePayload,
  fallbackOutputDir: string,
): RecoveryExtractReport {
  if (Array.isArray(payload)) {
    return {
      outputDir: fallbackOutputDir,
      recoveredCount: payload.length,
      totalBytesRecovered: 0,
      savedPaths: payload,
      summary: `Restored ${payload.length} item(s) to ${fallbackOutputDir}.`,
    };
  }
  const savedPaths = Array.isArray(payload.savedPaths) ? payload.savedPaths : [];
  const recoveredCount =
    typeof payload.recoveredCount === "number"
      ? payload.recoveredCount
      : typeof (payload as { restoredCount?: number }).restoredCount === "number"
        ? (payload as { restoredCount: number }).restoredCount
        : savedPaths.length;
  const totalBytesRecovered =
    typeof payload.totalBytesRecovered === "number"
      ? payload.totalBytesRecovered
      : typeof (payload as { totalBytesRestored?: number }).totalBytesRestored ===
          "number"
        ? (payload as { totalBytesRestored: number }).totalBytesRestored
        : 0;
  return {
    outputDir: payload.outputDir ?? fallbackOutputDir,
    recoveredCount,
    totalBytesRecovered,
    savedPaths,
    summary:
      payload.summary ??
      `Restored ${recoveredCount} item(s) to ${payload.outputDir ?? fallbackOutputDir}.`,
  };
}

function normalizeLostPartitionResponse(
  payload: LostPartitionScanPayload,
  channelCancelled: boolean,
): NormalizedLostPartitionResult {
  if (Array.isArray(payload)) {
    return {
      candidates: payload,
      scannedBytes: null,
      elapsedMs: null,
      cancelled: channelCancelled,
      summary: null,
    };
  }
  const candidates = Array.isArray(payload.candidates)
    ? payload.candidates
    : Array.isArray(payload.partitions)
      ? payload.partitions
      : [];
  return {
    candidates,
    scannedBytes:
      typeof payload.scannedBytes === "number" ? payload.scannedBytes : null,
    elapsedMs: typeof payload.elapsedMs === "number" ? payload.elapsedMs : null,
    cancelled: Boolean(payload.cancelled) || channelCancelled,
    summary: typeof payload.summary === "string" ? payload.summary : null,
  };
}

export function RecoveryPanel({
  selectedDevice,
  onRunningChange,
}: RecoveryPanelProps) {
  const [activeTab, setActiveTab] = useState<RecoveryStudioTab>("deep-scan");

  // Tab 1: Deleted files state
  const [searchByName, setSearchByName] = useState<boolean>(true);
  const [visibleRows, setVisibleRows] = useState<number>(ROWS_PER_PAGE);
  const [extractProgress, setExtractProgress] =
    useState<RecoveryProgressEvent | null>(null);
  const [scanCategoryTab, setScanCategoryTab] =
    useState<RecoveryCategoryId>("all");
  const [selectedTypes, setSelectedTypes] = useState<string[]>(() =>
    FILE_TYPE_OPTIONS.map((opt) => opt.id),
  );
  const [maxResults, setMaxResults] = useState<number>(10_000);
  const [outputDir, setOutputDir] = useState<string>("");
  const [isScanning, setIsScanning] = useState<boolean>(false);
  const [isCancelling, setIsCancelling] = useState<boolean>(false);
  const [isExtracting, setIsExtracting] = useState<boolean>(false);
  const [progress, setProgress] = useState<RecoveryProgressEvent | null>(null);
  const [scanReport, setScanReport] = useState<RecoveryScanReport | null>(null);
  const [extractReport, setExtractReport] =
    useState<RecoveryExtractReport | null>(null);
  const [selectedFileIds, setSelectedFileIds] = useState<Set<string>>(
    () => new Set(),
  );
  const [resultCategoryFilter, setResultCategoryFilter] =
    useState<RecoveryCategoryId>("all");
  const [resultSearchQuery, setResultSearchQuery] = useState<string>("");
  const [scanDeviceKey, setScanDeviceKey] = useState<string | null>(null);
  const [scanError, setScanError] = useState<string | null>(null);
  const [extractError, setExtractError] = useState<string | null>(null);

  // Tab 1: Inline File Preview state
  const [previewTarget, setPreviewTarget] = useState<RecoverableFile | null>(
    null,
  );
  const [previewData, setPreviewData] = useState<FilePreview | null>(null);
  const [isPreviewLoading, setIsPreviewLoading] = useState<boolean>(false);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [previewImageDecodeError, setPreviewImageDecodeError] =
    useState<boolean>(false);
  const [showPreviewHex, setShowPreviewHex] = useState<boolean>(false);

  // Tab 2: Recycle Bin / Trash state
  const [recycleDriveOrPath, setRecycleDriveOrPath] = useState<string>("");
  const [isScanningRecycle, setIsScanningRecycle] = useState<boolean>(false);
  const [isRestoringRecycle, setIsRestoringRecycle] = useState<boolean>(false);
  const [recycleItems, setRecycleItems] = useState<RecycleBinItem[] | null>(
    null,
  );
  const [recycleSummary, setRecycleSummary] = useState<string | null>(null);
  const [recycleSearchQuery, setRecycleSearchQuery] = useState<string>("");
  const [selectedRecycleIds, setSelectedRecycleIds] = useState<Set<string>>(
    () => new Set(),
  );
  const [recycleOutputDir, setRecycleOutputDir] = useState<string>("");
  const [recycleScanError, setRecycleScanError] = useState<string | null>(null);
  const [recycleRestoreError, setRecycleRestoreError] = useState<string | null>(
    null,
  );
  const [recycleRestoreReport, setRecycleRestoreReport] =
    useState<RecoveryExtractReport | null>(null);

  // Tab 3: Lost Partition Scanner state
  const [isScanningPartitions, setIsScanningPartitions] =
    useState<boolean>(false);
  const [isCancellingPartitions, setIsCancellingPartitions] =
    useState<boolean>(false);
  const [partitionProgress, setPartitionProgress] =
    useState<LostPartitionProgressPayload | null>(null);
  const [partitionScanResult, setPartitionScanResult] =
    useState<NormalizedLostPartitionResult | null>(null);
  const [partitionScanDeviceKey, setPartitionScanDeviceKey] = useState<
    string | null
  >(null);
  const [partitionScanError, setPartitionScanError] = useState<string | null>(
    null,
  );

  // Tab 4: File Repair Studio state
  const [repairInputPath, setRepairInputPath] = useState<string>("");
  const [repairOutputPath, setRepairOutputPath] = useState<string>("");
  const [isRepairing, setIsRepairing] = useState<boolean>(false);
  const [repairError, setRepairError] = useState<string | null>(null);
  const [repairReport, setRepairReport] = useState<FileRepairReport | null>(
    null,
  );

  const mountedRef = useRef<boolean>(true);
  const activeRunIdRef = useRef<number>(0);
  const scanJobIdRef = useRef<string | null>(null);
  const partitionJobIdRef = useRef<string | null>(null);
  const previewRunIdRef = useRef<number>(0);
  const isBusyRef = useRef<boolean>(false);
  const selectAllRef = useRef<HTMLInputElement | null>(null);
  const recycleSelectAllRef = useRef<HTMLInputElement | null>(null);

  const isBusy =
    isScanning ||
    isExtracting ||
    isScanningRecycle ||
    isRestoringRecycle ||
    isScanningPartitions ||
    isRepairing;
  isBusyRef.current = isBusy;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      onRunningChange?.(false);
    };
  }, [onRunningChange]);

  useEffect(() => {
    onRunningChange?.(isBusy);
  }, [isBusy, onRunningChange]);

  const deviceKey = selectedDevice
    ? deviceIdentityKey(selectedDevice)
    : null;
  // A scan can finish after the selection moved on; its results stay visible
  // but must never be previewed or recovered against another disk.
  const scanMatchesDevice = scanDeviceKey === deviceKey;

  useEffect(() => {
    previewRunIdRef.current += 1;
    setPreviewTarget(null);
    setPreviewData(null);
    setPreviewError(null);
    setIsPreviewLoading(false);

    // Results survive the disk being unplugged; picking another one clears them.
    if (!isBusyRef.current && deviceKey !== null) {
      setProgress(null);
      setScanReport(null);
      setExtractReport(null);
      setSelectedFileIds(new Set());
      setScanError(null);
      setExtractError(null);
      setIsCancelling(false);
      setPartitionProgress(null);
      setPartitionScanResult(null);
      setPartitionScanError(null);
      setIsCancellingPartitions(false);
    }
  }, [deviceKey]);

  const visibleFormatOptions = useMemo(() => {
    if (scanCategoryTab === "all") {
      return FILE_TYPE_OPTIONS;
    }
    return FILE_TYPE_OPTIONS.filter((opt) => opt.category === scanCategoryTab);
  }, [scanCategoryTab]);

  const carvedFiles = scanReport?.files ?? [];

  const categoryCounts = useMemo(() => {
    const counts: Record<RecoveryCategoryId, number> = {
      all: carvedFiles.length,
      photo: 0,
      video: 0,
      audio: 0,
      document: 0,
      archive: 0,
      database: 0,
      other: 0,
    };
    for (const file of carvedFiles) {
      const cat = normalizeCategory(file.category, file.fileType);
      counts[cat] += 1;
    }
    return counts;
  }, [carvedFiles]);

  const filteredCarvedFiles = useMemo(() => {
    const query = resultSearchQuery.trim().toLowerCase();
    return carvedFiles.filter((file) => {
      const cat = normalizeCategory(file.category, file.fileType);
      if (resultCategoryFilter !== "all" && cat !== resultCategoryFilter) {
        return false;
      }
      if (!query) {
        return true;
      }
      const hex = formatOffsetHex(file.offsetBytes).toLowerCase();
      return (
        Boolean(file.name?.toLowerCase().includes(query)) ||
        Boolean(file.folder?.toLowerCase().includes(query)) ||
        file.fileType.toLowerCase().includes(query) ||
        file.extension.toLowerCase().includes(query) ||
        file.id.toLowerCase().includes(query) ||
        cat.includes(query) ||
        formatConfidenceLabel(file.confidence).toLowerCase().includes(query) ||
        hex.includes(query) ||
        String(file.offsetBytes).includes(query)
      );
    });
  }, [carvedFiles, resultCategoryFilter, resultSearchQuery]);

  useEffect(() => {
    setVisibleRows(ROWS_PER_PAGE);
  }, [filteredCarvedFiles]);

  const allVisibleFilesSelected =
    filteredCarvedFiles.length > 0 &&
    filteredCarvedFiles.every((file) => selectedFileIds.has(file.id));
  const someVisibleFilesSelected =
    filteredCarvedFiles.length > 0 &&
    filteredCarvedFiles.some((file) => selectedFileIds.has(file.id)) &&
    !allVisibleFilesSelected;

  useEffect(() => {
    if (selectAllRef.current) {
      selectAllRef.current.indeterminate = someVisibleFilesSelected;
    }
  }, [someVisibleFilesSelected]);

  const selectedItems = useMemo(
    () => carvedFiles.filter((file) => selectedFileIds.has(file.id)),
    [carvedFiles, selectedFileIds],
  );

  // Filtered Recycle Bin items
  const filteredRecycleItems = useMemo(() => {
    const list = recycleItems ?? [];
    const query = recycleSearchQuery.trim().toLowerCase();
    if (!query) {
      return list;
    }
    return list.filter(
      (item) =>
        item.fileName.toLowerCase().includes(query) ||
        item.originalPath.toLowerCase().includes(query),
    );
  }, [recycleItems, recycleSearchQuery]);

  const allVisibleRecycleSelected =
    filteredRecycleItems.length > 0 &&
    filteredRecycleItems.every((item) => selectedRecycleIds.has(item.id));
  const someVisibleRecycleSelected =
    filteredRecycleItems.length > 0 &&
    filteredRecycleItems.some((item) => selectedRecycleIds.has(item.id)) &&
    !allVisibleRecycleSelected;

  useEffect(() => {
    if (recycleSelectAllRef.current) {
      recycleSelectAllRef.current.indeterminate = someVisibleRecycleSelected;
    }
  }, [someVisibleRecycleSelected]);

  const selectedRecycleItems = useMemo(
    () =>
      (recycleItems ?? []).filter((item) => selectedRecycleIds.has(item.id)),
    [recycleItems, selectedRecycleIds],
  );

  const toggleFileType = (typeId: string) => {
    if (isBusy) {
      return;
    }
    setSelectedTypes((prev) =>
      prev.includes(typeId)
        ? prev.filter((item) => item !== typeId)
        : [...prev, typeId],
    );
  };

  const handleSelectVisibleFormats = () => {
    if (isBusy) {
      return;
    }
    setSelectedTypes((prev) => {
      const next = new Set(prev);
      for (const opt of visibleFormatOptions) {
        next.add(opt.id);
      }
      return Array.from(next);
    });
  };

  const handleSelectAllFormats = () => {
    if (isBusy) {
      return;
    }
    setSelectedTypes(FILE_TYPE_OPTIONS.map((opt) => opt.id));
  };

  const handleClearFormats = () => {
    if (isBusy) {
      return;
    }
    if (scanCategoryTab === "all") {
      setSelectedTypes([]);
    } else {
      const visibleIds = new Set(visibleFormatOptions.map((opt) => opt.id));
      setSelectedTypes((prev) => prev.filter((id) => !visibleIds.has(id)));
    }
  };

  const toggleSelectAllVisibleFiles = () => {
    if (isBusy || filteredCarvedFiles.length === 0) {
      return;
    }
    setSelectedFileIds((prev) => {
      const next = new Set(prev);
      if (allVisibleFilesSelected) {
        for (const file of filteredCarvedFiles) {
          next.delete(file.id);
        }
      } else {
        for (const file of filteredCarvedFiles) {
          next.add(file.id);
        }
      }
      return next;
    });
  };

  const toggleFileSelection = (fileId: string) => {
    if (isBusy) {
      return;
    }
    setSelectedFileIds((prev) => {
      const next = new Set(prev);
      if (next.has(fileId)) {
        next.delete(fileId);
      } else {
        next.add(fileId);
      }
      return next;
    });
  };

  const handleStartScan = async () => {
    if (
      !selectedDevice ||
      isBusy ||
      (!searchByName && selectedTypes.length === 0)
    ) {
      return;
    }

    const runId = ++activeRunIdRef.current;
    const jobId = crypto.randomUUID();
    scanJobIdRef.current = jobId;
    previewRunIdRef.current += 1;
    isBusyRef.current = true;
    setIsScanning(true);
    setIsCancelling(false);
    setScanError(null);
    setExtractError(null);
    setScanDeviceKey(deviceKey);
    setScanReport(null);
    setExtractReport(null);
    setSelectedFileIds(new Set());
    setResultCategoryFilter("all");
    setResultSearchQuery("");
    setPreviewTarget(null);
    setPreviewData(null);
    setPreviewError(null);
    setIsPreviewLoading(false);
    setProgress({
      phase: "scanning",
      percent: 0,
      scannedBytes: 0,
      totalBytes: selectedDevice.reportedBytes,
      filesFound: 0,
    });

    const channel = new Channel<RecoveryProgressEvent>();
    channel.onmessage = (event) => {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setProgress(event);
    };

    try {
      const report = await invoke<RecoveryScanReport>("scan_deleted_files", {
        jobId,
        device: selectedDevice,
        byName: searchByName,
        fileTypes: selectedTypes,
        maxResults,
        onEvent: channel,
      });
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setScanReport(report);
    } catch (err) {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setScanError(
        formatErrorMessage(
          err,
          "Deleted-file scan failed. Check read permissions and elevation status.",
        ),
      );
    } finally {
      if (activeRunIdRef.current === runId) {
        isBusyRef.current = false;
        scanJobIdRef.current = null;
        setScanError(clearCancelNotice);
        if (mountedRef.current) {
          setIsScanning(false);
          setIsCancelling(false);
        }
      }
    }
  };

  // Cancels the scan or the recovery, whichever is running.
  const handleCancelScan = async () => {
    if ((!isScanning && !isExtracting) || isCancelling) {
      return;
    }
    const jobId = scanJobIdRef.current;
    if (!jobId) {
      return;
    }
    const setError = isExtracting ? setExtractError : setScanError;
    setIsCancelling(true);
    setError(clearCancelNotice);
    let accepted = false;
    try {
      accepted = await invoke<boolean>("cancel_job", { jobId });
    } catch {
      accepted = false;
    }
    // Only report a refusal while this run is still the one on screen.
    if (!accepted && mountedRef.current && scanJobIdRef.current === jobId) {
      setIsCancelling(false);
      setError(CANCEL_NOT_ACCEPTED_MESSAGE);
    }
  };

  const handlePreviewFile = async (file: RecoverableFile) => {
    if (!selectedDevice || isBusy || !scanMatchesDevice) {
      return;
    }
    const reqId = ++previewRunIdRef.current;
    setPreviewTarget(file);
    setPreviewData(null);
    setPreviewError(null);
    setPreviewImageDecodeError(false);
    setShowPreviewHex(false);
    setIsPreviewLoading(true);

    try {
      const preview = await invoke<FilePreview>("preview_carved_file", {
        device: selectedDevice,
        item: file,
      });
      if (!mountedRef.current || previewRunIdRef.current !== reqId) {
        return;
      }
      setPreviewData(preview);
    } catch (err) {
      if (!mountedRef.current || previewRunIdRef.current !== reqId) {
        return;
      }
      setPreviewError(
        formatErrorMessage(
          err,
          "Unable to generate inline preview for this file.",
        ),
      );
    } finally {
      if (mountedRef.current && previewRunIdRef.current === reqId) {
        setIsPreviewLoading(false);
      }
    }
  };

  const handleClosePreview = () => {
    previewRunIdRef.current += 1;
    setPreviewTarget(null);
    setPreviewData(null);
    setPreviewError(null);
    setIsPreviewLoading(false);
  };

  const trimmedOutputDir = outputDir.trim();
  const outputPathOnSourceDevice = Boolean(
    selectedDevice &&
      trimmedOutputDir.length > 0 &&
      isPathLikelyOnDevice(trimmedOutputDir, selectedDevice.mountPoints),
  );

  const handleRecoverSelected = async () => {
    if (
      !selectedDevice ||
      isBusy ||
      !scanMatchesDevice ||
      selectedItems.length === 0 ||
      trimmedOutputDir.length === 0 ||
      outputPathOnSourceDevice
    ) {
      return;
    }

    const runId = ++activeRunIdRef.current;
    const jobId = crypto.randomUUID();
    scanJobIdRef.current = jobId;
    isBusyRef.current = true;
    setIsExtracting(true);
    setIsCancelling(false);
    setExtractError(null);
    setExtractReport(null);
    setExtractProgress(null);

    const channel = new Channel<RecoveryProgressEvent>();
    channel.onmessage = (event) => {
      if (mountedRef.current && activeRunIdRef.current === runId) {
        setExtractProgress(event);
      }
    };

    try {
      const report = await invoke<RecoveryExtractReport>(
        "recover_carved_files",
        {
          device: selectedDevice,
          items: selectedItems,
          outputDir: trimmedOutputDir,
          jobId,
          onEvent: channel,
        },
      );
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setExtractReport(report);
    } catch (err) {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setExtractError(
        formatErrorMessage(
          err,
          "File recovery failed. Ensure the output directory is writable and on a different drive than the source device.",
        ),
      );
    } finally {
      if (activeRunIdRef.current === runId) {
        isBusyRef.current = false;
        scanJobIdRef.current = null;
        setExtractError(clearCancelNotice);
        if (mountedRef.current) {
          setIsCancelling(false);
          setIsExtracting(false);
        }
      }
    }
  };

  // Tab 2: Recycle Bin handlers
  const handleScanRecycleBin = async () => {
    if (isBusy) {
      return;
    }
    const runId = ++activeRunIdRef.current;
    isBusyRef.current = true;
    setIsScanningRecycle(true);
    setRecycleScanError(null);
    setRecycleRestoreError(null);
    setRecycleRestoreReport(null);
    setSelectedRecycleIds(new Set());

    const trimmedFilter = recycleDriveOrPath.trim();
    try {
      const raw = await invoke<RecycleBinScanPayload>("scan_recycle_bin", {
        driveOrPath: trimmedFilter.length > 0 ? trimmedFilter : null,
      });
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      const normalized = normalizeRecycleScanResponse(raw);
      setRecycleItems(normalized.items);
      setRecycleSummary(normalized.summary);
    } catch (err) {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setRecycleScanError(
        formatErrorMessage(
          err,
          "Failed to scan Recycle Bin / Trash metadata.",
        ),
      );
    } finally {
      if (activeRunIdRef.current === runId) {
        isBusyRef.current = false;
        if (mountedRef.current) {
          setIsScanningRecycle(false);
        }
      }
    }
  };

  const toggleSelectAllRecycle = () => {
    if (isBusy || filteredRecycleItems.length === 0) {
      return;
    }
    setSelectedRecycleIds((prev) => {
      const next = new Set(prev);
      if (allVisibleRecycleSelected) {
        for (const item of filteredRecycleItems) {
          next.delete(item.id);
        }
      } else {
        for (const item of filteredRecycleItems) {
          next.add(item.id);
        }
      }
      return next;
    });
  };

  const toggleRecycleItem = (itemId: string) => {
    if (isBusy) {
      return;
    }
    setSelectedRecycleIds((prev) => {
      const next = new Set(prev);
      if (next.has(itemId)) {
        next.delete(itemId);
      } else {
        next.add(itemId);
      }
      return next;
    });
  };

  const trimmedRecycleOutputDir = recycleOutputDir.trim();

  const handleRestoreRecycleItems = async () => {
    if (
      isBusy ||
      selectedRecycleItems.length === 0 ||
      trimmedRecycleOutputDir.length === 0
    ) {
      return;
    }
    const runId = ++activeRunIdRef.current;
    isBusyRef.current = true;
    setIsRestoringRecycle(true);
    setRecycleRestoreError(null);
    setRecycleRestoreReport(null);

    try {
      const raw = await invoke<RecycleRestorePayload>(
        "restore_recycle_bin_items",
        {
          items: selectedRecycleItems,
          outputDir: trimmedRecycleOutputDir,
        },
      );
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setRecycleRestoreReport(
        normalizeRecycleRestoreResponse(raw, trimmedRecycleOutputDir),
      );
    } catch (err) {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setRecycleRestoreError(
        formatErrorMessage(
          err,
          "Failed to restore selected Recycle Bin items.",
        ),
      );
    } finally {
      if (activeRunIdRef.current === runId) {
        isBusyRef.current = false;
        if (mountedRef.current) {
          setIsRestoringRecycle(false);
        }
      }
    }
  };

  // Tab 3: Lost Partition Scanner handlers
  const handleScanLostPartitions = async () => {
    if (!selectedDevice || isBusy) {
      return;
    }
    const runId = ++activeRunIdRef.current;
    const jobId = crypto.randomUUID();
    partitionJobIdRef.current = jobId;
    isBusyRef.current = true;
    setIsScanningPartitions(true);
    setIsCancellingPartitions(false);
    setPartitionScanError(null);
    setPartitionScanResult(null);
    setPartitionScanDeviceKey(deviceKey);
    setPartitionProgress({
      phase: "scanning",
      percent: 0,
      scannedBytes: 0,
      totalBytes: selectedDevice.reportedBytes,
      filesFound: 0,
      candidatesFound: 0,
    });

    let lastPhase = "scanning" as RecoveryPhase;
    const channel = new Channel<LostPartitionProgressPayload>();
    channel.onmessage = (event) => {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      lastPhase = event.phase;
      setPartitionProgress(event);
    };

    try {
      const raw = await invoke<LostPartitionScanPayload>(
        "scan_lost_partitions",
        {
          jobId,
          device: selectedDevice,
          onEvent: channel,
        },
      );
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setPartitionScanResult(
        normalizeLostPartitionResponse(raw, lastPhase === "cancelled"),
      );
    } catch (err) {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setPartitionScanError(
        formatErrorMessage(
          err,
          "Lost partition scan failed. Check raw device read permissions.",
        ),
      );
    } finally {
      if (activeRunIdRef.current === runId) {
        isBusyRef.current = false;
        partitionJobIdRef.current = null;
        setPartitionScanError(clearCancelNotice);
        if (mountedRef.current) {
          setIsScanningPartitions(false);
          setIsCancellingPartitions(false);
        }
      }
    }
  };

  const handleCancelPartitionScan = async () => {
    if (!isScanningPartitions || isCancellingPartitions) {
      return;
    }
    const jobId = partitionJobIdRef.current;
    if (!jobId) {
      return;
    }
    setIsCancellingPartitions(true);
    setPartitionScanError(clearCancelNotice);
    let accepted = false;
    try {
      accepted = await invoke<boolean>("cancel_job", { jobId });
    } catch {
      accepted = false;
    }
    // Only report a refusal while this run is still the one on screen.
    if (!accepted && mountedRef.current && partitionJobIdRef.current === jobId) {
      setIsCancellingPartitions(false);
      setPartitionScanError(CANCEL_NOT_ACCEPTED_MESSAGE);
    }
  };

  // Tab 4: File Repair Studio handlers
  const trimmedRepairInput = repairInputPath.trim();
  const trimmedRepairOutput = repairOutputPath.trim();
  const repairPathsIdentical =
    trimmedRepairInput.length > 0 &&
    trimmedRepairOutput.length > 0 &&
    trimmedRepairInput.toLowerCase() === trimmedRepairOutput.toLowerCase();

  const handleSuggestRepairOutput = () => {
    if (isBusy || trimmedRepairInput.length === 0) {
      return;
    }
    setRepairOutputPath(suggestRepairedOutputPath(trimmedRepairInput));
  };

  const handleRepairFile = async () => {
    if (
      isBusy ||
      trimmedRepairInput.length === 0 ||
      trimmedRepairOutput.length === 0 ||
      repairPathsIdentical
    ) {
      return;
    }
    const runId = ++activeRunIdRef.current;
    isBusyRef.current = true;
    setIsRepairing(true);
    setRepairError(null);
    setRepairReport(null);

    try {
      const report = await invoke<FileRepairReport>("repair_corrupted_file", {
        inputPath: trimmedRepairInput,
        outputPath: trimmedRepairOutput,
      });
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setRepairReport(report);
    } catch (err) {
      if (!mountedRef.current || activeRunIdRef.current !== runId) {
        return;
      }
      setRepairError(
        formatErrorMessage(
          err,
          "File repair failed. Verify the input file exists and the output path is writable.",
        ),
      );
    } finally {
      if (activeRunIdRef.current === runId) {
        isBusyRef.current = false;
        if (mountedRef.current) {
          setIsRepairing(false);
        }
      }
    }
  };

  const canScan =
    Boolean(selectedDevice) &&
    (searchByName || selectedTypes.length > 0) &&
    !isBusy;
  const canRecover =
    Boolean(selectedDevice) &&
    scanMatchesDevice &&
    selectedItems.length > 0 &&
    trimmedOutputDir.length > 0 &&
    !outputPathOnSourceDevice &&
    !isBusy;

  const scanDisabledReason = isBusy
    ? null
    : !selectedDevice
      ? "Choose the disk that held the files above."
      : !searchByName && selectedTypes.length === 0
        ? "Choose at least one file type to look for."
        : null;

  const failedFiles = extractReport?.failed ?? [];
  const extractHasProblems = Boolean(
    extractReport &&
      (extractReport.cancelled ||
        failedFiles.length > 0 ||
        (extractReport.unreadableBytes ?? 0) > 0),
  );

  const displayPhase: RecoveryPhase | null = scanReport
    ? scanReport.cancelled
      ? "cancelled"
      : "complete"
    : (progress?.phase ?? null);

  const displayPercent = scanReport
    ? scanReport.cancelled
      ? clampPercent(progress?.percent ?? 0)
      : 100
    : clampPercent(progress?.percent ?? 0);

  const showTelemetry = isScanning || progress !== null || scanReport !== null;

  const wizardStep: 1 | 2 | 3 = extractReport
    ? 3
    : selectedItems.length > 0
      ? 3
      : scanReport || isScanning
        ? 2
        : 1;

  const partDisplayPhase: RecoveryPhase | null = partitionScanResult
    ? partitionScanResult.cancelled
      ? "cancelled"
      : "complete"
    : (partitionProgress?.phase ?? null);

  const partDisplayPercent = partitionScanResult
    ? partitionScanResult.cancelled
      ? clampPercent(partitionProgress?.percent ?? 0)
      : 100
    : clampPercent(partitionProgress?.percent ?? 0);

  const showPartTelemetry =
    isScanningPartitions ||
    partitionProgress !== null ||
    partitionScanResult !== null;

  return (
    <div className="partition-stack">
      <section className="panel" aria-label="Recovery tools">
        <div className="panel-header">
          <div className="panel-title-group">
            <h3>What do you need to recover?</h3>
            <span className="badge badge-readonly">Only reads the disk</span>
          </div>
          {selectedDevice && (
            <span className="count-pill mono">{selectedDevice.name}</span>
          )}
        </div>

        <div
          className="partition-tabs"
          role="tablist"
          aria-label="Recovery workspace tabs"
        >
          {STUDIO_TABS.map((tab) => {
            const isActive = activeTab === tab.id;
            return (
              <button
                key={tab.id}
                type="button"
                role="tab"
                aria-selected={isActive}
                className={`partition-tab ${isActive ? "active" : ""}`}
                disabled={isBusy && !isActive}
                onClick={() => setActiveTab(tab.id)}
              >
                <strong>{tab.title}</strong>
                <span className="muted">{tab.subtitle}</span>
              </button>
            );
          })}
        </div>
      </section>

      {activeTab === "deep-scan" && (
        <div
          className="partition-stack"
          role="tabpanel"
          aria-label="Deep Scan & Preview"
        >
          <section className="panel" aria-label="Recovery Wizard Steps">
            <ol className="recovery-wizard-steps">
              <li
                className={`recovery-wizard-step ${
                  wizardStep === 1 ? "active" : "done"
                }`}
              >
                <span className="recovery-step-num">1</span>
                <div>
                  <strong>Search the disk</strong>
                  <p className="muted">
                    Look for deleted files by name or by content
                  </p>
                </div>
              </li>
              <li
                className={`recovery-wizard-step ${
                  wizardStep === 2
                    ? "active"
                    : wizardStep > 2
                      ? "done"
                      : ""
                }`}
              >
                <span className="recovery-step-num">2</span>
                <div>
                  <strong>Check what was found</strong>
                  <p className="muted">
                    Search the results and preview files before saving
                  </p>
                </div>
              </li>
              <li
                className={`recovery-wizard-step ${
                  wizardStep === 3 ? "active" : ""
                }`}
              >
                <span className="recovery-step-num">3</span>
                <div>
                  <strong>Save to another disk</strong>
                  <p className="muted">
                    Choose a folder that is not on the scanned disk
                  </p>
                </div>
              </li>
            </ol>
          </section>

          <section className="panel" aria-label="Deep Signature Carving Scan">
            <div className="panel-header">
              <div className="panel-title-group">
                <h3>Search for deleted files</h3>
                {displayPhase && (
                  <span
                    className={`badge ${PHASE_BADGE_CLASSES[displayPhase]}`}
                    data-phase={displayPhase}
                  >
                    {PHASE_LABELS[displayPhase]}
                  </span>
                )}
              </div>

            </div>

            {selectedDevice?.isSystemDisk && (
              <div className="banner banner-info" role="status">
                <div className="banner-body">
                  <strong>Read-only scan allowed on system disk</strong>
                  <p>
                    Scanning {selectedDevice.name} only reads raw sectors and
                    does not modify the drive. Any recovered files must still be
                    written to a separate physical drive.
                  </p>
                </div>
              </div>
            )}

            <div className="form-section">
              <div className="preset-group">
                <span className="preset-label">How to search</span>
                <div className="preset-options">
                  {[
                    { byName: true, label: "By name (minutes)" },
                    { byName: false, label: "By content (can take hours)" },
                  ].map((option) => (
                    <button
                      key={option.label}
                      type="button"
                      aria-pressed={searchByName === option.byName}
                      className={`preset-btn ${
                        searchByName === option.byName ? "active" : ""
                      }`}
                      disabled={isBusy}
                      onClick={() => setSearchByName(option.byName)}
                    >
                      {option.label}
                    </button>
                  ))}
                </div>
                <span className="muted field-help">
                  {searchByName
                    ? "Start here. Finds recently deleted files of any type with their original names and folders, on NTFS, FAT32 and exFAT."
                    : "Use this when the disk was formatted or damaged, or when searching by name missed the file. Reads the whole disk; original names are lost."}
                </span>
              </div>

              {!searchByName && (
              <>
              <div className="field-label-row">
                <span className="preset-label">
                  File types ({selectedTypes.length} of{" "}
                  {FILE_TYPE_OPTIONS.length} selected)
                </span>
                <div className="recovery-inline-actions">
                  <button
                    type="button"
                    className="btn-secondary btn-small"
                    disabled={isBusy}
                    onClick={handleSelectVisibleFormats}
                  >
                    {scanCategoryTab === "all"
                      ? "Select All"
                      : `Select ${getCategoryLabel(scanCategoryTab)}`}
                  </button>
                  {scanCategoryTab !== "all" && (
                    <button
                      type="button"
                      className="btn-secondary btn-small"
                      disabled={isBusy}
                      onClick={handleSelectAllFormats}
                    >
                      Select All {FILE_TYPE_OPTIONS.length}
                    </button>
                  )}
                  <button
                    type="button"
                    className="btn-secondary btn-small"
                    disabled={isBusy}
                    onClick={handleClearFormats}
                  >
                    Clear
                  </button>
                </div>
              </div>

              <div
                className="recovery-pill-bar"
                role="group"
                aria-label="Filter signature formats by category"
              >
                {CATEGORY_PILLS.map((pill) => {
                  const isActive = scanCategoryTab === pill.id;
                  const countInCat =
                    pill.id === "all"
                      ? FILE_TYPE_OPTIONS.length
                      : FILE_TYPE_OPTIONS.filter((o) => o.category === pill.id)
                          .length;
                  const selectedInCat =
                    pill.id === "all"
                      ? selectedTypes.length
                      : FILE_TYPE_OPTIONS.filter(
                          (o) =>
                            o.category === pill.id &&
                            selectedTypes.includes(o.id),
                        ).length;
                  return (
                    <button
                      key={pill.id}
                      type="button"
                      className={`recovery-filter-pill ${
                        isActive ? "active" : ""
                      }`}
                      onClick={() => setScanCategoryTab(pill.id)}
                    >
                      <span>{pill.label}</span>
                      <span className="recovery-pill-count">
                        {selectedInCat}/{countInCat}
                      </span>
                    </button>
                  );
                })}
              </div>

              <div className="recovery-type-grid">
                {visibleFormatOptions.map((option) => {
                  const checked = selectedTypes.includes(option.id);
                  return (
                    <label
                      key={option.id}
                      className={`checkbox-row recovery-type-chip ${
                        checked ? "selected" : ""
                      } ${isBusy ? "checkbox-disabled" : ""}`}
                    >
                      <input
                        type="checkbox"
                        checked={checked}
                        disabled={isBusy}
                        onChange={() => toggleFileType(option.id)}
                      />
                      <span>
                        <strong>{option.label}</strong>{" "}
                        <span className="muted mono">{option.ext}</span>
                      </span>
                    </label>
                  );
                })}
              </div>

              </>
              )}

              <div className="preset-group">
                <span className="preset-label">Stop after finding</span>
                <div className="preset-options">
                  {MAX_RESULTS_OPTIONS.map((limit) => (
                    <button
                      key={limit}
                      type="button"
                      className={`preset-btn ${
                        maxResults === limit ? "active" : ""
                      }`}
                      disabled={isBusy}
                      onClick={() => setMaxResults(limit)}
                    >
                      {limit.toLocaleString()} files
                    </button>
                  ))}
                </div>
              </div>
            </div>

            <div className="action-bar">
              {isScanning && (
                <button
                  type="button"
                  className="btn-secondary"
                  onClick={() => void handleCancelScan()}
                  disabled={isCancelling}
                >
                  {isCancelling ? "Cancelling..." : "Cancel"}
                </button>
              )}
              <button
                type="button"
                className="btn-primary"
                disabled={!canScan}
                onClick={() => void handleStartScan()}
              >
                {isScanning ? "Searching..." : "Search for deleted files"}
              </button>
              {scanDisabledReason && (
                <p className="muted verify-hint" role="status">
                  {scanDisabledReason}
                </p>
              )}
            </div>

            {scanError && (
              <div className="banner banner-error" role="alert">
                <div className="banner-body">
                  <strong>Scan failed</strong>
                  <p>{scanError}</p>
                </div>
              </div>
            )}

            {scanReport && !scanMatchesDevice && (
              <div className="banner banner-caution" role="status">
                <div className="banner-body">
                  <strong>Results are from another disk</strong>
                  <p>Scan the selected disk to preview or recover files.</p>
                </div>
              </div>
            )}

            {scanReport && (
              <div
                className={`banner ${
                  scanReport.cancelled ||
                  scanReport.limitReached ||
                  scanReport.unreadableBytes > 0
                    ? "banner-caution"
                    : "banner-success"
                } verdict-banner`}
                role="status"
              >
                <div className="banner-body">
                  <strong>
                    {scanReport.cancelled ? "Scan Cancelled" : "Scan Complete"}
                  </strong>
                  {scanReport.summary && <p>{scanReport.summary}</p>}
                  {scanReport.limitReached && (
                    <p>
                      The search stopped at the limit, so there may be more
                      files. Raise "Stop after finding" and search again.
                    </p>
                  )}
                  {scanReport.unreadableBytes > 0 && (
                    <p>
                      {formatBytes(scanReport.unreadableBytes)} could not be
                      read and was skipped. This disk may be failing: recover
                      what you need now, and avoid using it for anything else.
                    </p>
                  )}
                  <div className="verdict-metrics">
                    <span>
                      Scanned: <b>{formatBytes(scanReport.scannedBytes)}</b>
                    </span>
                    <span>
                      Files found:{" "}
                      <b>{scanReport.files.length.toLocaleString()}</b>
                    </span>
                    <span>
                      Elapsed: <b>{formatDuration(scanReport.elapsedMs)}</b>
                    </span>
                  </div>
                </div>
              </div>
            )}

            {showTelemetry && (
              <div className="verify-telemetry" aria-live="polite">
                <div className="progress-block">
                  <div className="progress-header">
                    <span className="progress-label">
                      {displayPhase
                        ? `${PHASE_LABELS[displayPhase]} progress`
                        : "Scan progress"}
                    </span>
                    <ProgressPercent value={displayPercent} running={isScanning} />
                  </div>
                  <div
                    className="progress-track"
                    role="progressbar"
                    aria-valuemin={0}
                    aria-valuemax={100}
                    aria-valuenow={Math.round(displayPercent)}
                    aria-label="Deleted file scan progress"
                  >
                    <div
                      className={`progress-fill ${
                        scanReport?.cancelled
                          ? "progress-fill-cancelled"
                          : "progress-fill-active"
                      }`}
                      style={{ width: `${displayPercent}%` }}
                    />
                  </div>
                </div>

                <dl className="telemetry-grid">
                  <div className="summary-item">
                    <dt>Scanned / Total</dt>
                    <dd className="tabular-nums">
                      {formatBytes(
                        progress?.scannedBytes ?? scanReport?.scannedBytes ?? 0,
                      )}{" "}
                      /{" "}
                      {formatBytes(
                        progress?.totalBytes ??
                          selectedDevice?.reportedBytes ??
                          scanReport?.scannedBytes ??
                          0,
                      )}
                    </dd>
                  </div>
                  <div className="summary-item">
                    <dt>Files Found</dt>
                    <dd className="tabular-nums">
                      {(
                        progress?.filesFound ??
                        scanReport?.files.length ??
                        0
                      ).toLocaleString()}
                    </dd>
                  </div>
                </dl>
              </div>
            )}
          </section>

          {scanReport && (
            <section className="panel" aria-label="Carved Files & Preview">
              <div className="panel-header">
                <div className="panel-title-group">
                  <h3>Files found</h3>
                  <span className="count-pill">
                    {filteredCarvedFiles.length.toLocaleString()} listed,{" "}
                    {selectedItems.length.toLocaleString()} selected
                  </span>
                </div>
              </div>

              {carvedFiles.length === 0 ? (
                <div className="state-box state-empty">
                  <p>No recoverable files found.</p>
                  <p className="muted">
                    {searchByName
                      ? "Try searching by content. It reads the whole disk and can find files whose names are gone."
                      : "Try more file types. Files that have been overwritten, and most files on SSDs, cannot be recovered."}
                  </p>
                </div>
              ) : (
                <>
                  <div className="recovery-results-toolbar">
                    <div
                      className="recovery-pill-bar"
                      role="group"
                      aria-label="Filter scan results by category"
                    >
                      {RESULT_CATEGORY_PILLS.filter(
                        (pill) => pill.id !== "other" || categoryCounts.other > 0,
                      ).map((pill) => {
                        const count = categoryCounts[pill.id];
                        const isActive = resultCategoryFilter === pill.id;
                        return (
                          <button
                            key={pill.id}
                            type="button"
                            className={`recovery-filter-pill ${
                              isActive ? "active" : ""
                            }`}
                            onClick={() => setResultCategoryFilter(pill.id)}
                          >
                            <span>{pill.label}</span>
                            <span className="recovery-pill-count">{count}</span>
                          </button>
                        );
                      })}
                    </div>

                    <div className="recovery-search-wrap">
                      <label htmlFor="recovery-search" className="sr-only">
                        Search found files
                      </label>
                      <input
                        id="recovery-search"
                        type="search"
                        className="text-input"
                        placeholder="Search by name, folder or type"
                        value={resultSearchQuery}
                        onChange={(e) => setResultSearchQuery(e.target.value)}
                      />
                    </div>
                  </div>

                  <div
                    className={`recovery-results-split ${
                      previewTarget ? "with-preview" : ""
                    }`}
                  >
                    <div className="bench-table-wrap recovery-table-wrap">
                      {filteredCarvedFiles.length === 0 ? (
                        <div className="state-box state-empty">
                          <p>No files match this filter.</p>
                          <p className="muted">
                            Clear the search box or choose All.
                          </p>
                        </div>
                      ) : (
                        <table className="bench-table">
                          <thead>
                            <tr>
                              <th scope="col" className="recovery-check-col">
                                <input
                                  ref={selectAllRef}
                                  type="checkbox"
                                  aria-label="Select every listed file"
                                  checked={allVisibleFilesSelected}
                                  disabled={isBusy}
                                  onChange={toggleSelectAllVisibleFiles}
                                />
                              </th>
                              <th scope="col">File</th>
                              <th scope="col">Type</th>
                              <th scope="col">Size</th>
                              <th scope="col">Condition</th>
                              <th scope="col">Preview</th>
                            </tr>
                          </thead>
                          <tbody>
                            {filteredCarvedFiles.slice(0, visibleRows).map((file) => {
                              const isChecked = selectedFileIds.has(file.id);
                              const isPreviewed = previewTarget?.id === file.id;
                              const cat = normalizeCategory(
                                file.category,
                                file.fileType,
                              );
                              return (
                                <tr
                                  key={file.id}
                                  className={
                                    isPreviewed ? "recovery-row-previewed" : ""
                                  }
                                >
                                  <td className="recovery-check-col">
                                    <input
                                      type="checkbox"
                                      aria-label={`Select ${getFileLabel(file)}`}
                                      checked={isChecked}
                                      disabled={isBusy}
                                      onChange={() =>
                                        toggleFileSelection(file.id)
                                      }
                                    />
                                  </td>
                                  <td className="recovery-file-cell">
                                    {getFileLabel(file)}
                                    {file.folder && (
                                      <span className="muted">
                                        {file.folder}
                                      </span>
                                    )}
                                  </td>
                                  <td>
                                    {cat === "other"
                                      ? file.extension.toUpperCase() || "File"
                                      : file.fileType.toUpperCase()}
                                  </td>
                                  <td className="tabular-nums">
                                    {formatBytes(file.sizeBytes)}
                                  </td>
                                  <td className="recovery-condition-cell">
                                    <span
                                      className={`badge ${getConfidenceBadgeClass(
                                        file.confidence,
                                      )}`}
                                    >
                                      {formatConfidenceLabel(file.confidence)}
                                    </span>
                                  </td>
                                  <td>
                                    <button
                                      type="button"
                                      className={
                                        isPreviewed
                                          ? "btn-secondary is-active recovery-preview-btn"
                                          : "btn-secondary recovery-preview-btn"
                                      }
                                      disabled={isBusy || !scanMatchesDevice}
                                      onClick={() =>
                                        void handlePreviewFile(file)
                                      }
                                    >
                                      {isPreviewLoading && isPreviewed
                                        ? "Loading..."
                                        : isPreviewed
                                          ? "Previewing"
                                          : "Preview"}
                                    </button>
                                  </td>
                                </tr>
                              );
                            })}
                          </tbody>
                        </table>
                      )}
                      {filteredCarvedFiles.length > visibleRows && (
                        <div className="recovery-more-row">
                          <span className="muted">
                            Showing {visibleRows.toLocaleString()} of{" "}
                            {filteredCarvedFiles.length.toLocaleString()}
                          </span>
                          <button
                            type="button"
                            className="btn-secondary btn-small"
                            onClick={() =>
                              setVisibleRows((rows) => rows + ROWS_PER_PAGE)
                            }
                          >
                            Show more
                          </button>
                        </div>
                      )}
                    </div>

                    {previewTarget && (
                      <aside
                        className="recovery-preview-card"
                        aria-label="Inline File Preview"
                      >
                        <div className="panel-header">
                          <div className="panel-title-group">
                            <h4>
                              {getFileLabel(previewTarget)}
                            </h4>
                            {previewData && (
                              <span className="badge badge-info-pill">
                                {previewData.previewKind.toUpperCase()}
                              </span>
                            )}
                            {previewData?.truncated && (
                              <span className="badge badge-neutral">
                                Truncated
                              </span>
                            )}
                          </div>
                          <div className="recovery-inline-actions">
                            <button
                              type="button"
                              className="btn-secondary btn-small"
                              disabled={isBusy}
                              onClick={() =>
                                toggleFileSelection(previewTarget.id)
                              }
                            >
                              {selectedFileIds.has(previewTarget.id)
                                ? "Unselect"
                                : "Select for Recovery"}
                            </button>
                            <button
                              type="button"
                              className="btn-secondary btn-small"
                              onClick={handleClosePreview}
                            >
                              Close
                            </button>
                          </div>
                        </div>

                        <div className="recovery-preview-meta mono">
                          <span>
                            Offset: {formatOffsetHex(previewTarget.offsetBytes)}
                          </span>
                          <span>
                            Size: {formatBytes(previewTarget.sizeBytes)}
                          </span>
                          {previewData?.mimeType && (
                            <span>MIME: {previewData.mimeType}</span>
                          )}
                        </div>

                        {isPreviewLoading && (
                          <div className="state-box" role="status">
                            <span className="spinner" aria-hidden="true" />
                            <span>Reading raw sectors for preview...</span>
                          </div>
                        )}

                        {previewError && (
                          <div className="banner banner-error" role="alert">
                            <div className="banner-body">
                              <strong>Preview unavailable</strong>
                              <p>{previewError}</p>
                            </div>
                          </div>
                        )}

                        {previewData && !isPreviewLoading && (
                          <div className="recovery-preview-body">
                            {previewData.previewKind === "image" &&
                            previewData.dataBase64 &&
                            !previewImageDecodeError &&
                            !showPreviewHex ? (
                              <div className="recovery-preview-image-frame">
                                <img
                                  src={`data:${previewData.mimeType};base64,${previewData.dataBase64}`}
                                  alt={`Carved ${previewTarget.fileType} preview at ${formatOffsetHex(previewTarget.offsetBytes)}`}
                                  className="recovery-preview-image"
                                  onError={() =>
                                    setPreviewImageDecodeError(true)
                                  }
                                />
                              </div>
                            ) : previewData.previewKind === "text" &&
                              previewData.textContent !== null &&
                              !showPreviewHex ? (
                              <pre className="recovery-preview-text">
                                {previewData.textContent ||
                                  "(Empty text preview)"}
                              </pre>
                            ) : (
                              <>
                                {previewImageDecodeError && (
                                  <p className="muted">
                                    Image header is partially damaged and could
                                    not decode visually; showing raw hex header
                                    dump.
                                  </p>
                                )}
                                <pre className="recovery-preview-hex">
                                  {previewData.hexDump ||
                                    "(No hex dump bytes returned)"}
                                </pre>
                              </>
                            )}

                            {previewData.previewKind !== "hex" &&
                              previewData.hexDump && (
                                <div className="recovery-preview-footer">
                                  <button
                                    type="button"
                                    className="btn-secondary btn-small"
                                    onClick={() =>
                                      setShowPreviewHex((prev) => !prev)
                                    }
                                  >
                                    {showPreviewHex
                                      ? "Show Rendered Preview"
                                      : "Inspect Hex Header"}
                                  </button>
                                </div>
                              )}
                          </div>
                        )}
                      </aside>
                    )}
                  </div>

                  <div className="form-section">
                    <div className="banner banner-caution" role="note">
                      <div className="banner-body">
                        <strong>
                          Save to a different disk
                        </strong>
                        <p>
                          Saving onto the scanned disk could overwrite the files
                          you are trying to get back, so it is blocked.
                        </p>
                      </div>
                    </div>

                    <div className="recovery-extract-row">
                      <div className="preset-group recovery-output-group">
                        <label
                          className="preset-label"
                          htmlFor="recovery-output-dir"
                        >
                          Save recovered files to
                        </label>
                        <PathField
                          id="recovery-output-dir"
                          kind="directory"
                          browseLabel="Browse for recovery output folder"
                          inputClassName={outputPathOnSourceDevice ? "text-input-error" : ""}
                          placeholder="e.g. D:\recovered\session-01 or /mnt/backup/recovered"
                          value={outputDir}
                          disabled={isBusy}
                          onChange={setOutputDir}
                        />
                        {outputPathOnSourceDevice ? (
                          <span className="field-error">
                            This folder is on the scanned disk. Choose a folder
                            on another disk.
                          </span>
                        ) : (
                          <span className="muted field-help">
                            Original folders are recreated here when they are
                            known.
                          </span>
                        )}
                      </div>

                      <button
                        type="button"
                        className="btn-primary recovery-extract-btn"
                        disabled={!canRecover}
                        onClick={() => void handleRecoverSelected()}
                      >
                        {isExtracting
                          ? "Recovering..."
                          : `Recover ${selectedItems.length.toLocaleString()} selected`}
                      </button>
                      {isExtracting && (
                        <button
                          type="button"
                          className="btn-secondary recovery-extract-btn"
                          onClick={() => void handleCancelScan()}
                          disabled={isCancelling}
                        >
                          {isCancelling ? "Cancelling..." : "Cancel"}
                        </button>
                      )}
                    </div>

                    {isExtracting && (
                      <div className="progress-block">
                        <div className="progress-header">
                          <span className="progress-label">
                            {formatBytes(extractProgress?.scannedBytes ?? 0)} of{" "}
                            {formatBytes(extractProgress?.totalBytes ?? 0)} saved
                          </span>
                          <ProgressPercent
                            value={clampPercent(extractProgress?.percent ?? 0)}
                            running={isExtracting}
                          />
                        </div>
                        <div
                          className="progress-track"
                          role="progressbar"
                          aria-valuemin={0}
                          aria-valuemax={100}
                          aria-valuenow={Math.round(
                            clampPercent(extractProgress?.percent ?? 0),
                          )}
                          aria-label="File recovery progress"
                        >
                          <div
                            className="progress-fill progress-fill-active"
                            style={{
                              width: `${clampPercent(extractProgress?.percent ?? 0)}%`,
                            }}
                          />
                        </div>
                      </div>
                    )}

                    {extractError && (
                      <div className="banner banner-error" role="alert">
                        <div className="banner-body">
                          <strong>Recovery failed</strong>
                          <p>{extractError}</p>
                        </div>
                      </div>
                    )}

                    {extractReport && (
                      <div
                        className={`banner ${
                          extractHasProblems
                            ? "banner-caution"
                            : "banner-success"
                        } verdict-banner`}
                        role="status"
                      >
                        <div className="banner-body">
                          <strong>
                            {extractReport.cancelled
                              ? "Recovery cancelled"
                              : extractHasProblems
                                ? "Recovery finished with problems"
                                : "Recovery complete"}
                          </strong>
                          {extractReport.summary && (
                            <p>{extractReport.summary}</p>
                          )}
                          {(extractReport.unreadableBytes ?? 0) > 0 && (
                            <p>
                              {formatBytes(extractReport.unreadableBytes ?? 0)}{" "}
                              could not be read, so some of these files have
                              gaps.
                            </p>
                          )}
                          {failedFiles.length > 0 && (
                            <>
                              <p>
                                {failedFiles.length.toLocaleString()} could not
                                be saved:
                              </p>
                              <ul className="recovery-saved-list">
                                {failedFiles
                                  .slice(0, MAX_LISTED_PATHS)
                                  .map((message, index) => (
                                    <li key={index}>{message}</li>
                                  ))}
                              </ul>
                            </>
                          )}
                          <div className="verdict-metrics">
                            <span>
                              Files Recovered:{" "}
                              <b>
                                {extractReport.recoveredCount.toLocaleString()}
                              </b>
                            </span>
                            <span>
                              Total Written:{" "}
                              <b>
                                {formatBytes(extractReport.totalBytesRecovered)}
                              </b>
                            </span>
                          </div>
                          <div className="hash-detail">
                            <span className="muted">Saved in: </span>
                            <span className="mono mono-break">
                              {extractReport.outputDir}
                            </span>
                          </div>
                          {extractReport.savedPaths.length > 0 && (
                            <ul className="recovery-saved-list mono mono-break">
                              {extractReport.savedPaths
                                .slice(0, MAX_LISTED_PATHS)
                                .map((savedPath) => (
                                  <li key={savedPath}>{savedPath}</li>
                                ))}
                              {extractReport.savedPaths.length >
                                MAX_LISTED_PATHS && (
                                <li>
                                  and{" "}
                                  {(
                                    extractReport.savedPaths.length -
                                    MAX_LISTED_PATHS
                                  ).toLocaleString()}{" "}
                                  more
                                </li>
                              )}
                            </ul>
                          )}
                        </div>
                      </div>
                    )}
                  </div>
                </>
              )}
            </section>
          )}
        </div>
      )}

      {activeTab === "recycle-bin" && (
        <div
          className="partition-stack"
          role="tabpanel"
          aria-label="Recycle Bin / Trash Recovery"
        >
          <section className="panel" aria-label="Recycle Bin Scanner">
            <div className="panel-header">
              <div className="panel-title-group">
                <h3>Recycle Bin</h3>
                <span className="count-pill">
                  Windows $Recycle.Bin · Linux .trashinfo · macOS .Trash
                </span>
              </div>

            </div>

            <div className="form-section">
              <div className="preset-group">
                <label
                  className="preset-label"
                  htmlFor="recycle-drive-filter"
                >
                  Optional Drive or Path Filter
                </label>
                <PathField
                  id="recycle-drive-filter"
                  kind="directory"
                  browseLabel="Browse for folder to scan"
                  placeholder="Leave blank for all drives, or enter e.g. C:\ or /home/user/.local/share/Trash"
                  value={recycleDriveOrPath}
                  disabled={isBusy}
                  onChange={setRecycleDriveOrPath}
                />
                <div className="quick-fill-row">
                  <span className="quick-fill-label">Quick filter:</span>
                  <button
                    type="button"
                    className={`preset-btn ${
                      recycleDriveOrPath.trim() === "" ? "active" : ""
                    }`}
                    disabled={isBusy}
                    onClick={() => setRecycleDriveOrPath("")}
                  >
                    All Drives
                  </button>
                  {selectedDevice?.mountPoints.map((mp) => (
                    <button
                      key={mp}
                      type="button"
                      className={`preset-btn mono ${
                        recycleDriveOrPath.trim() === mp ? "active" : ""
                      }`}
                      disabled={isBusy}
                      onClick={() => setRecycleDriveOrPath(mp)}
                    >
                      {mp}
                    </button>
                  ))}
                </div>
              </div>
            </div>

            <div className="action-bar">
              <button
                type="button"
                className="btn-primary"
                disabled={isBusy}
                onClick={() => void handleScanRecycleBin()}
              >
                {isScanningRecycle ? "Scanning..." : "Scan Recycle Bin"}
              </button>
            </div>

            {isScanningRecycle && (
              <div className="state-box" role="status" aria-live="polite">
                <span className="spinner" aria-hidden="true" />
                <span>
                  Inspecting Recycle Bin / Trash metadata entries...
                </span>
              </div>
            )}

            {recycleScanError && (
              <div className="banner banner-error" role="alert">
                <div className="banner-body">
                  <strong>Recycle Bin scan failed</strong>
                  <p>{recycleScanError}</p>
                </div>
              </div>
            )}

            {recycleItems !== null && !isScanningRecycle && (
              <div className="form-section">
                <div className="panel-header">
                  <div className="panel-title-group">
                    <h3>Items found</h3>
                    <span className="count-pill">
                      {filteredRecycleItems.length} shown ·{" "}
                      {selectedRecycleItems.length} selected
                    </span>
                  </div>
                  {recycleItems.length > 0 && (
                    <div className="recovery-search-wrap">
                      <label htmlFor="recycle-search" className="sr-only">
                        Filter recycle bin items
                      </label>
                      <input
                        id="recycle-search"
                        type="search"
                        className="text-input"
                        placeholder="Filter by filename or original path..."
                        value={recycleSearchQuery}
                        onChange={(e) => setRecycleSearchQuery(e.target.value)}
                      />
                    </div>
                  )}
                </div>

                {recycleSummary && (
                  <p className="muted">{recycleSummary}</p>
                )}

                {recycleItems.length === 0 ? (
                  <div className="state-box state-empty">
                    <p>No Recycle Bin / Trash items discovered.</p>
                    <p className="muted">
                      If the Recycle Bin was already emptied, switch to the Deep
                      Scan &amp; Preview tab to carve deleted files from raw
                      sectors.
                    </p>
                  </div>
                ) : filteredRecycleItems.length === 0 ? (
                  <div className="state-box state-empty">
                    <p>No Recycle Bin entries match your search filter.</p>
                  </div>
                ) : (
                  <>
                    <div className="bench-table-wrap recovery-table-wrap">
                      <table className="bench-table">
                        <thead>
                          <tr>
                            <th scope="col" className="recovery-check-col">
                              <input
                                ref={recycleSelectAllRef}
                                type="checkbox"
                                aria-label="Select all visible Recycle Bin items"
                                checked={allVisibleRecycleSelected}
                                disabled={isBusy}
                                onChange={toggleSelectAllRecycle}
                              />
                            </th>
                            <th scope="col">Original Name</th>
                            <th scope="col">Original Path</th>
                            <th scope="col">Deleted Timestamp</th>
                            <th scope="col">Size</th>
                          </tr>
                        </thead>
                        <tbody>
                          {filteredRecycleItems.map((item) => {
                            const checked = selectedRecycleIds.has(item.id);
                            return (
                              <tr key={item.id}>
                                <td className="recovery-check-col">
                                  <input
                                    type="checkbox"
                                    aria-label={`Select ${item.fileName}`}
                                    checked={checked}
                                    disabled={isBusy}
                                    onChange={() => toggleRecycleItem(item.id)}
                                  />
                                </td>
                                <td>
                                  <div className="recovery-name-cell">
                                    <span>{item.fileName}</span>
                                    {item.isDirectory && (
                                      <span className="badge badge-neutral">
                                        Folder
                                      </span>
                                    )}
                                  </div>
                                </td>
                                <td className="mono mono-break">
                                  {item.originalPath}
                                </td>
                                <td className="tabular-nums muted">
                                  {item.deletedTimestamp ?? "Unknown"}
                                </td>
                                <td className="tabular-nums">
                                  {formatBytes(item.sizeBytes)}
                                </td>
                              </tr>
                            );
                          })}
                        </tbody>
                      </table>
                    </div>

                    <div className="recovery-extract-row">
                      <div className="preset-group recovery-output-group">
                        <label
                          className="preset-label"
                          htmlFor="recycle-output-dir"
                        >
                          Restore Output Directory
                        </label>
                        <PathField
                          id="recycle-output-dir"
                          kind="directory"
                          browseLabel="Browse for restore output folder"
                          placeholder="e.g. D:\restored\trash-items or /mnt/backup/restored"
                          value={recycleOutputDir}
                          disabled={isBusy}
                          onChange={setRecycleOutputDir}
                        />
                        <span className="muted field-help">
                          Restores intact items without overwriting existing
                          files in their original location.
                        </span>
                      </div>

                      <button
                        type="button"
                        className="btn-primary recovery-extract-btn"
                        disabled={
                          isBusy ||
                          selectedRecycleItems.length === 0 ||
                          trimmedRecycleOutputDir.length === 0
                        }
                        onClick={() => void handleRestoreRecycleItems()}
                      >
                        {isRestoringRecycle
                          ? "Restoring..."
                          : `Restore Selected (${selectedRecycleItems.length})`}
                      </button>
                    </div>

                    {recycleRestoreError && (
                      <div className="banner banner-error" role="alert">
                        <div className="banner-body">
                          <strong>Restore failed</strong>
                          <p>{recycleRestoreError}</p>
                        </div>
                      </div>
                    )}

                    {recycleRestoreReport && (
                      <div
                        className="banner banner-success verdict-banner"
                        role="status"
                      >
                        <div className="banner-body">
                          <strong>Restore Complete</strong>
                          {recycleRestoreReport.summary && (
                            <p>{recycleRestoreReport.summary}</p>
                          )}
                          <div className="verdict-metrics">
                            <span>
                              Items Restored:{" "}
                              <b>
                                {recycleRestoreReport.recoveredCount.toLocaleString()}
                              </b>
                            </span>
                            {recycleRestoreReport.totalBytesRecovered > 0 && (
                              <span>
                                Total Written:{" "}
                                <b>
                                  {formatBytes(
                                    recycleRestoreReport.totalBytesRecovered,
                                  )}
                                </b>
                              </span>
                            )}
                          </div>
                          <div className="hash-detail">
                            <span className="muted">Output Directory: </span>
                            <span className="mono mono-break">
                              {recycleRestoreReport.outputDir}
                            </span>
                          </div>
                          {recycleRestoreReport.savedPaths.length > 0 && (
                            <ul className="recovery-saved-list mono mono-break">
                              {recycleRestoreReport.savedPaths.map((p) => (
                                <li key={p}>{p}</li>
                              ))}
                            </ul>
                          )}
                        </div>
                      </div>
                    )}
                  </>
                )}
              </div>
            )}
          </section>
        </div>
      )}

      {activeTab === "lost-partitions" && (
        <div
          className="partition-stack"
          role="tabpanel"
          aria-label="Lost Partition Scanner"
        >
          <section className="panel" aria-label="Lost Partition Scanner">
            <div className="panel-header">
              <div className="panel-title-group">
                <h3>Search for lost partitions</h3>
                {partDisplayPhase && (
                  <span
                    className={`badge ${PHASE_BADGE_CLASSES[partDisplayPhase]}`}
                  >
                    {PHASE_LABELS[partDisplayPhase]}
                  </span>
                )}
              </div>

            </div>

            <div className="banner banner-info" role="note">
              <div className="banner-body">
                <strong>Read-only orphaned boot sector &amp; superblock scan</strong>
                <p>
                  Searches raw disk offsets for deleted or overwritten NTFS
                  (VBR), FAT32, exFAT, and ext4 superblock signatures without
                  altering the partition table.
                </p>
              </div>
            </div>

            <div className="action-bar">
              {isScanningPartitions && (
                <button
                  type="button"
                  className="btn-secondary"
                  onClick={() => void handleCancelPartitionScan()}
                  disabled={isCancellingPartitions}
                >
                  {isCancellingPartitions ? "Cancelling..." : "Cancel"}
                </button>
              )}
              <button
                type="button"
                className="btn-primary"
                disabled={!selectedDevice || isBusy}
                onClick={() => void handleScanLostPartitions()}
              >
                {isScanningPartitions
                  ? "Scanning..."
                  : "Scan for Lost Partitions"}
              </button>
              {!selectedDevice && !isBusy && (
                <p className="muted verify-hint" role="status">
                  Select a source device above to scan for lost or orphaned
                  partitions.
                </p>
              )}
            </div>

            {partitionScanError && (
              <div className="banner banner-error" role="alert">
                <div className="banner-body">
                  <strong>Lost partition scan failed</strong>
                  <p>{partitionScanError}</p>
                </div>
              </div>
            )}

            {showPartTelemetry && (
              <div className="verify-telemetry" aria-live="polite">
                <div className="progress-block">
                  <div className="progress-header">
                    <span className="progress-label">
                      {partDisplayPhase
                        ? `${PHASE_LABELS[partDisplayPhase]} progress`
                        : "Partition scan progress"}
                    </span>
                    <ProgressPercent value={partDisplayPercent} running={isScanningPartitions} />
                  </div>
                  <div
                    className="progress-track"
                    role="progressbar"
                    aria-valuemin={0}
                    aria-valuemax={100}
                    aria-valuenow={Math.round(partDisplayPercent)}
                    aria-label="Lost partition scan progress"
                  >
                    <div
                      className={`progress-fill ${
                        partitionScanResult?.cancelled
                          ? "progress-fill-cancelled"
                          : "progress-fill-active"
                      }`}
                      style={{ width: `${partDisplayPercent}%` }}
                    />
                  </div>
                </div>

                <dl className="telemetry-grid">
                  <div className="summary-item">
                    <dt>Scanned / Total</dt>
                    <dd className="tabular-nums">
                      {formatBytes(
                        partitionProgress?.scannedBytes ??
                          partitionScanResult?.scannedBytes ??
                          0,
                      )}{" "}
                      /{" "}
                      {formatBytes(
                        partitionProgress?.totalBytes ??
                          selectedDevice?.reportedBytes ??
                          0,
                      )}
                    </dd>
                  </div>
                  <div className="summary-item">
                    <dt>Candidates Found</dt>
                    <dd className="tabular-nums">
                      {(
                        partitionProgress?.candidatesFound ??
                        partitionProgress?.filesFound ??
                        partitionScanResult?.candidates.length ??
                        0
                      ).toLocaleString()}
                    </dd>
                  </div>
                </dl>
              </div>
            )}

            {partitionScanResult && !isScanningPartitions && (
              <div className="form-section">
                {partitionScanDeviceKey !== deviceKey && (
                  <div className="banner banner-caution" role="status">
                    <div className="banner-body">
                      <strong>Results are from another disk</strong>
                      <p>These partitions were not found on the selected disk.</p>
                    </div>
                  </div>
                )}

                {partitionScanResult.summary && (
                  <p className="muted">{partitionScanResult.summary}</p>
                )}

                {partitionScanResult.candidates.length === 0 ? (
                  <div className="state-box state-empty">
                    <p>No orphaned partition signatures discovered.</p>
                    <p className="muted">
                      If individual files are still needed, use Deep Scan &amp;
                      Preview to carve files directly by signature.
                    </p>
                  </div>
                ) : (
                  <div className="recovery-partition-grid">
                    {partitionScanResult.candidates.map((cand, index) => (
                      <article
                        key={`${cand.offsetBytes}-${cand.filesystem}-${index}`}
                        className="recovery-partition-card"
                      >
                        <div className="panel-header">
                          <div className="panel-title-group">
                            <span
                              className={`badge ${getFilesystemBadgeClass(
                                cand.filesystem,
                              )}`}
                            >
                              {cand.filesystem.toUpperCase()}
                            </span>
                            <strong>
                              {cand.label?.trim() || "Unlabeled Volume"}
                            </strong>
                          </div>
                          <span className="count-pill tabular-nums">
                            {formatBytes(cand.estimatedSizeBytes)}
                          </span>
                        </div>

                        <dl className="summary-grid">
                          <div className="summary-item">
                            <dt>Start LBA</dt>
                            <dd className="mono tabular-nums">
                              {cand.startLba.toLocaleString()}
                            </dd>
                          </div>
                          <div className="summary-item">
                            <dt>Byte Offset</dt>
                            <dd className="mono tabular-nums">
                              {formatOffsetHex(cand.offsetBytes)} (
                              {cand.offsetBytes.toLocaleString()} B)
                            </dd>
                          </div>
                          <div className="summary-item">
                            <dt>Estimated Size</dt>
                            <dd className="tabular-nums">
                              {formatBytes(cand.estimatedSizeBytes)}
                            </dd>
                          </div>
                          <div className="summary-item">
                            <dt>Detected Signature</dt>
                            <dd className="mono">{cand.signature}</dd>
                          </div>
                        </dl>
                      </article>
                    ))}
                  </div>
                )}
              </div>
            )}
          </section>
        </div>
      )}

      {activeTab === "file-repair" && (
        <div
          className="partition-stack"
          role="tabpanel"
          aria-label="File Repair Studio"
        >
          <section className="panel" aria-label="File Repair Studio">
            <div className="panel-header">
              <div className="panel-title-group">
                <h3>Repair a damaged file</h3>
                <span className="badge badge-readonly">
                  Non-Destructive Copy
                </span>
              </div>

            </div>

            <div className="recovery-repair-types-grid">
              {REPAIR_SUPPORTED_CARDS.map((card) => (
                <div key={card.title} className="recovery-repair-type-card">
                  <div className="panel-header">
                    <strong>{card.title}</strong>
                    <div className="recovery-inline-actions">
                      {card.formats.map((fmt) => (
                        <span key={fmt} className="badge badge-removable">
                          {fmt}
                        </span>
                      ))}
                    </div>
                  </div>
                  <p className="muted">{card.detail}</p>
                </div>
              ))}
            </div>

            <div className="banner banner-info" role="note">
              <div className="banner-body">
                <strong>Original file is never modified</strong>
                <p>
                  File Repair Studio reads the corrupted source file and writes
                  the reconstructed output to a new file path so you can verify
                  the result safely.
                </p>
              </div>
            </div>

            <div className="format-controls-grid">
              <div className="preset-group">
                <label className="preset-label" htmlFor="repair-input-path">
                  Corrupted Input File Path
                </label>
                <PathField
                  id="repair-input-path"
                  kind="openFile"
                  browseLabel="Browse for corrupted file"
                  filters={REPAIR_FILTERS}
                  placeholder="e.g. D:\recovered\IMG_0042.jpg or /mnt/data/broken.pdf"
                  value={repairInputPath}
                  disabled={isBusy}
                  onChange={setRepairInputPath}
                />
                <span className="muted field-help">
                  Supports JPEG, PNG, GIF, MP4, MOV, PDF, ZIP, DOCX, XLSX, PPTX.
                </span>
              </div>

              <div className="preset-group">
                <div className="field-label-row">
                  <label className="preset-label" htmlFor="repair-output-path">
                    Repaired Output File Path
                  </label>
                  <button
                    type="button"
                    className="btn-secondary btn-small"
                    disabled={isBusy || trimmedRepairInput.length === 0}
                    onClick={handleSuggestRepairOutput}
                  >
                    Suggest Output Path
                  </button>
                </div>
                <PathField
                  id="repair-output-path"
                  kind="saveFile"
                  browseLabel="Browse for repaired file destination"
                  inputClassName={repairPathsIdentical ? "text-input-error" : ""}
                  filters={repairOutputFilters(trimmedRepairInput)}
                  defaultName={suggestRepairedOutputPath(trimmedRepairInput)}
                  placeholder="e.g. D:\repaired\IMG_0042_repaired.jpg"
                  value={repairOutputPath}
                  disabled={isBusy}
                  onChange={setRepairOutputPath}
                />
                {repairPathsIdentical ? (
                  <span className="field-error">
                    Output path must be different from the corrupted input file
                    path.
                  </span>
                ) : (
                  <span className="muted field-help">
                    Written as a separate repaired copy.
                  </span>
                )}
              </div>
            </div>

            <div className="action-bar">
              <button
                type="button"
                className="btn-primary"
                disabled={
                  isBusy ||
                  trimmedRepairInput.length === 0 ||
                  trimmedRepairOutput.length === 0 ||
                  repairPathsIdentical
                }
                onClick={() => void handleRepairFile()}
              >
                {isRepairing ? "Repairing..." : "Repair File"}
              </button>
              {!isBusy &&
                (trimmedRepairInput.length === 0 ||
                  trimmedRepairOutput.length === 0) && (
                  <p className="muted verify-hint" role="status">
                    Choose the damaged file and where to save the repaired copy.
                  </p>
                )}
            </div>

            {isRepairing && (
              <div className="state-box" role="status" aria-live="polite">
                <span className="spinner" aria-hidden="true" />
                <span>
                  Analyzing headers, chunks, and containers to repair file...
                </span>
              </div>
            )}

            {repairError && (
              <div className="banner banner-error" role="alert">
                <div className="banner-body">
                  <strong>File repair failed</strong>
                  <p>{repairError}</p>
                </div>
              </div>
            )}

            {repairReport && (
              <section
                className="recovery-repair-report"
                aria-label="Diagnostic Repair Report"
              >
                <div
                  className={`banner ${
                    repairReport.repaired ? "banner-success" : "banner-caution"
                  } verdict-banner`}
                  role="status"
                >
                  <div className="banner-body">
                    <div className="result-banner-title">
                      <strong>Diagnostic Repair Report</strong>
                      <span
                        className={`badge ${
                          repairReport.repaired
                            ? "health-pill-healthy"
                            : "health-pill-warning"
                        }`}
                      >
                        {repairReport.repaired
                          ? "Repaired"
                          : "No Repair Applied"}
                      </span>
                      <span className="badge badge-removable">
                        {repairReport.fileType.toUpperCase()}
                      </span>
                    </div>
                    {repairReport.summary && <p>{repairReport.summary}</p>}
                  </div>
                </div>

                <dl className="summary-grid">
                  <div className="summary-item">
                    <dt>Original Size</dt>
                    <dd className="tabular-nums">
                      {formatBytes(repairReport.originalBytes)}{" "}
                      <span className="muted">
                        ({repairReport.originalBytes.toLocaleString()} B)
                      </span>
                    </dd>
                  </div>
                  <div className="summary-item">
                    <dt>Repaired Size</dt>
                    <dd className="tabular-nums">
                      {formatBytes(repairReport.repairedBytes)}{" "}
                      <span className="muted">
                        ({repairReport.repairedBytes.toLocaleString()} B)
                      </span>
                    </dd>
                  </div>
                  <div className="summary-item">
                    <dt>Input File</dt>
                    <dd className="mono mono-break">
                      {repairReport.inputPath}
                    </dd>
                  </div>
                  <div className="summary-item">
                    <dt>Output File</dt>
                    <dd className="mono mono-break">
                      {repairReport.outputPath}
                    </dd>
                  </div>
                </dl>

                <div className="partition-two-col">
                  <div className="partition-subcard">
                    <div className="panel-header">
                      <h4>Issues Found</h4>
                      <span className="count-pill">
                        {repairReport.issuesFound.length}
                      </span>
                    </div>
                    {repairReport.issuesFound.length === 0 ? (
                      <p className="muted">No structural issues reported.</p>
                    ) : (
                      <ul className="recovery-diagnostic-list">
                        {repairReport.issuesFound.map((issue, idx) => (
                          <li key={`${issue}-${idx}`}>{issue}</li>
                        ))}
                      </ul>
                    )}
                  </div>

                  <div className="partition-subcard">
                    <div className="panel-header">
                      <h4>Actions Taken</h4>
                      <span className="count-pill">
                        {repairReport.actionsTaken.length}
                      </span>
                    </div>
                    {repairReport.actionsTaken.length === 0 ? (
                      <p className="muted">No repair actions required.</p>
                    ) : (
                      <ul className="recovery-diagnostic-list">
                        {repairReport.actionsTaken.map((action, idx) => (
                          <li key={`${action}-${idx}`}>{action}</li>
                        ))}
                      </ul>
                    )}
                  </div>
                </div>
              </section>
            )}
          </section>
        </div>
      )}
    </div>
  );
}
