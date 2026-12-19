import type { Video } from "./api";

/** Use the same recommendation for automatic playback and preparation. */
export function autoplayVideo(related: Video[] | undefined, hidden: Set<string>, currentId: string) {
  return related?.find((v) => v.id !== currentId && !hidden.has(v.id) && !(v.channelId && hidden.has(v.channelId)));
}

/** One pending lookup. Queue edits replace it before it reaches the worker. */
export class NextVideoPrefetch {
  private timer?: ReturnType<typeof setTimeout>;
  private target?: string;
  private checkedEnd = false;
  private send: (id: string) => void;

  constructor(send: (id: string) => void) {
    this.send = send;
  }

  update(id?: string, nearEnd = false) {
    if (this.target === id && (!id || !nearEnd || this.checkedEnd)) return;
    clearTimeout(this.timer);
    this.target = id;
    this.checkedEnd = nearEnd;
    if (!id) return;
    // Let rapid queue changes settle. Near the end, recheck once in case
    // the first lookup failed or a long video's successor has expired.
    this.timer = setTimeout(() => this.send(id), nearEnd ? 0 : 350);
  }
}
