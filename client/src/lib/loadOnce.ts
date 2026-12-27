/**
 * Load something lazily, once. Callbacks attached to the returned promise run
 * in the order of the calls; two separate `import()` calls of one module do
 * not promise that, the later one can resolve first. A failed load is
 * forgotten, so the next call tries again.
 */
export function loadOnce<T>(load: () => Promise<T>): () => Promise<T> {
  let loaded: Promise<T> | null = null;
  return () => {
    loaded ??= load().catch((err: unknown) => {
      loaded = null;
      throw err;
    });
    return loaded;
  };
}
