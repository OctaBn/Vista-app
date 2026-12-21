/** Where a video was, and when, the last time it got fresh streams after an error. */
export interface Recovery {
  at: number;
  time: number;
}

/** Whether a video that stopped with an error `at` seconds in should get fresh
 *  streams and carry on. Not when it just did and got no further: something
 *  else is wrong then. A livestream has no fixed position, so it goes by time. */
export function mayRecover(last: Recovery | null, at: number, live: boolean, now = Date.now()): boolean {
  if (!last) return true;
  return live ? now - last.time > 60_000 : Math.abs(at - last.at) > 10;
}
