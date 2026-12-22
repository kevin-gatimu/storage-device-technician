import { useEffect, useState } from "react";
import { getVersion } from "@tauri-apps/api/app";
import { invoke } from "@tauri-apps/api/core";
import { save } from "@tauri-apps/plugin-dialog";
import { formatErrorMessage } from "../utils/format";
import {
  defaultReportName,
  renderReportHtml,
  renderReportJson,
  type ReportModel,
} from "../utils/reportExport";

export function ReportExport({ model }: { model: ReportModel }) {
  const [isSaving, setIsSaving] = useState<boolean>(false);
  const [savedPath, setSavedPath] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    setSavedPath(null);
    setError(null);
  }, [model]);

  const handleExport = async (format: "html" | "json") => {
    setIsSaving(true);
    setSavedPath(null);
    setError(null);
    try {
      const picked = await save({
        defaultPath: defaultReportName(model, format),
        filters: [
          { name: `${format.toUpperCase()} report`, extensions: [format] },
        ],
      });
      if (picked === null) {
        return;
      }
      // save_report only accepts these extensions, and not every OS adds one.
      const path = picked.toLowerCase().endsWith(`.${format}`)
        ? picked
        : `${picked}.${format}`;
      const appVersion = await getVersion();
      const contents =
        format === "html"
          ? renderReportHtml(model, appVersion)
          : renderReportJson(model, appVersion);
      await invoke("save_report", { path, contents });
      setSavedPath(path);
    } catch (err) {
      setError(formatErrorMessage(err, "Unable to save the report."));
    } finally {
      setIsSaving(false);
    }
  };

  return (
    <div className="report-export">
      <div className="report-export-actions">
        <button
          type="button"
          className="btn-secondary"
          disabled={isSaving}
          onClick={() => void handleExport("html")}
        >
          Export HTML
        </button>
        <button
          type="button"
          className="btn-secondary"
          disabled={isSaving}
          onClick={() => void handleExport("json")}
        >
          Export JSON
        </button>
      </div>
      {savedPath && (
        <span className="muted mono mono-break" role="status">
          Report saved to {savedPath}
        </span>
      )}
      {error && (
        <span className="field-error" role="alert">
          {error}
        </span>
      )}
    </div>
  );
}
