import {
  getCurrentWindow,
  ProgressBarStatus,
  UserAttentionType,
} from "@tauri-apps/api/window";

const percentByJob = new Map<string, number>();
let shown: number | null = null;

// Shows the slowest running job on the taskbar button. These are extras, so
// a platform that lacks them must not disturb the job itself.
export function reportTaskbarProgress(id: string, percent: number | null) {
  if (percent === null) {
    percentByJob.delete(id);
  } else {
    percentByJob.set(id, percent);
  }
  const next =
    percentByJob.size > 0
      ? Math.floor(Math.min(...percentByJob.values()))
      : null;
  if (next === shown) {
    return;
  }
  shown = next;
  void getCurrentWindow()
    .setProgressBar(
      next === null
        ? { status: ProgressBarStatus.None }
        : { status: ProgressBarStatus.Normal, progress: next },
    )
    .catch(() => undefined);
}

// Flashes the taskbar button when a job ends while another window is in use.
export function signalJobFinished() {
  if (document.hasFocus()) {
    return;
  }
  void getCurrentWindow()
    .requestUserAttention(UserAttentionType.Informational)
    .catch(() => undefined);
}
