# Page Store Page Versions

**Status:** v1.3, 2026-12-12. v1.3 applies a tenth independent review (Section 16): one blocking defect in the task list, four smaller ones and seven nits, on top of v1.2. The test design (Section 13) comes before the tasks (Section 14), because the work is done test-driven. Written against `main` at `b35c10f`.
**Implements:** storage-layer-design.md §6.5, and the read-floor half of §4.5 promise 5 that needs it.
**Brief:** Kenneth's work items of 2026-12-05 and 2026-12-12: the requirement in plain language, an implementation design, tasks detailed enough to code from, and a detailed test design first.

---

## 1. The functional requirement, in plain language

The page store keeps **one image per page**, the newest. A read asks for a
page "as of an LSN". A read older than that image fails with `TooOld`,
which is right for a leader, who only ever reads the newest state.

A **follower** (a replica replaying the log a little behind) fills page
misses at its own applied LSN. If the store only had the newest image, a
follower would receive a page **newer than its own snapshot**.

Page versions fix that. As promises:

1. **A reader states what it needs.** It registers a floor: "I will never
   ask for anything before LSN F". It can raise its floor, and releases it
   when it leaves.
2. **The store states what it keeps.** The store answers with its own
   promise, the **protected LSN**: "I can serve every page exactly at or
   above this LSN". `oldest_readable_lsn` reports it, and a floor below it
   is refused with `TooOld`.
3. **An old read is exact.** Before overwriting a page, the store saves the
   old image with the records of that batch. A read between two versions is
   answered from the saved copy and equals the log's replay byte for byte:
   never newer than asked, and never older either.
4. **Space follows the promises.** When every reader has moved past a saved
   version, its space is reclaimed.
5. **A stuck reader cannot fill the disk.** Version space is capped per
   scope. Above the cap the store raises its protected LSN, readers below
   it are cut off, and they resync.

In one sentence: **readers say how far back they look, the store says how
far back it can answer, and it keeps exactly that much.**

---

## 2. Scope and boundaries

**What it serves.** Followers and read replicas in the managed service
(architecture §2.3, §4.4), and any other reader that registers a floor.

**What it does not serve:**

- **Branches.** A branch reads a parent page as of the fork LSN (product
  §4.5, architecture §4.3, storage §4.5 promise 4), and it may do so for as
  long as it exists. The version log is a *short-history* structure: per
  page it costs one image plus every record since the floor, so its cost
  grows with how long a reader stays behind. A fork LSN never moves, so a
  branch would grow without bound and the cap would cut it off. Branching
  must get fork-LSN pages another way, most naturally from the archive's
  page images and log. A branch must not register a floor.
- **Point-in-time restore.** Served from the archive (architecture §7).
- **A limit per database.** The cap is per scope and set per store
  instance. Product §4.1 asks for a per-database limit for undo; the page
  store has no per-scope settings today, so that is deferred.
- **Encryption.** The format reserves the fields §7 needs.

**Per page-store instance.** The architecture gives each scope two page
store replicas (D7); a lost one is rebuilt from the log, and the page
client routes each read to one of them. Each replica materializes on its
own, so each has its own promise, floors and version log. Nothing in this
design is shared between replicas.

**Single-box mode.** Nobody registers a floor, so nothing is saved and
nothing changes. There is no setting to turn on.

---

## 3. Decisions at a glance

| # | Question | Decision |
|---|---|---|
| D1 | Where versions live | Append-only files per scope, named by generation: `pgv-{scope}-{gen}`. |
| D2 | What one entry holds | The old image, or a flag saying it was blank, plus the batch's records for that page, with the page's LSN before and after. |
| D3 | When to save | While a promise is outstanding: every overwrite above the **durable** promise (Section 6), for every page in the batch. One append and one sync, before the doublewrite. |
| D4 | A page's first overwrite | An entry with the blank-image flag. |
| D5 | R4's cap on folding past a floor | **Retired.** Saved entries protect the floor instead. |
| D6 | The read path | The index decides: an entry that covers `at_lsn` serves the read, without reading the newest image. A read that nothing covers takes today's path. A gap is `TooOld`, never a stale page. Never cached. |
| D7 | Durability | The entry is synced before the doublewrite. A failed append fails the batch. |
| D8 | The promise across restarts | **Persisted per scope**, as a promise record appended to the scope's own version log. The manifest does not change. |
| D9 | Readers | `set_read_floor` waits for a batch in progress and refuses below the promise. **New:** `release_read_floor` and `read_floor_holders`. |
| D10 | Space while a reader lags | Compaction merges a page's entries and drops what no reader needs. It runs in bounded steps. |
| D11 | The cap | `max_version_bytes` per scope. Above it the promise rises until usage is at most half the cap, and readers below it are cut off. |
| D12 | Concurrency | No new gate. Compaction writes the next generation and swaps the index under the state lock. Readers name the generation they read. |
| D13 | `oldest_readable_lsn` | The promise, or the materialized LSN when there is none. |
| D14 | Startup | **`open` does not read version logs.** A scope's log is read the first time the scope needs it. |
| D15 | Branches | Out of scope (Section 2). |
| D16 | On/off setting | **None.** Versions engage when a reader registers a floor. |
| D17 | Format versions | The entry carries a version number. A flag is reserved for records-only continuation entries. Older binaries ignore version files. |
| D18 | Background work | Persistence, compaction and index rebuilds run from the existing materializer and at the tail of `flush`. No task or timer per scope. |
| D19 | Where the rules live | The promise rules are a pure module with no I/O. The store supplies inputs and performs the module's actions. |
| D20 | Entry alignment | Every entry starts on a 4 KiB block boundary and fills whole blocks. |

---

## 4. How it works

```text
reader ── set_read_floor(F) ──►   waits for a batch in progress, then
                                  accepted iff F ≥ servable
        ◄── TooOld { oldest } ──   otherwise

flush:
  read the scope's version log if this is its first use             (no gate)
  [flush gate]
    snapshot: each page's chain and its old image
    while a promise is outstanding:
        append one entry per page above the durable promise,        (new)
        with the promise record when the promise is dirty
        sync                                                         (new, before the doublewrite)
    doublewrite, sync, install, publish, manifest, clear            (unchanged)
  [no gate]
    housekeeping: persist a raised promise, step compaction,        (new)
                  delete unused generations

read at `at_lsn`:
  newest image's LSN ≤ at_lsn → newest image + pending chain        (unchanged)
  otherwise → the saved entry that covers `at_lsn`, its records      (new)
              applied up to `at_lsn`; TooOld if nothing covers it
```

---

## 5. The contract and the reader protocol

### 5.1 `PageSource` changes

```rust
/// A reader's floor and how far it is behind the scope's ingested LSN.
#[non_exhaustive]
pub struct ReaderFloor {
    pub reader: ReaderId,
    pub lsn: Lsn,
    /// `ingested − lsn`.
    pub lag_bytes: u64,
}

/// Records that `reader` will not ask for pages below `lsn`.
/// Fails with `TooOld { oldest }` when `lsn` is below `oldest_readable_lsn`,
/// and then records nothing.
fn set_read_floor<'a>(&'self, ctx: &'a OpCtx<'_>, scope: ScopeId, reader: ReaderId, lsn: Lsn)
    -> LocalBoxFuture<'a, Result<(), StoreError>>;

/// The reader leaves: its floor is forgotten. An unknown reader is a no-op.
fn release_read_floor<'a>(&'self, ctx: &'a OpCtx<'_>, scope: ScopeId, reader: ReaderId)
    -> LocalBoxFuture<'a, Result<(), StoreError>>;

/// Every registered floor of the scope.
fn read_floor_holders(&self, scope: ScopeId) -> Result<Vec<ReaderFloor>, StoreError>;
```

`oldest_readable_lsn` keeps its signature. It now names the promise, or
the materialized LSN when there is none. That is a change: today it names
the ingested LSN. Both are true answers (anything at or above the
materialized LSN is served from the newest image plus its chain); the new
one promises more.

**What each call takes.** `set_read_floor` first reads the scope's version
log if this is its first use (Section 9), then takes the flush gate
briefly. It must wait for a batch in progress, because it is judged
against the state that batch leaves (Section 6.1). `release_read_floor`
takes only the state lock: releasing can only move the promise up. Neither
writes the manifest.

### 5.2 Promises the store keeps

- **Exact.** A page served at `at_lsn` equals the replay of every record
  for it that ends at or below `at_lsn`, from any version (§4.5 promise 1).
- **Never stale by accident.** If the store cannot cover `at_lsn`, the
  read fails with `TooOld { oldest }`. It never returns an older page.
- **The promise holds.** Every `at_lsn` at or above `oldest_readable_lsn`
  succeeds, or the reader has been told otherwise by a `TooOld`.
- **Log is not pinned.** A promise never holds log. Entries carry their own
  records.

### 5.3 The reader protocol

A reader (a follower, a read replica, or the page client on its behalf):

1. **Registers before its first read** on an instance, at or above
   `oldest_readable_lsn`. A follower registers its current applied LSN;
   its later reads are at later applied LSNs, so the floor stays valid.
2. **Keeps its `ReaderId` unique** among the readers of the scope on that
   instance. A reader node uses its `NodeId`. Registering again with the
   same id replaces that reader's floor. `ReaderId(0)` is reserved for
   the phantom in `read_floor_holders`; registering it is refused with
   `Unsupported("reader id 0 is reserved")`.
3. **Raises its floor to free space.** A floor is only a lower bound, so
   raising it is never needed for correctness. Refreshes are batched per
   pair of nodes and rate-limited by the page client (architecture §2.4).
   An idle scope sends nothing: its floor does not move and it has no
   overwrites.
4. **Re-registers after the instance restarts**, with the floor it had.
   The page client does this when it reconnects. The instance honors its
   saved promise for `floor_grace` to leave time for that.
5. **Releases the floor** when it stops reading the scope for good.
6. **On `TooOld { oldest }`, resyncs**: it reads nothing below `oldest`
   again. A follower keeps applying until its applied LSN, which is always
   a mini-transaction boundary (S16), is at or above `oldest`. A reader
   that fetches a whole page set starts at the first mini-transaction
   boundary at or above `oldest`, which it finds in the log.

Rule 6 matters because a value the store chooses itself (the cap, Section
6.4) is a page's record end, which can fall inside a mini-transaction.

### 5.4 Requirements on the page client (`cascade-storage-remote`)

The client is not built yet. Its design must:

- register every reader's floor with **every** instance of the scope, and
  re-register all of them when a connection to an instance is rebuilt,
  PACED across the instance's grace window, HOT SCOPES FIRST (a scope
  whose log an early flush has already read starts its grace at that
  walk, so its re-registration has the least time): each registration's
  first-use walk runs on the client's task and is bounded by the cap, so
  a node with thousands of scopes streams its re-registrations instead
  of bursting them;
- batch and rate-limit floor refreshes per pair of nodes;
- treat `TooOld` from one instance as "try another instance", and fail the
  read only when every instance refuses.

A rebuilt instance has no old versions, so readers lagging behind its
materialized LSN use the other instance until they have passed it.

---

## 6. The promise

Per scope, in memory:

| Field | Meaning |
|---|---|
| `floors: ReaderId → Lsn` | Registered floors. |
| `phantom: Option<Lsn>` | A promise record that a walk read. It is honored like a registered floor until `floor_grace` after the store was started. |
| `protected: Option<Lsn>` | What the store promises now. |
| `persisted: Option<Lsn>` | The latest promise record written to the log. |
| `durable` | `persisted`, or `protected` when nothing is persisted yet. What the disk can be trusted to keep. In code the field is `kept_lsn`, to keep it apart from the scope's durable LSN. |
| `servable` | `protected`, or `materialized` when it is `None`. |

