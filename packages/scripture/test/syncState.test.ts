import { test } from "node:test";
import assert from "node:assert/strict";
import { effect, MemRows, OpError, type Change, type OpIntent, type Row } from "../src/ops.ts";
import { collect, PROTOCOL, SyncState, type ClientMsg, type ServerMsg } from "../src/syncState.ts";

const K = "kjv-1769-v1";

/** Authoritative rows + per-connection queues; mirrors crates/server/src/sync.rs semantics. */
class FakeServer {
  rows = new MemRows();
  log: Change[] = [];
  conns = new Set<Conn>();
  /** Changes up to this seq can't be replayed (retention). */
  prunedThrough = 0;

  connect(client: SyncState): Conn {
    const conn = new Conn(this, client);
    this.conns.add(conn);
    client.connected((m) => conn.up.push(m));
    return conn;
  }

  handle(conn: Conn, m: ClientMsg) {
    if (m.type === "hello") {
      const at = m.after > 0 ? this.log[m.after - 1] : undefined;
      const gone = m.after > 0 && (!at || (m.last_op != null && at.op_id !== m.last_op)); // space::needs_reset
      if (gone || m.after < this.prunedThrough) {
        // Can't replay: the whole state, and which of the client's pending ops are already in it.
        const applied = (m.pending ?? []).filter((id) => this.log.some((c) => c.op_id === id));
        const last_op = this.log.at(-1)?.op_id ?? null;
        conn.down.push({ type: "reset", seq: this.log.length, last_op, rows: this.rows.allRows(), changes: [], applied });
      } else for (const c of this.log) if (c.seq > m.after) conn.down.push({ type: "change", change: c });
      conn.down.push({ type: "ready", seq: this.log.length, pruned_through: this.prunedThrough });
      conn.live = true;
      return;
    }
    const op = m.op;
    const dup = this.log.find((c) => c.op_id === op.op_id);
    if (dup) {
      conn.down.push({ type: "ack", op_id: op.op_id, seq: dup.seq });
      return;
    }
    let change: Change;
    try {
      change = { ...effect(this.rows, op), seq: this.log.length + 1 };
    } catch (e) {
      if (!(e instanceof OpError)) throw e;
      conn.down.push({ type: "reject", op_id: op.op_id, code: e.code, message: e.code });
      return;
    }
    this.rows.applyChange(change);
    this.log.push(change);
    conn.down.push({ type: "ack", op_id: op.op_id, seq: change.seq });
    for (const c of this.conns) if (c.live) c.down.push({ type: "change", change });
  }
}

class Conn {
  up: ClientMsg[] = [];
  down: ServerMsg[] = [];
  live = false;
  readonly server: FakeServer;
  readonly client: SyncState;
  constructor(server: FakeServer, client: SyncState) {
    this.server = server;
    this.client = client;
  }
  /** Deliver one queued message in each direction (if any). Returns false once closed. */
  stepUp() {
    const m = this.up.shift();
    if (m) this.server.handle(this, m);
  }
  stepDown(): boolean {
    const m = this.down.shift();
    if (m && !this.client.receive(m)) {
      this.close();
      return false;
    }
    return true;
  }
  close() {
    this.server.conns.delete(this);
    this.client.disconnected();
    this.up = [];
    this.down = [];
  }
  flush() {
    while (this.up.length || this.down.length) {
      this.stepUp();
      if (!this.stepDown()) return;
    }
  }
}

let idn = 0;
const newId = () => `id${++idn}`;
const now = () => 1000;
const client = () => new SyncState("owner", newId, now);

/** All rows, sorted, for comparing a client's view with the server. */
const dump = (m: MemRows): Row[] =>
  m.allRows().sort((a, b) => {
    const ka = a.table + (a.table === "palette" ? "" : a.id);
    const kb = b.table + (b.table === "palette" ? "" : b.id);
    return ka < kb ? -1 : ka > kb ? 1 : 0;
  });

