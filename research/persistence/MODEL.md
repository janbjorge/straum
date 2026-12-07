# A model of a resume from a file

One page to keep track of [PERSISTENCE.md](../PERSISTENCE.md). It
names the parts, the LSNs and the rules. Then a model tried each order
of events and showed which rule stops which failure.

## 1. The parts

```mermaid
flowchart LR
  subgraph PG[PostgreSQL: the source of truth]
    H[commits, each ends at an LSN]
    S[permanent slot:<br/>confirmed_flush in memory,<br/>on disk at each checkpoint]
    W[witness row: a nonce]
    T[systemid and timeline]
  end
  subgraph ST[Straum process]
    C[cells in memory]
    A[applied LSN]
    R[read LSN]
  end
  F[(file: cells + LSN + timeline<br/>+ systemid + nonce + schema)]
  H -- stream from the slot --> R --> A --> C
  C -- save, atomic --> F
  F -- then write the nonce --> W
  A -. confirm only the file's LSN .-> S
  F -- start check --> S & W & T
```

## 2. The LSNs, in order

```text
 restart_lsn <= confirmed_flush <= file LSN <= applied <= read <= server end
 |-- server keeps WAL --|           |-- in the file --|-- in memory only --|
```

- The server keeps WAL from `restart_lsn`, so a resume can read
  everything after the file's LSN.
- After a server crash, `confirmed_flush` goes back to its value at the
  last checkpoint (`slot.c:2330`). It never goes past the file.
- `START_REPLICATION` at the file's LSN starts at
  max(file LSN, `confirmed_flush`) and skips each commit before it
  (`logical.c:631-660`, `snapbuild.c:308`). If `confirmed_flush` is
  past the file, PostgreSQL skips commits with no error. The start
  check does not resume in that case.

## 3. The rules

| Rule | What it says | Stops |
| --- | --- | --- |
| A | Write the cells and their LSN in one atomic file: temp file, `fsync`, rename, `fsync` of the directory. | A file whose cells and LSN do not agree. The model does not have this rule: it saves in one step. |
| B | Confirm to the slot only the LSN of the last file. | Nothing for safety (section 5). With B, a crash gives a resume and not a full load. |
| C1 | Resume only if `confirmed_flush` <= the file's LSN. | Lost commits after a slot that someone made again, or that confirmed past the file. |
| C2 | Resume only if the timeline and the systemid are the file's. | Cells with commits that a failover or a point-in-time restore removed. |
| C3 | Resume only if the witness row holds the file's nonce. | A restore of a disk snapshot, which keeps the timeline and the slot. |
| C4 | Resume only if each table, column and type is as saved. | A schema change while Straum was down. The model does not have this rule. |
| D | Any other case: drop the slot, delete the file, load in full. | Everything else. The full load is the one path of truth. |

## 4. The start

```mermaid
flowchart TD
  S([start]) --> F{file reads whole?<br/>magic, version, checksum, spec hash}
  F -- no --> L
  F -- yes --> SL{slot exists and is valid?}
  SL -- no --> L
  SL -- yes --> CF{"C1: confirmed_flush <= file LSN?"}
  CF -- no --> L
  CF -- yes --> TL{"C2: same systemid and timeline?"}
  TL -- no --> L
  TL -- yes --> WI{"C3: witness nonce = file nonce?"}
  WI -- no --> L
  WI -- yes --> SC{"C4: same tables, columns, types?"}
  SC -- no --> L
  SC -- yes --> RS[resume: cells from the file,<br/>START_REPLICATION at the file LSN]
  L[full load: drop the slot, delete the file,<br/>new slot, COPY every table]
```

## 5. What the model found

A script ran the model on 2026-12-07. The repository does not keep
the script: a property test of `decide` takes its place
(PERSISTENCE.md, section 10.2).
It tries every order of 13 events, with at most 3 commits, 3 files
and 3 timelines. In each state it checks that a Straum that runs holds
exactly the commits that PostgreSQL holds up to its applied LSN.

