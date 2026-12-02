# Running writes

`exec` is the one command that changes data. It's a separate command rather than a flag on
`query`, so a write is never one typo away from a read.

```sh
schemaic exec "UPDATE orders SET state = 'sent' WHERE id = 7" -c prod -d shop
schemaic exec - -c prod -d shop < change.sql
```

It takes one statement, given [the same three ways](reading.md#giving-the-statement) as `query`,
with its `:name` placeholders [filled in by `-p`](reading.md#filling-in-parameters).
Several statements are refused rather than half-run — run them one at a time, so a failure
part-way isn't something you have to piece back together, or run the file as
[a script](#running-a-script).

A write prints how many rows it changed — `(3 rows affected)`, or `{"affected": 3}` with
`--format json`. A statement that returns rows prints them instead.

## What it refuses, and what it asks

The command checks the statement before it connects, and there are two kinds of answer.

*Refused outright* — exit code 3, and no flag changes it:

- any write on a connection marked **Read-only**;
- a statement that needs a database when there is none to run in. Pass `-d`, or give the
  connection a default database.

*Asked first* — exit code 3 with the reason, unless you add `--yes`:

- a `DELETE` or `UPDATE` with no `WHERE`;
- a `TRUNCATE`;
- a statement that deletes stored rows along with their table — a `DROP TABLE`, a
  `DROP DATABASE` or `DROP SCHEMA`, a `CREATE OR REPLACE TABLE`.

`--yes` answers the question; it can't lift a refusal. In particular it never lets a write through
on a read-only connection — turn **Read-only** off in the connection's settings if you mean to
write there.

An ordinary write, such as an `UPDATE` with a `WHERE`, runs without asking: typing `exec` is your
say-so. That holds even with **Confirm before running writes** turned on for the editor.

## Running a script

`--script` runs a whole `.sql` file — a migration, the output of
[`compare`](reading.md#compare), or a [`dump`](reading.md#dump) to restore — on one connection,
statement by statement, in order:

```sh
schemaic compare -c staging -d shop --source-connection prod --source-database shop > m.sql
schemaic exec --script -f m.sql -c staging -d shop --yes
schemaic exec --script -c staging -d shop --yes - < m.sql
```

The script comes from `-f`, from stdin with `-`, or as the argument. `-f` takes a pipe as well as
a file, such as `-f /dev/stdin` or `-f <(…)`. It is run as written, so `-p` can't be used with
it, and a script on stdin can't share it with `--password-stdin`. A script given as the argument
that carries a password is warned about on stderr, as a statement is — pass it with `-f` or `-`.

A file or stdin in UTF-16 with its byte-order mark — what Windows PowerShell 5.1's `>` writes — is
read as such, and a byte that isn't valid UTF-8 becomes a replacement character rather than
stopping the run.

Before anything is sent:

- *Every script needs `--yes`*, whatever it holds — it isn't read for what it does, so there is no
  script that runs without the question. Without it, exit code 3.
- *A read-only connection refuses it*, even with `--yes`, even a file of `SELECT`s. So does having
  no database to run in.
- *A script that moves to another database is refused*, and the lines that do it are named: a
  `USE`, psql's `\connect`, or a `CREATE DATABASE` or `DROP DATABASE` naming any database other
  than the one you passed. Run it against the database it names, or remove those lines from a
  copy. A MySQL or MariaDB dump names the database it came from in its `USE` line, so restore it
  into a database of that name.

It stops at the first statement the server refuses. Nothing goes to stdout; stderr says how it
ended:

```text
schemaic: 3 statements ran
```

```text
schemaic: no such table: nope
schemaic: the statement on line 2 failed: INSERT INTO nope VALUES (1);
schemaic: 1 statement ran before it; unless the script holds its own transaction, those are applied
```

The statements before the failure stay applied, unless the script wraps itself in its own
transaction — fix the cause and work out where to pick up, rather than running the whole file
again. A failure exits with code 4 — but a connection Schemaic refuses to open, such as one whose
[init SQL](../connections/safeguards.md#init-sql) it won't run, exits with code 3, as on every
command.

On SQL Server the script is sent batch by batch, split at its `GO` lines (one batch if it has
none), so stderr counts batches: `2 batches ran`. When a batch of several statements fails, stderr
names `the batch starting on line 12`, and statements of that batch, before and after the error,
may have been applied — SQL Server carries on past an error inside a batch.

`--timeout` defaults to an hour with `--script`. A script stopped by it exits with code 5, and the
statements that ran before it may be applied.

It runs plain SQL text. A PostgreSQL archive in `pg_dump`'s custom format isn't one — restore that
with `pg_restore`.

## When it times out

`exec` gives up after `--timeout` seconds (30 by default) and exits with code 5. The statement was
already sent by then, and cancelling it doesn't undo what the server may have done — on an engine
without transactions, part of it may have been applied. Check before running it again.

## The write log

Every write `exec` runs is added to the same write log as the app's own, `write_log.jsonl` in the
settings folder. A script is one line there: the file, how many statements ran, and the one that
failed. Values in its SQL are masked unless **Keep values in the write log** is on in
**Settings** › **Query**.

## Applying a comparison

`apply` runs the plan [`compare`](reading.md#compare) prints, so one database's structure comes to
match another's. It takes `compare`'s arguments — `-c` and `-d` for the database to change,
`--source-connection` and `--source-database` for the one to match, `-t` to narrow it to tables —
so you can review with one and apply with the other:

```sh
schemaic compare -c staging -d shop --source-connection prod --source-database shop
schemaic apply -c staging -d shop --source-connection prod --source-database shop --allow-destructive old_table --yes
```

It reads both databases afresh, so what it plans is what differs now, not when you ran `compare`.
The plan goes to stdout — the same script `compare` prints — and a summary, with its
`destructive:` lines, to stderr. Then, before anything is sent:

- *Nothing runs without `--yes`*, even a plan that only adds things. Without it the plan is
  printed and the command exits 3.
- *Each object a destructive step touches has to be named* with `--allow-destructive`, as its
  `destructive:` line names it — once per object, repeating the flag. `--yes` alone doesn't
  reach a drop. An object left unnamed exits 3. Naming one no destructive step touches, such as
  a typo, is a usage error (exit 2), so it can't pass as consent to something else.

Some plans are refused outright, with exit code 3, and no flag changes it:

- *A read-only connection*, one marked **Read-only**, before either database is read. Nothing
  here unlocks it.
- *A plan that can't write everything it lists* — its `not in the script:` lines. Running it
  would apply only part of a change.
- *A plan no order runs through*: foreign keys that form a cycle, or a name a dropped table holds
  that a new one needs. Reorder `compare`'s script by hand and run it with
  [`exec --script`](#running-a-script).

### Applying only what was reviewed

To review a plan now and apply it later — in a pull request, say — save `compare`'s script and
hand it to `apply` with `--expect`:

```sh
schemaic compare -c staging -d shop --source-connection prod --source-database shop > plan.sql
schemaic apply -c staging -d shop --source-connection prod --source-database shop --expect plan.sql --allow-destructive old_table --yes
```

`apply` still plans afresh, but runs nothing unless that plan is the script in `plan.sql`. If it
isn't, the command exits 8 and says the first line where they differ and what each side has
there. What runs is exactly what was reviewed, or nothing.

- *The file has to match character for character*, except for what a shell adds when it writes
  it: the encoding (UTF-8 or UTF-16, with or without a byte-order mark), CRLF line endings and
  trailing newlines. So PowerShell's `>` works.
- *A reviewed plan isn't consent.* `--yes` and each `--allow-destructive` are still needed.
- *An empty file expects no differences.* If the databases agree, it exits 0. A file with a plan
  in it when there's nothing left to do — someone applied it already — exits 8.
- *A file that's missing or isn't text* is a usage error (exit 2), before either database is
  read.

Like `compare`, it needs saved connections: it takes no `--url` and no `--password-stdin`.
Reading the two databases has `compare`'s two minutes; `--timeout` bounds the run itself, an hour
by default.

| Exit | What happened                                                                         |
|------|---------------------------------------------------------------------------------------|
| 0    | The plan was applied, or there was nothing to apply                                    |
| 4    | A statement failed, or `--timeout` stopped the run before anything was applied. Where earlier statements can't be rolled back — MySQL and MariaDB commit DDL statement by statement — stderr says how many are already applied |
| 5    | `--timeout` stopped the run, and part of the plan may have been applied                |
| 8    | `--expect` only: the plan is no longer the script in the file. Nothing ran             |

Every failure ends by saying that running `apply` again is safe: it compares afresh and plans
only what is still missing. Fix the cause and run the same command again. The run is one line in
[the write log](#the-write-log), as a script is.

The [MCP server](mcp.md) has no tool for it.

## Ending a session

`kill` ends one of the server's sessions — the one holding the lock everyone is waiting on, say.
Find its id with [`sessions`](reading.md#looking-into-a-slow-server):

```sh
schemaic sessions -c prod
schemaic kill 4127 -c prod --yes
schemaic kill 4127 -c prod --query --yes
```

- *Ending a session* rolls back any transaction it has open, and its client sees the connection
  drop.
- *`--query`* cancels only the statement the session is running and keeps the session connected.
  What happens to its open transaction depends on the engine: on MySQL and MariaDB it stays open;
  on PostgreSQL it is left aborted, so its uncommitted work is lost either way. SQL Server has no
  such kill, so there `--query` exits 2.

Like `exec`'s questions, every kill needs `--yes`. Without it the command exits 3 and prints what
would happen. On a connection marked **Read-only**, or with `--read-only`, it is refused (exit 3)
and `--yes` doesn't help. Both refusals come before anything is sent.

An id that isn't in the server's list of sessions right now exits 2. The list stops at 500
sessions, though, and an id past that can't be checked: ending it is left to the server, which
refuses an id it doesn't have (exit 4), and `--query` on it exits 2, since whether it is running
anything can't be seen. What was done is said on stderr. SQLite and DuckDB have no server sessions, so `kill` exits 2 there.

The [MCP server](mcp.md) has no kill: an agent is told to send you to **Server activity** in the
app instead.