const createTag = (id: string, name: string): OpIntent => ({ kind: "tag_create", id, name, color: "#336699", now: 1 });
const paint = (tag: string, start: number, end: number, id: string): OpIntent => ({ kind: "paint", tag, text_id: K, start, end, new_id: id, now: 2 });

function converged(server: FakeServer, ...clients: SyncState[]) {
  for (const c of clients) {
    assert.deepEqual(dump(c.view), dump(server.rows));
    assert.deepEqual(c.pending, []);
    assert.equal(c.seq, server.log.length);
  }
}

test("sync: online edits are confirmed and match the server", () => {
  const server = new FakeServer();
  const a = client();
  const conn = server.connect(a);
  conn.flush();
  assert.equal(a.status, "synced");
  assert.equal(a.submit([createTag("T", "Grace")]), null);
  assert.equal(a.submit([paint("T", 10, 20, "g1")]), null);
  assert.equal(a.pending.length, 2, "optimistic until confirmed");
  assert.ok(a.view.taggings.get("g1"), "visible immediately");
  conn.flush();
  converged(server, a);
});

test("sync: offline edits queue and are sent after reconnecting", () => {
  const server = new FakeServer();
  const a = client();
  assert.equal(a.submit([createTag("T", "Grace"), paint("T", 1, 5, "g1")]), null);
  assert.equal(a.status, "offline");
  server.connect(a).flush();
  converged(server, a);
  assert.deepEqual(server.log.map((c) => c.kind), ["tag_create", "paint"]);
});

test("sync: concurrent edits from two devices rebase and converge", () => {
  const server = new FakeServer();
  const [a, b] = [client(), client()];
  const [ca, cb] = [server.connect(a), server.connect(b)];
  ca.flush();
  cb.flush();
  a.submit([createTag("T", "Grace")]);
  ca.flush();
  cb.flush();
  // Both paint overlapping ranges before seeing each other's edit.
  a.submit([paint("T", 10, 20, "ga")]);
  b.submit([paint("T", 15, 30, "gb")]);
  ca.stepUp(); // server applies a's paint first
  cb.flush(); // b receives a's change (rebasing its pending paint), then its own op is merged on the server
  ca.flush();
  converged(server, a, b);
  const live = [...a.view.taggings.values()].filter((t) => t.deleted_at === null);
  assert.deepEqual(live.map((t) => [t.start, t.end]), [[10, 30]], "merged into one tagging");
});

test("sync: an edit invalidated by another device is dropped with a notice", () => {
  const server = new FakeServer();
  const [a, b] = [client(), client()];
  const [ca, cb] = [server.connect(a), server.connect(b)];
  ca.flush();
  cb.flush();
  a.submit([createTag("T", "Grace")]);
  ca.flush();
  cb.flush();
  const notices: string[] = [];
  b.onNotice((m) => notices.push(m));
  b.submit([paint("T", 1, 2, "gb")]); // queued...
  a.submit([{ kind: "tag_delete", id: "T", now: 5 }]); // ...while a deletes the tag
  ca.flush();
  cb.flush();
  ca.flush();
  converged(server, a, b);
  assert.equal(notices.length, 1);
  assert.equal(b.canUndo(), false, "the dropped op left the undo stack");
});

test("sync: undo and redo go through the server; a conflicting undo is refused", () => {
  const server = new FakeServer();
  const [a, b] = [client(), client()];
  const [ca, cb] = [server.connect(a), server.connect(b)];
  ca.flush();
  cb.flush();
  a.submit([createTag("T", "Grace")]);
  a.submit([paint("T", 10, 20, "g1")]);
  ca.flush();
  assert.equal(a.undoStep(), null);
  ca.flush();
  assert.equal(a.view.taggings.get("g1")?.deleted_at, 1000, "undo tombstoned the tagging");
  assert.equal(a.redoStep(), null);
  ca.flush();
  assert.equal(a.view.taggings.get("g1")?.deleted_at, null, "redo restored it");
  cb.flush();
  // b extends the tagging; a's undo of its paint would clobber that, so it is refused and kept.
  b.submit([paint("T", 20, 25, "g2")]);
  cb.flush();
  ca.flush();
  const notices: string[] = [];
  a.onNotice((m) => notices.push(m));
  assert.equal(a.undoStep()?.code, "conflict");
  assert.equal(notices.length, 1);
  assert.equal(a.canUndo(), true);
  converged(server, a, b);
});

