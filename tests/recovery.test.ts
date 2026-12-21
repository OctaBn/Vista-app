import assert from "node:assert/strict";
import test from "node:test";
import { mayRecover } from "../src/recovery.ts";

test("a video recovers each time it got further, but not twice in the same place", () => {
  assert.equal(mayRecover(null, 0, false), true);
  const last = { at: 600, time: 0 };
  assert.equal(mayRecover(last, 600, false), false);
  assert.equal(mayRecover(last, 605, false, 1e9), false);
  assert.equal(mayRecover(last, 1200, false), true);
  // After going back in the video.
  assert.equal(mayRecover(last, 60, false), true);
});

test("a livestream recovers again after a minute", () => {
  assert.equal(mayRecover({ at: 0, time: 0 }, 0, true, 30_000), false);
  assert.equal(mayRecover({ at: 0, time: 0 }, 0, true, 61_000), true);
});