| Policy | Result | States | Crashes with a file that resume |
| --- | --- | --- | --- |
| All rules | SAFE | 461,952 | 30,177 of 30,177 |
| Without C3 (witness) | BROKEN: disk snapshot restore | 301 | |
| Without B and C1 | BROKEN: slot made again | 15,227 | |
| Without B, with C1 | SAFE | 640,095 | 31,491 of 52,902 (59.5%) |
| Without C1 | BROKEN: slot made again | 14,098 | |
| Without C2 and C3, failover slots | BROKEN: failover | 235 | |
| Without C2 and C3, failover slots and `synchronized_standby_slots` | SAFE | 35,928 | 3,491 of 3,491 |
| Without C3, no disk snapshot restore | SAFE | 22,556 | 1,748 of 1,748 |

What it tells:

- **C1 is the rule for safety. B is the rule for resumes.** Without B,
  Straum confirms what it read. Then each crash after a read past the
  file fails C1, and 40.5% of crashes load in full. With B, each crash
  with a file resumes.
- **C3 is the only rule that catches a restore of a disk snapshot.**
  Without a witness row, the shortest failure is 5 steps:

```text
  1. commit                                       pg=[1] tl=1 slot[none] | straum down | file[none]
  2. start: full load                             pg=[1] tl=1 slot[confirmed=1 on_disk=1] | straum cells=[1] applied=1 read=1 | file[none]
  3. save                                         pg=[1] tl=1 slot[confirmed=1 on_disk=1] | straum cells=[1] applied=1 read=1 | file[lsn=1 tl=1]
  4. restore of a disk snapshot, keeps 0 commits  pg=[] tl=1 slot[confirmed=0 on_disk=0] | straum down | file[lsn=1 tl=1]
  5. start: resume                                pg=[] tl=1 slot[confirmed=0 on_disk=0] | straum cells=[1] applied=1 read=1 | file[lsn=1 tl=1]
```

- **C1 catches a slot that someone made again with the same name.**
  Without it, Straum loses the commit at LSN 1:

```text
  1. start: full load                             pg=[] tl=1 slot[confirmed=0 on_disk=0] | straum cells=[] applied=0 read=0 | file[none]
  2. commit                                       pg=[1] tl=1 slot[confirmed=0 on_disk=0] | straum cells=[] applied=0 read=0 | file[none]
  3. save                                         pg=[1] tl=1 slot[confirmed=0 on_disk=0] | straum cells=[] applied=0 read=0 | file[lsn=0 tl=1]
  4. slot invalidated                             pg=[1] tl=1 slot[confirmed=0 on_disk=0 invalid] | straum down | file[lsn=0 tl=1]
  5. slot made again, same name                   pg=[1] tl=1 slot[confirmed=1 on_disk=1] | straum down | file[lsn=0 tl=1]
  6. commit                                       pg=[1, 2] tl=1 slot[confirmed=1 on_disk=1] | straum down | file[lsn=0 tl=1]
  7. start: resume                                pg=[1, 2] tl=1 slot[confirmed=1 on_disk=1] | straum cells=[] applied=0 read=1 | file[lsn=0 tl=1]
  8. read                                         pg=[1, 2] tl=1 slot[confirmed=1 on_disk=1] | straum cells=[] applied=0 read=2 | file[lsn=0 tl=1]
  9. apply                                        pg=[1, 2] tl=1 slot[confirmed=1 on_disk=1] | straum cells=[2] applied=2 read=2 | file[lsn=0 tl=1]
```

- **With failover slots, C2 is necessary.** The exception is a server
  with `synchronized_standby_slots`. With it, the server does not send
  a commit that the standby does not have. Then a
  failover keeps each commit that Straum read.

## 6. From the model to the code

[PERSISTENCE.md](../PERSISTENCE.md) section 10 puts each rule in the
crates. `can_resume` becomes `decide` in `straum-app`. The events
become a fake `Source` and a fake `Saved`, and a seeded property
test runs them on the real `Writer`.

## 7. What the model leaves out

- One table and one Straum. The model does not have two Straums on one
  slot.
- The model writes the file and the witness row in one step each. A
  crash between them gives a nonce that does not match, so a full
  load.
- C4 (schema), the systemid (same role as the timeline here), the
  physical stream and its page state.
- Commits are whole. pgoutput v1 sends a transaction only at commit.
- `pg_resetwal`. It keeps the systemid and the timeline. Only C3 can
  catch a rollback that it causes.
- The model saves the cells as the list of applied commit ids. The
  check compares those lists, so it catches a lost, extra or changed
  commit.
