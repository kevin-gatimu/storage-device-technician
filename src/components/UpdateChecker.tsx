import { useEffect, useState } from "react";
import { getVersion } from "@tauri-apps/api/app";
import { check, type Update } from "@tauri-apps/plugin-updater";
import { relaunch } from "@tauri-apps/plugin-process";
import { formatErrorMessage } from "../utils/format";

type UpdateStatus =
  | "idle"
  | "checking"
  | "upToDate"
  | "available"
  | "downloading"
  | "installing"
  | "error";

export function UpdateChecker({ disabled }: { disabled: boolean }) {
  const [appVersion, setAppVersion] = useState<string>("0.1.0");
  const [status, setStatus] = useState<UpdateStatus>("idle");
  const [availableUpdate, setAvailableUpdate] = useState<Update | null>(null);
  const [progressPercent, setProgressPercent] = useState<number>(0);
  const [message, setMessage] = useState<string | null>(null);

  useEffect(() => {
    void getVersion()
      .then(setAppVersion)
      .catch(() => setAppVersion("dev"));
  }, []);

  const handleCheck = async () => {
    setStatus("checking");
    setMessage(null);
    setAvailableUpdate(null);
    try {
      const update = await check();
      if (update) {
        setAvailableUpdate(update);
        setStatus("available");
        setMessage(`v${update.version} is available`);
      } else {
        setStatus("upToDate");
        setMessage("You're on the latest version.");
      }
    } catch (err) {
      setStatus("error");
      setMessage(
        formatErrorMessage(err, "Update check unavailable in dev/offline mode."),
      );
    }
  };

  const handleInstall = async () => {
    if (!availableUpdate) {
      return;
    }
    setStatus("downloading");
    setProgressPercent(0);
    let downloaded = 0;
    let contentLength = 0;
    try {
      await availableUpdate.downloadAndInstall((event) => {
        if (event.event === "Started") {
          contentLength = event.data.contentLength ?? 0;
        } else if (event.event === "Progress") {
          downloaded += event.data.chunkLength;
          if (contentLength > 0) {
            setProgressPercent(
              Math.min(100, Math.round((downloaded / contentLength) * 100)),
            );
          }
        } else if (event.event === "Finished") {
          setStatus("installing");
          setProgressPercent(100);
        }
      });
      await relaunch();
    } catch (err) {
      setStatus("error");
      setMessage(formatErrorMessage(err, "Failed to download/install update."));
    }
  };

  return (
    <div className="updater-box" aria-label="App updates">
      <div className="updater-row">
        <span className="muted mono">v{appVersion}</span>
        {status === "available" ? (
          <button
            type="button"
            className="btn-primary updater-btn"
            disabled={disabled}
            onClick={() => void handleInstall()}
          >
            Install v{availableUpdate?.version}
          </button>
        ) : (
          <button
            type="button"
            className="btn-secondary updater-btn"
            disabled={
              disabled ||
              status === "checking" ||
              status === "downloading" ||
              status === "installing"
            }
            onClick={() => void handleCheck()}
          >
            {status === "checking"
              ? "Checking..."
              : status === "downloading"
                ? `Downloading ${progressPercent}%`
                : status === "installing"
                  ? "Restarting..."
                  : "Check Updates"}
          </button>
        )}
      </div>
      {message && (
        <p
          className={
            status === "error"
              ? "updater-msg updater-msg-error"
              : "updater-msg muted"
          }
          title={message}
        >
          {message}
        </p>
      )}
    </div>
  );
}