The store also keeps `started_at: Option<Instant>`: the time of `start`
on the injected clock, from which every phantom's grace is counted.

### 6.1 Rules

| Event | Effect |
|---|---|
| `set_read_floor(reader, F)` | Waits for a batch in progress. Refused with `TooOld { oldest: servable }` if `F < servable`. Otherwise `F' = min(F, max(ingested, servable))` is recorded: never above the ingested LSN (nothing older is needed), and never below the promise. Then `protected = min(floors, phantom)`, or `None` when both are empty (Section 9.1). `lag_bytes` subtracts with saturation. |
| A reader raises its floor | If it was the lowest, `protected` rises to the new lowest floor. |
| `release_read_floor(reader)` | The floor is forgotten. `protected` rises to the new lowest floor, or becomes `None` when no floor and no phantom remain. |
| A walk reads a promise record | It becomes the phantom floor and is honored like a registered floor until `floor_grace` after the later of `start` and that walk. When it expires, it is dropped. A store that was never started has no clock, so it never expires. |
| Version bytes above the cap | Section 6.4. |

Five laws:

- **Entries follow the durable promise.** While `durable` is `Some(P)`,
  every overwrite above `P` saves an entry. Not the readers connected at
  that moment, and not the promise in memory either: after a crash the
  store honors `persisted`, which can be lower than the promise in memory
  when a raise has not been written yet. An overwrite between the two
  still needs its entry.
- **`protected` never decreases, except when a walk installs a phantom
  after a restart.** The phantom is the promise the disk kept, and
  `protected` follows it down; every other event (register, raise,
  release, cap, append) only moves it up or holds it. A reader that joins
  after the restart registers at or above `oldest_readable_lsn`, which
  reports the phantom once the registration's own first-use walk has run
  (Section 9).
- **Release follows the durable promise.** Compaction drops only versions
  that end at or below `durable`. Nothing else may lower `persisted`.
- **The first promise is durable before it is relied on.** A scope's first
  promise record is synced before any manifest write that moves
  `materialized` past the promise: with the entries when there are any, on
  its own otherwise. Without this, a crash could leave a promise the store
  never wrote, and a reader back after the restart would be refused for a
  floor the store can serve.
- **A registration waits for a batch.** Only the step from no promise to a
  promise is at risk. A batch that has already decided to write no entry
  would otherwise overwrite pages past a floor accepted while it runs. A
  raise or a release needs no wait: the batch in progress is already saving
  entries above the lower promise.

### 6.2 When the promise record is written

The promise is a **promise record** appended to the scope's version log
(Section 11). It carries the promised LSN, or "no promise".

- **With the entries.** When a batch has entries to write and the promise
  is dirty, the record rides in the same append: no extra sync.
- **On its own, at establishment.** When a scope first has a promise and
  a flush would move `materialized` past it with no entry to carry the
  record, the record is appended and synced on its own first. This
  includes a flush that touches no page.
- **On its own, from housekeeping.** When a raise has waited
  `promise_persist_interval` with no append, housekeeping writes it, so
  space can be released. A scope raises its promise on its own at most
  this often.

Housekeeping's own append takes the flush gate, so it cannot interleave
with a detach, which removes the scope's files under that gate.

A failed standalone append fails the scope's flush, as a failed append in
a batch does: the tail of its log is now unknown. After that, housekeeping
writes nothing more to the scope's log.

**Waking.** The materializer parks with no timer when it has nothing to do,
so every time-based housekeeping names its deadline. A scope whose flush
has failed names none: nothing more is written to its log. Its park is the
earliest of: the cadence (chains exist), an advance deadline, a dirty
promise's `promise_persist_interval`, and a phantom's `floor_grace`. A
compaction in progress is work, not a wait: the materializer steps it
instead of parking.

**A timed park is still a park.** The materializer waits for whichever
comes first, its timer or its waker. In the code today a timed park
sleeps for the whole interval, and a wake that arrives meanwhile is
lost. That already costs an urgent scope up to one advance interval. In
the same park a 60 s grace would hold it, or a store being dropped, for
up to 60 s. So the timed park races the timer against the materializer's
waker. The scheduler's backoff timer has the same shape and the same
fix: it races the scheduler's waker, so a scope queued while another
sits in backoff does not wait for that backoff to end. A raised or
released floor, a phantom that is established, and a compaction that
starts each wake the materializer once.

`persisted` is `None` (nothing promised) until the scope's log is read
(Section 9). A store that never had a reader never writes a promise
record.

**Why not the manifest.** The manifest is one 4 KiB block that holds every
scope, about 113 of them today. A promise that changes with every
advancing follower would turn it into a store-wide hot spot, and a new
manifest version would stop older binaries from opening the store. A
record in the scope's own log costs nothing extra, touches one scope, and
is ignored by older binaries.

**Downgrade.** An older binary ignores `pgv-*` files. It saves nothing and
serves nothing below the newest image, so lagging readers get `TooOld` and
resync. No data is at risk. A scope detached under an older binary leaves
its version files behind; a newer binary removes them at its next `open`.

### 6.3 The grace clock

The grace is measured on the store's injected clock (`Rt::now`). Today
the store falls back to the system clock when it has not been started,
against architecture Rule 4. That fallback is removed: time-based
behavior, including the grace, exists only once the store is started.
`start` records the time. A phantom's grace runs from the later of
`start` and the walk that discovered it: a scope first touched long after
`start` gets its own full grace, so a follower re-registering late is not
refused at the moment its promise is read.

A store that is never started has no clock. Its phantom is still honored.
Only a cap raise or damage can drop it, as they can a registered floor.
It has no intervals either: housekeeping persists a dirty promise at
once, at the tail of the flush that made it dirty.

### 6.4 The cap

`max_version_bytes` per scope, checked after every append and after a
scope's log is first read.

**What it measures.** For a floor, or an entry end, `X`: the sum of the
sizes of every entry that ends above `X`. The sizes are raw. The images
compaction could merge are not subtracted. An entry that is not needed at
all does not count, because it does not end above an `X` that has passed
it.

**When it applies.** Only while a floor or a phantom exists. With neither,
nobody needs old versions, so there is nothing to cut off.

When the bytes above the lowest floor exceed the cap, raise `protected` to
the smallest entry end whose bytes are at most half the cap, and drop
every floor below it. The phantom counts as a floor here. There is always
such an end: above the last entry's end nothing is needed.

A dropped floor is refused if it re-registers (`TooOld` with the new
promise), and a read below the new promise fails once compaction has
removed the entries that covered it. Until then the entries are still
there and reads below the new promise still succeed from them.
`pagestore_version_cut_off` is logged. Half the cap is the target so that
one cut-off does not cause another.

### 6.5 Seeing who holds space

`read_floor_holders` lists every floor with its lag, as the log store's
`retention_holders` does for log. The phantom, when present, is listed as
`ReaderId(0)`: it holds space the same way a registered floor does. An operator or `cascade-cluster` reads it
and releases a stuck reader. At 80% of the cap, measured the same way and again only while a floor or
a phantom exists, `pagestore_version_space_high` is logged once per
crossing.

### 6.6 The rules are a pure module

The rules above have no I/O. They are a pure module: a function from a
state and an event to the next state and a list of actions, such as write
a promise record, drop floors, retire a generation or log an event. The
events are register, raise, release, log read, append done (with the
bytes) and clock tick. Cap and expiry are not events of their own: an
append that crosses the cap, and a tick that passes the grace, derive
from these. The store supplies the LSNs and the clock and
performs the actions. The model check (P01) runs against the module, so it
can cover every short sequence of events.

---

## 7. The write path

`Snapshot` keeps, for each batch page, the **old image** it already loads
to compose the new one. In `flush`, the scope's log is read first if this
is its first use (Section 9). Then, inside `write_batch` and the flush
gate:

1. If `durable` is `None`: append nothing. (`flush` has already read an
   unread log before this point, so `durable` here is the real one.)
2. Otherwise append one entry per page whose new page LSN is above
   `durable`, and the promise record after them when the promise is dirty
   (L12 pins that position). One padded write at the generation's append
   point, then one `sync`, both before the doublewrite is written. A newly created file
   also gets a namespace sync.
3. If the scope has a promise, no promise record has been written yet
   (`persisted` is `None`) and this batch wrote no entry in step 2, append
   and sync the record on its own before the doublewrite.
4. Publish the entries to the index under the state lock, in the hold that
   advances the append point.

A flush that touches no page (an advance) follows step 3 before its
manifest write.

**Failure.** An I/O error in the append fails the batch: the scope's flush
is marked failed, as for any other failed write in a batch. The
doublewrite area was not touched, so there is no batch to complete. A
partial append is the torn tail of Section 9.

**Leftover entries.** An entry is identified by
`(page, old_page_lsn, new_page_lsn)`.

| Crash point | On reopen |
|---|---|
| Before the entry sync | Old images still in their home files. The partial entry is a torn tail. |
| After the entry sync, before the doublewrite sync | No batch to complete. The entry describes an overwrite that never happened: a **leftover**. It is harmless: a read inside its range may be served from it, and that answer is exact, because its records are the log's own. |
| After the doublewrite sync, before the manifest | Recovery completes the batch. Its entries are already there. |

An append whose three fields match an indexed entry is skipped: the same
transition, already recorded. The same page and old LSN with a different
new LSN is written too. That is the retry of a failed batch whose snapshot
now holds more records; reads select the fuller entry. Keying on the page
and old LSN alone would skip the retry and leave a gap.

**Cost.** Writes: one more sync per batch, under the store-wide flush
gate, and three blocks (12 KiB) per overwritten page while a promise is
outstanding. Reads: an old read costs the whole entry that covers it,
image, records and CRC, however far behind the reader is. For a hot page
with a reader at the floor and a 1 GiB cap, one entry can hold millions
of records, so one 8 KiB miss can read hundreds of megabytes. That is
the format's known read amplification (D2's trade; the CRC spans the
entry, so a later version could stream-validate and stop at `at_lsn`).
`version_stats().read_bytes` counts it.
In the managed service a promise is always outstanding, because every
scope has a follower. D17 reserves the flag that lets a later version
store the image once per page and then only records; that is a follow-up
to measure, not part of this work.

---

## 8. The read path

The read has already caught up to `at_lsn`, as today. Then:

1. **Read the log if a promise may exist.** If `at_lsn < materialized` and
   the scope has a version log that has not been read, read it now
   (Section 9).
2. **Let the index decide.** Under the state lock, look for an entry of the
   page that covers `at_lsn`: `old_page_lsn ≤ at_lsn < new_page_lsn`. If
   several do (a leftover next to the retries of its batch), take the one
   with the greatest `new_page_lsn`. Copy its location and count the reader
   in its generation. Found: serve from it, without reading the newest
   image.
3. **Otherwise today's path.** The newest image plus its chain serves the
   read, as now. If the image that path loads is newer than `at_lsn`, the
   page was overwritten after all: read the log if it is unread, and look
   again. A batch indexes its entries in the same state-lock hold that
   publishes the new base (Section 7, step 4): a read sees the old base
   with the full chain or the new base with the trimmed one, and both are
   exact, so the covering entry is there by then.
