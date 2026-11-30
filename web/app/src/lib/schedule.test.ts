import test from "node:test";
import assert from "node:assert/strict";
import { SCHEDULE_PRESETS, presetOf, scheduleLabel, validCron } from "./schedule.ts";

test("a saved cron reopens on its preset, a custom one stays raw", () => {
  assert.equal(presetOf("0  9 * *   1-5"), "Zile lucrătoare 09:00", "extra spaces still match the weekdays preset");
  assert.equal(presetOf("*/15 * * * *"), null);
  assert.equal(scheduleLabel("*/15 * * * *"), "*/15 * * * *");
  for (const p of SCHEDULE_PRESETS) assert.equal(scheduleLabel(p.cron), p.label);
});

test("only five-field expressions are accepted", () => {
  assert.equal(validCron("0 9 * * 1"), true);
  assert.equal(validCron("0 9 * *"), false);
  assert.equal(validCron("0 0 9 * * 1"), false);
});
