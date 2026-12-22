import { useEffect, useId, useRef } from "react";
import { formatTimeLeft } from "../utils/format";
import { reportTaskbarProgress } from "../utils/window";

// Early progress says little about the rest, so wait before estimating.
const MIN_ELAPSED_MS = 5000;
const MIN_PERCENT = 1;

interface ProgressPercentProps {
  value: number;
  running: boolean;
}

// Percentage with an estimate of the time left. It also drives the taskbar button.
export function ProgressPercent({ value, running }: ProgressPercentProps) {
  const id = useId();
  const startRef = useRef<{ at: number; value: number } | null>(null);
  const now = Date.now();

  if (!running) {
    startRef.current = null;
  } else if (startRef.current === null || value < startRef.current.value) {
    startRef.current = { at: now, value };
  }

  useEffect(() => {
    reportTaskbarProgress(id, running ? value : null);
  }, [id, running, value]);
  useEffect(() => () => reportTaskbarProgress(id, null), [id]);

  const start = startRef.current;
  const gained = start ? value - start.value : 0;
  const elapsed = start ? now - start.at : 0;
  const timeLeft =
    gained >= MIN_PERCENT && elapsed >= MIN_ELAPSED_MS && value < 100
      ? formatTimeLeft((elapsed * (100 - value)) / gained)
      : null;

  return (
    <span className="progress-percent">
      {value.toFixed(1)}%
      {timeLeft && <span className="progress-time-left">{timeLeft}</span>}
    </span>
  );
}
