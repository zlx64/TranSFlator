import { describe, expect, it } from "vitest";
import { applyJobLogEvent, emptyJobLog, MAX_LOG_LINES } from "./jobLog";

describe("applyJobLogEvent", () => {
  it("history replaces the log and later lines continue from it", () => {
    let s = applyJobLogEvent(emptyJobLog, { type: "log", line: "stale", seq: 1 });
    s = applyJobLogEvent(s, { type: "history", lines: ["a", "b"], last_seq: 2 });
    expect(s.lines).toEqual(["a", "b"]);
    s = applyJobLogEvent(s, { type: "log", line: "c", seq: 3 });
    expect(s).toEqual({ lines: ["a", "b", "c"], lastSeq: 3 });
  });

  it("drops lines already shown (reconnect overlap)", () => {
    let s = applyJobLogEvent(emptyJobLog, { type: "history", lines: ["a", "b"], last_seq: 2 });
    s = applyJobLogEvent(s, { type: "log", line: "b", seq: 2 });
    expect(s.lines).toEqual(["a", "b"]);
  });

  it("a retry clears the log with an empty history", () => {
    let s = applyJobLogEvent(emptyJobLog, { type: "history", lines: ["old"], last_seq: 5 });
    s = applyJobLogEvent(s, { type: "history", lines: [], last_seq: 5 });
    s = applyJobLogEvent(s, { type: "log", line: "new", seq: 6 });
    expect(s.lines).toEqual(["new"]);
  });

  it("keeps at most MAX_LOG_LINES", () => {
    let s = applyJobLogEvent(emptyJobLog, {
      type: "history",
      lines: Array.from({ length: MAX_LOG_LINES }, (_, i) => `l${i}`),
      last_seq: MAX_LOG_LINES,
    });
    s = applyJobLogEvent(s, { type: "log", line: "last", seq: MAX_LOG_LINES + 1 });
    expect(s.lines).toHaveLength(MAX_LOG_LINES);
    expect(s.lines[0]).toBe("l1");
    expect(s.lines.at(-1)).toBe("last");
  });

  it("ignores other events", () => {
    expect(applyJobLogEvent(emptyJobLog, { type: "progress", pct: 5 })).toBe(emptyJobLog);
  });
});