test("sync: a snapshot restores state, pending ops and undo across a reload", () => {
  const server = new FakeServer();
  const a = client();
  server.connect(a).flush();
  a.submit([createTag("T", "Grace")]);
  a.disconnected();
  a.submit([paint("T", 3, 9, "g1")]); // offline
  const snap = JSON.parse(JSON.stringify(a.snapshot()));
  const reloaded = new SyncState("owner", newId, now, snap);
  assert.deepEqual(dump(reloaded.view), dump(a.view));
  server.connect(reloaded).flush();
  converged(server, reloaded);
  assert.equal(reloaded.undoStep(), null, "undo history survived the reload");
  assert.ok(new SyncState("someone-else", newId, now, snap).view.tags.size === 0, "another owner starts empty");
});

test("sync: a gap in seq makes the client reconnect", () => {
  const a = client();
  a.connected(() => {});
  const change: Change = { seq: 5, op_id: "x", kind: "tag_create", rows: [] };
  assert.equal(a.receive({ type: "change", change }), false);
});

test("sync: a message type it doesn't know is ignored, not a reason to reconnect", () => {
  // A client that dropped the socket on `history` (from before reading history) reconnected into it forever.
  const a = client();
  let hello: ClientMsg | undefined;
  a.connected((m) => (hello ??= m));
  assert.deepEqual(hello && "history" in hello && hello.history, true, "this client asks for history");
  assert.equal(a.receive({ type: "something_newer" } as unknown as ServerMsg), true);
});