4. **When nothing can answer, say so.** If the newest image is newer than
   `at_lsn` and no entry covers `at_lsn`, return `TooOld { oldest: servable }`.
   This is the normal answer to a read below the promise, and today's
   answer to a batch that lands between a read's catch-up and its load.
   It is a gap only when `at_lsn` is at or above the promise: then a later
   entry is missing, and `pagestore_version_gap` is logged.

Serving from an entry:

- Read its blocks and validate them. A failure is
  `Corruption { Page { scope, page } }`; `pagestore_version_bad_entry` is
  logged and the log is marked for a rebuild (Section 9.3).
- Compose into a copy: the image, or zeros if it was blank; then the
  records in order, stopping at the first whose end is above `at_lsn`. The
  page LSN is the last applied record's end.
- Decrement the reader count. If that brings a retired generation to zero
  readers, wake the materializer. Return the image. It is never cached.

**A read below the promise is not refused outright.** Section 4.5 promise
5 of the storage design lets a request below `oldest_readable_lsn` succeed
when the store still holds a version old enough. A leader relies on that:
its durable LSN can be stale, so it may ask below `materialized` for a
page that has not changed since. That page's newest image is old enough
and needs no entry. So a read is refused only when nothing can answer it
exactly: step 4.

**Why a read at or above the promise always finds an answer.** Every
overwrite above `durable` writes an entry, and `durable ≤ protected ≤
`at_lsn`. So the page's newest image is newer than `at_lsn` exactly when an
overwrite crossed `at_lsn`, and that overwrite's entry covers it. A read
that nothing covers therefore finds an image at or below `at_lsn`.

**Why a gap is `TooOld` and not a stale page.** Without a covering entry
the store cannot know the page at `at_lsn`. Returning the page as of the
previous entry would be an older page, which promise 5 forbids.

The composition is written in its general form, for D17's continuation
entries: apply the records of every entry from the nearest earlier entry
that carries an image up to the chosen one. In this version that is one
entry.

A read whose I/O fails because the scope was detached meanwhile returns
`UnknownScope`.

## 9. Reading a version log at first use

`open` records, from the file listing it already does, which scopes have a
version log. It reads none of them.

A scope's log is read **the first time the scope needs it**: at a floor
registration, at an old read, and before every first batch after `open` —
whether or not that batch would append. The decision to append depends on
`durable`, which only the read can learn; a flush that skipped the read
because it expects to append nothing could let `materialized` pass an
unwritten promise (the round-5 regression P19 pins). Two threads may read the same log at once; each builds an index
outside the locks, and the first result installed under the state lock
wins. A build counts as a reader of the generation it reads, so a
retired generation's file is not deleted under it.

`oldest_readable_lsn` does no I/O. Before a scope's log has been read it
reports `materialized`, which is always a true answer and may be higher
than the saved promise.

A first-use read that fails because the scope was detached returns
`UnknownScope`. One that fails for any other reason fails the caller: a
`flush` marks the scope's flush failed, because it cannot know the
promise it must keep.

### 9.1 The walk

Start at block 0 of the live generation (the highest number). At each
block boundary:

- **A zero block** is the end of the log. Stop.
- **A valid entry** (magic, version, kind, bounds, padding and CRC all
  pass) goes into the index. Step past its blocks.
- **Anything else** stops the walk at that block.

A page entry is indexed. The latest promise record sets `persisted` and
becomes the phantom (Section 6.1), with its grace from this walk.

The append point is the block the walk stopped at. The next append starts
there. Then `protected` is `min(floors, phantom)`, or `None`, and the cap
is checked.

### 9.2 Torn tail or damage

After a stop, the walk looks at the following block boundaries, up to
`tail_scan_bytes`, for a valid entry.

- **None found: a torn tail**, the end of an interrupted append. Nothing
  after it is trusted. The append point is that block, the next append
  overwrites from there, and the promise stands. Overwriting is safe
  because a synced append is never torn, and an unsynced one belongs to a
  batch that never completed.
- **One found: the file is damaged.** Old versions are abandoned for the
  scope. The promise in memory becomes the lowest remaining floor or
  `None`: floors below `materialized` and the phantom are dropped,
  `persisted` becomes `None`, the promise is marked dirty, and
  `pagestore_version_log_damaged` is logged. The generation is
  **retired**: nothing in it is indexed, and the next append starts
  generation +1. A compaction in progress is cancelled. The promise is
  raised to what the store can keep, never answered with a guess.

Damage further than `tail_scan_bytes` after a stop is never found: it is
classified as a torn tail. The next append starts a new generation from
the stop block, and reads that the unindexed entries would have covered
are `TooOld` (Section 8, step 4). That is the accepted cost of the scan
bound.

### 9.3 A rebuild

A bad entry found by a read (Section 8) means the index no longer
describes the file. Housekeeping repeats the walk, which classifies the
damage and lowers the promise if there is any.

### 9.4 Generations

A generation begins in one of two ways. Compaction's is complete when it
appears: it is written as a temp file and renamed after its sync. The
first generation, and the one a walk starts after damage, are created by
an ordinary append and can be torn like any other; a walk treats a torn
first block as an empty log. The highest number is live, unless a walk
retired it.

A generation is **retired** when a newer one is live (compaction) or when
a walk found damage. Its file is deleted when its reader count is zero:
the reader whose decrement reaches zero wakes the materializer, and
housekeeping deletes it. In a store that was never started, the deletion
happens at the next `flush` tail or first use.

Lower generations and a stale `pgv-{scope}.tmp` are removed when the log
is read, and by `open`'s orphan sweep for scopes the manifest no longer
lists (S18). The sweep must enumerate scopes from every file kind,
`pgv-*` included: today it lists only page and record files, so a scope
whose `pgv-*` files are its only leftovers (detached under an older
binary, or a crash between per-file removes) would never be swept.

**Why not at `open`.** The architecture promises that restart depends on
how far page writing lagged, not on the size of the data (§6). Reading
every log at `open` breaks that for a node holding thousands of scopes.
A first read costs one walk of one scope's log, on the caller's task, at
most about twice the cap in size (Section 12.1).

---

## 10. Compaction

Housekeeping is one function, `maintain(scope)`. It persists a due
promise, steps a compaction, deletes unused generations and rebuilds a
suspect log. `flush` calls it after it releases its flush gate, and the
materializer calls it directly for a scope that its pick names for
housekeeping.

The pick says which kind of work it named: a flush or housekeeping.
Housekeeping is not a flush. It never returns `Clean`, so it never starts
the cadence sleep that a `Clean` flush does in the materializer today.
Without that, every compaction step would be followed by a cadence tick.
The pick's order becomes: urgent scopes, scopes due housekeeping, then
the soft-watermark, chained and advance-due classes. Housekeeping ranks
ahead of materialization because it is bounded work that frees space and
persists promises.

One compaction at a time per scope.

### 10.1 What is reclaimable

An entry with range `[old, new)` is **needed** while `durable` is `Some(P)`
and `new > P`. Two kinds of bytes are reclaimable:

- **Released:** entries that are not needed.
- **Mergeable:** for a page with several needed entries, every image but
  the oldest one. Entry *k*'s records applied to entry *k−1*'s image give
  entry *k*'s image.

Compaction runs when reclaimable bytes exceed both `compact_min_bytes`
and half the log.

### 10.2 The plan

Per page, over the needed entries:

1. Sort by old LSN, and among equal old LSNs by new LSN, greatest first.
   The first starts the merged entry.
2. For each later entry, append only its records that end above the merged
   entry's current `new_page_lsn`, and raise that LSN to the entry's if it
   is higher. An entry that adds nothing is dropped.

The merged entry has the first entry's image (or its blank flag) and old
LSN, and the highest new LSN. Its records ascend and none repeats.

**Why step 2.** A leftover sits next to the retries of its batch. It covers
more than a retry and overlaps the entries after it. Concatenating every
entry's records would duplicate records, put them out of LSN order, and
stamp the entry with a new LSN below its last record.

The latest promise record is written too.

### 10.3 The steps

1. **Plan** (state lock): snapshot the plan and the append point `A`, a
   block offset. Mark the scope `compacting`.
2. **Write** (no gate): write `pgv-{scope}.tmp`. A step writes whole
   entries and returns once it has written at least `compact_step_bytes`,
   so one scope's large compaction does not hold the materializer. A
   merged entry larger than that is a step of its own. The source blocks
   before `A` are immutable. Each step counts itself as a reader of the
   generation it copies from, so the file is not deleted under it.
3. **Swap** (flush gate, briefly): copy EVERY byte from `A` to the
   append point — page entries and promise records alike; a promise
   record appended after the plan rides here. If that tail is larger than
   `compact_step_bytes`, the swap is postponed (the compaction stays
   alive) and a later tick retries it, so the gated hold stays bounded.
   Otherwise: sync, rename to `pgv-{scope}-{gen+1}`, sync the namespace,
   then under the state lock point the index at the new offsets, make the
   generation live and retire the old one.

No index entry names the old generation after the swap. Its file is
deleted when its reader count is zero (Section 9.4).

### 10.4 Failures

| Failure | Result |
|---|---|
| I/O error in the write step | Nothing has changed. Remove the temp file, log `pagestore_version_compact_failed`, clear `compacting`. The scope's flush is not failed. The next trigger retries. |
| I/O error in a standalone promise append | The scope's flush is marked failed, as for a failed append in a batch (Section 6.2). Housekeeping writes nothing more to that scope's log. |
| The scope is detached during the write step | The step holds no gate, so it cannot be excluded. After its I/O, every step checks under the state lock that the scope is attached and that this compaction is still the scope's. If not, it removes its temp file and stops. |
| A crash in that window | The scope is still listed, so `open`'s sweep does not touch the temp file. It is removed when the scope's log is next read (Section 9.4). |
| Crash before the rename | The old generation is live and complete. `open`'s sweep removes the temp file. |
| Crash after the rename | The new generation is live and complete: it has the plan and the tail. The old one is removed when the log is read. |
| Damage found while a compaction runs | The compaction is cancelled and its temp file removed (Section 9.2). |
| The scope's flush has failed | Compaction is skipped. |

---

## 11. The version log format (one-way door: pin in golden tests)

File `pgv-{scope}-{gen}`. **Every entry starts on a 4 KiB block boundary
and fills whole blocks.** The bytes after an entry inside its last block
are zero. A reader reads exactly the entry's blocks.

```text
  0  magic u32            0x5056454E
  4  len u32              bytes after this field
  8  crc u32              over the bytes after this field
 12  version u16          1
 14  kind u8              1 = page entry, 2 = promise record
 15  flags u8             page entry: bit 0 = the image is blank and absent
                                bit 1 = continuation (reserved, must be 0)
 16  segment u32
 20  page_no u32
 24  old_page_lsn u64     the saved image's page LSN
 32  new_page_lsn u64     the image's page LSN after all the entry's records
 40  rec_count u32
 44  image_bytes u32      0 or 8192
 48  key_version u32 | nonce [u8;12] | tag [u8;16]    zeros until §7
 80  reserved, zero, to 128
128  page entry: the image, then rec_count frames back to back
     promise record: valid u8 (0 = no promise) | reserved u8 ×3 | protected u64 | reserved
