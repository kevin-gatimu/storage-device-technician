import { useRef, useState, type ReactNode } from "react";
import { open, save, type DialogFilter } from "@tauri-apps/plugin-dialog";
import { formatErrorMessage } from "../utils/format";

export const ALL_FILES: DialogFilter = { name: "All files", extensions: ["*"] };

interface PathFieldProps {
  id: string;
  value: string;
  onChange: (value: string) => void;
  kind: "directory" | "openFile" | "saveFile";
  // Accessible name of the Browse button.
  browseLabel: string;
  disabled: boolean;
  placeholder?: string;
  inputClassName?: string;
  filters?: DialogFilter[];
  // Suggested file name for a save dialog when the field is empty.
  defaultName?: string;
  // Extra controls shown on the same row.
  children?: ReactNode;
}

export function PathField({
  id,
  value,
  onChange,
  kind,
  browseLabel,
  disabled,
  placeholder,
  inputClassName,
  filters,
  defaultName,
  children,
}: PathFieldProps) {
  const [dialogError, setDialogError] = useState<string | null>(null);
  const [isBrowsing, setIsBrowsing] = useState<boolean>(false);
  // Read after the dialog closes, when a job may have locked the field.
  const disabledRef = useRef<boolean>(disabled);
  disabledRef.current = disabled;

  const handleBrowse = async () => {
    setDialogError(null);
    setIsBrowsing(true);
    try {
      const current = value.trim();
      const picked =
        kind === "saveFile"
          ? await save({ filters, defaultPath: current || defaultName })
          : await open({
              directory: kind === "directory",
              filters,
              defaultPath: current || undefined,
            });
      // Null means the user cancelled, so the field keeps its value.
      if (typeof picked === "string" && !disabledRef.current) {
        onChange(picked);
      }
    } catch (err) {
      setDialogError(
        formatErrorMessage(err, "Unable to open the file dialog."),
      );
    } finally {
      setIsBrowsing(false);
    }
  };

  return (
    <>
      <div className="path-field-row">
        <input
          id={id}
          type="text"
          className={`text-input mono ${inputClassName ?? ""}`}
          placeholder={placeholder}
          value={value}
          disabled={disabled}
          onChange={(e) => onChange(e.target.value)}
        />
        <button
          type="button"
          className="btn-secondary"
          aria-label={browseLabel}
          title={browseLabel}
          disabled={disabled || isBrowsing}
          onClick={() => void handleBrowse()}
        >
          Browse...
        </button>
        {children}
      </div>
      {dialogError && (
        <span className="field-error" role="alert">
          {dialogError}
        </span>
      )}
    </>
  );
}