function rng(seed: number) {
  let s = seed >>> 0;
  return () => {
    s = (s + 0x6d2b79f5) >>> 0;
    let t = s;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

test("sync: random multi-device interleavings always converge", () => {
  for (let seed = 1; seed <= 120; seed++) {
    const r = rng(seed);
    const int = (n: number) => Math.floor(r() * n);
    const server = new FakeServer();
    const clients = [client(), client(), client()];
    const conns: (Conn | null)[] = clients.map(() => null);
    for (let step = 0; step < 300; step++) {
      const i = int(clients.length);
      const c = clients[i]!;
      const conn = conns[i];
      const roll = int(10);
      if (roll < 3) {
        const tags = [...c.view.tags.values()].filter((t) => t.deleted_at === null).map((t) => t.id);
        const tag = tags[int(tags.length)];
        const s = int(50);
        // Comments: on a tagging this client sees (another client may have merged or erased it meanwhile).
        const taggings = [...c.view.taggings.values()].filter((t) => t.deleted_at === null).map((t) => t.id);
        const comments = [...c.view.comments.values()].filter((x) => x.deleted_at === null).map((x) => x.id);
        const commentOp = (): OpIntent | null => {
          if (comments.length && int(2)) {
            const id = comments[int(comments.length)]!;
            return int(2) ? { kind: "comment_update", id, body: `edit ${step}`, now: step } : { kind: "comment_delete", id, now: step };
          }
          if (!taggings.length) return null;
          return { kind: "comment_create", id: `c${seed}_${step}`, tagging: taggings[int(taggings.length)]!, body: `note ${step}`, now: step };
        };
        const comment = int(4) === 0 ? commentOp() : null;
        const intent: OpIntent = comment ??
          (!tag || int(8) === 0
            ? createTag(`t${seed}_${step}`, `n${int(4)}`)
            : int(10) === 0
              ? { kind: "tag_delete", id: tag, now: step }
              : int(3) === 0
                ? { kind: "erase", tag, text_id: K, start: s, end: s + 1 + int(8), split_id: `s${seed}_${step}`, now: step }
                : paint(tag, s, s + 1 + int(8), `p${seed}_${step}`));
        c.submit([intent]);
      } else if (roll < 4) {
        if (int(2)) c.undoStep();
        else c.redoStep();
      } else if (roll < 5) {
        if (conn) conn.close();
        conns[i] = conn ? null : server.connect(c);
      } else if (conn) {
        if (int(2)) conn.stepUp();
        else if (!conn.stepDown()) conns[i] = null;
      }
    }
    // Everyone comes online and drains.
    for (let round = 0; round < 3; round++) {
      clients.forEach((c, i) => {
        conns[i] ??= server.connect(c);
        conns[i]!.flush();
        if (!server.conns.has(conns[i]!)) conns[i] = null;
      });
    }
    clients.forEach((c, i) => {
      conns[i] ??= server.connect(c);
      conns[i]!.flush();
    });
    for (const c of clients) {
      assert.deepEqual(dump(c.view), dump(server.rows), `seed ${seed}: views converge on the server state`);
      assert.deepEqual(c.pending, [], `seed ${seed}: nothing left pending`);
    }
  }
});

test("sync: a multi-op step undoes in reverse order (palette before the tag it references)", () => {
  const server = new FakeServer();
  const a = client();
  const conn = server.connect(a);
  conn.flush();
  assert.equal(a.submit([createTag("T", "Grace"), { kind: "palette_set", tags: ["T"], now: 3 }]), null);
  conn.flush();
  assert.equal(a.undoStep(), null, "reverting the palette first, then the tag, is valid");
  conn.flush();
  assert.equal(a.view.tags.get("T")?.deleted_at, 1000);
  assert.deepEqual(a.view.pal?.tags, []);
  assert.equal(a.redoStep(), null);
  conn.flush();
  assert.deepEqual(a.view.pal?.tags, ["T"]);
  converged(server, a);
});

test("sync: two tabs sharing an outbox never lose or double-apply ops", () => {
  const server = new FakeServer();
  const a = client();
  server.connect(a).flush();
  a.submit([createTag("T", "Grace")]);
  a.disconnected();
  a.submit([paint("T", 1, 4, "g1")]); // offline in tab A
  // Tab B starts from the shared snapshot and adopts A's outbox (A may close before it reconnects).
  const snap = JSON.parse(JSON.stringify(a.snapshot()));
  const b = new SyncState("owner", newId, now, { ...snap, pending: [], undo: [], redo: [] });
  b.adopt(snap.pending);
  assert.ok(b.view.taggings.get("g1"), "B shows A's queued edit");
  assert.equal(b.canUndo(), false, "undo history is per tab");
  const cb = server.connect(b);
  cb.flush();
  converged(server, b);
  // A comes back later and re-sends the same ops: acked as duplicates, applied once, no spurious notices.
  const notices: string[] = [];
  a.onNotice((m) => notices.push(m));
  server.connect(a).flush();
  converged(server, a, b);
  assert.equal(server.log.filter((c) => c.op_id === snap.pending[snap.pending.length - 1].op_id).length, 1);
  assert.deepEqual(notices, []);
  // Adopting an op that is already confirmed is a no-op.
  b.adopt(snap.pending);
  assert.deepEqual(b.pending, []);
});

test("sync: reset replaces the confirmed state and rebases pending ops onto it", () => {
  const a = client();
  a.connected(() => {});
  a.receive({ type: "ready", seq: 0 });
  a.submit([createTag("T", "Grace")]); // pending, never confirmed by this "server"
  const other: Row[] = [{ table: "tag", id: "U", name: "Hope", color: "#123456", created_at: 1, updated_at: 1, deleted_at: null }];
  const ch: Change = { seq: 7, op_id: "elsewhere", kind: "tag_create", rows: [{ before: null, after: other[0]! }] };
  assert.equal(a.receive({ type: "reset", seq: 7, rows: other, changes: [ch] }), true);
  assert.equal(a.seq, 7);
  assert.ok(a.view.tags.get("U"), "the reset state is shown");
  assert.ok(a.view.tags.get("T"), "the pending op is replayed on top");
  assert.equal(a.pending.length, 1);
  a.adopt([{ op_id: "elsewhere", kind: "tag_create", id: "U", name: "Hope", color: "#123456", now: 1 }]);
  assert.equal(a.pending.length, 1, "ops in the reset's changes count as confirmed");
});

test("sync: confirmed comments survive a snapshot (the persisted base includes every table)", () => {
  const server = new FakeServer();
  const a = client();
  server.connect(a).flush();
  a.submit([createTag("T", "Grace")]);
  a.submit([paint("T", 3, 9, "g1")]);
  a.submit([{ kind: "comment_create", id: "c1", tagging: "g1", body: "Note", now: 1 }]);
  server.connect(a).flush();
  assert.equal(a.pending.length, 0, "all confirmed");
  const snap = JSON.parse(JSON.stringify(a.snapshot()));
  const reloaded = new SyncState("owner", newId, now, snap);
  assert.equal(reloaded.view.comments.get("c1")?.body, "Note");
});

test("sync: a client behind the retention window gets a reset; its already-applied ops drop silently", () => {
  const server = new FakeServer();
  const [a, b] = [client(), client()];
  const notices: string[] = [];
  a.onNotice((m) => notices.push(m));
  const [ca, cb] = [server.connect(a), server.connect(b)];
  ca.flush();
  cb.flush();
  a.submit([createTag("T", "Grace")]);
  ca.flush();
  a.submit([createTag("U", "Hope")]); // reaches the server, but `a` goes away before hearing back
  ca.stepUp();
  ca.close();
  cb.flush();
  b.submit([paint("T", 20, 30, "g2")]);
  cb.flush();
  server.prunedThrough = server.log.length; // a month passes
  assert.equal(a.pending.length, 1);
  assert.equal(a.undo.length, 2);
  const again = server.connect(a);
  assert.deepEqual(again.up[0], { type: "hello", after: 1, last_op: a.lastOp, pending: [a.pending[0]!.op_id], history: true, protocol: PROTOCOL });
  again.flush();
  converged(server, a);
  assert.deepEqual(notices, [], "the tag already exists because the op was applied, not because of a conflict");
  assert.equal(a.undo.length, 0, "undo can't reach pruned changes");
});

test("sync: an ack at or below our seq confirms a pending op (applied long ago; its change was pruned)", () => {
  const server = new FakeServer();
  const a = client();
  server.connect(a).flush();
  a.submit([createTag("T", "Grace")]);
  const op = a.pending[0]!;
  server.connect(a).flush(); // applied at seq 1
  server.prunedThrough = 1;
  const b = client();
  const notices: string[] = [];
  b.onNotice((m) => notices.push(m));
  const conn = server.connect(b);
  conn.flush(); // a reset to seq 1
  b.pending.push(op); // an op b held but didn't list in its hello (say, adopted from another tab since)
  conn.up.push({ type: "op", op });
  conn.flush(); // the server sees a duplicate and acks it with its old seq
  assert.deepEqual(b.pending, [], "confirmed by the old ack");
  assert.ok(b.isConfirmed(op.op_id));
  assert.deepEqual(notices, []);
  converged(server, b);
});

test("sync: after a reset, an op missing from the hello isn't dropped; the server says whether it was applied", () => {
  const server = new FakeServer();
  const a = client();
  server.connect(a).flush();
  a.submit([createTag("T", "Grace")]);
  a.submit([paint("T", 10, 20, "g1")]);
  const [tagOp, paintOp] = a.pending;
  server.connect(a).flush(); // both applied
  server.prunedThrough = server.log.length;
  const b = client();
  const notices: string[] = [];
  b.onNotice((m) => notices.push(m));
  const conn = server.connect(b);
  conn.stepUp(); // hello lists nothing
  b.adopt([tagOp!, paintOp!]); // say, from another tab's outbox
  conn.flush(); // reset (applied: []): neither applies to it (id_exists); after ready both are sent and acked
  assert.deepEqual(notices, [], "they were applied, not refused");
  assert.ok(b.isConfirmed(tagOp!.op_id) && b.isConfirmed(paintOp!.op_id));
  converged(server, b);
});

test("sync: a client ahead of a space restored from an older backup is reset to it, keeping its unsent edits", () => {
  const server = new FakeServer();
  const a = client();
  const conn = server.connect(a);
  conn.flush();
  a.submit([createTag("T", "Grace")]);
  conn.flush();
  const backup = { rows: server.rows.clone(), log: [...server.log] }; // seq 1
  a.submit([createTag("U", "Hope")]);
  a.submit([paint("T", 10, 20, "g1")]);
  conn.flush(); // a has seen seq 3
  assert.equal(a.seq, 3);
  assert.equal(a.lastOp, server.log[2]!.op_id, "the op of the change at its seq");
  conn.close();
  // The space is restored to seq 1, then someone else's edit takes seq 2 (a's seq 2 was "U").
  server.rows = backup.rows;
  server.log = backup.log;
  const b = client();
  const cb = server.connect(b);
  cb.flush();
  b.submit([createTag("V", "Peace")]);
  cb.flush();
  a.submit([createTag("W", "Joy")]); // offline meanwhile
  const again = server.connect(a);
  assert.deepEqual(again.up[0], { type: "hello", after: 3, last_op: a.lastOp, pending: [a.pending[0]!.op_id], history: true, protocol: PROTOCOL });
  again.flush();
  cb.flush();
  converged(server, a, b);
  assert.ok(a.view.tag("V") && a.view.tag("W") && !a.view.tag("U"), "the server's state plus the unsent edit");
  assert.ok(a.wentBack);
  // Once the space passes a's old seq, a stale client is still caught by the op at its seq.
  const c = new SyncState("owner", newId, now, { owner: "owner", seq: 2, lastOp: "lost", rows: [], changes: [], pending: [], undo: [], redo: [] });
  server.connect(c).flush();
  converged(server, c);
});

test("sync: a replay is applied in one go at ready (no rebuild or notice per change), and reads stay current", () => {
  const server = new FakeServer();
  const writer = client();
  const w = server.connect(writer);
  w.flush();
  writer.submit([createTag("T", "Grace")]);
  for (let i = 0; i < 300; i++) writer.submit([paint("T", 1000 + i * 10, 1001 + i * 10, `g${i}`)]);
  w.flush();

  const reader = client();
  reader.submit([createTag("R", "Mine")]); // a pending op of its own, so each change would mean a rebuild
  let notified = 0;
  reader.onChange(() => notified++);
  const r = server.connect(reader);
  r.stepUp(); // hello
  notified = 0;
  while (r.down.length > 1) r.stepDown(); // every change, not yet `ready`
  assert.equal(notified, 0, "nobody is told of each replayed change");
  assert.equal(reader.view.taggings.size, 300, "but reading the view mid-replay sees them");
  r.flush(); // ready; its own op goes up and comes back
  assert.ok(notified <= 3, `${notified} notices`);
  assert.deepEqual(dump(reader.view), dump(server.rows));
  assert.equal(reader.pending.length, 0);
});

test("collect: drops deleted rows whose change is pruned and that nothing refers to", () => {
  const tagging = (id: string, over: Partial<Row> = {}) =>
    ({ table: "tagging", id, tag: "T", text_id: K, start: 1, end: 2, created_at: 0, deleted_at: 5, merged_into: null, ...over }) as Row;
  const rows = new MemRows([
    { table: "tag", id: "T", name: "T", color: "#000", created_at: 0, updated_at: 0, deleted_at: null },
    { table: "tag", id: "D", name: "D", color: "#000", created_at: 0, updated_at: 0, deleted_at: 5 },
    tagging("live", { deleted_at: null }),
    tagging("erased"),
    tagging("recent"), // its last change isn't pruned yet
    tagging("hasComment", { tag: "D" }), // keeps the deleted tag D too
    tagging("leaf", { merged_into: "mid" }),
    tagging("mid", { merged_into: "live" }), // freed once `leaf` goes
    tagging("dOld", { tag: "D" }),
    { table: "comment", id: "c1", tagging: "hasComment", body: "x", created_at: 0, edited_at: null, deleted_at: null },
    { table: "comment", id: "c2", tagging: "erased", body: "x", created_at: 0, edited_at: null, deleted_at: 5 },
  ] as Row[]);
  const dead = new Map<string, number>([
    ["tag:D", 3], ["tagging:erased", 2], ["tagging:recent", 9], ["tagging:hasComment", 2], ["tagging:leaf", 2],
    ["tagging:mid", 2], ["tagging:dOld", 3], ["comment:c2", 2],
  ]);
  assert.equal(collect(rows, dead, 4), 5);
  assert.deepEqual([...rows.taggings.keys()].sort(), ["hasComment", "live", "recent"]);
  assert.deepEqual([...rows.comments.keys()], ["c1"]);
  assert.deepEqual([...rows.tags.keys()].sort(), ["D", "T"]);
  assert.deepEqual([...dead.keys()].sort(), ["tag:D", "tagging:hasComment", "tagging:recent"]);
});

test("sync: at ready the client drops what the server collected; a snapshot keeps each tombstone's seq", () => {
  const server = new FakeServer();
  const a = client();
  const conn = server.connect(a);
  conn.flush();
  a.submit([createTag("T", "Grace")]);
  a.submit([paint("T", 10, 20, "g1")]);
  a.submit([{ kind: "erase", tag: "T", text_id: K, start: 10, end: 20, split_id: null, now: 3 }]);
  conn.flush();
  assert.equal(a.base.taggings.get("g1")?.deleted_at, 3);
  const snap = a.snapshot();
  assert.deepEqual(snap.dead, [["tagging:g1", 3]]);
  const b = new SyncState("owner", newId, now, snap);
  server.prunedThrough = 2; // the erase (seq 3) is still revertible
  const again = server.connect(b);
  again.flush();
  assert.ok(b.base.taggings.has("g1"));
  conn.close();
  server.prunedThrough = 3;
  server.rows.taggings.delete("g1"); // as the server's own collection did
  const third = server.connect(b);
  third.flush();
  assert.equal(b.base.taggings.has("g1"), false);
  converged(server, b);
});

test("sync: rows from a reset or an older snapshot count as last written at its seq (collected late, never early)", () => {
  const gone = { table: "tagging", id: "g", tag: "T", text_id: K, start: 1, end: 2, created_at: 0, deleted_at: 1, merged_into: null } as Row;
  const tag = { table: "tag", id: "T", name: "T", color: "#000", created_at: 0, updated_at: 0, deleted_at: null } as Row;
  const a = client();
  a.connected(() => {});
  a.receive({ type: "reset", seq: 5, rows: [tag, gone], changes: [] });
  a.receive({ type: "ready", seq: 5, pruned_through: 4 });
  assert.ok(a.base.taggings.has("g"));
  const old = { owner: "owner", seq: 5, rows: [tag, gone], changes: [], pending: [], undo: [], redo: [] };
  const b = new SyncState("owner", newId, now, old);
  b.connected(() => {});
  b.receive({ type: "ready", seq: 5, pruned_through: 4 });
  assert.ok(b.base.taggings.has("g"));
  b.receive({ type: "ready", seq: 5, pruned_through: 5 });
  assert.equal(b.base.taggings.has("g"), false);
});
