import { describe, expect, test } from "bun:test";
import { ScreenHub, type ScreenFrame, type ScreenKey } from "./screen-hub";

const KEY: ScreenKey = { id: "a1", host: "findl", project: "nebula", lines: 120 };
const tick = (ms = 0) => new Promise((r) => setTimeout(r, ms));
const until = async (ok: () => boolean, ms = 1000) => {
  const end = Date.now() + ms;
  while (!ok()) { if (Date.now() > end) throw new Error("timed out"); await tick(2); }
};

/** A screen that answers each read with the next queued output, repeating the last one. */
function screen(outputs: string[]) {
  const state = { reads: 0 };
  const read = async () => { const output = outputs[Math.min(state.reads, outputs.length - 1)]!; state.reads++; return { output, host: "findl" }; };
  return { state, read };
}

const screens = (frames: ScreenFrame[]) => frames.filter((f) => f.event === "screen").map((f) => (f.data as { output: string }).output);

describe("ScreenHub", () => {
  test("two viewers of one session share one read loop and both see every new screen", async () => {
    const hub = new ScreenHub({ fastMs: 5, slowMs: 5 });
    const s = screen(["one", "two", "three"]);
    const a: ScreenFrame[] = [], b: ScreenFrame[] = [];
    const offA = hub.subscribe(KEY, s.read, (f) => a.push(f));
    const offB = hub.subscribe(KEY, s.read, (f) => b.push(f));
    await until(() => screens(a).includes("three") && screens(b).includes("three"));
    expect(hub.loops()).toBe(1);
    expect(screens(a)).toEqual(["one", "two", "three"]);
    expect(screens(b)).toEqual(["one", "two", "three"]);
    offA(); offB();
  });

  test("identical consecutive reads send one screen frame", async () => {
    const hub = new ScreenHub({ fastMs: 2, slowMs: 2 });
    const s = screen(["same"]);
    const got: ScreenFrame[] = [];
    const off = hub.subscribe(KEY, s.read, (f) => got.push(f));
    await until(() => s.state.reads >= 5);
    expect(screens(got)).toEqual(["same"]);
    off();
  });

  test("a viewer joining a warm session gets the last screen without a new read", async () => {
    const hub = new ScreenHub({ fastMs: 10_000, slowMs: 10_000 });
    const s = screen(["warm"]);
    const off = hub.subscribe(KEY, s.read, () => {});
    await until(() => s.state.reads === 1);
    const got: ScreenFrame[] = [];
    const late = hub.subscribe(KEY, s.read, (f) => got.push(f));
    expect(screens(got)).toEqual(["warm"]);
    expect(s.state.reads).toBe(1);
    off(); late();
  });

  test("poke reads at once instead of waiting for the next interval", async () => {
    const hub = new ScreenHub({ fastMs: 10_000, slowMs: 10_000 });
    const s = screen(["before", "after"]);
    const got: ScreenFrame[] = [];
    const off = hub.subscribe(KEY, s.read, (f) => got.push(f));
    await until(() => s.state.reads === 1);
    hub.poke("a1");
    await until(() => screens(got).includes("after"), 200);
    expect(screens(got)).toEqual(["before", "after"]);
    off();
  });

  test("a failed read sends an error frame and the loop keeps reading", async () => {
    const hub = new ScreenHub({ fastMs: 2, slowMs: 2 });
    let n = 0;
    const got: ScreenFrame[] = [];
    const off = hub.subscribe(KEY, async () => {
      if (n++ === 0) throw Object.assign(new Error("findl is offline"), { status: 503 });
      return { output: "back", host: "findl" };
    }, (f) => got.push(f));
    await until(() => screens(got).includes("back"));
    expect(got[0]).toMatchObject({ event: "error", data: { code: 503 } });
    off();
  });

  test("the last viewer leaving stops the loop", async () => {
    const hub = new ScreenHub({ fastMs: 2, slowMs: 2 });
    const s = screen(["x"]);
    const offA = hub.subscribe(KEY, s.read, () => {});
    const offB = hub.subscribe(KEY, s.read, () => {});
    await until(() => s.state.reads >= 2);
    offA();
    expect(hub.loops()).toBe(1);
    offB();
    expect(hub.loops()).toBe(0);
    await tick(10);
    const reads = s.state.reads;
    await tick(30);
    expect(s.state.reads).toBe(reads);
  });
});
