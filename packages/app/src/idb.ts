// The base cache (confirmed rows at a seq, per space) in IndexedDB: localStorage holds about 5 MB per origin for
// everything, which a heavy user's base alone could fill, and writing it there meant a synchronous JSON string of every
// row. One record per space key, written whole but only when its seq changes (store.ts `saveNow`).
//
// The base is a cache: a write that never lands (the page closed first: IndexedDB writes are asynchronous) only
// means a longer replay next time, since the outbox of unsent ops stays in localStorage, written synchronously.
// Any tab may write; a record never goes to a lower seq unless its space went back (`force`), decided inside the
// write's transaction, so two tabs can't interleave a check and a write.

const DB_NAME = "bible-tags";
const STORE = "base";

/** What a base record holds (`Snapshot` without the per-tab parts). */
export type BaseRecord = {
  owner: string;
  seq: number;
  lastOp?: string | null;
  rows: unknown[];
  changes: unknown[];
  confirmed?: string[];
  dead?: [string, number][];
};

let db: Promise<IDBDatabase | null> | undefined;

/** The database, or null where IndexedDB is unavailable or blocked (then nothing is cached: each start replays). */
function open(): Promise<IDBDatabase | null> {
  db ??= new Promise((resolve) => {
    try {
      const req = indexedDB.open(DB_NAME, 1);
      req.onupgradeneeded = () => req.result.createObjectStore(STORE);
      req.onsuccess = () => resolve(req.result);
      req.onerror = () => resolve(null);
      req.onblocked = () => resolve(null);
    } catch {
      resolve(null);
    }
  });
  return db;
}

function done<T>(req: IDBRequest<T>): Promise<T> {
  return new Promise((resolve, reject) => {
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error);
  });
}

/** The base cached under `key`, if any. */
export async function getBase(key: string): Promise<BaseRecord | undefined> {
  const d = await open();
  if (!d) return undefined;
  try {
    return (await done(d.transaction(STORE).objectStore(STORE).get(key))) as BaseRecord | undefined;
  } catch {
    return undefined;
  }
}

/** Write `base` under `key` unless the cached one is of the same owner and further along (or at the same change).
 *  `force`: write anyway (the space went back: an older backup). Resolves to whether it was written. */
export async function putBase(key: string, base: BaseRecord, force: boolean): Promise<boolean> {
  const d = await open();
  if (!d) return false;
  return new Promise<boolean>((resolve, reject) => {
    const tx = d.transaction(STORE, "readwrite");
    const store = tx.objectStore(STORE);
    let wrote = false;
    tx.oncomplete = () => resolve(wrote);
    tx.onerror = tx.onabort = () => reject(tx.error);
    // Keep the get -> put inside `onsuccess` rather than across an `await` so the transaction can't auto-commit
    // between them in any browser.
    const get = store.get(key);
    get.onsuccess = () => {
      const old = get.result as BaseRecord | undefined;
      const behind =
        !old ||
        old.owner !== base.owner ||
        old.seq < base.seq ||
        (old.seq === base.seq && (old.lastOp ?? null) !== (base.lastOp ?? null));
      if (!force && !behind) return;
      wrote = true;
      store.put(base, key);
    };
  });
}

/** Forget every cached base (signing out). */
export async function clearBases(): Promise<void> {
  const d = await open();
  if (!d) return;
  const tx = d.transaction(STORE, "readwrite");
  tx.objectStore(STORE).clear();
  await new Promise<void>((resolve) => {
    tx.oncomplete = tx.onerror = tx.onabort = () => resolve();
  });
}