```

- **Why whole blocks.** The device writes only at 4 KiB-aligned offsets
  with 4 KiB-aligned lengths. Entries packed back to back would start the
  next append inside a block, and the walk could not tell zero padding
  from a torn entry. A page entry is 8 KiB of image, a header and its
  records: three blocks for a page with up to about 3.9 KiB of records, so
  alignment costs nothing for it.
- **Records** are re-encoded with `encode(record, lsn, 0)`: the chain keeps
  a record and its LSN, not the header's epoch or flags. A reader of an
  entry needs only the record and its LSN. Each frame is self-delimiting,
  and the standard walker decodes them.
- **Validation of an entry:** magic, `version == 1`, `kind` is 1 or 2,
  flags within those defined, `len` no more than the file's remaining
  length (a corrupt length cannot request a huge buffer, and the bound is
  against the file only, so lowering the cap across a restart cannot make
  old entries invalid), `image_bytes` is 0 or 8192, reserved
  and padding bytes zero, CRC. For a page entry also: `old < new`, the
  frames ascend, each ends within `(old, new]`, and there are
  `rec_count` of them.
- **`len` counts the 120 header bytes after it plus the body.**
- **Merged entries are large.** Compaction joins every record since the
  floor, so one entry can hold far more records than a single batch's
  chain bound. That is why the bound on `len` is the cap and the file,
  not the chain bound.
- **An entry with an unknown version** is a block that is not a valid
  entry. It stops the walk like any other.
- **The continuation flag** is reserved so that a later version can write
  an entry with no image whose records continue the page's previous entry.
  The read path already composes that way.
- **The reserved bytes** are for §7. A version entry holds page contents:
  it is encrypted with the scope's key and removed on drop (S21).
- **In-memory index:** per page, entries ordered by `old_page_lsn`, each
  with `new_page_lsn`, generation, block offset, block count and the blank
  flag.

---

## 12. Configuration, statistics, events

### 12.1 `Config`

| Field | Default | Meaning |
|---|---|---|
| `max_version_bytes: u64` | 1 GiB | The bytes a scope's version log may still need above a floor or entry end before readers below are cut off (Section 6.4). The file may be about twice that before compaction. |
| `floor_grace: Duration` | 60 s | How long after `start` a saved promise is honored while no reader re-registers. |
| `promise_persist_interval: Duration` | 10 s | A raised promise is written on its own at most this often per scope. |
| `compact_min_bytes: u64` | 1 MiB | With half the log, the threshold for compaction. |
| `compact_step_bytes: u64` | 8 MiB | A compaction step returns once it has written at least this much. A larger entry is a step of its own. Validated as at least one 4 KiB block. |
| `tail_scan_bytes: u64` | 64 MiB | How far the walk looks for a valid entry after a stop. A cost bound only. |

Validation adds `ConfigError::VersionCapBelowMinimum` (the cap must be at
least 16 MiB), `CompactStepBelowBlock` and `TailScanTooSmall` (at least
1 MiB).

### 12.2 Statistics

`ScopeStats` gains four fields:

| Field | Meaning |
|---|---|
| `protected: Option<Lsn>` | The promise, as `oldest_readable_lsn` reports it. |
| `readers: usize` | Registered floors. |
| `version_entries: u64` | Page entries in the index. |
| `version_bytes: u64` | The live generation's size on disk. Retired generations that wait to be deleted do not count. |

Both version fields are zero until the scope's log has been read.

A new `PageStore::version_stats()` returns four store-wide counters:
`appends`, `compactions`, `cut_offs` and `read_bytes` (the entry bytes old
reads consumed — the read amplification of Section 7). They live on the store, not in
the background state. `bg_stats()` is all zeros before `start`, and these
events also happen when a caller flushes directly.

### 12.3 Events

| Event | Level | When |
|---|---|---|
| `pagestore_version_cut_off` | Warn | The cap raised the promise. Scope and new LSN. |
| `pagestore_version_space_high` | Warn | A scope crossed 80% of the cap. |
| `pagestore_version_log_damaged` | Error | A walk found damage. |
| `pagestore_version_gap` | Warn | A read found a missing entry. |
| `pagestore_version_bad_entry` | Error | A read found an entry that fails its check. |
| `pagestore_version_compact_failed` | Warn | A compaction step failed. |

---

## 13. Test design

Every test is written before the code that makes it pass, and each one is
checked once by breaking that code on purpose: the "must fail when" column
says how.

### 13.1 Oracles

- **`replay_until(lsn)`.** New in the harness. Replays every appended
  record that ends at or below `lsn`, in log order, through
  `PageMut::append_cell`, opening a page when the page says it is full.
  Returns any page's bytes and its page LSN. It uses the page format
  alone, so the store is never asked to vouch for itself.
- **The model.** A pure function in the test, about 40 lines, that applies
  the rules of Section 6 to a sequence of events and returns the promised
  LSN and the floors. It is compared with the promise module (D19), not
  with the whole store, so every short sequence can be covered.
- **The fake.** `MemPageStore` keeps a copy of a page whenever it changes,
  so it serves old reads from its own history. The conformance suite and a
  real-versus-fake comparison use it as the second implementation.

### 13.2 Fixtures

| Name | Shape |
|---|---|
| G3 | One segment. Three groups, one 3000-byte row each: rows 1 and 2 fill page 0, row 3 opens page 1. `a`, `b`, `c` are the three insert records' end LSNs. |
| GN | N groups, one 200-byte row each, all on page 0. `at(k)` is group k's insert end. |
| GH | Hot page: 40 groups, one 100-byte row each, all on page 0, flushed every 4 groups. Cap-scale tests REPEAT a fixture until a byte count passes its bound; the loop is bounded in bytes, not groups. |
| Readers | `ReaderId(1)`, `ReaderId(2)`, ... |
| Device | `MemBlockDevice` with a raw handle for fabricating and corrupting version files; `CountingDevice`, a wrapper new in the harness, counts reads, writes and syncs per file name. A crash keeps a random half of the unsynced 4 KiB blocks, so a cut inside an append leaves a torn tail. The `PumpRt` rig records every sleep it is asked for: its `advance` wakes every parked task whether or not one was, so a test that depends on time asserts the sleep was requested. |

`version_state(scope)`, also behind `test-hooks`, returns the scope's
version state for assertions: the live and retired generations, the
append block, the indexed entries, reader counts, `protected`,
`persisted`, the phantom, and whether a compaction is running.

`ensure_version_log(scope)` is a test-only entry (also behind
`test-hooks`) that runs the scope's first-use read: the same code path
the three triggers call, callable before any trigger exists.

Test hooks, behind the `test-hooks` feature: `drop_index_entry(scope,
page, k)` removes one entry from the in-memory index; `set_hook(Point,
closure)` runs at `PreAppend` (before a batch's version append),
`PostDecide` (after a batch decided which entries to write, before any),
`PreReadIo` (after a reader copied its location, before the read) or
`PreSwap` (before a compaction's swap).

### 13.3 Format and pure logic

Unit tests, no async (Task 2).

| # | Setup and action | Expected | Must fail when |
|---|---|---|---|
| F01 | Encode an entry with a hand-written image and two frames. | The bytes equal the pinned ones; the entry fills three blocks with zeros after its end. | Any field moves, or the entry is not block-aligned. |
| F02 | Decode what encode produced, for blank and non-blank entries, over random images and records. | Equal to the input. | Encoding is not a round trip. |
| F03 | Decode an entry with, one at a time: a wrong CRC, a wrong magic, version 2, kind 3, an undefined flag bit, `len` one too many and one too few, `image_bytes` 100, `old == new`, a nonzero reserved byte, a nonzero padding byte. | Each is rejected. | Any case is accepted. |
| F04 | A log of five entries. Remove blocks so that it is cut at every block boundary and inside every block; walk each. | Exactly the entries whose blocks are all present are indexed; the walk stops at the first missing or incomplete block. | A partial entry is indexed. |
| F05 | Flip each byte of a three-entry log in turn. | Only the entry containing that byte fails. | A flip changes another entry's result. |
| F06 | An entry of 128 + 8192 + 100 bytes, then a promise record. | The entry occupies blocks 0 to 2; the promise record starts at block 3 and occupies one block. | An entry starts inside another's block, or a block is skipped between them. |
| F07 | Parse `pgv-7-0`, `pgv-7-12`, `pgv-7.tmp`, `pgv-7`, `pgv-7-x`, `pg-7-1`, `pgm-7-1`, `pg-dblwrite`, `pg-MANIFEST`. | The first three parse as version names; the rest do not; `parse_page_file("pgv-7-0")` is `None`. | Any name is confused with another kind. |
| F08 | Round-trip a promise record with a promise and with none. | Equal. | Not a round trip. |
| F09 | Merge a page's entries `[0,10)`, `[10,20)`, `[20,30)`. | One entry `[0,30)`: the first image, the records in order. | Records are reordered, or a later image is used. |
| F10 | Merge `[0,10)` and `[0,15)` for one page. | One entry `[0,15)` with the fuller one's records. | Both survive, or the shorter one wins. |
| F11 | With `durable = Some(100)`, entries ending at 90, 100 and 101. | The first two are released, the third kept. With `durable = None` all three are released. With a raise to 120 in memory only, the same as for 100. | An in-memory raise releases anything. |
| F12 | A page with three needed entries. | Mergeable bytes are two images. | An oldest image is counted. |
| F13 | Entries ending at 10, 20, 30, 40 with sizes 30, 30, 30, 10; cap 64; floor 5. | The promise is 30: 40 bytes are still needed above 20, and 10 above 30. | A larger promise is chosen, or one leaving more than 32 bytes. |
| F14 | Minimum 512 KiB: 600 KiB reclaimable in a 1 MiB log, then in a 2 MiB log. Minimum 1 MiB: 900 KiB reclaimable in a 1 MiB log. | Run, not run, not run. | The threshold ignores either bound. |
| F15 | A bad block with no valid entry after it; a bad block followed by a valid entry; a valid entry further than `tail_scan_bytes`. | Torn tail; damaged, generation retired; torn tail. | The cases are confused. |
| F16 | An entry whose `len` is one byte above the file's remaining length. | Rejected without a large allocation. | The bound is not checked. |
| F17 | Merge a leftover `(100, 250)` holding r1, r2, r3 with the retries of its batch, `(100, 150)` and `(150, 200)`. | One entry `(100, 250)` with r1, r2 and r3 once each, in order. | Records repeat, fall out of order, or the entry ends below its last record. |
| F18 | A merged entry with more records than `max_chain_records`. Then page entries whose frames fall out of order, or end above `new_page_lsn`. | The first is valid; the others are rejected. | The chain bound is applied to merged entries, or malformed records pass. |

### 13.4 Contract, fake and conformance

`page_source_floors_suite` runs against the fake and the real store from
Task 1, and `page_versions_suite` from Task 1 on the fake and from Task 6,
the read path, on the real store. Both live in `cascade-storage-api`,
which depends on neither `cascade-page` nor `cascade-redo`: their expected
pages are what the toy redo writes. C06 and C07 are store tests instead,
in `cascade-pagestore`: C06 needs records that are ingested and not
flushed, which neither suite's store has, and C07 needs a cut-off, which
the fake cannot make.

| # | Setup and action | Expected | Must fail when |
|---|---|---|---|
| C01 | Register a floor at the materialized LSN; then one below it. | Accepted; then `TooOld { oldest }` with the materialized LSN, and the reader is absent. | A low floor is accepted, or is recorded after a refusal. |
| C02 | Register reader 1 at F1, then at F2. | One floor, F2. | Two entries, or F1 remains. |
| C03 | Release an unknown reader; release a reader of an unknown scope. | Ok; `UnknownScope`. | Either differs. |
| C04 | Two readers, ingested at 1000, floors 600 and 800. | `read_floor_holders` gives both, with lags 400 and 200. | A lag or a reader is wrong. |
| C05 | No floor, then one at the materialized LSN, then a record for that page above the floor; read the page at the floor. | The content is that of the last record at or below the floor, as `toy_apply` writes it, not the newer one's. | `TooOld`, or the newer content. |
| C06 | Store test. Records are ingested and not flushed, so materialized is below ingested. At each step: no floor; a floor; after a release. | `oldest_readable_lsn` is materialized, the floor, materialized. | It reports the ingested LSN with no floor. |
| C07 | Store test, after P10's cut-off. The dropped reader registers its old floor again. | `TooOld` with the new promise. | The old floor is accepted. |
| C08 | Nothing pending, so materialized equals ingested. Register a floor above the ingested LSN; then a second reader at the materialized LSN. | The first is recorded at the ingested LSN with lag 0; the second is accepted. | The floor is stored as given, and the second reader is refused. |

### 13.5 Reading a log at first use

Component tests on `MemBlockDevice`, with logs written through the raw
device handle (Tasks 3 to 6; Section 14 assigns each case).

| # | Setup and action | Expected | Must fail when |
|---|---|---|---|
| L01 | Fabricate a 64 MiB `pgv-S-0`; `open`. | No read of that file. | The walk runs at `open`. |
| L02 | A file with a persisted promise below the materialized LSN; reopen; read `oldest_readable_lsn`; register the saved promise. | `materialized`; then the saved promise. | The first answer is the saved promise before the log was read. |
| L03 | A fabricated log with two entries; one flush; read a page that the old entry covers. | Three entries; the old one still serves. | The append overwrites the old entries. |
| L04 | Files for generations 0, 1, 2 and a `.tmp`. | Generation 2 is live; the other three are removed. | A lower generation is used, or a file is left. |
| L05 | Version files of a scope the manifest does not list. | Removed at `open`. | Left behind. |
| L06 | Remove the last block of the last entry of a fabricated log (a torn append); reopen; trigger the first read. | The complete entries are indexed and nothing else; the walk stops at the missing block; the append point is that block; no damage is reported. | A partial entry is indexed, or the torn tail is called damage. |
| L07 | Fabricate a log; flip a byte in a middle entry, with a valid entry after it; reopen; trigger the first read. | The walk stops there, classifies damage, indexes nothing and retires the generation: `version_state` shows it retired with no entries; the event is logged. | The damaged entry is indexed, or the generation is left live. |
| L08 | An entry with version 2 in the middle, with a valid entry after it; then as the last entry. | Damaged, generation retired; then a torn tail. | The entry is indexed, or skipped without classification. |
| L09 | Two threads trigger the first read together (a hook holds one build). | Exactly one index is installed. (The append-and-read half lives in L03, Task 6.) | Both builds install, or neither does. |
| L10 | Detach a scope with three generations and a `.tmp`. | All removed. | Any is left. |
| L11 | The device fails a read during the first read of a log; `flush`. | The flush fails and the scope's flush is marked failed. | The batch proceeds without the promise. |
| L12 | A reader at Lsn(0); two healthy flushes, the first with its promise record after its entries; reopen; trigger the first read. | Every entry is indexed; no damage is reported. | The walk stops inside an entry's padding, or reports damage. |
| L13 | After L07's walk and a floor registered at the materialized LSN: a flush, then a read below `materialized` and one above. | The flush appends to a new generation; a read below is `TooOld`; a read above is exact. | The retired generation is appended to, or an older page is returned. |

### 13.6 The promise

P01 is a pure test (Task 2). The rest are store tests (Tasks 4 to 8;
Section 14 assigns each case), with virtual time from `PumpRt` where time
matters.

| # | Setup and action | Expected | Must fail when |
|---|---|---|---|
| P01 | Every event sequence of length up to 7 over Section 6.6's events — register, raise, release, log read, append done (with bytes that may cross the cap), clock tick (that may pass the grace) — with LSNs from {100, 200, 300} and two readers, through the promise module and through the model. | The same promise and the same floors after every event. | The module and the model ever differ. |
| P02 | G3, nothing flushed; reader 1 registers at `a`. | The promise is `a`. | It stays `None`. |
| P03 | Reader 1 at `a`. Reader 2 registers below `a`, then at `a`. | `TooOld`; then accepted and the promise still `a`. | A lower late floor is accepted. |
| P04 | Readers at `a` and `b`. Raise `a` to `c`; then raise `b` to `c`. | The promise is `b`, then `c`. | A raise by the lowest reader changes nothing. |
| P05 | Readers at `a` and `b`; a flush, so that promise `a` is written with its entries. Release both. Flush, then flush again. | The promise is `None`. The first flush still writes the entries above the durable promise `a`, with the record saying there is no promise. The second writes nothing. | Entries stop before the record is durable, or continue after it. |
| P06 | Reader at `a`; flush; reopen; a flush before any reader returns; read at `a`. | An entry is written for the second flush; the read is exact. | Saving depends on who is registered. |
| P07 | As P06 up to its flush after the reopen (that flush reads the log, which establishes the phantom), started on the rig with nothing else due. A sleep covering `floor_grace` is requested; advance virtual time past it. | The promise is the materialized LSN; a reader at `a` is now refused. | No sleep is requested, or the phantom never expires. |
| P08 | As P06; the reader re-registers at `a` within the grace. | The promise stays `a`. | The reader is refused. |
| P09 | Cap 16 MiB; reader 1 at `a`, reader 2 near the tip; GN until the bytes needed above `a` exceed the cap. | After compaction, reader 1's read is `TooOld` with the new promise; reader 2's read is exact; the live file's size is at most the cap. | A stuck reader keeps growing the log. |
| P10 | Cap 16 MiB; one reader at Lsn(0); a hot page flushed until more than 16 MiB of entries are needed above it. | The cut-off event is logged; `version_state` shows a promise equal to one entry's `new_page_lsn`, the lowest end with at most 8 MiB needed above it. Reads still work from the entries that remain. | The store disagrees with F13's rule, or no cut-off happens. |
| P11 | Cross 80% of the cap, fall below, cross again. | The event is logged twice. | It is logged on every append, or never. |
| P12 | Reader at `a`; raise the floor; flush a batch that has entries. | One write and one sync on the version file: the promise record rides with the entries. | A second sync appears. |
| P13 | Reader at `a`; raise the floor; no flush. A sleep covering `promise_persist_interval` is requested; advance past it; pump. | One append and one sync; `persisted` is the new promise. | No sleep is requested, the raise is never written, or it is written at once. |
| P14 | Reader at `a`; raise to `c`; nothing persisted; force compaction. | Entries ending above `a` are kept. Persist, compact again: those ending at or below `c` are released. | Compaction trusts the in-memory promise. |
| P15 | Reader at `a`; release it; let housekeeping persist; compact. | Nothing is left. | Entries survive with no promise. |
| P16 | A store that was never started, with a phantom; `floor_grace` 1 ms; wait 10 ms of real time; flush. | The phantom still holds: an entry is written. | The store reads the system clock. |
| P17 | No promise. `PostDecide` holds a flush that decided to write no entry. A reader registers at the materialized LSN from another thread. | The registration does not return while the batch is in flight. After it, the registration is `TooOld` with the new materialized LSN. | The registration returns Ok during the batch. |
| P18 | Reader at `a`; raise to `c` in memory; an overwrite ends between `a` and `c`; crash before the raise is persisted; reopen; read at `a`. | An entry was written; the read is exact. | The overwrite skips its entry because it is below the promise in memory. |
| P19 | Reader at `a`; a flush that touches no page moves `materialized` past `a`; crash before housekeeping; reopen; the reader re-registers at `a` and reads. | Accepted; exact. | The first promise is not durable before `materialized` passes it. |
| P20 | A compaction is in progress and nothing else is due. | The pick names the scope for housekeeping; `maintain` steps the compaction; no cadence sleep follows. | The step is followed by a cadence sleep. |
| P23 | After R09 marked the log: housekeeping runs. | The walk finds the damage: the generation is retired and `persisted` is `None`. | Nothing is rebuilt, or the log stays marked. |
| P24 | A phantom and a floor below `materialized` exist. A read then finds a bad entry (R09), and housekeeping runs. | Floors below `materialized` and the phantom are dropped; the promise is the lowest remaining floor or `None`; after housekeeping, the reader whose floor was dropped gets `TooOld`. | A dropped floor or the phantom keeps the promise below `materialized`. |
| P25 | A phantom puts the materializer into a timed park for `floor_grace`. A scope then pauses at the chain bound. No virtual time passes. | The materializer wakes at once and drains the paused scope. | The wake is lost and the paused scope waits for the timer. |
| P28 | A scope first touched long after `start`: its walk discovers a persisted promise; a reader registers that floor within the grace counted from the walk. | Accepted; `oldest_readable_lsn` is the discovered promise. | The grace ran from `start` and the reader is refused. |
| P27 | Promise 50 is persisted; `materialized` moves to 90 through lawful flushes (entries above 50 saved); restart. A new reader registers at 90. | The walk installs the phantom: `oldest_readable_lsn` is 50, not 90. The pre-crash reader re-registering at 50 within the grace is accepted. | Registration sets the promise to the new reader's 90 and the old reader is refused. |
| P26 | A raise is due from housekeeping with no batch (P13's setup). The device fails that append's sync. | The scope's flush is marked failed. Later housekeeping writes nothing to its log. | The failure is ignored, or housekeeping keeps writing. |
| P21 | A log whose valid promise record comes before a damaged block. The store is started on the rig within the grace; trigger the first read. | The walk takes the record, then finds the damage: the phantom is dropped, `persisted` is `None`, the promise is `None`, the generation is retired. | The walk leaves the phantom or `persisted` in place. |
| P22 | The post-copy hook holds a flush inside the flush gate. A reader registers at the materialized LSN from another thread. | The registration does not return until the hook is released; then it is judged against the state the batch left. | The registration returns while the batch is in flight. |

### 13.7 The write path

Store tests (Tasks 5 and 6; Section 14 assigns each case).

| # | Setup and action | Expected | Must fail when |
|---|---|---|---|
| W01 | G3, no reader; flush. | No `pgv-*` file exists. | A file is created. |
| W02 | G3; reader 1 at Lsn(0); flush; decode the file. | One entry per page, each with the blank flag and that page's records, each starting on a block boundary; the bytes pass F03's checks. | A page has no entry. |
| W03 | G3; reader at `b`; flush. | Page 1 gets an entry (it changes above `b`); page 0 gets none (it does not change above `b`). | An entry is written for an unchanged page. |
| W04 | A page's first overwrite. | The blank flag is set and there is no image. | 8 KiB of zeros is stored, or the page is skipped. |
| W05 | Reader; arm a cut after the entry's sync; flush; reopen. | No batch was completed; the old image is in its home file. | The batch is completed, or the old image is gone. |
| W06 | A leftover entry (by W05), then re-ingest and a flush whose snapshot holds one more group. | Two entries for the page: same old LSN, different new LSN. A retry with the same snapshot adds none. | The fuller retry is skipped. |
| W07 | The device fails the version file's sync; flush; flush again. | The first flush fails and the scope's flush is marked failed; the second returns that failure; the doublewrite area holds no batch. | The batch continues, or the failure is not sticky. |
| W13 | A never-started store trips the cap; a flush tail. | The cut-off's raise is persisted at that flush tail without waiting for an interval. | The raise is never persisted. |
| W08 | Reader; a batch of three pages. | One write and one sync on the version file. | One sync per entry. |
| W09 | G3 with a reader at Lsn(0); two flushes. | `materialized` reaches `ingested`; no page is withheld. | R4's cap still withholds folds. |
| W10 | The background-pause geometry with a floor below the bound. | The chains drain; the scope does not stay paused. | The floor-bound pause remains. |
| W11 | After L07's walk (damage, promise `None`): a reader registers at the materialized LSN; a flush. | The new entry lands in the next generation; the retired file is not written. | The retired generation is appended to. |
| W12 | A walk stopped at a torn tail (L06); a flush. | The new entry starts at the missing block. | The append starts elsewhere. |

### 13.8 The read path

Store tests (Task 6).

| # | Setup and action | Expected | Must fail when |
|---|---|---|---|
| R01 | G3; reader at Lsn(0); flush; read page 0 at `b`. | Equals `replay_until(b)`; page LSN `b`. | The entry's records are dropped. |
| R02 | As R01; read page 0 at `a`. | Byte-equal to what a read at `a` returned before the flush. | The newest image is returned. |
| R03 | GN with 30 groups; reader at Lsn(0); flush every 5 groups. For every group's insert end and commit end, read page 0. | Each equals `replay_until`. | Any LSN differs. |
| R04 | As R03, for every LSN in the range. | The returned page LSN is at or below the ask and equals `replay_until`'s. | A newer or older page is returned. |
| R05 | G3; reader at Lsn(0); flush; read page 1 at `b`, then at `c`. | Zeros with page LSN 0; then row 3 applied. | `TooOld` at `b`. |
| R06 | G3; reader at `b`; flush; read page 0 at `a`. | `TooOld { oldest: b }`; no gap is logged, because `a` is below the promise. | The read succeeds, or a gap is logged for a read below the promise. |
| R07 | As R03; `drop_index_entry` on one entry; read every LSN. | Reads needing it are `TooOld`; none returns an older page. | A stale page is returned. |
| R08 | An old read with `cache_pages` large. | `cached_pages` is unchanged. | The old image is cached. |
| R09 | Flip a byte in a synced entry after the log was read; read through it. | `Corruption { Page }`; `version_state` shows the log marked for a rebuild. | The read returns `TooOld`, or nothing is marked. |
| R10 | `PreReadIo` hook: read the generation's reader count inside the hook and after. | 1, then 0. | The count is never taken. |
| R11 | G3; reader at Lsn(0); flush; reopen; read page 0 at `b` with no flush first. | Exact. | The first read does not read the log. |
| R12 | The same log through the real store and the fake; 50 LSNs. | The same bytes and page LSNs. | Either implementation differs. |
| R13 | As R11, with `cache_pages` 0. Count the reads of the page file during the old read. | None: the entry served it. | The newest image is read first. |
| R14 | A page whose newest image is at 40, a promise at 10, and entries `[10, 20)` and `[30, 40)`: the entry for `[20, 30)` is missing. Read at 25. | `TooOld { oldest }`, and `pagestore_version_gap` is logged. | The read returns the page as of 20, or never returns. |
| R15 | No promise. Records are ingested and flushed past `at`. A page last changed before `at`; read it at `at`, below `materialized`. | Served exactly from the newest image. No `TooOld`. | Every read below `servable` is refused. |
| R16 | A reader at Lsn(0); a flush, so an entry covers `at`. Release the reader. Before housekeeping persists that, read at `at`, now below `servable`. | Served exactly from the entry: below the promise a read is refused only when nothing can answer it. | The read is refused although the entry is there. |

### 13.9 Compaction

Store tests (Task 8).

| # | Setup and action | Expected | Must fail when |
|---|---|---|---|
| M01 | GH with a reader; reclaimable below the threshold. | The file is unchanged. | Compaction runs early. |
| M02 | GH with a reader at Lsn(0), flushed to the end. | After compaction page 0 has one entry with all records, the latest promise record is present, the live file is the next generation, the old one is deleted; every read is exact. | More than one entry survives, or a read differs. |
| M03 | A kept set of 24 MiB; `compact_step_bytes` 8 MiB; call `flush` three times, reading between calls. | Three steps; reads are exact throughout; appends still land. | One call does it all, or a read fails mid-way. |
| M04 | `PreSwap` hook holds the compaction; append; release the hook. | The appended entry is in the new generation after the swap. | The tail is lost. |
| M05 | `PreReadIo` hook holds a reader on the old generation while a compaction completes; the reader finishes; housekeeping runs. | The reader finishes with a valid entry; the old file is still there while the reader holds it and is gone after the housekeeping. | The file is deleted under the reader, or is never deleted. |
| M06 | The device fails a write in the write step. | The index, generation and files are as before, without the temp file; the event is logged; the flush succeeded. | The scope's flush is failed, or the temp file is left. |
| M07 | Cut inside the compaction, at every operation; reopen. | The live generation is complete; every read at or above the promise is exact or `TooOld`. | An incomplete generation is live. |
| M08 | Detach during the write step; wait for the step to end. | No panic; no file and no state remain. | A step uses the gone scope, or leaves its temp file. |
| M09 | A scope whose flush has failed. | Compaction is skipped. | It runs. |
| M10 | A rebuild retires the generation while a compaction is alive (the `PreSwap` hook fires the retirement before the swap). | The swap observes the cancellation, removes its temp file, and the retired file is deleted after its readers. | The file is deleted under a live compaction. |

### 13.10 Crash consistency

`CutDevice` (Task 9).

| # | Setup and action | Expected | Must fail when |
|---|---|---|---|
| K01 | G3 with a reader at Lsn(0). Cut a flush with versions at every operation. After each: reopen. | Catch-up and a flush make every page equal `replay_until`; every read at or above the promise is exact or `TooOld`; no read is older than asked. | Any cut breaks one of the three. |
| K02 | The 240-seed soak with a floor registered. | The same three. | A seed fails. |
| K03 | Cut a compaction at every operation; reopen. | Reads exact or `TooOld`. | A cut breaks it. |
| K04 | Cut inside a standalone promise append; reopen. | The previous promise holds; reads at or above it are exact or `TooOld`. | A read is older than asked. |
| K05 | Cut inside the version append; reopen; flush; read. | Exact. | The torn entry is indexed. |

### 13.11 Concurrency, device, cost, statistics

Task 10.

| # | Setup and action | Expected | Must fail when |
|---|---|---|---|
| X01 | `PostDecide` hook holds a flush; register a floor from another thread; release. | The registration waits for the batch and is then accepted or refused by the promise the batch leaves; the reader's first read is exact. | The reader is accepted during the batch and then reads below the promise. |
| X02 | Two flushes of one scope and an old reader, on three threads. | No entry is lost; reads are exact or `TooOld`. | A gap appears. |
| X03 | Four threads of old reads against appends and compactions for two seconds. | No panic; every read exact or `TooOld`. | Any other outcome. |
| X04 | The real-device suite: a batch with versions, an old read, a compaction. | Exact. | Unaligned I/O fails. |
| X05 | GH with a reader: bytes written to the version file. | At most ten entries of three blocks, plus the promise record; after compaction one entry. | More is written. |
| X06 | The same without a reader. | Zero version bytes. | Any is written. |
| X07 | Run P09 and M02 in a store that was never started; read the statistics. | `version_stats` shows the cut-off and the compaction. `ScopeStats` shows entries, bytes, readers and the promise, each matching what happened. | A counter is off, or is zero without `start`. |
| X08 | A hot page with a reader at Lsn(0), flushed until the entry is large; one old read of it. | `version_stats().read_bytes` grows by the entry's full size for that read. | The counter is absent, or under-reports. |

### 13.12 Outside the page store

| # | Setup and action | Expected | Must fail when |
|---|---|---|---|
| B01 | A buffer pool in follower role gets `TooOld` on a miss. | The error is returned; no second read at the durable LSN. | The retry runs for a follower. |
| B02 | A pool in leader role gets `TooOld` once. | One retry at the durable LSN, as today. | The leader's retry is removed. |

---

## 14. Tasks

Each task is one or more commits. The order inside a task is always:
write its tests and see them fail, write the code, see them pass, run the
mutation in the "must fail when" column once, run the workspace tests and
clippy, commit.

| Task | What | Tests first | Notes |
|---|---|---|---|
| 0 | **Buffer pool: the `TooOld` retry is leader-only.** Add a role to the pool's construction, honored by both miss paths, `page` and `page_exclusive`. | B01, B02 | In `cascade-bpm`. Small, and it removes a hazard that is already in the code. |
| 1 | **Contract.** `release_read_floor`, `read_floor_holders`, `ReaderFloor`; the refusal; the fake's history; `oldest_readable_lsn` names the materialized LSN with no floor. Update the fake and the three test wrappers (`Eager` in this crate's
conformance test, `CountingSource` and `TooOldFirst` in the pool tests). | C01–C04 and C08 in `page_source_floors_suite`, on both stores; C05 in `page_versions_suite`, on the fake | A contract change (architecture Rule 9): the suite changes in the same commit. In `a_read_as_of_an_older_lsn_serves_that_moment_through_the_chain`, the
assertion that names the ingested LSN becomes one naming the materialized
LSN, and moves below that test's flush (at its old place nothing has been
flushed and the materialized LSN is 0). |
| 2 | **Pure logic and the harness.** The entry and promise-record codec, names, validation bounds, the walk over blocks, the merge plan, released and mergeable bytes, the cap threshold, the trigger, and the promise module (D19). Also the harness the later tasks' tests need: `replay_until`, `CountingDevice`, the raw fabrication handle, the `PumpRt` sleep recording, and the four hook points. | F01–F18, P01 | No I/O and no async in the product code. The harness additions are test code with their own checks (a `replay_until` self-test against a hand-built page). |
| 3 | **First use: the walk.** Reading a log when a scope first needs it, generations, the orphan sweep (all file kinds), detach, torn tail and damage, with `version_state` and the test-only `ensure_version_log` trigger. Logs are fabricated through the raw device handle; the store appends nothing yet. | L01, L04–L08, L10 | `remove_scope_files` learns the third kind of file, and the orphan sweep enumerates it. L07 ends at the retired generation: its effect on the promise is P21, its effect on the next append is L13 (Task 6, after a floor is registered). |
| 4 | **The promise in the store.** The scope's fields, the store's use of the promise module, the registration's wait, damage's effect on the promise, the clock without a system-clock fallback. | P02–P04, L02, P21, P22, C06 | State only, plus L02's registration: registering is what triggers the scope's first-use walk, which this task's `ensure_version_log` also exercises. Nothing writes entries yet, so no case here looks at one. |
| 5 | **Write path, and retire R4.** Entries in `write_batch`, the three-field identity, failure, promise records riding with entries. Delete R4's cap and its three tests. | W01–W13, L09, L11, L12, P05, P16, P17, P27 | R4 goes in the same commit as the entries, so floors are never unprotected. |
| 6 | **Read path.** | R01–R16, L03, L13, P06, and C05 on the real store | The real store joins `page_versions_suite`. |
| 7 | **Persistence, grace, cap, report.** Housekeeping, the cut-off, the 80% event, the materializer's deadlines. | P07, P08, P10–P13, P18, P19, P23–P26, C07 | `maintain` is the tail of `flush` and a fifth class in the materializer's pick, which says whether it named a flush or housekeeping. Both timed parks learn to race their wakers. |
| 8 | **Compaction.** | M01–M10, P09, P14, P15, P20, P28 | |
| 9 | **Crash.** The cut sweep and the soak with versions. | K01–K05 | Extends the existing crash suite. |
| 10 | **Concurrency, device, cost, statistics, documents.** | X01–X08 | Documents: this crate's `CONTEXT.md`; storage S9 and §4.5; architecture §4.3's `PageSource` sketch. |

A rule for the order: a case belongs to the first task after which it can
pass, and no task's tests look at something a later task builds. Tasks 3
and 4 therefore assert on `version_state` and on files, not on entries the
store has written.

Not in this work, to track separately:

- **Two lost-wake bugs in the code today.** The scheduler's backoff
  sleep and the materializer's timed park both sleep for the whole
  interval without racing their waker (Section 6.2). They are
  independent of this design and can be fixed on their own now; Task 7
  covers them in case they are not.

- **Records-only continuation entries**, once the write cost is measured.
- **A per-database cap.**
- **The tenant tag.** The page store's background I/O runs with database
  id 0 today, against the workspace invariant that every I/O carries one.
- **The manifest's capacity.** One block holds about 113 scopes; the
  architecture targets 10,000 per node.
- **Document drift.** The architecture names the retired HLD v2 as the
  storage design of record, and the workspace `AI/CONTEXT.md` names the
  deleted `cascade-storage` crate.

---

## 15. Alignment

| Source | What it asks | How this design meets it |
|---|---|---|
| Architecture §2.1, §3.2 | The page store merges the log into pages and serves a page as of an LSN | Responsibility, layer and connections are unchanged. |
| Architecture §2.3, §4.4, §5.2 | A follower fills misses at its applied LSN | The reader protocol (Section 5.3). |
| Architecture §2.4 | 10,000 scopes per node; no task or timer per scope; an idle scope sends nothing | No per-scope task or timer (D18). An idle scope saves nothing. Refreshes are the page client's to batch. |
| Architecture §4.3, D7, §7 | Two page store replicas; the page client routes reads | Promises are per instance (Section 2, Section 5.4). |
| Architecture §6 | Restart depends on lag, not on data size | Logs are read at first use (D14). |
| Architecture §1 Rule 4 | Time is injected | The grace uses the injected clock; the system-clock fallback goes (Section 6.3). |
| Rule 5 | One owner per byte format, with golden tests | The format is in `layout.rs`; F01. |
| Rule 6 | A contract ships a conformance suite and a fake; both pass | Sections 13.1 and 13.4. |
| Rule 9 | Contract changes are reviewed, with their suite; public contract types are `#[non_exhaustive]` | Task 1. `ReaderFloor` carries the attribute; the crate's older structs do not, which predates this design. |
| Appendix A.1, product §4.8 | Formats carry versions; a node keeps writing the old format until the cluster switches | The entry has a version. The manifest does not change, so downgrade costs lagging readers a resync and nothing else. |
| Architecture §8 | Differential, simulation, crash and mode tests | Section 13: the replay oracle, the real-versus-fake comparison, exhaustive cuts and the soak. |
| Product §4.1 | Fewer settings | No on/off setting. The six settings are limits with defaults. |
| Product §4.1 | Bounded and visible retention | The cap, the holders report and the 80% event. A limit per database is deferred. |
| Product §4.2, §4.4; S11, S21 | One key per scope; every copy is unreadable after a drop | One file per scope; the reserved fields; detach removes every version file. |
| Product §4.3 | Read replicas add no load on the leader | Unchanged by this design. |
| Product §4.4 | One database's spike does not slow another | The cap is per scope. The extra sync per batch and the compaction swap's bounded tail copy are under the store-wide flush gate, costs this design adds to an existing limit (the background design's L1). |
| Product §4.5 | Copy-on-write branches | Out of scope, stated (Section 2). |
| Storage §4.5 promise 5 | Below `oldest_readable_lsn` a request succeeds if the store holds a version old enough | A read is refused only when nothing can answer it (Section 8) |
| S9, S16, S17, S18, S19 | Exact as-of; mini-transaction boundaries; page LSN; ids never reused; failed syncs are permanent | Sections 5.2, 5.3 rule 6, 7, 9.4, 7. |

---

## 16. Review record

**v0.1 to v0.2** (the review of 2026-12-12): entries follow the store's own
promise, not the registered readers; floors are refused below the promise;
the read has a continuity check; a page's first overwrite is saved;
compaction merges; detach removes version files; the format has alignment,
an end LSN and reserved bytes; compaction uses generations and no gate.

**v0.2 to v0.3** (the review against the architecture and product
definition):

| # | v0.2 | v0.3 |
|---|---|---|
| A1 | Assumed one page store | Promises, floors and logs are per instance; the page client's duties are listed |
| A2 | Silent on branches | Out of scope, with the reason |
| A3 | `open` reads every version log | Logs are read at first use |
| A4 | The promise lives in a version 2 manifest | A promise record in the scope's own log; the manifest does not change |
| A5 | An on/off setting | None |
| A6 | No version number in the entry; nothing on downgrade | Both |
| A7 | No reader protocol, `ReaderId` rules, or page client duties | Section 5 |
| A8 | Not said when floors take a gate, when a raise is persisted, what a failed append does, or what a bad entry returns | Sections 6 to 8 |
| A9 | Compaction in one pass on the materializer | Bounded steps |
| A10 | A limit per store, an event after the cut | Also a holders report and a warning at 80% |
| A11 | 29 test titles | 95 cases with the mutation each must catch (Section 13), before the tasks |
| A12 | Eight steps | Eleven tasks, each with its tests first |

**v0.3 to v0.4** (an independent review by a reviewer with no access to the
author's reasoning; every finding was verified against the code or
re-derived before being applied):

| # | Severity | v0.3 | v0.4 |
|---|---|---|---|
| N1 | Blocking | Entries packed back to back, and the next append starting where a failed one began. The device writes only whole aligned blocks, so the next append could not start there. Worse, an append's zero padding stopped the walk, which then found the next append's first entry and declared every healthy log damaged. | Every entry starts on a block boundary and fills whole blocks (D20). A zero block is the end of the log. Damage retires the generation. |
| N2 | Blocking | A floor was registered under the state lock only, judged against the materialized LSN. A flush that had already decided to write no entry then overwrote pages past the accepted floor. | `set_read_floor` takes the flush gate (D9). |
| N3 | Blocking | Compaction's write step holds no gate, so a detach could remove the scope's files and the step could then recreate one or fail on a vanished handle. | Each step re-checks after its I/O and removes its own temp file. Housekeeping's append takes the flush gate. |
| N4 | Blocking | Entries followed the promise in memory. A raise not yet written let an overwrite skip its entry, and a crash then broke the promise on disk. A flush touching no page could also move `materialized` past a promise never written. | Entries follow the durable promise (Section 6.1). The first promise is durable before it is relied on. |
| N5 | Should-fix | "Both floor calls take only the state lock", although registration reads the log | Stated per call (Section 5.1) |
| N6 | Should-fix | No upper bound on a floor: a lag that underflows, and a promise that locks other readers out | A floor above the ingested LSN is recorded as the ingested LSN |
| N7 | Should-fix | No trigger for deleting a retired generation; M05 named the wrong hook | Section 9.4; M05 corrected |
| N8 | Should-fix | F13's explanation contradicted its answer | Corrected |
| N9 | Should-fix | `ReaderFloor` not `#[non_exhaustive]` | Added |
| N10 | Should-fix | The entry claimed to keep records' group-end flags; the chain does not keep them | Frames are re-encoded (Section 11) |
| N11 | Nit | P01 drove a whole store per event sequence | The promise rules are a pure module (D19); P01 drives it |
| N12 | Nit | Leftover "versions on"; "four test implementations"; a scan bound that did not bound | Corrected; the bound is a cost bound only |

The test design grew from 95 to 100 cases: C08, L12, P17 to P19.

**v0.4 to v0.5** (a second independent review; every finding was verified
against the design and the code before being applied):

| # | Severity | v0.4 | v0.5 |
|---|---|---|---|
| O1 | Blocking | Compaction merged a page's entries by concatenating their records. A leftover overlaps the retries of its batch, so the merged entry repeated records, put them out of order, and ended below its last record. | The merge appends only records that end above what it already has (Section 10.2). An entry's records must ascend and lie within its range (Section 11). |
| O2 | Blocking | An entry's `len` was bounded by one batch's chain bound. A merged entry spans many batches and would be rejected by the store's own check. | The bound is the file and twice the cap. |
| O3 | Should-fix | "The index decides, without reading the newest image", but the path began "when the newest image's page LSN is above `at_lsn`", which needs the image | The path is stated around coverage: an entry that covers `at_lsn` serves the read; a read that nothing covers takes today's path; a gap is `TooOld` (Section 8) |
| O4 | Should-fix | The materializer parks with no timer; nothing said the new deadlines wake it. Two timing tests passed on the rig anyway | Every time-based housekeeping names its deadline; the rig records requested sleeps and the tests assert them |
| O5 | Should-fix | The clamp of a floor above the ingested LSN was stated ambiguously, and C08 failed when pages were pending | `F' = min(F, ingested)` is defined once; C08 states its precondition |
| O6 | Nit | `old < new` was required of promise records too | Page entries only |
| O7 | Nit | A retired generation's promise record still counted as `persisted` | `persisted` becomes `None` on damage |

The test design grew from 100 to 105 cases: F17, F18, P20, R13 and R14.

**v0.5 to v0.6** (a third independent review; every finding was verified
before being applied):

| # | Severity | v0.5 | v0.6 |
|---|---|---|---|
| Q1 | Blocking | Fourteen cases were filed under tasks where they could not pass: they needed the write path, the read path or compaction, which came later. Doing those tasks test-first would have left the tree red | Tasks reordered (write path, read path, then persistence, then compaction), every case assigned to the first task after which it can pass, and a `version_state` hook so early tasks assert on state |
| Q2 | Should-fix | P05 expected no entry writes after the last reader left. The durable promise still requires them until the record saying so is on disk | P05 states both halves |
| Q3 | Should-fix | A damaged log dropped floors and `persisted`, but not the phantom | The phantom is dropped too (P21) |
| Q4 | Should-fix | P10 asked for F13's byte-sized geometry, which the store's minimum cap and block alignment rule out | P10 has a store-scale geometry |
| Q5 | Should-fix | P07 did not say what establishes the phantom before the timer is expected | Stated |
| Q6 | Should-fix | The cap never said which bytes it counts | It counts what compaction cannot reclaim (Section 6.4) |
| Q7 | Nit | The crash table said no read selects a leftover; the read path selects any covering entry, and that is exact | Corrected |

The test design grew from 105 to 110 cases: L13, P21, P22, W11 and W12.

**v0.6 to v0.7** (a fourth independent review; every finding was verified
against the design and the code before being applied):

| # | Severity | v0.6 | v0.7 |
|---|---|---|---|
| T1 | Blocking | Task 6 had the real store join C07, which needs the cap, and R09, which needs the rebuild: both are Task 7 | C07 joins the real store in Task 7. R09 stops at the mark; P23 covers the rebuild |
| T2 | Blocking | Housekeeping named deadlines up to 60 s in a park that, in the code, sleeps without racing its waker. An urgent scope would wait up to 60 s | A timed park races the timer against the waker, for the materializer and for the scheduler (Section 6.2, P25) |
| T3 | Should-fix | The cap had a step that could never run, no rule for the case with no floor, and did not say whether mergeable images count | One reachable rule, a stated no-floor case, raw sizes (Section 6.4) |
| T4 | Should-fix | P21's precondition could not be reached in Task 4 | P21 is a single walk in Task 4; P24 covers a later rebuild in Task 7 |
| T5 | Should-fix | Housekeeping ran through `flush`, whose `Clean` result makes the materializer sleep one cadence tick, so every compaction step would be followed by a sleep | Housekeeping is `maintain`, called directly for housekeeping (Section 10, P20) |
| T6 | Nit | The grace ran from `open` in two places and from `start` in two | From `start`, everywhere |

The test design grew from 110 to 113 cases: P23, P24 and P25.

**v0.7 to v0.8** (a fifth independent review; every finding was verified
against the design and the code before being applied):

| # | Severity | v0.7 | v0.8 |
|---|---|---|---|
| U1 | Blocking | C07 needed a cut-off on the fake, which has no cap, and neither suite's harness can set one | C07 is a store test, after P09. C06 is a store test too, since neither suite's store has records that are ingested and not flushed |
| U2 | Should-fix | The read path refused every read below the promise. Promise 5 of the storage design lets such a read succeed when the store holds a version old enough, and a leader with a stale durable LSN relies on it | Refused only when nothing can answer (Section 8, R15, R16) |
| U3 | Should-fix | Three counters lived in the background state, which is all zeros before `start` | `version_stats()` on the store |
| U4 | Should-fix | C05 expected `replay_until`, which the contract crate cannot use | Expected pages come from the toy redo |
| U5 | Should-fix | A compaction step bounded by bytes could make no progress on a larger merged entry | A step writes whole entries and always at least one |
| U6 | Should-fix | `version_bytes` and `version_entries` were not defined | Defined (Section 12.2) |
| U7 | Nit | Task 0 said "its miss path"; there are two. An existing assertion and one event were not mentioned | Both paths; the assertion and the event are named |

The test design grew from 113 to 115 cases: R15 and R16.

**v0.8 to v0.9** (a sixth independent review; every finding was verified
against the design and the code before being applied):

| # | Severity | v0.8 | v0.9 |
|---|---|---|---|
| V1 | Blocking | C07, moved to Task 7 in the round before, was written to run after P09 and its compaction, which are Task 8 | C07 runs after P10's cut-off, which is Task 7 |
| V2 | Should-fix | Task 1 listed C05 on the real store; Section 13.4 has it join the real store in Task 6 | Task 1 has C05 on the fake only; Task 6 adds the real store |
| V3 | Should-fix | The phantom needed a clock a never-started store does not have, and three sections disagreed on when it is set and dropped | `phantom: Option<Lsn>` with a store-wide `started_at`; set by a walk, dropped by expiry, a cap raise or damage, never expiring without a clock |
| V4 | Should-fix | Every refusal below the promise logged a missing entry | Logged only at or above the promise |
| V5 | Should-fix | Nothing said what a failed standalone promise append does | It fails the scope's flush; housekeeping then writes nothing more to that log |
| V6 | Nit | "A generation file exists only complete" is true only of compaction's | Both ways a generation begins are stated |
| V7 | Nit | Compaction's write step did not count itself as a reader of the file it copies from | It does (M10) |

The test design grew from 115 to 117 cases: P26 and M10.

**v0.9 to v1.0** (a seventh independent review; every finding was verified
by tracing the rules before being applied):

| # | Severity | v0.9 | v1.0 |
|---|---|---|---|
| W1 | Blocking | P10 asserted a read below the raised promise returns `TooOld` at once, but entries remain until compaction (the round-5 change) | P10 asserts the entries still serve; P09 in Task 8 tests the refusal after compaction, and C07 the refused re-registration |
| W2 | Should-fix | W11 and L13 flushed after a damage walk, which left no promise, so no entry would be written | Both register a floor at the materialized LSN first |
| W3 | Should-fix | The clamp could record a floor below the promise after a crash where the promise is above the ingested LSN | `F' = min(F, max(ingested, servable))`, and `lag_bytes` saturates |
| W4 | Nit | A flush-failed scope still named a promise deadline | It names none (Section 6.2) |

**v1.0 to v1.1** (an eighth independent review, which chose its own
angles; every finding was verified against the design or the code before
being applied):

| # | Severity | v1.0 | v1.1 |
|---|---|---|---|
| X1 | Blocking | Three rules stated `protected` differently: the registration row, the walk, and the law that it never decreases. After a restart, a new reader's registration and the walk's phantom gave two different promises | One rule: `protected = min(floors, phantom)`, and the walk is the one event that may lower it (P27) |
| X2 | Should-fix | Task 3's cases had no first-use trigger inside Task 3: the three triggers are built later | The test-only `ensure_version_log` trigger; L11 moves to Task 5, L09 loses its append half |
| X3 | Should-fix | C06 needed Task 4's promise state | C06 moves to Task 4 |
| X4 | Should-fix | The orphan sweep listed only page and record files, so a scope whose only leftovers were version files was never swept | The sweep enumerates every file kind (L05) |
| X5 | Should-fix | One old read of a hot page costs the whole entry, and no budget, stat or event named it | The cost is stated; `version_read_bytes` counts it (X08) |
| X12 | Nit | Lowering `max_version_bytes` across a restart made every long merged entry invalid (config-dependent `len` bound) | The `len` bound is against the file only |
| X6 | Should-fix | A restarting instance's re-registration storm was unbounded and unpaced | The page client paces re-registrations across the grace window |
| X7 | Nit | The walk's size bound said the cap; the file can be twice that | Twice the cap |
| X8 | Nit | The fifth pick class had no stated priority | After urgent scopes, ahead of materialization (Section 10) |
| X9 | Nit | `read_floor_holders` did not say whether the phantom is listed | It is, as `ReaderId(0)` |
| X10 | Nit | The promise's `durable` collides with the scope's durable LSN in the same file | The code-level name is `kept_lsn` |
| X11 | Nit | P01's event list differed from the module's | One event set (Section 6.6) |

(Two of the review's nit sub-points were stale: Task 0 already names both
miss paths, and Task 1 already names the changed assertion.)

The test design grew from 117 to 119 cases: P27 and X08.

**v1.1 to v1.2** (a ninth independent review; every finding was verified
by tracing the rules before being applied):

| # | Severity | v1.1 | v1.2 |
|---|---|---|---|
| Y1 | Blocking | L02 and L12 were filed in Task 3, but L02's registration half needs Task 4 and L12's flushes are Task 5 | L02 to Task 4, L12 only in Task 5 |
| Y2 | Should-fix | The misclassification paragraph contradicted itself and L06: an append cannot overwrite blocks and still index them | Removed: damage within the scan retires; beyond it, the torn-tail cost is stated |
| Y3 | Should-fix | Compaction's tail copy said "the entries", so a promise record appended after the plan would be dropped with its generation | Verbatim byte copy from the plan point |
| Y4 | Should-fix | A phantom discovered long after `start` was born expired | The grace runs from the later of `start` and the discovering walk (P28) |
| Y5 | Should-fix | The crash row said `open`'s sweep removes a listed scope's temp file; the sweep skips listed scopes | Removed at the log's next read, or by the sweep if unlisted |
| Y6 | Should-fix | `version_read_bytes` was required and tested but absent from the statistics | In `version_stats()` |
| Y7 | Nit | "Indexes before the doublewrite" disagreed with the publish-after-install order | One order, both read states exact |
| Y8 | Nit | Task 1's assertion change pinned a value before any flush | The assertion moves below the flush |
| Y9 | Nit | "The promise is lowered" on damage; damage raises it | Wording |
| Y10 | Nit | GH could not reach cap scale; P09's "usage" was ambiguous | Fixture loops bounded in bytes; the measure is the live file |
| Y11 | Nit | `ReaderId(0)` for the phantom could collide with a real reader | Reserved; registration refused |
| Y12 | Nit | The `len` bound against the cap made a lowered cap abandon healthy logs | Bound against the file only |
| Y13 | Nit | A never-started store's cut-off raise had no persist path | Eager persistence at the flush tail (W13) |
| Y14 | Nit | Review-record accuracy: L09's text and the implementor names | Corrected and named |

The test design grew from 118 to 121 cases: P28, W13.

---

**v1.2 to v1.3** (a tenth independent review; every finding was verified
against the design and the code before being applied):

| # | Severity | v1.2 | v1.3 |
|---|---|---|---|
| Z1 | Blocking | P27 was filed in Task 4, but its setup needs lawful flushes that save entries: the write path, Task 5 (and R4 still stands in Task 4's tree) | P27 moves to Task 5 |
| Z2 | Should-fix | L09 sat in Task 5 and Task 6 with a read-path assertion | Task 5 only, trimmed to the index assertion; L03 covers the append-and-read |
| Z3 | Should-fix | "Before the first batch that would append" was circular: whether a batch appends is learned from the read | Every flush reads an unread log first, before deciding anything |
| Z4 | Should-fix | The swap's tail copy was unbounded I/O under the store-wide flush gate | Postponed when the tail exceeds `compact_step_bytes` |
| Z5 | Should-fix | The re-registration wave's aggregate walk cost was unbudgeted, and a hot scope's early walk could cut its follower off | Hot scopes first, pacing within the grace, the per-scope cap bounds each walk |
| Z6 | Nit | Two names for the read-amplification counter | `version_stats().read_bytes` everywhere |
| Z7 | Nit | `ReaderId(0)` refusal had no error | `Unsupported` |
| Z8 | Nit | `CompactStepBelowBlock` had no stated minimum | One 4 KiB block |
| Z9 | Nit | M10 named a hook that does not exist | `PreSwap` fires the retirement |
| Z10 | Nit | Harness prerequisites belonged to no task | Task 2 builds them |
| Z11 | Nit | A law sentence was false before a scope's log was read | Reads the log first |
| Z12 | Nit | The promise record's position in the append was unstated while L12 pinned it | After the entries |
| Z13 | Nit | Review-record order and growth arithmetic | Chronological; 117 to 119 |


## 17. Alternatives considered

- **Old base, then replay the log at read time.** Feasible for the heap,
  and what a Postgres standby does. Rejected: one lagging reader would pin
  the shared log for every scope on its stream; it needs a second routing
  that must mirror ingest forever; and it costs a segment's records per
  miss.
- **Postgres needs none of this** because a standby owns its pages. Here
  compute owns no pages and asks a separate tier for a page as of an LSN.
- **Images only, no records.** A read between two versions needs the
  records in between.
- **Keep chains back to the floor instead of folding.** A hot page's chain
  grows without bound, against §6.2.
- **The promise in the manifest.** One block for every scope, and a new
  manifest version. See Section 6.2.
- **A separate promise file per scope.** Three syncs per raise, where a
  record in the log costs none when it rides with the entries.
- **Walk every log at `open`.** Breaks the restart budget of architecture
  §6. An index file beside the log can still be added later if the first
  read of a large log turns out to matter.
- **Read every log eagerly in the background after `open`.** It spends the
  walk on scopes that may never be read, on the one materializer task.
- **Entries packed back to back.** Saves under 4 KiB per entry and cannot
  be written with aligned appends. See Section 11.
- **A floor registered under the state lock only.** A batch in progress
  has already decided what to save. See Section 6.1.
- **Concatenating entries when merging.** A leftover overlaps the retries
  of its batch. See Section 10.2.
