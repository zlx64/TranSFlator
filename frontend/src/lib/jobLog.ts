import type { JobEvent } from "./api";

/** Lines kept on screen for one job (the server keeps up to 1000). */
export const MAX_LOG_LINES = 1000;

export interface JobLogState {
  lines: string[];
  /** Number of the last line shown; later `log` events must be higher. */
  lastSeq: number;
}

export const emptyJobLog: JobLogState = { lines: [], lastSeq: 0 };

/**
 * Applies a job event to the visible log. The server sends a `history` frame
 * on every (re)connect, which replaces the log, then numbered `log` events.
 * Lines numbered at or below `lastSeq` are already shown and are skipped, so
 * reconnects never duplicate or drop lines.
 */
export function applyJobLogEvent(state: JobLogState, ev: JobEvent): JobLogState {
  if (ev.type === "history") {
    return { lines: ev.lines.slice(-MAX_LOG_LINES), lastSeq: ev.last_seq };
  }
  if (ev.type === "log") {
    const seq = ev.seq ?? 0;
    if (seq > 0 && seq <= state.lastSeq) return state;
    const lines =
      state.lines.length >= MAX_LOG_LINES
        ? [...state.lines.slice(-(MAX_LOG_LINES - 1)), ev.line]
        : [...state.lines, ev.line];
    return { lines, lastSeq: seq > 0 ? seq : state.lastSeq };
  }
  return state;
}
