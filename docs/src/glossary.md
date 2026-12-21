# Glossary

This glossary gives each thing one name. The code's name follows in
parentheses where it differs; "also" lists other spellings. ADRs win
over the guide and this glossary.

## Straum

- **Straum**: the product, capitalised in prose; `straum` is every
  identifier: binary, crates, role, publication, slot, chart (ADR-0012).
- **Straum SQL**: the `CREATE VIEW` subset that specs and asks use, with
  one spelling per meaning ([Spec](spec.md)). Also "the subset",
  "the notation", "the canon" (ADR-0004).
- **Guide**: the mdBook under `docs/src`, its pages fixed by ADR-0014.
  Also "user guide", "the docs". `llms.txt` lists the pages.
- **ADR**: the settled decisions on one subject in `docs/adr/`
  (ADR-0001).

- **Port**: a trait at the edge of `straum-app` that an outer crate
  implements ([Architecture](design.md#architecture)).
- **Adapter**: a crate between the use cases and the outside:
  `straum-http`, `straum-notation`, `straum-pg`.
- **Client**: a program outside Straum that sends asks over HTTP (ADR-0025).
- **Driver**: a crate with no rule of Straum's: `straum-libpq`,
  `straum-disk`.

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
- **Name** (`Identifier`): the `AS name` of the time, a key or a
  measure, the only way an ask reaches it. Also "output name", "select
  name".
- **Flag**: a command-line option ([Command line](cli.md)); the chart
  calls one a value (`maxLag`).

- **Table** (`straum_domain::Table`): a `schema.table`; PostgreSQL's word is
  relation (`Relation`).
- **Alias** (`Ref::alias`): the `AS name` after a table; asks never see one.

## Keys and joins

- **Key**: a selected column that is not a measure
  ([Keys](spec.md#keys)).
- **Dim column** (`Attribute`): a dim's column a view selects, read
  through the cell's join column at ask time. Also "attribute".
- **Join**: how a view reaches a dim: `INNER JOIN`, `LEFT OUTER JOIN`,
  `EXISTS`, `NOT EXISTS` ([Joining a dim](spec.md#joining-a-dim)).
- **Join column** (`Via::Fact`): the fact column a join reads its key
  from; it keys the cells. Also "via", "join id".
- **Projection** (`Projection`): a dim as Straum holds it: dim key to
  the coded columns of its rows ([Dims](how-it-works.md#dims)).

- **By key** (`ByKey`): a key read from a fact column or its null-ness; the
  guide says key.
- **Null-ness key** (`ByKey::IsNull`): `(e.col IS NULL) AS name`
  ([Null-ness keys](spec.md#null-ness-keys)).
- **Ref** (`Ref`, `RefKind`): a join as the domain holds it: left, inner,
  semi or anti.
- **Chain** (`Via::Attribute`): a join whose key comes from an earlier dim.
- **Join row** (`JoinRow`): one way a cell's joins resolve: the dim row
  found per join, or none.

## Time

- **Time** (`Time`): a view's `buckets(column, widths...) AS name`
  item ([Time](spec.md#time)); its **name** (`Time::name`) is what asks
  group and bound it by, `bucket` in the guide's views.
- **Bucket**: one span of the time column at one width
  ([Cells](how-it-works.md#cells)).
- **Bucket width** (`Width`): a span on a grid from the epoch, written
  in its largest unit (`1 hour`, `7 days`). The first divides a day.
  Each wider one is a multiple of the one before. Also "grain".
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
  (`Store::advance`). Straum drops the buckets before it and refuses an
  ask that would read them (`AskError::PastRetention`).
- **Wall clock**: how a `timestamp` reads: no zone, printed with a `Z`
  that means nothing ([Time](spec.md#time)).

- **Time column** (`Time::column`): the column the `buckets` item reads.
- **Row width** (`Ask::row_width`): the bucket width an ask answers by
  ([Rows a day or a week apart](asks.md#rows-a-day-or-a-week-apart)).
- **Bucket edge**: a multiple of a bucket width; each ask bound sits on one
  ([Parameters](asks.md#parameters)).

## Measures and cells

- **Measure** (`Measure`): a named aggregate in a view, with an optional
  `FILTER` ([Measures](spec.md#measures)).
- **Cell**: one value of the rollup key, with its row count and a state
  per input column ([Cells](how-it-works.md#cells)).
- **Cell state** (`State`, `StateKind`): what a cell keeps for an input
  column ([What a cell keeps](aggregates.md#what-a-cell-keeps)). The
  kind `Extent` keeps a count per value.
- **Code** (`Codes`): the integer that stands for the value of a key or a
  dim column, so a cell key is a few integers
  ([The store](design.md#the-store)).
- **Merge**: adding the states of the cells an ask reads into one answer
  per group ([Merging](aggregates.md#merging)).
- **Rollup** (`Rollup`): every cell of one fact, per width.
- **Store** (`Store`): every rollup and projection, behind one `RwLock`
  ([The store](design.md#the-store)).

- **Aggregate** (`Aggregate`): the function a measure applies.
- **Input column** (`Aggregate::input`): the column an aggregate reads;
  measures over one column share its state.
- **Cell loop** (`CellLoop`): an ask's pass over its cells, filtering and
  merging them.
- **Distributive**, **algebraic**, **holistic**: what a part keeps to merge
  ([Merging](aggregates.md#merging)).
- **Fraction** (`Fraction`) and **rank**: the `f` of `percentile_disc(f)`
  and the position `ceil(f * n)`
  ([Median and percentiles](aggregates.md#median-and-percentiles)).
- **Sketch**: an approximate summary that merges; Straum has none.
- **Rollup key** (`Fact::rollup_key`): keys, join columns, bucket; the guide
  says "cell key".
- **Bound cells** (`Bound`): a second rollup keyed by dim column values,
  beside the **keyed cells** ([Dims](how-it-works.md#dims)).
- **Pour** (`Bound::pour`): moving keyed cells into the bound cells their
  join rows now resolve to.
- **Overlay** (`Overlay`): a dim key's rows before a change, so bound cells
  drop what those rows joined.

## Asks and answers

- **Ask** (`Ask`): a query and its parameters sent to `POST /ask` or
  `POST /subscribe` ([Asks](asks.md)). `straum-http` calls the parsed
  form `asked`.
- **Query**: an ask's one `SELECT` over a view
  ([The query](asks.md#the-query)).
- **Parameter** (`Literal`): a `$n` value of an ask
  ([Parameters](asks.md#parameters)).
- **Range** (`Ask::from`, `Ask::to`): the `[from, to)` an ask reads; its
  **bounds** are the two conditions on the time (`Ask::bounded`). Tests
  say "window".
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
- **Subscription**: an ask that stays open at `POST /subscribe`. It
  pushes each change of its answer as events
  ([Subscriptions](asks.md#subscriptions)).
- **Feed** (`Feed`): one task for all subscriptions with an equal ask,
  the same parsed `Ask`. It runs the ask once after each commit that
  touched what the ask reads. It sends each client the patch from the
  rows that the client has ([A subscription](design.md#a-subscription)).
- **Event**: one message of a subscription: `rows`, `patch`, `as_of`,
  `error` or `end`. Its `id` is the applied LSN of the rows that the
  client has after it. Not a usage event.
- **Patch**: the event with the rows that changed after the last `rows`
  or `patch` event, in `upsert` and `delete`. A patch after a run of
  spans also upserts the rows of the spans that did not change. A patch
  with no rows gives only a new `id`.
- **as_of** (`Lag::caught_up`): every commit before it is in the answer
  ([The answer](asks.md#the-answer)).
- **Straum-LSN** and **Server-Timing**: response headers
  ([The answer](asks.md#the-answer)).

- **Ask error** (`AskError`): a fault of an ask that reads but does not fit
  its view.
- **Ask syntax** (`AskSyntax`): how the binary reads an ask and words its
  errors for `straum-http`.
- **Literal** (`Literal`): a constant in a `FILTER` or `WHERE`.
- **Condition** (`Condition`): `key =`, `IN`, `IS NULL`; a **filter** is
  conditions joined by `AND`.
- **Comparison** (`MeasureCondition`): `measure op $n` in `HAVING`
  ([HAVING](asks.md#having)).
- **Cover** (`Rollup::cover`): the buckets an ask reads
  ([Answering an ask](how-it-works.md#answering-an-ask)).
- **Limit**: what a `--max-*` flag caps ([straum run](cli.md#straum-run)).
- **Ask turn** (`turns`): a permit to read the store, one for each core.
  With none free, an ask gets 503 busy and a feed skips a run
  ([Answering an ask](design.md#answering-an-ask)). Also "turn".
- **View turn** (`metadata_turns`): a permit to read the views, 2 in all;
  `GET /views`, `GET /llms.txt` and `GET /` take one.
- **Touched** (`Touched`): the buckets of a view that a commit changed, or
  all of it. A feed skips an ask that no commit touched
  ([The store](design.md#the-store)).
- **Span** (`Store::spans`): the buckets of an ask around a touched bucket,
  in its range ([What a run reads](asks.md#what-a-run-reads)).
- **Subscription state** (`State`): the row key and a 128-bit hash of each
  row that a client has ([A subscription](design.md#a-subscription)).
- **Gap**: the wait of 250 ms before a feed looks for a new commit.
- **Straum-Ready**: the `true` or `false` header of `GET /status`
  ([Endpoints](asks.md#endpoints)).
- **Column type** (`ColumnType`): a column's type as the catalog gave it at
  load; a parameter must fit it.
- **Scale**: the digits past the point of a `numeric(p, s)`
  ([Measures](spec.md#measures)).

## Running

- **Start** (`Writer::start`): a new slot, a **load** of each table in
  its snapshot, then the stream
  ([Load once](how-it-works.md#load-once-follow-every-commit)).
  In the **reload mode**, a **load** with no slot, then a **reload
  round** on each interval
  ([The reload mode](how-it-works.md#the-reload-mode)).
- **Fail hard**: a failure ends the process with exit 1. Whatever runs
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
- **Caught up** (`Wal::applied`): the position up to which Straum applied
  every commit, WAL with nothing for Straum included. The lag counts to
  it. In the **reload mode**, the server's insert position read before the
  snapshot of the served store, at or below the applied position.
- **Snapshot** (`Snapshot`, `TransactionSnapshot`): the database at the
  consistent point, which the load reads.
- **Consistent point** (`Snapshot::at`, `Consistency`): where the
  database takes the snapshot and the stream starts. The design page
  writes it L.
- **Stream** (`Stream`): the commits after the consistent point;
  `Following` is where it stands.
- **Reload round** (`Writer::reloading`): a load of every table into
  a new store beside the served store, then a swap. A failed round
  keeps the served store ([A reload round](design.md#a-reload-round)).
- **Reload mode** (`Replication::Reload`, `--reload-every`): Straum
  follows no stream and runs a **reload round** on each interval
  ([The reload mode](how-it-works.md#the-reload-mode)).
- **Commit** (`Commit`): the changes of one transaction, which Straum
  applies whole. "Transaction" only where PostgreSQL's word is needed.
- **Change** (`Change`, `HeapChange`): one insert, update, delete or
  truncate of a spec table.
- **Unfit** (`Change::Unfit`): a change the store can't take, which
  stops Straum ([Following](how-it-works.md#following)).
- **Status** (`Status`): what `GET /status` and `straum status` show;
  not the stream's status report (`StreamThread::report`).

- **Applied** and **committed** (`State::applied`, `Commit::committed`): the
  last commit in the store, and when PostgreSQL committed it.
- **Progress** (`Progress`): what the writer did beside the store, behind its
  own lock.
- **Step** (`Writer::step`): one turn of the writer; a failed one is a
  **failure** and Straum exits.
- **Apply** (`State::apply`): putting a commit into the store under the write
  lock.
- **Apply rate** (`Rate`): commits and changes applied each second, which
  `/status` shows.
- **Source** (`Source`, `Postgres`): the port to PostgreSQL. "Source of
  truth" means PostgreSQL itself.
- **Plain connection** (`Postgres::plain`): a connection beside the
  replication connection
  ([What Straum costs the server](postgresql.md#what-straum-costs-the-server)).
- **WAL retained** (`Wal::retained`): bytes PostgreSQL keeps for the slot
  ([straum status](cli.md#straum-status)).
- **Watchdog** (`SlotGuard`): threads that end the stream when the slot holds
  more than `--max-retained-wal`
  ([What Straum costs the server](postgresql.md#what-straum-costs-the-server)).
- **Memory watch** (`memory.rs`): the thread that ends Straum when memory
  passes `--max-memory` ([straum run](cli.md#straum-run)).
- **Held** (`App::held`): what `GET /views` and `straum views` show
  ([straum views](cli.md#straum-views)).
- **Shell**: `straum shell`, a prompt at a running Straum
  ([straum shell](cli.md#straum-shell)).
- **A view's rows** (`App::rows`): what `GET /views/NAME` and `\rows` print
  ([Endpoints](asks.md#endpoints)).
- **Definition** (`Definition`): a view's `CREATE VIEW` as the spec wrote it
  ([Endpoints](asks.md#endpoints)).
- **Health check**: `/livez` and `/readyz`
  ([Endpoints](asks.md#endpoints)).
- **Health listener** (`Listeners::health`): the port that `--health-listen`
  opens ([Connections](deploy.md#connections)).

## PostgreSQL

- **Setup**: the SQL `straum plan` prints
  ([Setting up PostgreSQL](postgresql.md#1-run-the-setup-sql)).
- **Setup check** (`catalog::check`, `Error::Setup`): the catalog
  compared with the spec at every start and by `straum check`
  ([What Straum checks](postgresql.md#what-straum-checks-at-start)).
  Also "start check", "catalog check".
- **DSN** (`Dsn`): data source name, a libpq connection string as psql
  takes it. It is a URL or `key=value` pairs. libpq completes it from
  its variables, the service file and the password file
  ([Connect](postgresql.md#2-connect)). libpq calls it a `conninfo`.
- **Publication**: holds every spec table on the logical stream
  (`--publication`).
- **Replication slot**: the temporary slot each start creates; "the
  slot" in the guide.
- **Replication** (`Replication`, `--reload-every`): logical decoding,
  or the reload mode. `Reload` reads no WAL: each **reload round**
  reads every table again.
- **LSN** (`Lsn`): log sequence number, a WAL position; a `Wal` reading
  holds `written`, `applied` and `restart`.

- **Problem**: one line of a failed setup check.
- **Role**: the role Straum connects as (`--role`).
- **xid** (`Xid`): a transaction id.
- **Replication connection**: the session that creates the slot and streams.
- **OID** (`Oid`): PostgreSQL's id for a catalog row.
- **Catalog** (`Catalog`): the system tables as the setup check reads them.
- **Old row** (`Change::Update::old`): the row before an update or delete
  ([Following](how-it-works.md#following)).
- **Label** (`EnumLabel`): an enum value's text
  ([Enum columns](spec.md#enum-columns)).
- **Poison value** (`ValueError::at`): a value Straum can't read, such as
  `NaN`; it stops the load or the stream.

## Saved state

- **Save file**: the file that Straum saves its state in: a magic, a
  version, a file id, sections and END
  ([The save file](save-file.md), ADR-0026).
- **Save directory** (`--save-dir`): the directory of the save file of
  `straum run`, which one process at a time holds
  ([The file of straum run](save-file.md#the-file-of-straum-run)).
- **Damaged file**: a save file that breaks a rule of its layout, such
  as a CRC that does not match. `straum inspect` exits with 4
  ([straum inspect](cli.md#straum-inspect)).
- **Unsupported file**: a save file of another version, or with an
  unknown critical tag or flag. It is not damage. `straum inspect` exits
  with 5 ([straum inspect](cli.md#straum-inspect)).
- **Origin** (`Origin`): what the cells come from. It holds the system
  identifier, the timeline, the spec hash, the format fingerprint and a
  hash of each spec table, column and type (ADR-0027).
- **Serve** (`serve`, `Step::Served`): a start of the reload mode
  that takes the store from the save file in place of the first load.
  The save must be younger than the interval on the clock of the
  server. It holds the **snapshot time** of the store
  ([A start in the reload mode](save-file.md#a-start-in-the-reload-mode),
  ADR-0027).

- **File id**: 16 random bytes, new for each save, that start each CRC
  (ADR-0026).
- **Section**: a part of a save file, with a tag, flags and a length
  (ADR-0026).
- **HEADER**: section 0: the LSN, the timeline, the system identifier, the
  spec hash, the schema hash and the format fingerprint (ADR-0026).
- **Schema hash**: a SHA-256 hash of each spec table and its columns, which
  PostgreSQL computes ([The origin](save-file.md#the-origin)).
- **Spec hash**: a SHA-256 hash of the spec as Straum parsed it
  ([The origin](save-file.md#the-origin)).
- **Saved** (`Saved`): the port of `straum-app` that the save file sits
  behind ([A start from the save
  file](save-file.md#a-start-from-the-save-file)).
- **Critical section**: a section that a reader must know; an unknown one
  makes the file unsupported (ADR-0026).
- **Save frame** (`frame` in `straum-disk`): 1 byte to 4 MiB of a section,
  with its own CRC (ADR-0026).
- **END**: the last part of a save file; it lists each section (ADR-0026).

## Testing

- **Reference** (`Reference`): what a test compares an answer with; a
  planted bug must make it fail.
- **Taxi trips**: the yellow trips of the Taxi and Limousine Commission
  (TLC) for January to June 2024 ([Performance](performance.md)); the
  **taxi month** is January. The **warehouse copy** is outside the
  repository.

- **Fake** (`Fake`): a scripted PostgreSQL; `PostgresContainer` is a real
  one in Docker.

## Clashes

| Word | Meanings | Verdict |
| --- | --- | --- |
| key | view key; dim key; cell key; rollup key; row key; `Condition::key` | bare key is a view key; qualify the rest |
| event | a message of a subscription; a usage event, one row of `public.events` that `events` counts | qualify in prose: "usage event" |
| attribute / dim column | code, ADRs / guide | dim column in prose; attribute stays in code |
| level / width | design.md, ADR-0004 / spec.md | level is the cells, width the duration |
| retained | a width kept for a time (`Retention`); WAL retained (`Wal::retained`) | retention is a width's; the slot's bytes are always "WAL retained" |
| frame | the frame of an answer (ADR-0025); a save frame of a save file (`frame` in `straum-disk`, ADR-0026) | bare frame is an answer's; write "save frame" for the other |
