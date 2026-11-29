// Host-label and host-selection reads send one repeated query parameter per host
// (~44 bytes each). A single GET for the whole visible set crosses the 8KB
// request-line buffer at ~180 ids and 414s, silently dropping data for the
// entire list, so ids are split into bounded batches that each stay well under
// the buffer, with only a couple of them in flight at once.
export const HOST_QUERY_BATCH_SIZE = 50;
export const HOST_QUERY_CONCURRENCY = 2;

/** Keep an open inspector on a stable query key while the rendered rows change. */
export function chunkHostIds(hostIds: string[], inspectedHostId?: string): string[][] {
  const unique = Array.from(new Set(hostIds.filter((id) => id && id !== inspectedHostId)));
  const batches: string[][] = inspectedHostId ? [[inspectedHostId]] : [];
  for (let index = 0; index < unique.length; index += HOST_QUERY_BATCH_SIZE) {
    batches.push(unique.slice(index, index + HOST_QUERY_BATCH_SIZE));
  }
  return batches;
}

export type HostBatchRequest<T> = (batch: string[], signal: AbortSignal) => Promise<T>;

/**
 * Bound how many batch requests run at once. Batches waiting for a slot are
 * removed from the queue as soon as their signal aborts, so a scrolled-away
 * window never occupies a request slot for data nobody renders.
 */
export function createHostBatchQueue<T>(request: HostBatchRequest<T>): HostBatchRequest<T> {
  let active = 0;
  const waiting: (() => void)[] = [];
  return (batch, signal) => new Promise<T>((resolve, reject) => {
    const cancel = () => {
      const index = waiting.indexOf(start);
      if (index !== -1) waiting.splice(index, 1);
      reject(new DOMException("Cancelled", "AbortError"));
    };
    const start = () => {
      signal.removeEventListener("abort", cancel);
      active += 1;
      void Promise.resolve()
        .then(() => {
          signal.throwIfAborted();
          return request(batch, signal);
        })
        .then(resolve, reject)
        .finally(() => {
          active -= 1;
          waiting.shift()?.();
        });
    };
    if (signal.aborted) {
      cancel();
    } else if (active < HOST_QUERY_CONCURRENCY) {
      start();
    } else {
      waiting.push(start);
      signal.addEventListener("abort", cancel, { once: true });
    }
  });
}
