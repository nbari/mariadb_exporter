[![Test & Build](https://github.com/nbari/mariadb_exporter/actions/workflows/build.yml/badge.svg)](https://github.com/nbari/mariadb_exporter/actions/workflows/build.yml)
[![codecov](https://codecov.io/gh/nbari/mariadb_exporter/graph/badge.svg?token=LR19CK9679)](https://codecov.io/gh/nbari/mariadb_exporter)
[![Crates.io](https://img.shields.io/crates/v/mariadb_exporter.svg)](https://crates.io/crates/mariadb_exporter)
[![License](https://img.shields.io/crates/l/mariadb_exporter.svg)](LICENSE)

# mariadb_exporter

MariaDB metrics exporter for Prometheus written in Rust.

## Features

* **Modular collectors** – Enable only what you need; heavy/optional collectors stay off by default.
* **Compatibility** – Metric names align with Prometheus `mysqld_exporter` (prefixed `mariadb_`).
* **Lean defaults** – Essential availability, InnoDB, and replication metrics enabled by default; optional collectors opt-in.
* **Low footprint** – Designed to minimize cardinality and avoid expensive scans.
* **Resilient** – Serves `/metrics` (HTTP 200) even when MariaDB is unreachable. During an outage, `mariadb_up` becomes `0`, and DB-dependent metrics are omitted to avoid stale data. Only an overload of the exporter itself is signalled with a status code — see [Scrape concurrency and timeout](#scrape-concurrency-and-timeout).
* **No stale data** – A collector never serves a previous scrape's values as current. If its source becomes unavailable (plugin uninstalled, `performance_schema` table missing, feature disabled, privilege revoked) the series it owned *disappear* instead of freezing. See [Scrape outcomes](#scrape-outcomes).
* **Optional tracing** – OpenTelemetry/OTLP is a default-off Cargo feature. Release binaries keep local logs and `x-request-id`; rebuild with `--features telemetry` for OTLP. See [Optional OpenTelemetry tracing](#optional-opentelemetry-tracing).

## Download or build

Install via Cargo:

```bash
cargo install mariadb_exporter
```

Or grab a prebuilt binary, `.deb`, or `.rpm` from the
[GitHub Releases](https://github.com/nbari/mariadb_exporter/releases) — built for
Linux (`x86_64` and `aarch64`, static musl) and macOS (`x86_64` and `aarch64`).
Container images (`linux/amd64`, `linux/arm64`) are published to `ghcr.io`.

### Version

`mariadb_exporter -V` prints the package version. `mariadb_exporter --version`
also includes the short commit hash and commit date when built from a Git
checkout, and whether the build includes the optional `telemetry` feature:

```text
mariadb_exporter 0.11.1 (8ba707eac 2026-11-28)
telemetry: disabled
```

Crates.io builds include the commit hash recorded by Cargo. A build from
sources without commit metadata prints the package version.

## Usage

### Recommended Setup (Secure)

**Best practice: Use Unix socket with dedicated user**

Create the exporter user with minimal privileges:

```sql
-- Create user for local socket connection only with connection limit
CREATE USER 'exporter'@'localhost' IDENTIFIED BY '' WITH MAX_USER_CONNECTIONS 3;

-- Grant minimal required permissions for all collectors
GRANT SELECT, PROCESS, REPLICATION CLIENT, REPLICA MONITOR ON *.* TO 'exporter'@'localhost';

FLUSH PRIVILEGES;
```

`REPLICA MONITOR` is what `SHOW REPLICA STATUS` asks for since MariaDB 10.5.9; without it
the replication collector publishes nothing, and replica lag with it. An exporter user
created from an earlier version of these instructions lacks it: add it with
`GRANT REPLICA MONITOR ON *.* TO 'exporter'@'localhost'`. `REPLICATION CLIENT`, which the
server lists as `BINLOG MONITOR`, covers the binary log statements.

Run the exporter:

```bash
mariadb_exporter --dsn "mysql:///mysql?socket=/var/run/mysqld/mysqld.sock&user=exporter"
```

**Why this is secure:**
- ✅ No password needed (socket authentication)
- ✅ User restricted to `localhost` only (no network access)
- ✅ Minimal privileges (read-only + monitoring)
- ✅ Connection limit prevents resource exhaustion
- ✅ No exposure to network attacks

### Alternative: TCP Connection

For remote monitoring or testing:

```bash
mariadb_exporter --dsn "mysql://exporter:password@host:3306/mysql"
```

Create user for network access:

```sql
CREATE USER 'exporter'@'%' IDENTIFIED BY 'strong_password_here' WITH MAX_USER_CONNECTIONS 3;
GRANT SELECT, PROCESS, REPLICATION CLIENT, REPLICA MONITOR ON *.* TO 'exporter'@'%';
FLUSH PRIVILEGES;
```

### Common DSN Formats

* **Unix socket (recommended)**: `mysql:///mysql?socket=/var/run/mysqld/mysqld.sock&user=exporter`
* TCP: `mysql://user:password@host:3306/database`
* TLS required: `mysql://user:password@host/mysql?ssl-mode=REQUIRED`
* TLS verify identity: `mysql://user:password@host/mysql?ssl-mode=VERIFY_IDENTITY&ssl-ca=/path/to/ca.pem`

TLS for the MariaDB connection is configured in the DSN (`ssl-mode`, `ssl-ca`,
`ssl-cert`, `ssl-key`). The exporter serves `/metrics` over plain HTTP and has no option
for HTTPS; put a TLS-terminating proxy in front of it if the scrape must be encrypted.

Renewed TLS files are picked up without a restart. Every ten seconds the exporter
compares the files the DSN names with the ones in use: `ssl-cert` and `ssl-key` whenever
the mode uses TLS, `ssl-ca` with `VERIFY_CA` and `VERIFY_IDENTITY`. When they have
changed it opens one connection with the new files, and only if that works do new
connections use them; sessions that are open are left alone.

- Replace a file by renaming a new one over it, as a Kubernetes secret mount or
  cert-manager does. Files that are missing, half written or do not fit together are
  not put into use: the previous ones stay, the log says
  `changed TLS files are not in use` at `ERROR` with the reason, and the next check
  tries again.
- For a change of the authority, put both authorities into the `ssl-ca` file before the
  server changes its certificate, as with any client.
- The connection that tries the new files is one more than the three of the pool. It is
  opened while no scrape runs, so it does not take a session from a collector. A scrape
  that arrives meanwhile waits for it, normally for the milliseconds of a handshake;
  after one second the connection is given up, and tried again when that scrape has
  ended. Only the third attempt in a row is not given up, so that scrapes which follow
  each other without a pause cannot keep renewed files from being used; the scrape that
  meets it may wait up to six seconds.
- An account at its `MAX_USER_CONNECTIONS` is refused that connection (error 1226 or
  1203). MariaDB sends that refusal after the TLS handshake and the authentication, so
  it says about the files what an opened connection would say, and counts as success.
  This was measured against MariaDB itself, not through a proxy that has connection
  limits of its own.
- A TLS parameter that names a directory, a FIFO or a device when the exporter starts
  is refused, unless the file system does not say within a second what it names.
  Afterwards such a file, or one larger than 4 MiB, is not read and the previous files
  stay in use.
- With `ssl-mode=PREFERRED` and a server without TLS the files are never used, and the
  log says once that they are not verified.
- The contents of a certificate or key are never logged or put into a response; an error
  that would quote them reads `a TLS certificate or key cannot be parsed as PEM`.

### Change Port

Default port is `9306`:

```bash
mariadb_exporter --dsn "..." --port 9187
```

## Available collectors

Collectors are toggled with `--collector.<name>` or `--no-collector.<name>`.

* `--collector.default` (enabled) – Core status (uptime, threads, connections, traffic), InnoDB basics, replication basics, binlog stats, config flags, version, `mariadb_up`, audit log enabled status.
* `--collector.exporter` (enabled) – Exporter self-metrics (process, scrape, cardinality).
* `--collector.innodb` – Advanced InnoDB metrics from `SHOW ENGINE INNODB STATUS`: LSN tracking, checkpoint age, active transactions, and semaphore waits where the server still reports them (before 10.6); adaptive hash index search counters from the global status.
* `--collector.tls` – Whether the server accepts TLS (`@@have_ssl`), plus the TLS version, cipher and certificate dates seen on the exporter's own connection.
* `--collector.query_response_time` – Histogram from the `query_response_time` plugin: `le` buckets 0.1, 1.0 and 10.0 where the plugin has a boundary there (all three with the default `query_response_time_range_base = 10`), plus `+Inf`, `_count` and `_sum` (omitted while queries slower than the plugin's top bound report no time). The plugin counts a query that takes exactly a bound, to the microsecond, in the next bucket, so these buckets hold the queries faster than their bound. Skipped while `query_response_time_stats` is off globally; since MariaDB 11.5 a session can override it with `query_response_time_session_stats`, and counts from such sessions are then not published.
* `--collector.statements` – Statement digest summaries/top latency from `performance_schema`.
* `--collector.schema` – Table size, row estimates and allocated-but-unused space (`DATA_FREE`) for the largest 20 non-system tables.
* `--collector.auto_increment` – How much of its type's range each `AUTO_INCREMENT` column has used, for the 20 columns closest to the end. At `1` the next insert into the table fails.
* `--collector.activity` – Sessions by command and state, sessions per account (top 20), the longest-running statement, and open InnoDB transactions: by state, the oldest, how many are older than 1, 5 and 60 minutes, and how many sessions sit idle inside one.
* `--collector.index_usage` – Which indexes are read and which are not: rows read through the 20 most-read indexes, the number of non-unique indexes without a read, and the size of the 20 largest of those. From `INDEX_STATISTICS` (`@@userstat=1`) or `performance_schema`.
* `--collector.replication` – Replica role/lag/thread status, relay log size/pos, binlog file count, and per-channel replication metrics for multi-source replicas.
* `--collector.locks` – Metadata/table lock waits from `performance_schema`.
* `--collector.metadata` – `metadata_lock_info` table counts.
* `--collector.userstat` – Per-user stats (requires `@@userstat=1` and `USER_STATISTICS`).
* `--collector.system` – Host CPU/memory/load and `MariaDB` process-group usage, read from the OS (never from the database). Only meaningful when the exporter runs on the database host. See [`src/collectors/system/README.md`](src/collectors/system/README.md). Process-group memory is read from `/proc/<pid>/statm` (RSS); `--system.process-memory=pss` switches to `/proc/<pid>/smaps_rollup`, which accounts shared pages proportionally but makes the kernel walk every page-table entry — budget for it before enabling.

### Enabled by default

* `default`
* `exporter`

Everything else is opt-in.

Replication lag semantics:
* `mariadb_slave_status_seconds_behind_master` and `mariadb_replica_seconds_behind_master_seconds` use `-1` for unknown lag (`NULL`, stopped replication, query failure, or not a replica).
* On multi-source replicas, aggregate lag is the worst known channel lag (max), and aggregate `*_io_running` / `*_sql_running` are `1` only when all channels are running.
* Per-channel replication metrics are exported as `mariadb_replica_*_by_channel{channel_name,connection_name}`.

### Enable all collectors

To enable **all collectors** for maximum visibility:

```bash
mariadb_exporter \
  --dsn "mysql:///mysql?socket=/var/run/mysqld/mysqld.sock&user=exporter" \
  --collector.default \
  --collector.exporter \
  --collector.innodb \
  --collector.tls \
  --collector.query_response_time \
  --collector.statements \
  --collector.schema \
  --collector.auto_increment \
  --collector.activity \
  --collector.index_usage \
  --collector.replication \
  --collector.locks \
  --collector.metadata \
  --collector.userstat \
  --collector.system
```

Or using environment variables:

```bash
export MARIADB_EXPORTER_DSN="mysql:///mysql?socket=/var/run/mysqld/mysqld.sock&user=exporter"
export MARIADB_EXPORTER_PORT="9306"

mariadb_exporter \
  --collector.default \
  --collector.exporter \
  --collector.innodb \
  --collector.tls \
  --collector.query_response_time \
  --collector.statements \
  --collector.schema \
  --collector.auto_increment \
  --collector.activity \
  --collector.index_usage \
  --collector.replication \
  --collector.locks \
  --collector.metadata \
  --collector.userstat \
  --collector.system
```

**Note:** Some collectors require additional privileges or database configuration:
- `innodb` – Requires `PROCESS` privilege (included in recommended setup)
- `replication` – Requires `REPLICA MONITOR` for the replica status and `BINLOG MONITOR` (`REPLICATION CLIENT`) for the binary logs (both included in recommended setup)
- `tls` – The version, cipher and certificate expiry come from the exporter's own connection, so they need a DSN that uses TLS (`ssl-mode=REQUIRED`); over a plaintext or Unix-socket DSN only `mariadb_ssl_server_configured` is published
- `query_response_time` – Requires `query_response_time` plugin enabled
- `statements` – Requires `performance_schema` enabled
- `schema` – Queries `information_schema` (can be slow on large databases)
  - `mariadb_info_schema_table_data_free_bytes` is `DATA_FREE`, a coarse signal. InnoDB
    reports free extents of the tablespace, not free space inside pages: a small table
    can stay at 0 after deletes, and a growing one can show a few MiB of preallocated
    extents. For a table stored in the shared (system) tablespace the figure is that
    tablespace's: it repeats across such tables and a partitioned table adds it once per
    partition. MyISAM reports the unused bytes of its data file, left by deleted rows and
    by rows an update made shorter; MEMORY reports the bytes of deleted rows. The tables
    (up to 20) are chosen by data + index size, so a large table that was emptied can
    leave the list while its file is still big.
- `auto_increment` – Queries `information_schema` for every table's counter and columns
  (can be slow on servers with many tables, like `schema`)
  - `mariadb_info_schema_auto_increment_used_ratio{schema,table,column}` is
    `(AUTO_INCREMENT - 1) / last value of the column's type`: `0` for a table nothing
    was inserted into, `1` when no value is left. `TINYINT` to `BIGINT`, signed and
    unsigned, are measured; the range counted is 1 to the last value, since the counter
    does not hand out lower ones. `1` is kept for a column without a value left: a
    `BIGINT` column close to its end, where a double can no longer follow the counter,
    reads `0.9999999999999999` until then.
  - Only the 20 columns with the highest ratio are published, and only tables the
    exporter's account can see: `information_schema` lists nothing else.
    `--exclude-databases` applies.
  - Not measured: `SEQUENCE` objects (their position is not in `information_schema`;
    it would take one statement per sequence, and what can be read runs ahead of the
    values handed out by the sequence's cache), `FLOAT` and `DOUBLE` counters, MERGE
    tables (the tables under them are measured) and tables the server cannot open.
    A MyISAM or Aria table whose counter restarts per key prefix (the column is not
    first in its key) reads `0` whatever it holds.
  - Example alert: `mariadb_info_schema_auto_increment_used_ratio > 0.8`.
- `activity` – Reads `information_schema.PROCESSLIST` and `information_schema.INNODB_TRX`,
  both of which need `PROCESS` (included in recommended setup). Without it the process
  list holds the account's own sessions only, so the collector publishes nothing then.
  - `mariadb_info_schema_processlist_sessions{command,state}`: `command` is the server's
    (`Sleep`, `Query`, `Execute`, ...); `state` is reduced to a fixed set:
    `waiting_for_metadata_lock`, `waiting_for_table_lock`, `waiting_for_backup_lock`
    (behind `FLUSH TABLES WITH READ LOCK` or a backup), `waiting_other`, `user_sleep`
    (`SLEEP()`), `user_lock` (`GET_LOCK()`), `other` (any other state: the session is
    working) and `none`. The statement text is never read.
  - `mariadb_info_schema_processlist_sessions_by_user{user}`: the 20 accounts with the
    most sessions. Replication threads and the event scheduler are counted by command
    only.
  - `mariadb_info_schema_processlist_longest_statement_seconds`: `0` when no client
    statement is running. It is the time since the statement began, the time it has
    waited for locks included. Only sessions that run something count (`Query`,
    `Execute`, `Prepare`, `Fetch`, ...): idle sessions, server threads, replicas being
    sent the binary log and connections that have not logged in do not.
  - `mariadb_info_schema_innodb_trx_transactions{state}` (`running`, `lock_wait`,
    `rolling_back`, `committing`): a session waiting for a row lock shows here as
    `lock_wait`; its process-list state says nothing of it.
  - `mariadb_info_schema_innodb_trx_oldest_transaction_seconds` (`0` when none is open),
    `mariadb_info_schema_innodb_trx_transactions_older_than{seconds="60"|"300"|"3600"}`
    and `mariadb_info_schema_innodb_trx_idle_sessions` (idle inside a transaction).
    The server gives a transaction's start as a time of day in its own time zone. Where
    that zone has daylight saving, a transaction begun in the hour before clocks go back
    reads up to an hour too young; a server that runs in UTC is not affected.
  - A transaction is listed from its first read or write of an InnoDB table: a session
    that has only run `START TRANSACTION`, or has touched other engines only, does not
    count as inside a transaction.
  - The exporter's own sessions are left out, by the thread ids its pool was given
    since the server last started.
  - Example alerts: `mariadb_info_schema_innodb_trx_oldest_transaction_seconds > 600`,
    `sum(mariadb_info_schema_processlist_sessions{state="waiting_for_metadata_lock"}) > 5`.
- `index_usage` – Needs a source that counts reads per index for every table, and
  publishes nothing without one:
  - `information_schema.INDEX_STATISTICS` while `@@userstat=1`
    (`mariadb_index_usage_source_info{source="userstat"}`), else
  - `performance_schema.table_io_waits_summary_by_index_usage`
    (`source="performance_schema"`), while the Performance Schema is on with its
    default table instrumentation, watches every table (`setup_objects`), counts the
    reads of every session (`setup_actors` as shipped and no thread with
    `INSTRUMENTED = 'NO'`, unless the `thread_instrumentation` consumer is off) and
    has not run out of room (`Performance_schema_table_instances_lost`,
    `..._table_handles_lost`, `..._index_stat_lost` and `..._thread_instances_lost`
    at 0).

  It also reads `information_schema.STATISTICS`, which opens every table (as the
  `schema` collector does), and `mysql.innodb_index_stats` for the sizes; `SELECT` on
  `*.*` covers both (included in recommended setup). `--exclude-databases` applies.
  Neither source says whether its counting was interrupted: reads made while
  `userstat` was off for a time, while the Performance Schema left tables or accounts
  out, or by a session that was taken out of its instrumentation and has since gone,
  are missing without a trace. The collector checks how the source is set up now, not
  how it was. Know the history of the source before dropping an index it calls unused.
  Only the indexes of tables the exporter's account can see are counted and listed:
  with an account that may read some schemas only, the figures are those of these
  schemas.
  - `mariadb_index_usage_rows_read_total{schema,table,index}`: rows read through the
    index, for the 20 most-read.
  - `mariadb_index_usage_unused_indexes`: indexes without a read. Counted are
    non-unique `BTREE` and `HASH` indexes; primary keys and unique indexes enforce a
    constraint whether they are read or not.
  - `mariadb_index_usage_unused_index_size_bytes{schema,table,index}`: the 20 largest
    of them, by InnoDB's persistent statistics (as old as the last `ANALYZE` or
    automatic recalculation; summed over partitions). Unused indexes of other engines
    are counted, not listed.
  - **"Without a read" means since the source began to count**: since the server
    started, `userstat` was switched on, or the statistics were reset
    (`FLUSH INDEX_STATISTICS`, `TRUNCATE` of the summary table). The server does not
    say when that was. Let a full business cycle pass (month end, reports) before
    dropping an index, and consider `ALTER TABLE ... ALTER INDEX ... IGNORED` first.
  - Not counted as reads by either source (measured on 11.4): a full-text search, so
    `FULLTEXT` indexes are left out of the unused ones; and the checks of a foreign
    key, so an index that only backs one reads as unused (the server refuses to drop
    it).
- `locks`, `metadata` – Require `performance_schema` enabled
- `userstat` – Requires `@@userstat=1` and `USER_STATISTICS` enabled
- `system` – Reads the OS, not the database. Only enable it when the exporter runs on the same host as `MariaDB`; on managed services (RDS, SkySQL, …) it would describe the exporter's host instead

### InnoDB Advanced Metrics

The `--collector.innodb` provides deep visibility into InnoDB internals by parsing `SHOW ENGINE INNODB STATUS`:

**Metrics exposed:**
* `mariadb_innodb_lsn_current` – Current log sequence number
* `mariadb_innodb_lsn_flushed` – LSN flushed to disk
* `mariadb_innodb_lsn_checkpoint` – Last checkpoint LSN
* `mariadb_innodb_checkpoint_age_bytes` – Uncheckpointed bytes (LSN current - checkpoint)
* `mariadb_innodb_active_transactions` – Count of active InnoDB transactions
* `mariadb_innodb_semaphore_waits_total` – Semaphore wait events (internal contention)
* `mariadb_innodb_semaphore_wait_time_ms_total` – Total semaphore wait time
* `mariadb_innodb_adaptive_hash_searches_total` – Adaptive hash index hits
* `mariadb_innodb_adaptive_hash_searches_btree_total` – AHI misses requiring B-tree lookup

**Use cases:**
* Monitor checkpoint age to prevent log file overflow
* Track LSN progression for write workload analysis
* Detect long-running transactions
* Identify internal InnoDB contention (semaphore waits)
* Measure adaptive hash index efficiency

**Requirements:**
* `PROCESS` privilege (for `SHOW ENGINE INNODB STATUS`)

**Enable with:**
```bash
mariadb_exporter --collector.default --collector.innodb
```

## Scrape outcomes

Every collector reports one of three outcomes per scrape, and the exporter settles the
registry accordingly.

| Outcome | Meaning | Effect on the registry | `/metrics` |
| --- | --- | --- | --- |
| **Fresh** | The collector published a current snapshot. A successful *empty* result is Fresh when "zero rows" is the current truth. | The new snapshot replaces the old one; entities that vanished from a valid snapshot are removed. | Exposed as usual. |
| **Skipped** | The collector published nothing because its source is known to be unavailable — plugin not installed, `performance_schema` table absent, feature disabled, privilege revoked. | Every series the collector owned is removed. | Those series are **absent**. Siblings are unaffected. |
| **Err** | An unexpected or transient fault — lost connection, timeout, deadlock, malformed data, or a feature probe that itself failed. | The last good snapshot is **preserved** so the collector can resume. | HTTP 200 with `mariadb_up 1`, `# Error collecting metrics from '<name>': …` comments, and *only* the `mariadb_exporter_*` self-observation families. Database-dependent families are withheld for that scrape so a preserved snapshot is never timestamped as current. |

Connectivity failure is unchanged: HTTP 200, `mariadb_up 0`, fresh exporter/build metrics,
and no database metrics. `mariadb_up` is never fabricated to `0` because a collector failed
— the connectivity check succeeded, so it stays `1`.

### Scrape concurrency and timeout

The three outcomes above describe a scrape that *ran*. Two situations are about the scrape
itself and are answered with a status code instead, because there is no honest exposition to
return:

| Situation | Status | Meaning |
| --- | --- | --- |
| A scrape is already in flight | `503 Service Unavailable` | `/metrics` is single-flight. Overlapping scrapes are refused rather than piled onto an already-slow server. |
| The scrape exceeded `--scrape.timeout-ms` | `504 Gateway Timeout` | The scrape was **aborted** and its in-flight queries were dropped. Their connections return to the pool when the server ends the statements, or are closed if it stays silent (see below). |

`--scrape.timeout-ms` defaults to `15000`. Set it below your Prometheus `scrape_timeout` so
the exporter, not the scraper, decides when to give up.

Note that the shipped default does **not** satisfy that advice: Prometheus's own
`scrape_timeout` defaults to `10s`, which is below `15000`ms, so with both defaults the
scraper gives up first and the exporter's budget never fires. Nothing breaks — the client
disconnect drops the request future, which releases the gate and aborts the scrape — but the
`504` never appears and the decision of when to give up stays with Prometheus. Lower
`--scrape.timeout-ms` below your `scrape_timeout` to move it back to the exporter.

The single-flight gate is held by the *request*, not by the scrape task. It is therefore
released on every exit path — success, collector error, panic, timeout, and client
disconnect — so a scrape that never finishes cannot wedge `/metrics` at `503` permanently
([`nbari/pg_exporter#34`][issue-34]).

A gate release is not a promise that all work has finished: a `spawn_blocking` sample already
running cannot be cancelled, and the server may still be finishing a statement it was told to
stop. The gate bounds *exporter* concurrency, not server-side work; a role-level connection
limit is the hard backstop there.

Server-side work is bounded too, on a best-effort basis: every pooled connection caps
`max_statement_time` (`MariaDB`) and `lock_wait_timeout` at the scrape budget, rounded up
to whole seconds for the lock wait, and keeps any stricter limit it inherited from the
server or the account. The cap applies to each statement, not to the scrape as a whole,
and the server enforces it at execution checkpoints. A statement still running or waiting
on a lock past it is stopped by the server, instead of holding a thread for
`lock_wait_timeout`'s default of a day after the exporter has given up on it.

The connection of a query that was given up stays with the pool until the server has
ended the statement, and is then used again: MariaDB runs a statement on after its client
disconnects, and closing the connection early would open a fourth session for an account
that allows three (`MAX_USER_CONNECTIONS 3`). A connection is closed instead when nothing
has arrived one budget and one second after its query was given up (16 seconds with the
default budget), so a server that went silent cannot keep the pool's three connections;
without that limit `/metrics` reported `mariadb_up 0` for a server that was reachable
again. Two limits remain:

- A query given up while its rows were arriving does not get its connection back: the
  driver cannot resume a result it stopped reading halfway, so that connection is closed
  after the same wait.
- The driver tests a connection once more after this check, without a limit. A server
  that stops answering between the two still keeps that connection until the network
  gives up.

An aborted scrape is recorded as an abort, never as a success: every collector still in
flight increments
`mariadb_exporter_collector_scrape_aborted_total{collector="..."}` and reports
`mariadb_exporter_collector_last_scrape_success 0`. Alert on
`rate(mariadb_exporter_collector_scrape_aborted_total[5m]) > 0` to catch a collector that
is not finishing within `--scrape.timeout-ms` — the collector is not necessarily at fault,
since the abort bounds the whole scrape.

Per-collector timers only start *after* the connectivity check, so a scrape abandoned while
`SELECT 1` is still in flight moves none of them. `mariadb_exporter_scrape_aborted_total`
counts that case: it is incremented once per scrape, without a `collector` label, whenever a
scrape exceeds `--scrape.timeout-ms`.

The two counters are deliberately asymmetric, because a client disconnect and a budget
timeout are not observed the same way. A disconnect drops the request future, so no code in
the exporter runs at that point — it cannot increment a scrape-level counter. Those aborts
are visible only through the per-collector counter, and only for collectors that had already
started. A budget timeout, by contrast, is observed by the exporter itself and increments
both.

[issue-34]: https://github.com/nbari/pg_exporter/issues/34

### Alerting implications

Because an unavailable source now yields **absence** rather than a stale or zero value,
threshold alerts on those series go quiet instead of firing on stale data. Alerts that need
to notice a disappearing source should use `absent()` / `absent_over_time()`, and scrape
health should be watched with the exporter's own metrics:

```promql
# The exporter is up but a collector keeps failing.
mariadb_exporter_collector_last_scrape_success == 0

# A source that used to report has gone away.
absent_over_time(mariadb_info_schema_query_response_time_seconds_count[10m])
```

An honest zero is still published where zero is a fact — for example `mariadb_ssl_server_configured 0`
when TLS is genuinely not in use, or `mariadb_replica_configured 0` on a server with no
replication. A zero is never published to stand in for "could not read".

On normal shutdown (SIGINT or SIGTERM on Unix), the exporter drains its HTTP server,
then waits up to two seconds for the shared MariaDB pool to close gracefully, including
TLS shutdown. Exceeding that pool-close limit returns an error and a nonzero exit status.

## Health endpoints and Kubernetes probes

| Endpoint | Checks | Answers |
| --- | --- | --- |
| `/livez` | The HTTP server and the runtime respond. It does not connect to MariaDB. | `200` |
| `/health` | The above, plus a connection to MariaDB and a ping. | `200`, or `503` when MariaDB cannot be reached |

Both answer `GET` with a small JSON body (name, version, commit; `/health` adds
`database`), and `HEAD` and `OPTIONS` without one. `/health` gives MariaDB two seconds in
all, for a connection and for the answer to its ping, and answers `503` when they have
passed; the connection of a ping that was not answered is closed. `/livez` is available
in releases after 0.12.1.

Use `/livez` for a liveness probe and `/health` for a readiness probe. A liveness probe on
`/health` fails for as long as MariaDB is down, so the kubelet restarts the exporter's
container after the probe's failure threshold (three consecutive failures, ten seconds
apart, by default), and a restart cannot repair the database. It also loses the signal of the outage: the running
exporter keeps answering `/metrics`, with `mariadb_up 0` while the server cannot be
reached (see [Scrape outcomes](#scrape-outcomes)); a restarting one fails the scrape
itself. Do not probe `/metrics` either; every probe would run a full scrape, and a probe
that arrives during Prometheus's scrape is refused with `503`.

The image is distroless: it has no shell and no HTTP client, so use `httpGet` probes. A
minimal Deployment with both probes, a non-root user and a read-only root filesystem:

```yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: mariadb-exporter
spec:
  replicas: 1
  selector:
    matchLabels:
      app: mariadb-exporter
  template:
    metadata:
      labels:
        app: mariadb-exporter
    spec:
      securityContext:
        runAsNonRoot: true
        seccompProfile:
          type: RuntimeDefault
      containers:
        - name: mariadb-exporter
          image: ghcr.io/nbari/mariadb_exporter:latest
          env:
            - name: MARIADB_EXPORTER_DSN
              valueFrom:
                secretKeyRef:
                  name: mariadb-exporter
                  key: dsn
          ports:
            - name: metrics
              containerPort: 9306
          livenessProbe:
            httpGet:
              path: /livez
              port: metrics
          readinessProbe:
            httpGet:
              path: /health
              port: metrics
            timeoutSeconds: 3
          securityContext:
            allowPrivilegeEscalation: false
            readOnlyRootFilesystem: true
            capabilities:
              drop: ["ALL"]
```

The readiness probe's `timeoutSeconds` is above the two seconds `/health` gives MariaDB,
so that an outage is answered with `503` instead of being cut off by the default of one
second.

While MariaDB is down the pod is not ready, and the exporter should still be scraped so
that `mariadb_up 0` is recorded. Let Prometheus scrape the pod's own address: its
Kubernetes service discovery also lists targets that are not ready and only labels them
(`__meta_kubernetes_pod_ready` with `role: pod`, `__meta_kubernetes_endpoint_ready` with
`role: endpoints`, `__meta_kubernetes_endpointslice_endpoint_conditions_ready` with
`role: endpointslice`), so check that your relabeling does not drop them. A scrape sent
to the Service's cluster IP does not reach a pod that is not ready, unless the Service
sets `publishNotReadyAddresses`, which then applies to everything that uses that Service.

When the exporter runs as a sidecar in the MariaDB pod, as with the Unix socket setup
above, give it the liveness probe only. A pod is ready only when all of its containers
are, so a readiness probe on the exporter would take the database out of its Service
whenever the exporter cannot get a connection within two seconds, for example while slow
collector queries hold all three of its connections.

## Project layout

```
mariadb_exporter
├── bin
├── cli
├── collectors
│   ├── activity
│   ├── auto_increment
│   ├── config.rs
│   ├── default
│   ├── exporter
│   ├── index_usage
│   ├── innodb
│   ├── locks
│   ├── metadata
│   ├── mod.rs
│   ├── query_response_time
│   ├── register_macro.rs
│   ├── registry.rs
│   ├── replication
│   ├── schema
│   ├── statements
│   ├── system
│   ├── tls
│   ├── userstat
│   └── util.rs
└── src/lib.rs
```

Each collector lives in its own subdirectory for clarity and easy extension.

## Optional OpenTelemetry tracing

OpenTelemetry/OTLP support is a **default-off Cargo feature**. Standard release
binaries, packages, and container images omit it. Prometheus metrics, local logs
(`RUST_LOG` / `-v`), request spans, and `x-request-id` correlation remain available
in every build.

| Build | Endpoint configured | Behavior |
| --- | --- | --- |
| Default | No | Local logging only |
| Default | Yes | Local logging only; startup warning that OTEL configuration is ignored |
| `--features telemetry` | No | Local logging only; no exporter is started |
| `--features telemetry` | Yes | Local logging plus OTLP/gRPC traces, incoming trace context, and `x-trace-id` responses for active traces |

```sh
cargo build --release --features telemetry
./target/release/mariadb_exporter --version  # reports telemetry: enabled
OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4317 \
  ./target/release/mariadb_exporter -v
```

Only OTLP/gRPC is supported. Optional `OTEL_EXPORTER_OTLP_HEADERS` supplies
comma-separated `key=value` authentication metadata; HTTPS uses native certificate
roots. A default build warns once on stderr when `OTEL_EXPORTER_OTLP_ENDPOINT` is
set and never prints the endpoint or header values.

For a custom telemetry-enabled image:

```sh
podman build -f Containerfile --build-arg CARGO_FEATURES=telemetry -t mariadb-exporter:telemetry .
```

## Testing

> **Zero-setup option:** the repo ships a compose-based
> [Dev Container](.devcontainer/README.md) (Rust + MariaDB, plus an optional
> Prometheus + Grafana profile). With [DevPod](https://devpod.sh): `scripts/dev-up`,
> then `just test` inside — no host database needed.

Run tests:

```bash
cargo test
```

Run with container-backed integration (requires a container runtime):

```bash
just test
```

The isolated MariaDB tests use the Docker or Podman CLI and honor `DOCKER_HOST`.
Rootless Podman can also run them directly with its local storage.

Test with Unix socket connection (production-like setup):

```bash
# Test with combined MariaDB + exporter container (most realistic)
just test-socket
```

Lint both the default build and the telemetry feature:

```bash
cargo clippy --all-targets
cargo clippy --all-targets --all-features
```

### Socket Connection Testing

For detailed information on testing with Unix socket connections, see [TESTING_SOCKET.md](TESTING_SOCKET.md).

Quick start:

```bash
# Test with combined MariaDB + exporter container (most realistic)
just test-socket
```

## Developer Guidelines

See the [Development Guide (CONTRIBUTING.md)](CONTRIBUTING.md) for the full local
workflow, safe-coding rules, and the pre-commit hook. Additional tooling:

- **[.devcontainer/](.devcontainer/README.md)** — one-command Rust + MariaDB dev
  environment (+ optional Prometheus/Grafana via `just metrics-dev`).
- **[scripts/benchmark/](scripts/benchmark/README.md)** — self-contained local
  soak/leak harness (`run-soak.sh` + `check-soak.sh`) driven by `mariadb_loadtest.py`.

### Architecture

The project follows a modular collector architecture:

```
mariadb_exporter/
├── bin/                 # Binary entry point
├── cli/                 # CLI argument parsing
├── collectors/          # All metric collectors
│   ├── mod.rs          # Collector trait and registration
│   ├── registry.rs     # Collector orchestration
│   ├── config.rs       # Collector enable/disable logic
│   └── */              # Individual collector modules
└── exporter/           # HTTP server (Axum)
```

### Adding a New Collector

1. Create a subdirectory under `src/collectors/` with a `mod.rs`
2. Define a struct implementing the `Collector` trait:
   - `register_metrics(&self, registry: &Registry)` - Register Prometheus metrics
   - `collect(&self, pool: &MySqlPool)` - Fetch data and update metrics (async)
   - `enabled_by_default(&self)` - Whether collector runs by default
3. Add ONE line to `register_collectors!` macro in `src/collectors/mod.rs`:
   ```rust
   register_collectors! {
       // ... existing collectors ...
       your_collector => YourCollector,
   }
   ```

The macro automatically generates all registration boilerplate.

### Strict Linting Rules

This project enforces strict clippy lints (see `Cargo.toml`):

- **DENY**: `unwrap_used`, `expect_used`, `panic`, `indexing_slicing`, `await_holding_lock`
- Use `?` for error propagation, never `.unwrap()` or `.expect()`
- Use `.get()` instead of `[index]` for slicing
- Use pattern matching or `.ok()` instead of `.unwrap()`

Exceptions are allowed only in test code with `#[allow(clippy::unwrap_used)]`.

### Testing

```bash
# Run unit tests
cargo test

# Run with container integration
just test

# Lint (must pass)
cargo clippy --all-targets --all-features

# Validate Grafana dashboard
just validate-dashboard
```

### Dashboard Development

When adding metrics to the Grafana dashboard:

1. Ensure metrics are exported by collectors
2. Add panels following existing structure (clean, professional, no emojis)
3. Use template variables (`$job`, `$instance`)
4. Add clear descriptions (Goal/Action format)
5. Validate before committing: `just validate-dashboard`

See [grafana/README.md](grafana/README.md) for detailed dashboard documentation.

### Commit Guidelines

- Run tests before committing: `cargo test`
- Run clippy: `cargo clippy --all-targets --all-features`
- Validate dashboard if modified: `just validate-dashboard`
- Keep commit messages clear and descriptive

## Notes

* User statistics: enable with `SET GLOBAL userstat=ON;` (or `@@userstat=1`) to expose `userstat` metrics.
* Metadata locks: load `metadata_lock_info` plugin for the `metadata` collector.
* Performance schema is needed for statements/locks collectors to return data. Each source is published only while it collects: statement digests need the `global_instrumentation` and `statements_digest` consumers, and `mariadb_perf_schema_metadata_lock_count` needs the metadata lock instrument, which is off by default (`performance_schema_instrument='wait/lock/metadata/sql/mdl=ON'` in the server configuration).
* Optional collectors skip gracefully when prerequisites aren't present.
