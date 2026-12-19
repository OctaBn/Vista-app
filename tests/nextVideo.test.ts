import assert from "node:assert/strict";
import test from "node:test";
import { autoplayVideo, NextVideoPrefetch } from "../src/nextVideo.ts";

test("autoplay skips the current video, hidden channels and hidden videos", () => {
  const related = ["current", "hidden", "blocked", "next"].map((id) => ({
    id, channelId: id + "-channel", title: id, channel: "", thumbnail: "",
  }));
  const hidden = new Set(["hidden", "blocked-channel"]);
  assert.equal(autoplayVideo(undefined, hidden, "current"), undefined);
  assert.equal(autoplayVideo(related, hidden, "current")?.id, "next");
  hidden.add("next");
  assert.equal(autoplayVideo(related, hidden, "current"), undefined);
});

test("rapid edits prepare only the final queue head and clearing cancels pending work", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const sent: string[] = [];
  const next = new NextVideoPrefetch((id) => sent.push(id));
  next.update("related");
  t.mock.timers.tick(100);
  next.update("queued");
  t.mock.timers.tick(500);
  next.update("queued");
  t.mock.timers.tick(500);
  next.update("canceled");
  next.update();
  t.mock.timers.tick(500);
  assert.deepEqual(sent, ["queued"]);
});

test("recheck a long video's successor just once near the end", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const sent: string[] = [];
  const next = new NextVideoPrefetch((id) => sent.push(id));
  next.update("queued");
  t.mock.timers.tick(500);
  for (let i = 0; i < 10; i++) {
    next.update("queued", true);
    t.mock.timers.tick(1000);
  }
  assert.deepEqual(sent, ["queued", "queued"]);
});
