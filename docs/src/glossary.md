# Glossary

This glossary gives each thing one name across the guide, the
architecture decision records (ADRs), the code and its errors. The
code's name follows in parentheses where it differs; "also" lists
spellings still found elsewhere, as in the notes under `research/`.
ADRs win over the guide and this glossary. The clashes at the end are
open.

## Straum

- **Straum**: the product, capitalised in prose; `straum` is every
  identifier: binary, crates, role, publication, slot, chart (ADR-0012).
- **Straum SQL**: the `CREATE VIEW` subset specs and asks are written
  in, one spelling per meaning ([Spec](spec.md)). Also "the subset",
  "the notation", "the canon" (ADR-0004).
- **Guide**: the mdBook under `docs/src`, its pages fixed by ADR-0014.
  Also "user guide", "the docs". `llms.txt` lists the pages.
- **ADR**: the settled decisions on one subject in `docs/adr/`
  (ADR-0001).
- **Port**: a trait at the edge of `straum-app` that an outer crate
  implements; `Source` is the only one
  ([Architecture](design.md#architecture)).
- **Adapter**: a crate between the use cases and the outside:
  `straum-http`, `straum-notation`, and `straum-pg`, which implements
  `Source` ([Architecture](design.md#architecture)).
- **Client**: a program outside Straum that sends asks over HTTP, such
  as a dashboard plugin. It reads `/views` and the frame, and is not a
  crate (ADR-0025).
- **Driver**: a crate that holds no rule of Straum's: `straum-libpq`,
  under `straum-pg`, around libpq, PostgreSQL's own client; and
  `straum-disk`, under the binary, the save file
  ([Architecture](design.md#architecture)).

## Spec

- **Spec** (`Spec`): the file of `CREATE VIEW` statements, and the
  parsed whole ([Spec](spec.md)).
- **View** (`Fact`): one `CREATE VIEW`, the name an ask reads `FROM`;
  never created in PostgreSQL ([Spec](spec.md#synopsis)).
- **Fact table** (`Fact::table`): the table in `FROM`, whose rows the
  view counts ([The tables](spec.md#the-tables)).
- **Dim** (`Dim`): a table a view joins, held as a projection and
  followed like a fact ([Dims](how-it-works.md#dims)). Also "joined
  table", "dimension".
- **Dim key** (`Dim::key`): the dim's columns a join equals; not a view
  key ([Joining a dim](spec.md#joining-a-dim)).
- **Spec table** (`Member`): a fact or a dim, when the role doesn't
  matter; what a load copies and the publication holds. Also "every
  table the spec names".
- **Table** (`straum_domain::Table`): a `schema.table`, written whole
  with an alias; PostgreSQL's word is relation (`Relation`).
- **Alias** (`Ref::alias`): the `AS name` after a table; asks never see
  one.
- **Name** (`Identifier`): the `AS name` of the time, a key or a
  measure, the only way an ask reaches it. Also "output name", "select
  name".
- **Flag**: a command-line option ([Command line](cli.md)); the chart
  calls one a value (`maxLag`).

## Keys and joins

- **Key**: a selected column that is not a measure
  ([Keys](spec.md#keys)).
- **By key** (`ByKey`, `Fact::by_keys`): a key read straight from a
  fact column or its null-ness; the guide says key.
- **Null-ness key** (`ByKey::IsNull`): `(e.col IS NULL) AS name`, a
  boolean key ([Null-ness keys](spec.md#null-ness-keys)).
- **Dim column** (`Attribute`): a dim's column a view selects, read
  through the cell's join column at ask time. Also "attribute".
- **Join**: how a view reaches a dim: `INNER JOIN`, `LEFT OUTER JOIN`,
  `EXISTS`, `NOT EXISTS` ([Joining a dim](spec.md#joining-a-dim)).
- **Ref** (`Ref`, `RefKind`, `RefIndex`, `JoinError`): the join as the
  domain holds it; its kind is left, inner, semi or anti.
- **Join column** (`Via::Fact`): the fact column a join reads its key
  from; it keys the cells. Also "via", "join id".
- **Chain** (`Via::Attribute`): a join whose key comes from a dim joined
  before it.
- **Join row** (`JoinRow`): one way a cell's joins resolve: per join the
  dim row found, or none.
- **Projection** (`Projection`): a dim as Straum holds it: dim key to
  the coded columns of its rows ([Dims](how-it-works.md#dims)).

## Time

- **Time** (`Time`): a view's `buckets(column, widths...) AS name`
  item ([Time](spec.md#time)); its **name** (`Time::name`) is what asks
  group and bound it by, `bucket` in the guide's views.
- **Time column** (`Time::column`): the `timestamptz` or `timestamp`
  the `buckets` item reads.
- **Bucket**: one span of the time column at one width
  ([Cells](how-it-works.md#cells)).
- **Bucket width** (`Width`): a span on a grid from the epoch, written
  in its largest unit (`1 hour`, `7 days`); the first divides a day,
  each wider one is a multiple of the one before. Also "grain".
- **Narrowest width** (`Time::width`): the first width `buckets`
  lists, the one each row goes in; the rest are the **wider widths**
  (`Time::wider`). Also "finest", "the `date_bin` width", as PostgreSQL
  writes the item as `date_bin` at it.
- **Level** (`Level`): the cells of one width
  ([The store](design.md#the-store)).
- **Retention** (`Retention`): a width kept for a time, written
  `keep('1 hour', '14 days')` in `buckets`; the second string is its
  **duration** (`Retention::kept_for`) ([Keeping a width for a
  time](spec.md#keeping-a-width-for-a-time)). Also "kept width".
- **Horizon** (`kept_from`): where a retained width's buckets start:
  PostgreSQL's time less the duration, floored to the next wider width
  (`Store::advance`). Buckets before it are dropped; an ask that would
  read them is refused (`AskError::PastRetention`).
- **Row width** (`Ask::row_width`, `AskKey::WiderBucket`): the bucket
  width an ask answers by: the narrowest for the time's name, or the
  wider one `buckets(bucket, '1 day')` names ([Rows a day or a week
  apart](asks.md#rows-a-day-or-a-week-apart)).
- **Bucket edge**: a multiple of a bucket width; each bound an ask
  writes sits on one of its row width ([Parameters](asks.md#parameters)).
- **Wall clock**: how a `timestamp` reads: no zone, printed with a `Z`
  that means nothing ([Time](spec.md#time)).

## Measures and cells

- **Measure** (`Measure`): a named aggregate in a view, with an optional
  `FILTER` ([Measures](spec.md#measures)).
- **Aggregate** (`Aggregate`): the function a measure applies; its
  argument is the walker's "aggregated column".
- **Input column** (`Aggregate::input`, `Input`, `Reads`): the column
  an aggregate reads; measures over one column share its state.
- **Cell**: one value of the rollup key, with its row count and a state
  per input column ([Cells](how-it-works.md#cells)).
- **Cell state** (`State`, `StateKind`): what a cell keeps for an input
  column ([What a cell keeps](aggregates.md#what-a-cell-keeps)). The
  kind `Extent` keeps a count per value.
- **Code** (`Codes`): the integer a key's or a dim column's value is
  held as, so a cell key is a few integers
  ([The store](design.md#the-store)).
- **Merge**: adding the states of the cells an ask reads into one answer
  per group ([Merging](aggregates.md#merging)).
- **Cell loop** (`CellLoop`): an ask's pass over its cells, filtering
  and merging them.
- **Distributive**, **algebraic**, **holistic**: what a part keeps to
  merge ([Merging](aggregates.md#merging)).
- **Fraction** (`Fraction`) and **rank**: the `f` of
  `percentile_disc(f)` and the position `ceil(f * n)` it answers
  ([Median and percentiles](aggregates.md#median-and-percentiles)).
- **Sketch**: an approximate summary that merges; Straum has none.
- **Rollup** (`Rollup`): every cell of one fact, per width.
- **Rollup key** (`Fact::rollup_key`): by keys, join columns, bucket.
  The guide says "cell key".
- **Bound cells** (`Bound`): a second rollup keyed by dim columns'
  values, beside the **keyed cells** (`Read::Keyed`)
  ([Dims](how-it-works.md#dims)).
- **Pour** (`Bound::pour`): moving a keyed bucket's cells into the bound
  cells its join rows resolve to now.
- **Overlay** (`Overlay`): a dim key's rows before a change, read so
  bound cells drop what those rows joined.
- **Store** (`Store`): every rollup and projection, behind one `RwLock`
  ([The store](design.md#the-store)).

## Asks and answers

- **Ask** (`Ask`): a query and its parameters sent to `POST /ask` or
  `POST /subscribe` ([Asks](asks.md)). `straum-http` calls the parsed
  form `asked`.
- **Query**: an ask's one `SELECT` over a view
  ([The query](asks.md#the-query)).
- **Ask error** (`AskError`): one thing wrong with an ask that read but
  doesn't fit its view; data in the domain, worded by
  `describe_ask_error` in `straum-notation`.
- **Ask syntax** (`AskSyntax`): what the binary hands `straum-http`:
  how to read an ask (`ReadAsk`) and how to word its errors.
- **Parameter** (`Literal`): a `$n` value of an ask
  ([Parameters](asks.md#parameters)).
- **Literal** (`Literal`): a constant in a spec's `FILTER` or `WHERE`.
- **Condition** (`Condition`, `ConditionCheck`, `JoinCheck`): `key =`,
  `IN`, `IS NULL`; a **filter** is conditions joined by `AND`.
- **Comparison** (`MeasureCondition`): `measure op $n` in `HAVING`
  ([HAVING](asks.md#having)).
- **Range** (`Ask::from`, `Ask::to`): the `[from, to)` an ask reads; its
  **bounds** are the two conditions on the time (`Ask::bounded`). Tests
  say "window".
- **Cover** (`Rollup::cover`): the buckets an ask reads, widest in the
  middle ([Answering an ask](how-it-works.md#answering-an-ask)).
- **Limit**: what a `--max-*` flag caps
  ([straum run](cli.md#straum-run)); `Limits` holds `--max-lag`,
  `--max-retained-wal` and `--max-stream-memory`.
- **Answer** (`Answer`, `Answered`): `as_of` and rows, as JSON or a
  table ([The answer](asks.md#the-answer)). Also "reply" for the HTTP
  message.
- **Frame**: the columns of an answer, then its rows. Each column has a
  name, a column role and a column type (ADR-0025).
- **Column role**: `time`, `key` or `measure`; what a column of a
  frame is in its view (ADR-0025).
- **Row** (`AnswerRow`): one group of an answer; fact rows and dim rows
  are rows too.
- **Row key**: the keys that the `GROUP BY` of an ask names. The rows of
  an answer are unique and sorted by it
  ([Subscriptions](asks.md#subscriptions)).
- **Ask turn** (`turns`): a permit to read the store, one for each core.
  An ask, `GET /views`, a view's rows, `GET /llms.txt`, the markdown of
  `GET /` and each run of a feed take one. When none is free, an ask gets
  503 busy and a feed skips a run ([Answering an
  ask](design.md#answering-an-ask)). Subscriptions may hold at most half
  of them, at least one. Also "turn".
- **Subscription**: an ask that stays open at `POST /subscribe`. It
  pushes each change of its answer as events
  ([Subscriptions](asks.md#subscriptions)).
- **Feed** (`Feed`): one task for all subscriptions with an equal ask,
  the same parsed `Ask`. It runs the ask once after each commit that
  touched what the ask reads, and sends each client the patch from the
  rows that it has ([A subscription](design.md#a-subscription)).
- **Touched** (`Touched`, `Since::Same`): what the changes of a commit
  changed of a view: the start of the `date_bin` bucket of each fact row
  that came or went, or all of the view. A feed skips the run of an ask
  that no commit touched ([The store](design.md#the-store)).
- **Span** (`Store::spans`, `Since::Part`): the bucket of the rows of an
  ask around a touched bucket, in the range of the ask. Spans that meet
  are one span. A feed runs an ask by the time with both ends only on its
  spans ([What a run reads](asks.md#what-a-run-reads)).
- **Event**: one message of a subscription: `rows`, `patch`, `as_of`,
  `error` or `end`. Its `id` is the applied LSN of the rows that the
  client has after it. Not a usage event.
- **Patch**: the event with the rows that changed after the last `rows`
  or `patch` event, in `upsert` and `delete`. A patch after a run of
  spans also upserts the rows of the spans that did not change. A patch
  with no rows gives only a new `id`.
- **Subscription state** (`State`): the row key and a 128-bit hash of
  each row that a client of a feed has. Clients at one LSN share one
  state. It holds no rows ([A subscription](design.md#a-subscription)).
- **Gap**: the wait of 250 ms before a feed looks for a new commit again
  ([A subscription](design.md#a-subscription)).
- **as_of** (`Lag::caught_up`): every commit before it is in the answer
  ([The answer](asks.md#the-answer)).
- **Straum-LSN** and **Server-Timing**: response headers
  ([The answer](asks.md#the-answer)).
- **Straum-Ready**: the response header of `GET /status`, `true` or
  `false`, as `/readyz` says ([Endpoints](asks.md#endpoints)).
- **Column type** (`ColumnType`): a column's type as the catalog gave it
  at load; a parameter must fit it.
- **Scale**: the digits past the point of a `numeric(p, s)`
  ([Measures](spec.md#measures)).

## Running

- **Start** (`Writer::start`): a new slot, a **load** of each table in
  its snapshot, then the stream
  ([Load once](how-it-works.md#load-once-follow-every-commit)).
  In the **reload mode**, a **load** with no slot, then a **reload
  round** on each interval
  ([The reload mode](how-it-works.md#the-reload-mode)).
- **Fail hard**: a failure ends the process with exit 1; whatever runs
  Straum starts it again, a **restart**, from a new slot, or with no
  slot in the **reload mode** ([States](deploy.md#states)). Straum
  retries in the process only a failed **reload round**.
- **States**: Loading, Ready, Lagging, Exited, Stopping
  ([States](deploy.md#states)); no enum.
- **Ready** (`Status::ready`): every table loaded and lag within
  `--max-lag`; else "not ready" and why.
- **Lag** (`Lag`): time since Straum last caught up with PostgreSQL's
  write-ahead log (WAL) ([States](deploy.md#states)). Also "behind".
  In the **reload mode**, the time since the round of the served store
  started ([Reload mode](deploy.md#reload-mode)).
- **Caught up** (`Wal::applied`): the position every commit up to is
  applied, WAL with nothing for Straum included; the lag counts to it.
  In the **reload mode**, the server's insert position read before the
  snapshot of the served store, at or below the applied position.
- **Snapshot** (`Snapshot`, `TransactionSnapshot`): the database at the
  consistent point, which the load reads.
- **Consistent point** (`Snapshot::at`, `Consistency`): where the
  snapshot is taken and the stream starts. The design page writes it L.
- **Stream** (`Stream`): the commits after the consistent point;
  `Following` is where it stands.
- **Applied** and **committed** (`State::applied`, `Following::applied`,
  `Commit::committed`): the last commit in the store, and when
  PostgreSQL committed it.
- **Progress** (`Progress`): the following, what the writer did beside
  the store, behind its own lock so the status never waits on an ask.
- **Step** (`Writer::step`): one turn of the writer; one that fails is
  a **failure**, after which the writer takes no more and Straum
  exits.
- **Reload round** (`Writer::reloading`): a load of every table into
  a new store beside the served store, then a swap. A failed round
  keeps the served store ([A reload round](design.md#a-reload-round)).
- **Reload mode** (`Replication::Reload`, `--reload-every`): Straum
  follows no stream and runs a **reload round** on each interval
  ([The reload mode](how-it-works.md#the-reload-mode)).
- **Commit** (`Commit`): one transaction's changes, applied whole.
  "Transaction" only where PostgreSQL's word is needed.
- **Change** (`Change`, `HeapChange`): one insert, update, delete or
  truncate of a spec table.
- **Unfit** (`Change::Unfit`): a change the store can't take, which
  stops Straum ([Following](how-it-works.md#following)).
- **Apply** (`State::apply`): putting a commit into the store under the
  write lock.
- **Apply rate** (`Rate`): commits and changes applied each second
  between the last two readings of the server's WAL, which `/status`
  shows.
- **Source** (`Source`, `Postgres`): the port to PostgreSQL. "Source of
  truth" means PostgreSQL itself.
- **Plain connection** (`Postgres::plain`): a connection beside the
  replication connection. One reads the WAL position each second, the
  watchdog has its own, the load another, and the physical stream one
  more for table layouts ([What Straum costs the
  server](postgresql.md#what-straum-costs-the-server)).
- **WAL retained** (`Wal::retained`): bytes PostgreSQL keeps for the
  slot, from where a physical slot was made
  ([straum status](cli.md#straum-status)).
- **Watchdog** (`SlotGuard`, `watchdog.rs`): two threads that end the
  stream when the slot holds more than `--max-retained-wal`, or when
  they get no reading of the slot for too long
  ([What Straum costs the server](postgresql.md#what-straum-costs-the-server)).
- **Memory watch** (`memory.rs`): the thread that reads Straum's
  resident memory, `VmRSS` on Linux or `ps` elsewhere, each second for
  `/status`. It ends Straum when memory passes `--max-memory`, or when
  it can no longer read a figure and `--max-memory` is set
  ([straum run](cli.md#straum-run)).
- **Status** (`Status`): what `GET /status` and `straum status` show;
  not the stream's status report (`StreamThread::report`).
- **Held** (`App::held`): what `GET /views` and `straum views` show
  ([straum views](cli.md#straum-views)).
- **Shell**: `straum shell`, a prompt at a running Straum
  ([straum shell](cli.md#straum-shell)).
- **A view's rows** (`App::rows`): what `GET /views/NAME` and
  `\rows` print ([Endpoints](asks.md#endpoints)).
- **Definition** (`Definition`): a view's `CREATE VIEW` statement as
  the spec wrote it, which `GET /views/NAME/spec` and `\d VIEW` print
  ([Endpoints](asks.md#endpoints)).
- **Health check**: `/livez` and `/readyz`
  ([Endpoints](asks.md#endpoints)).
- **Health listener** (`Listeners::health`): the second port that
  `--health-listen` opens. It serves the health checks and `/status`
  alone, with connections of its own
  ([Connections](deploy.md#connections)).

## PostgreSQL

- **Setup**: the SQL `straum plan` prints
  ([Setting up PostgreSQL](postgresql.md#1-run-the-setup-sql)).
- **Setup check** (`catalog::check`, `Error::Setup`): the catalog
  compared with the spec at every start and by `straum check`
  ([What Straum checks](postgresql.md#what-straum-checks-at-start)).
  Also "start check", "catalog check".
- **Problem**: one line of a failed setup check.
- **Role**: the role Straum connects as (`--role`); unrelated to
  `catalog::Purpose`.
- **DSN** (`Dsn`): data source name, a connection string of libpq's as
  psql takes it: a URL or `key=value` pairs, which libpq completes from
  its variables, the service file and the password file
  ([Connect](postgresql.md#2-connect)). libpq calls it a `conninfo`.
- **Publication**: holds every spec table on the logical stream
  (`--publication`).
- **Replication slot**: the temporary slot each start creates; "the
  slot" in the guide.
- **Replication** (`Replication`, `--wal`, `--reload-every`):
  logical decoding or the physical WAL. `Reload` reads no WAL: each
  **reload round** reads every table again.
- **Physical stream** (`Physical`, `Replay`): the physical WAL turned
  into pgoutput messages
  ([The physical stream](how-it-works.md#the-physical-stream)).
- **Redo point**: where a checkpoint's recovery starts; the first change
  to a page after it carries a **full-page image**.
- **Page state** (`Heap`, `Page`): the rows Straum keeps of each changed
  page since the last redo point.
- **Layout** (`Layout`): how a table's rows lie on its pages.
- **Pipeline** (`wal::pipeline::Pipeline`): records to commits: page
  state, transactions, publisher, decoder ([Start](design.md#start)).
- **WAL record** (`wal::Record`): one WAL entry, written by one
  **resource manager** (`xl_rmid`). One **passed by**
  (`Interest::PassBy`) names only other relation files' pages, and the
  reader skips it unchecked.
- **Block reference** (`Block`): a page a record changes, by **relation
  file** (`RelationFile`) and **block number** (`BlockNumber`).
- **Slot on a page** (`SlotNumber`): a row's place on a heap page; not a
  replication slot.
- **xid** (`TransactionId`, `Xid`): a transaction id; a
  **subtransaction** is a savepoint's own. `xact` is PostgreSQL's word.
- **Running transactions** (`xact::Running`): the `RUNNING_XACTS`
  record.
- **Relcache invalidation** (`Invalidated`): a commit's note that a
  table's catalog entry changed.
- **Varlena** and **TOAST** (The Oversized-Attribute Storage Technique):
  a value with a length header, and the table a long one moves to,
  leaving a pointer. Such a value is **stored out of line**
  (`Drift::OutOfLine`).
- **WAL problem** (`wal::Problem`): WAL Straum can't read; it stops the
  stream.
- **Replication connection**: the session that creates the slot and
  streams; the load reads the slot's snapshot on a plain connection.
- **LSN** (`Lsn`): log sequence number, a WAL position; a `Wal` reading
  holds `written`, `applied` and `restart`.
- **OID** (`Oid`): object identifier, PostgreSQL's id for a catalog row:
  table, type, enum label.
- **Catalog** (`Catalog`, `Class`, `Column`): the system tables as the
  setup check reads them.
- **Old row** (`Change::Update::old`): the row before an update or
  delete ([Following](how-it-works.md#following)).
- **Label** (`EnumLabel`): an enum value's text
  ([Enum columns](spec.md#enum-columns)).
- **Poison value** (`ValueError::at`): a value Straum can't read, such
  as `NaN`; it stops the load or the stream.

## Saved state

- **Save file**: the file that Straum saves its state in: a magic, a
  version, a file id, sections and END
  ([The save file](save-file.md), ADR-0026).
- **File id**: 16 random bytes, new for each save. Each CRC of the save
  file starts with it, so a part from another file fails (ADR-0026).
- **Section**: a part of a save file, with a tag, flags and a length,
  in save frames. The container does not read its payload (ADR-0026).
- **HEADER**: section 0: the LSN, the redo point, the timeline, the
  system identifier, the spec hash, the schema hash and the format
  fingerprint (ADR-0026).
- **Safe redo point** (`wal::redo`, `Postgres::redo`): a checkpoint
  redo point that a resume can stream from for a save at an applied
  LSN. Each transaction open at that LSN got its xid after it
  ([The save file](design.md#the-save-file), ADR-0027).
- **Schema hash**: a SHA-256 hash of each spec table, its file node and
  each column and type, which PostgreSQL computes. HEADER holds it, and
  a start compares it with the server
  ([The origin](save-file.md#the-origin), ADR-0027).
- **Spec hash**: a SHA-256 hash of the spec as Straum parsed it. HEADER
  holds it ([The origin](save-file.md#the-origin)).
- **Save directory** (`--save-dir`): the directory of the save file of
  `straum run`, which one process at a time holds
  ([The file of straum run](save-file.md#the-file-of-straum-run)).
- **Saved** (`Saved`): the port of `straum-app` that the save file sits
  behind: read, write and delete
  ([A start from the save file](save-file.md#a-start-from-the-save-file)).
- **Critical section**: a section that a reader must know. An unknown
  one makes the file unsupported, and Straum loads in full (ADR-0026).
- **Save frame** (`frame` in `straum-disk`): 1 byte to 4 MiB of a
  section, with its own CRC. It is not the frame of an answer
  (ADR-0026).
- **END**: the last part of a save file. It lists each section, and no
  byte follows it (ADR-0026).
- **Damaged file**: a save file that breaks a rule of its layout, such
  as a CRC that does not match. `straum inspect` exits with 4
  ([straum inspect](cli.md#straum-inspect)).
- **Unsupported file**: a save file of another version, or with an
  unknown critical tag or flag. It is not damage. `straum inspect` exits
  with 5 ([straum inspect](cli.md#straum-inspect)).
- **Origin** (`Origin`): what the cells come from: the system
  identifier, the timeline, the spec hash, the format fingerprint and a
  hash of each spec table, column and type (ADR-0027).
- **Resume** (`Start::Resume`, `decide`): a start that takes the cells
  from the save file and streams from the saved redo point. It skips
  each commit at or below the saved LSN. Only the physical stream
  resumes (ADR-0027).
- **Serve** (`serve`, `Step::Served`): a start of the reload mode
  that takes the store from the save file in place of the first load.
  The save must be younger than the interval on the clock of the
  server. It holds the **snapshot time** of the store in place of a
  redo point
  ([A start in the reload mode](save-file.md#a-start-in-the-reload-mode),
  ADR-0027).

## Testing

- **Reference** (`Reference`): what a test compares an answer with; a
  planted bug must make it fail.
- **Fake** (`Fake`): a scripted PostgreSQL; `PostgresContainer` is a
  real one in Docker.
- **Taxi trips**: the yellow trips of the Taxi and Limousine Commission
  (TLC) for January to June 2024 ([Performance](performance.md)); the
  **taxi month** is January. The **warehouse copy** is outside the
  repository.

## Clashes

| Word | Meanings | Verdict |
| --- | --- | --- |
| key | view key; dim key; cell key; rollup key; row key; `Condition::key` | bare key is a view key; qualify the rest |
| event | a message of a subscription; a usage event, one row of `public.events` that `events` counts | qualify in prose: "usage event" |
| attribute / dim column | code, ADRs / guide | dim column in prose; attribute stays in code |
| level / width | design.md, ADR-0004 / spec.md | level is the cells, width the duration |
| retained | a width kept for a time (`Retention`); WAL retained (`Wal::retained`) | retention is a width's; the slot's bytes are always "WAL retained" |
| state | `app::State`; `source::State`; cell state (`State`); running states | qualify in prose |
| the crate for Straum SQL | `straum-notation` | `straum-sql` needs an `ALLOWED` change in `scripts/check-layers.py`; not done |
| frame | the frame of an answer (ADR-0025); a save frame of a save file (`frame` in `straum-disk`, ADR-0026) | bare frame is an answer's; write "save frame" for the other |
| slot | replication slot; a row's slot on a heap page (`SlotNumber`) | qualify: "replication slot", "slot on a page" |
