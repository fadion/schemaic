# `cli/run.rs`

`cli/run.rs` — dispatch, and the module that owns the output contract. **stdout is data; stderr
is everything else** — no banners, no warnings, no progress — which is what makes `--format=json`
safe to parse and `--format=csv` safe to redirect. The other half is `Exit`, and it has **eight**
outcomes rather than two: 0 ok, 2 usage (including a connection, `-f` file or `describe` or `sample` table that is not there, `grants`' account that is not there, `kill`'s session that is not there in an uncut list, a performance read the server cannot answer, and `vars --status`, `users`, `grants`, `sessions`, `kill` or `kill --query` on an engine without the list or the kill — below), 3 a guard
refusal, 4 a server or connection failure, 5 a **write** whose deadline passed after it was
sent, 6 a read `--limit` cut short, under `query --fail-on-cap` only, 7 an `import` whose file
the check refused, nothing written (`Exit::Rejected`), 8 an `apply --expect` whose plan made now
is not the reviewed one, nothing run (`Exit::Differs`). A new outcome gets a new
number, never an old one's — 7 is not 3, because no guard refused and the fix is in the file,
and not 2, because the command line was right; 8 is not 3 either, because no guard refused —
the databases moved. A caller that can only tell success from failure
retries the refusal that will never succeed and gives up on the timeout that would have;
`the_exit_codes_are_the_documented_ones` pins the numbers, because scripts depend on them.
**The top-level `--help` lists them** (`args.rs`'s `AFTER_HELP`), and
`the_help_lists_every_exit_code_and_no_other` holds the list to `every_exit()` — all eight
variants, beside a nested `_exhaustive` `match` so a ninth fails to compile until it is added
there, and so to the help. `the_help_lists_every_format` does the same for the formats against
`Format::NAMES`, and checks `query --help` names each. Both were seen red before the section
existed.
**5 is the one a script must not retry blind**: 4 says retrying may work, and the timed-out
MyISAM `UPDATE` that got it had already changed 9 of 40 rows (`exec.rs` has the rest). Which
outcome gets which code is `exit_for_no_connection` and `exit_for_no_rows`, pure and tested
(`a_connection_not_exposed_is_a_refusal_and_a_missing_one_is_usage`,
`a_guard_refusal_a_server_failure_and_an_unknown_write_exit_differently`) rather than spelled
at each call site.
**6 answers issue #3**: a capped `--format json` read exited 0 with the only word of the cap on
stderr, so a script or agent reading stdout alone got a clean-looking answer that was silently
short — the issue's "there are only 200 companies". `exit_for_rows(rs, fail_on_cap)` gives it
only when `rs.truncated` and the flag are both true (`a_capped_read_exits_6_only_when_asked_to`,
`a_complete_read_exits_0_whatever_the_flag_says`), and `run_query` asks it *after* the rows
and the truncation warning are out: the rows are still printed, being correct and only
incomplete. **Not 4**, because nothing failed and retrying returns the same cap. The in-band
alternative the issue also offered is declined under `format.rs`.
Verified against PostgreSQL 16: `--limit 2 --format jsonl` on a 4078-row table exited 0
without the flag and 6 with it, rows and stderr warning printed both times; `table` with the
flag exited 6 under its capped footer; a complete result with the flag exited 0.
**3 promises that nothing was sent, and the order of the steps is what keeps that true** — with
one stated class of exception, the database layer's standing refusals (`NoRows::DbRefused`,
`DbRefusal::stands`, `query.rs`'s entry) — init SQL, transport, MySQL's `sql_mode` and character
set, a plan MySQL will not make read-only, a read-only PostgreSQL path that shadows a builtin —
some made after connecting, all before the statement ran, which `Exit::Refused`'s doc and the
`--help` line both name:
select the connection, take the statement, gate it (`query::gate`) or approve it
(`ExecRequest::approved`), and only then connect. It used to connect first, so a refusal had
already read the keyring and logged in over SSH, and a loop on a refusal made a real SSH login
each time round. That is why opening is two functions: `select_conn` reads no secret and dials
nothing, and `connect` is the half that does. `connect` hands back the `TunnelHandle` alongside
the `Db` because dropping it closes the tunnel, and it hydrates and patches a *clone* of the
**saved** connection (or of the `--url`'s, below), so the guard's subject is what the user configured — for `exec`, the
connection `ExecRequest` carries, so what is dialled is what was judged. **The tunnel is
bounded by `--timeout` in a `tokio::time::timeout` of its own**, because the statement's
deadline never covered it: an SSH endpoint that accepts TCP and never sends a banner held the
command until something killed it. Measured after the fix, an unreachable SSH host under
`--timeout 2` returned in 2.02 s. `ssh::open_tunnel` now bounds its own handshake too (20 s to
connect, 60 s to authenticate — the `ssh.rs` entry has why), so this wrapper is no longer the
only thing between a silent endpoint and a hung command. It stays: `--timeout` may be shorter
than either, and whichever bound is shorter answers first.
**A `--url` connection takes the same two steps, and is built rather than looked up.**
`select_conn` returns a `Cow<'a, Connection>`: `Borrowed` for a saved one, through
`select::select` and its CLI-access gate exactly as before, and `Owned` for a URL, through
`one_off_connection(url, read_only, stdin_is_protocol)` — `core::conn_import::read_url`, which
is `parse_url` keeping what an unreviewed caller has to judge it on, then three refusals and
three decisions. A `--url` is a connection nobody reviews: in the app the same string becomes a
row with its notes beside it and a tick to withhold, and here it is dialled.
**A URL that carried a secret is refused**, exit 2, and the secret is never repeated: argv is
readable by every process on the machine and lands in the shell's history, the exposure the rest
of this CLI keeps a password out of, so the message points at `--password-stdin` and
`SCHEMAIC_PASSWORD` instead — or at `SCHEMAIC_PASSWORD` alone when
`ConnArgs::stdin_is_protocol` is set (`mcp`'s, below), since offering a flag the command does not
have sends the user to a parse error (`a_url_with_a_password_is_refused`, both wordings). **It
asks `UrlReading::carried_secret`, what the text held, not whether the parsed connection kept a
password** — the refusal used to test `conn.password`, which let through an Entra
`ActiveDirectoryPassword` string's `Password=` (the parser clears it; `core/conn_import.md` has
why), MySQLdb's `passwd`
(which `apply_params` did not read) and every secret key no parser reads — libpq's
`sslpassword`, JDBC's `trustStorePassword` — all on the command line just the same
(`a_url_carrying_any_secret_is_refused`). **A sign-in that sends the user's own identity is
refused** — any `auth` but `AuthMode::Password`, the message naming the host: Windows sign-in's
NTLM exchange, or a Microsoft Entra, AWS or Google Cloud token, would go to whatever host the URL
names, and a URL's host is nobody's promise. It is the CLI's form of the import's unticked
`ImportNote::SignsInAs` row, and the answer it gives is to save the connection in Schemaic.
**And so is an `ImportNote::ExternalLogin`** — an Entra method Schemaic lacks, which leaves
`auth` a password and would go in as a SQL login of that name
(`a_url_signing_in_as_the_user_is_refused`). **`cli_access` is `true`** — the person typed the
connection, and the flag exists to keep a *saved* one out of reach until they say so —
**`read_only` is the URL's or'd with `--read-only`'s**, so a `mode=ro`, a
`target_session_attrs=read-only` or an `ApplicationIntent=ReadOnly` (`conn_import`'s
`asks_read_only` has the list) is kept and the flag can only add one: the URL is the whole of the
connection's configuration, and that word is the person's only statement of it
(`a_url_asking_for_read_only_is_read_only`). The AI data level is left as `parse_url` left it,
unset — only `mcp` reads it, and `serve_mcp` sets it from `--ai-data` (below)
(`a_url_connection_has_cli_access_and_the_read_only_asked_for`). Every caller
then shadows `let conn = &*conn;`, so nothing downstream knows which it got. In `connect`, **a
`--url` connection never asks the keyring**: it was never saved, so the keyring holds nothing of
it, and its id is the parser's placeholder `0`, which could name another connection's entries
there. Its password is the pipe's, else the `SCHEMAIC_PASSWORD` environment variable
(`schemaic_core::PASSWORD_ENV` — an environment variable is not argv, and a CI secret store hands one over that
way; in core rather than here because the app clears it from every AI agent it spawns,
`ai::inherited_env_to_clear`), else empty; a saved connection ignores that variable and is hydrated through
`hydrate_for_cli` as before. Its notices are said once per connection per run
(`unsaid_notices`, over the process-wide `SAID_NOTICES`), since `connect` runs once per look-up and
`apply` looks its target up three times; another connection's notice is still its own
(`a_connections_notice_is_said_once_per_run`). Nothing about a URL connection is saved. The no-database hint goes
through `no_database_hint_for(&ConnArgs, how)`, which for a URL says to pass `-d` or end the URL
with `/<database>` — `schemaic databases -c <name>`, the saved form's advice, names nothing a URL
user has. Smoke-tested by the change's author against an empty profile: a `sqlite:` URL query, a
MariaDB `mysql://` URL with `SCHEMAIC_PASSWORD`, a password-carrying URL refused, and
`--read-only` refusing a `DELETE` with exit 3, nothing written to the profile.
**"Take the statement" binds its `-p` values, so every gate after it reads what the engine will
be sent.** `statement` — shared by `query`, `explain`, `export` and `exec` — reads the source and
returns it through `bind`, which is `core::params::substitute`, the app's substitution rather than
a second one: the same scan decides what is a placeholder, and the same rendering quotes text and
refuses a number that is not one. `query::gate`, `ExecRequest::approved` and the write log's entry
therefore all hold the bound statement, never the template — the composition that makes the `sql`
kind safe, since a raw value can turn a read into a write and a gate shown `SELECT 1; :x` would
pass what the engine runs as `SELECT 1; DELETE FROM t`
(`the_statement_the_gates_read_has_the_values_in_it`, seen red against `statement` returning the
template). **A placeholder with no `-p` is refused, never sent as written** — on MySQL `:id` is a
syntax error at best — and so is a name given twice, since which of two values wins is not
something to leave to argument order; both, and a `number` that is not one, are a `warn` and
`Exit::Usage` before anything is gated or dialled (`a_statement_missing_a_param_is_a_usage_error`,
`bind_refuses_a_placeholder_with_no_value`, `bind_refuses_a_name_given_twice`,
`bind_refuses_a_number_that_is_not_one`). A `-p` the statement never asks for is only a warning on
stderr, and the statement runs (`bind_reports_a_param_the_statement_never_asks_for`).
**The credential warning asks where the credential came from, not whether any `-p` was given** —
`credential_on_argv`, the one predicate for every path that takes SQL from argv, `exec
--script`'s argument among them, which never asked. Any `-p` used to make the whole statement "on
the command line", so a password in a file or on stdin was blamed on argv beside an unrelated
`-p`, and the advice — pipe it on stdin — left one given through `-p` exactly where it was. It
reads the bound text for whether a credential is there at all, then the template statement by
statement: `carries_credential` reads a **shape** (`IDENTIFIED BY`, `WITH PASSWORD`), so
`IDENTIFIED BY :pw` has one in the template too, and what tells a `-p` secret from a written one
is whether the statement of that shape holds a placeholder. That, or a raw `-p` that brought the
shape into a template with none, is `CredentialOnArgv::Param`, warned about from any source with
advice to write the password into the statement and pipe that; a written one is `Statement`,
warned about only when the statement was the argument
(`a_credential_is_blamed_on_the_part_of_argv_it_came_from`).
**Every byte of data goes through `emit`, never `print!`**, which panics when the write fails:
`schemaic list | head -3` exited 101 — no code the contract names — with a panic message on the
stderr an agent reads as the diagnosis. A `BrokenPipe` is a quiet `Exit::Ok`, the reader having
had what it wanted, and any other write error is `Exit::Failed`
(`a_closed_stdout_ends_quietly_and_any_other_write_error_fails`). The
tokio runtime is **current-thread and built here**, mirroring `--mcp-serve`: one statement on
one connection has no use for a pool and would pay its startup. **Both build it through
`block_on_own_stack`, on a scoped thread with `RUNTIME_STACK` (8 MiB), never on the main
thread**: `block_on` keeps the whole future on the calling thread's stack, and Windows gives the
main thread 1 MiB where Linux gives 8. In a debug build the MCP server's `list_schema` overflowed
it on every engine — the process died mid-call and the agent reported the server as
*connection closed* (reproduced against Azure SQL; the release build did not overflow on that
path) — and `schemaic version` overflowed too, since `dispatch`'s future carries every command's
state at once. The GUI never met it: its DB work runs on tokio's worker threads. A panic on the
runtime thread is resumed on the caller, so a bug still ends the process as it did before
(`a_future_larger_than_the_callers_stack_runs_on_its_own_thread`,
`a_panic_on_the_runtime_thread_reaches_the_caller`). `list` builds a `ResultSet` and
hands it to the same renderers a query's rows go through, so `--format=json` means the same
thing there as here and there is no second table-drawing path to keep in step. **Without
`--all` it says on stderr how many it left out**, not only when it left out everything: a
listing of three read as "these are my connections", and the fourth, with no CLI access, was
simply absent — the reader went looking for a typo. `list_note(total, shown, all)` is the pure
decision: silent under `--all` or when nothing was hidden, "K connection(s) without CLI access
not shown" pointing at `schemaic list --all` otherwise, and an empty list still no error but a
hint, since "none has CLI access yet" is the correct answer to *what may I use* and the
baffling one without it. **Nothing saved at all is a different sentence** — add one in
Schemaic, no `--all` advice — because the old single hint told a user with no connections to
turn CLI access on (`list_counts_what_it_hid`, `list_is_quiet_when_it_hid_nothing`,
`an_empty_list_says_whether_anything_is_saved`). stdout stays the rows alone. `database_for` is
the engine's implied database first (`schemaic_db::Engine::implied_database`, `main` on
SQLite, the catalogue the file names on DuckDB), then the flag, then the connection's own through `Connection::default_database`, else
`None` — an empty string there would read as a real database name to the guard's `no_database`
arm, which is why the saved name is read blank-as-none (`a_blank_saved_database_is_none`).
*First*, not a fallback, is `mcp::Endpoint::standalone`'s rule for its reason: a SQLite file has
exactly one database, so a `-d` there names nothing else. It was the flag, else the raw
`conn.database`, so `dump` and `compare` on a SQLite file demanded a `-d` that any value
satisfied. `Engine::implied_database` is `Db::implied_database`'s answer asked of the engine
alone, and the `Db` method now delegates to it, because the CLI resolves its database before it
has connected. **It takes the connection's `file`**, because on DuckDB that is what names the
database — `connection::duckdb_catalog_name`, the file's name up to its first dot. DuckDB's arm
answered `None`, on the reasoning that only an open could confirm the catalogue's name, so
`schemaic exec`, `exec --script`, `dump` and `compare` on a saved DuckDB connection refused with
*No database selected* and a hint to pick a default in Schemaic — a field the DuckDB form does
not have — while `schemaic query`, which needs none, worked. The rule itself is
`default_database(flag, conn)`, factored out for `mcp` and `compare`, whose `-d` is not in a
`Target` (`mcp_defaults_to_the_connections_database`, which covers the flag and the saved name;
`a_sqlite_file_defaults_to_main` pins the implied-first half, a `-d` and a stale saved name both
losing to `main`, and `a_duckdb_file_defaults_to_the_catalogue_its_file_names` the same on
DuckDB, a `-d other` losing to `shop`).
**`version` is answered at the top of `dispatch`, before `load_connections_readonly` runs**: it
needs no saved connection, and a damaged `connections.json` must not stop anyone learning which
build they have — the first thing asked of someone reporting it damaged. Checked by hand with a
corrupt file: `schemaic version` printed `schemaic 0.27.1` and exited 0, `schemaic list` 4. The
`match` below keeps an `unreachable!` arm for it; folding `version` into that `match` like its
peers would look tidier and put the file read back in front of it. **`completions` is answered
right after it, for the same reason** — a completion script is the parser's own shape and needs
no connection — and shares that `unreachable!` arm. **Under the AI panel's agent these two are
the only commands that answer**: next, `agent_refusal(command, under_agent)` — pure,
`under_agent` being whether `schemaic_core::AGENT_CHILD_ENV` is set, as it is in every agent
child the panel spawns and so in whatever that agent's shell runs — refuses every other command
with a `warn` and `Exit::Refused`, before anything is read or dialled, because the assistant's
way to a connection is the panel's own tools at the level the user chose, and an agent shell
running `schemaic exec` or `query` would step past both
(`under_the_panels_agent_only_version_and_completions_answer`, which holds `version` and
`completions` to answering and every other command to refusing only when the variable is set).
`agent_refusal` exempts the two by its own answer, not only by `dispatch` returning them first, so
moving the refusal above the early returns would change nothing. It is a speed bump and not a boundary —
a shell can unset the variable — and `ai/harness.md` says what does stand there. **The output
flags are judged next, still before the file is read**: `command.output_args()` resolved through
`OutputArgs::output`, and a pair that does not go together — `--no-header` with a format that
has no header — is a `warn` and `Exit::Usage` before anything is read, the way clap's own
refusals are. The resolved
`Output` is what `list`, `databases`, `ping`, `tables`, `describe`, `sample`, `search`,
`statements`, `indexes`,
`sizes`, `locks`, `sessions`, `vars`, `users`, `grants`, `run_query`, `run_explain`,
`run_exec` and `emit_rows` take in place of
a `Format`. No test pins that order; it is the code's.
**`databases` lists the names `-d` takes, because a CLI user usually starts with none.** The
app never needs a default database — the tree lists every one — so a saved connection often
has none, and on MySQL 8.4 `schemaic query -c AEU "SELECT COUNT(*) FROM company"` failed with
the server's bare `ERROR 1046 (3D000): No database selected` and nothing pointing at `-d`
(issue #2). It is `Db::fetch_databases` — the names of the list the schema tree is built from
(`Db::list_databases`, less its single-user flag), system
schemas left out, though not the ones the user hid there — rendered like `list` through
`format::render_rows` as a one-column `database` result, so `--format` means what it does
elsewhere. It takes the same `select_conn` and `connect` as the others, and a failed connection
or listing is exit 4; `deadline.rs` has what its `--timeout` does and does not bound.
**`ping` is the app's health check, run once**: `select_conn` (so the CLI-access gate and exits
2 and 3 as everywhere), `connect` (keyring or `--password-stdin`, the tunnel under `--timeout`),
then `Db::ping` — log in, `SELECT 1` — under `deadline::with_deadline`. An answer is **one
row**, `ping_rows(conn, elapsed)`: `connection`, `engine`, `endpoint`, `status` (`ok`) and `ms`,
whole milliseconds as a `UInt` and timed around `Db::ping` alone, so its login is in the figure
and the tunnel is not. It goes through `format::render_rows`, so `--format` and `--no-header`
mean what they do for `list` (`a_ping_reports_the_connection_and_its_round_trip`). **No answer
is the driver's error on stderr and exit 4, and there is no "down" row**: a script tests the
exit code, and a person reads the driver's reason on stderr, where every other failure goes.
**`tables` and `describe` are `run_catalog`, which is `run_query`'s order with a statement the
user did not type**: `select_conn`, the dialect, `database_for`, the `catalog.rs` builder, then
`query::gate` asked early as `run_query` asks it, then `connect` and `read_only_query`. A canned
statement the gate refused would be this crate's bug, but it is still refused before a login. A
builder's `None` — MySQL or PostgreSQL with no database — is a `warn` that the subcommand "needs
a database to look in", the `Refused` arm of the no-database hint below, and `Exit::Usage`, with
nothing dialled. `tables` prints its rows and the truncation warning as `query` does.
`describe` runs under `DESCRIBE_CAP`, 32 768, a bound on memory rather than a cap any real
table meets (SQLite's compile-time column ceiling is 32 767), and **zero rows is "no table or
view named 'x' in <db>", exit 2** — the command named something that is not there, as a
connection that is not there is.
**`describe --ddl`, `sample` and `search` read through `inspect.rs`, the lookup and the search the
MCP tools make** (`cli/inspect.md`). `describe --ddl` refuses `--format csv` first, before a
connection is selected — a `CREATE` statement has no place in a CSV, and the sentence is
`inspect::describe_refusal`'s, pure and tested there (`cli/inspect.md`) — then hands over to
`describe_with_ddl`, which **resolves the table once, in the catalogue, and reads both halves off
that one table**. It used to resolve the name twice: the rows through `run_catalog` and
`catalog::describe_sql`, which reads the name as a query would (`to_regclass` through the search
path, `OBJECT_ID` through the login's default schema), and the DDL through `find_described`,
whose bare name prefers `public` — so with `app.orders` and `public.orders` on PostgreSQL and
`app` first on the path, `describe orders --ddl` printed `app`'s columns over `public`'s `CREATE`
(finding S2-L1-01). Now this file's `lookup_table` comes first — `select_conn`, `perf_database`
(no database is its `warn`, the `Refused` hint and exit 2), `connect`, then
`inspect::describe_lookup` under `--timeout` — so a name the catalogue does not have is exit 2
with a `hint:` to name it as `tables` lists it before any column is read, and a read that failed
or ran out of time is `schema_read_failed`'s line and exit 4. Both arms return through
`lookup_exit(&Lookup)`, the pure split — `NotFound` 2, `Failed` and `TimedOut` 4 — that a script
retrying on 4 depends on (`a_lookup_maps_missing_to_2_and_a_failed_read_to_4`). The columns are then
`Described::columns_sql`, `catalog::describe_found_sql` over the found table's own namespace and
name (`cli/catalog.md`), asked of `query::gate` and read with `query::read_only_query` on the
handle the lookup opened — one dial, where the old flow dialled twice. As with `sample` below,
the gate is asked after the connect, since the statement cannot be built until the table is
found. **So with `--ddl` the whole answer follows the catalogue's resolution** — name it as
`tables` lists it, as the flag's help says — **and plain `describe` the server's**, unchanged; the
two can answer a bare name with different tables, which is the price of keeping plain `describe`
meaning what the name would mean in a query (`the_column_read_names_the_table_the_catalogue_found`
in `inspect.rs`).
`describe_ddl_exit` prints table and vertical as the rows and then `inspect::ddl_text` after a
blank line, and json and jsonl as one object, `inspect::ddl_json`, pretty or on one line.
**`sample <table>` is the MCP `sample_rows` read on `query`'s path.** `lookup_table` hands back a
`FoundTable` that holds the open `Db` and its tunnel, so the rows are read over the handle the
table was found on rather than a second dial; the statement is `filter::table_query` with
`BrowseKey::None` at `--limit`, and it goes through `query::read_only_query` — the text gate, a
sealed handle, `Enforce::ReadOnly` — where the tool's `sample` reads under `Enforce::Generated`.
Two things follow from that difference. The gate is asked after the connect and the catalogue
read, not before as `run_catalog` asks it of its canned statements, because the statement cannot
be built until the table is found: a refusal of it would be this crate's bug, but it would be an
exit 3 after a login. And `ReadOnly` refuses the PostgreSQL path that shadows a builtin, which is
why `mcp.rs`'s `sample` left it (`cli/mcp.md`), so on such a database `schemaic sample` is refused
where `sample_rows` answers. Its failures are `run_query`'s, through `exit_for_no_rows`.
**`search <text>` is `search_objects` with a `database`, as rows.** `select_conn`, `perf_database`
— the search reads one database in full, and none is exit 2 — then a blank text refused by
`inspect::search_refusal`, exit 2,
then `connect`, `inspect::read_schema` under `--timeout` (a failure `schema_read_failed`'s exit
4), and `inspect::search` over that one catalogue with `full` set and `--limit` as its cap,
printed through `inspect::search_result` and `emit_rows`. **Nothing found is an answer**: exit 0,
an empty result on stdout and "nothing in <db> contains …" on stderr. A capped search says on
stderr that it stopped at `--limit`, and a term shorter than `body_search::MIN_TERM_CHARS` gets a
`hint:` that definitions are searched only from three characters. No text gate is asked and no
`Enforce` session opened, for `dump`'s reason: what reaches the server is a catalogue read.
**`statements`, `indexes`, `sizes` and `locks` are the MCP performance tools' reads as rows** —
the same `Db` methods, ranked by the same `core::workload` functions and built into the same
`cli/perf.rs` tables, so a script, an agent and the app's *Performance* view are told one thing of
one server. Each is `select_conn` (the CLI-access gate, exits 2 and 3 as everywhere), then what can
be refused without the server, then `connect`, then the reads. No text gate is asked and no
`Enforce` session opened: the SQL sent is the database layer's fixed catalogue reads, with nothing
of the user's in it (`db/overview.md`). Nor is the connection's AI data level, under which the
tools withhold `top_statements` and `current_locks` below *Full* — that level is `mcp`'s alone to
read (`cli/args.md`), and here, as for `query`, CLI access is the gate. **Rows go to stdout
through `emit_rows`, in any `--format`; every note goes to stderr** — the usage note, "counted
since …", what an empty list means, that a server lists contended locks only, that the lock list
was capped — so stdout is the rows alone, and a source that is on but has counted nothing, an
index list with no findings, or a server with no locks is **exit 0 and no rows**, with its note.
**What the server cannot answer is exit 2, never an empty list**, because a script reading `$?`
and stdout would take one as "nothing is slow": the answer is not there, as a `describe` table is
not, and retrying will not bring it — `Exit::Usage`'s doc says so, and so does the help's second
line under 2. That is `statements` on a source that is off or unreadable
(`StatementReport::Unavailable`), its `reason()` on stderr and, where `enable_sql()` has one, a
`hint: to turn it on, run: <statement>` — printed, never run; `indexes --missing` off SQL Server
(`workload::supports_missing_index_hints`) and `locks` on an engine with no server sessions
(`activity::supports_activity`), **both asked of the saved connection's dialect before
connecting**; and `sizes --indexes` with an empty list where `workload::index_sizes_per_table_only`
says the engine sizes indexes per table, which only the read can tell, told apart from a database
with no indexes (exit 0) — a MySQL database of primary keys alone included, which read "no indexes
to size" and exit 0 while the predicate asked for index bytes — and `sizes` with or without
`--indexes` on an engine that reports no sizes at all (`workload::reports_sizes`, DuckDB), which
printed an empty table and exited 0. `indexes` and `sizes` need a database — `perf_database`, which is
`database_for` or a `warn`, the no-database `hint:`'s `Refused` arm and exit 2, before anything
is dialled — while `statements` passes `database_for`'s `Option` through, `fetch_top_statements`
resolving `None` to the connection's own, and `locks` has no `-d` at all. **Every read goes through
`with_deadline_read(what, read, token, timeout)`**, `deadline::with_deadline` with the reporting
added — `reading <what> failed: …` or `reading <what> exceeded Ns`, both exit 4. **Its name is
load-bearing**, and so is the shape of its call sites: `deadline.rs`'s gate is lexical, and finds a
`db.` read wrapped only when `with_deadline` (a prefix of this name) precedes it with no `;`, `{`
or `}` between, so each `format!` label is hoisted into a `what` variable above the call — written
inline, its `{database}` would end the gate's search and fail it. `indexes` reads the schema
(`fetch_schema`, the one read here that listens to its token) and then either the stats, printing
`workload::index_health`'s findings, `perf::usage_note` and — on SQL Server — a hint naming
`indexes --missing`; or `fetch_missing_indexes` at `MISSING_INDEX_ROWS` (50, the Performance
view's figure, where the tool takes `PERF_ROWS`), paired with their DDL by `perf::suggestions` and
printed through `missing_with_ddl_result`, **the DDL a column of the row** rather than the tool's
numbered text below the table (`cli/perf.md`), then a note to check each against `schemaic
indexes` before creating it. Nothing is run. `sizes` is `workload::largest` over
`fetch_table_stats` at `--limit`. **What `statements`, `sizes` and `locks` print and how they
exit is decided in `perf.rs`, not here**: `perf::statements_outcome`, `sizes_outcome` and
`locks_outcome` turn what the read returned into a `perf::Outcome` — the rows, the `Note::Warn`/
`Note::Hint` lines and whether the server `answered` — and `perf_exit` prints it and maps
`answered: false` to `Exit::Usage`, so the exit contract is unit-tested (`cli/perf.md`) where it
had been written inline after a live `connect`, which is where the primary-key-only exit 0 sat
unseen. The runners themselves still have no unit test; their argument surface is `args.rs`'s,
their tables and outcomes `perf.rs`'s.
**`vars`, `users` and `grants` are the *Server variables* viewer's and the account browser's
reads as rows, and nothing else** — the same `Db` methods, through `cli/admin.rs`'s pure tables,
with no grant or revoke beside them (that would need `run_ddl`'s preview, which has no headless
form). Each is `select_conn`, then what can be refused without the server, then `connect`, then
the reads under `with_deadline_read`; as for the performance commands, no text gate is asked and
no `Enforce` session opened, the SQL sent being the database layer's own catalogue reads.
**`vars`** refuses `--status` where `server_vars::supports_status` is false — every engine but
MySQL and MariaDB — with `admin::vars_refusal(dialect, status)`'s sentence as a `warn` and exit 2
before connecting, rather than leaving it to
`Db::fetch_server_vars`' own refusal after `connect` had read the keyring and opened any tunnel.
It then reads the settings or the counters and filters them through `admin::vars_result`; a
pattern that matches nothing is exit 0 and no rows, with a note on stderr, as `search`'s empty
answer is. **`users` and `grants` refuse
an engine with no accounts first** — `accounts_refusal`, which warns with
`admin::accounts_refusal(dialect)`'s sentence, `users::supports_users` asked of the
saved connection's dialect, a `warn` and exit 2 before dialling, so SQLite and DuckDB are told
whoever can open the file can do anything to it. Both pass `database_for`'s answer down, since
`Db::fetch_principals` reads SQL Server's database users in it and `Db::fetch_grants` PostgreSQL's
per-database privileges, and both read the accounts through `read_accounts` —
`fetch_principals` under `with_deadline_read`, then `users::sort_principals`, the browser's
order. `users` prints them through `admin::users_result` and then `Principals::note` on stderr,
what the list does not cover. `grants` picks its accounts with `admin::grant_subjects` — a name
that matches none is that function's sentence and exit 2, after the account list was read —
then makes one `fetch_grants` per account, as the browser
does, each under its own `with_deadline_read`. **That call is written inline in the loop, with
the `format!` label hoisted into `what` above it**, for `deadline.rs`'s lexical gate, as the
performance commands' are. The rows are `admin::grants_result`, then each distinct grant note
once (`admin::grant_notes`) and the account list's note, all on stderr. A failed or timed-out
read is `with_deadline_read`'s line and exit 4, and on `grants` one account's failure ends the
command with nothing printed. The runners still dial, so none is tested end to end, but what each
decides before dialling is: the two refusals are `admin.rs`'s pure functions
(`the_pre_dial_refusals_answer_by_capability`), their arguments `args.rs`'s and their tables
`admin.rs`'s. The refusals were inline `if`s in the runners until the R2-L6-01 finding, with no
test holding them — as were `describe --ddl`'s, `search`'s, `sessions`'s and the lookup's exit,
each now a pure function beside its module.
**`sessions` and `kill` are *Server activity*'s list and its Kill on the command line**
(`cli/sessions.md`). **`sessions`** is `select_conn`, then `no_sessions_refusal` —
`sessions::sessions_refusal`, `activity::supports_activity` asked of the saved connection's
dialect, a `warn` and exit 2 before dialling, so SQLite and DuckDB are told they have no server
sessions (`only_a_server_has_sessions`) — then `connect` and
`read_sessions`: `Db::fetch_sessions` under `with_deadline_read`, then `activity::prepare`, the
panel's own sort and `blocks` derivation, which also answers whether the list was cut at
`activity::MAX_SESSIONS`. The rows are `sessions::sessions_result` through `emit_rows`; an empty
list is exit 0 with a note that the command's own session is left out, and a cut one says so on
stderr. As for the reads above, no text gate is asked and no `Enforce` session opened.
**`kill <id>` is the one write among the server commands, and is asked of as `exec` is.** Its
order is the contract, and after `select_conn` it is **`sessions::kill_gate`'s**, a pure function
returning a `KillStop` (the sentence, the exit, the hint) that `kill` only prints: an engine with
no server sessions (`sessions_refusal`, the sentence `sessions` gives, exit 2); `supports_kill_kind` — SQL Server has
no `--query`, a cancel that keeps the session — exit 2; a read-only connection, saved or
`--read-only` beside a `--url`, refused with `activity::read_only_refusal`'s sentence, exit 3; and
without `--yes`, `sessions::kill_question` — the panel's confirm for a session known only by its
id — with a `hint:` to add `--yes`, exit 3. **All four are before anything is dialled**, and
**`--yes` answers the question and never a refusal**, `exec`'s rule: no flag gets a kill past a
read-only connection. The ladder was inline `if`s in `kill` until the S2-L6-01 finding, and with
it no test held the order; `the_kill_gate_refuses_in_its_order_before_dialling` (`cli/sessions.md`)
now does, a read-only connection without `--yes` included. `no_sessions_refusal` stays, but only
`sessions` calls it. Only then `connect`, `read_sessions`, and `kill_refusal` against the live
list and **whether `read_sessions` cut it** — an id the server no longer lists, or `--query` on a
session running no statement, is exit 2. `kill` used to throw that flag away, so a live session
past the first `activity::MAX_SESSIONS` was refused as "no session N" (S2-L1-03); now an id a cut
list does not hold is let through to end, and an id the server does not have meets the server's
own refusal inside `kill_session` — an error, so exit 4 rather than 2 — while `--query` on such an
id is still exit 2, for the reason `cli/sessions.md` gives. **That check catches an id that has
gone, not one the server has since handed to another connection**: the id is the caller's word,
and nothing here can tell the two apart. The kill is `Db::kill_session(id, kind)` under
`deadline::with_deadline` directly rather than `with_deadline_read`, because it is a write: a
timeout — the deadline's, or `kill_session`'s own `CANCEL_TIMEOUT`, which arrives as a connect
timeout — is **exit 5**, the kill may have landed, said with a pointer to `schemaic sessions`;
any other error is exit 4. PostgreSQL's `false` answer is read through `activity::kill_verdict`
inside `kill_session` (`db/overview.md`), and what was done goes to stderr — "ended session N" or
"cancelled the statement session N was running" — exit 0, with nothing on stdout: `kill` has no
output flags. **There is no MCP twin** (`cli/mcp.md`).
**`--watch N` re-runs `locks`, `statements` or `sessions` every N seconds** through `watched(watch,
out, tick)`: without the flag it is one tick, the command as it always was; with it,
`watch::draw_for` is asked before the first tick, so `--watch` with `--format json` is a `warn`
and exit 2 with nothing read (`watching_json_is_refused_before_the_first_tick`, which counts the
ticks run: none with the flag, one without it), and then `watch::watch` runs the tick until Ctrl+C or a tick that
does not exit 0 (`cli/watch.md`). Each tick is the whole runner — `select_conn`, `connect`, the
read — so every tick dials afresh, the one-connection-per-operation rule kept at the tick's grain.
**`export` is `run_export`, `run_query`'s order with the format judged first.** The format is
the command line's to get right, so it is resolved before a connection is selected:
`ExportFormat::from_name(--format)`, else `ExportFormat::for_path(--output)`, and neither is a
`warn` naming the six — json, csv, sql, md, html, xlsx — and `Exit::Usage`, an extensionless
output with no `--format` included. Then `select_conn`, `statement`, `query::gate` in the
connection's dialect (a refusal is exit 3 with nothing sent, as for `query`), `connect` under
`query::DEFAULT_TIMEOUT` — the export's own `--timeout` bounds the read, not the login — and
`query::read_only_export`. **The one line of success goes to stderr** — `wrote N rows to
<path>` — since stdout is not where the rows went. A failure is `run_query`'s: the message, the
no-database `hint:` when it applies, and `exit_for_no_rows`.
**`explain` is `run_explain`, `run_query`'s order around the MCP server's `explain`**:
`select_conn`, `statement`, `query::gate` in the connection's dialect, `connect`, then
`query::read_only_explain` — the one function both front ends plan through, so the CLI's plan
is the tool's, on the same read-only session behind the same gate. The gate's refusal is exit 3
with nothing sent, a standing refusal of the database layer's exit 3 after connecting, and a
server failure or timeout exit 4, with the no-database `hint:`, all as `query`. **The plan's rows go to stdout through the ordinary renderers**, by way of the pure
`plan_rows(&QueryPlan) -> ResultSet`, so `--format` and `--no-header` mean what they mean for
a query, and two details there are load-bearing. **The `ResultSet` is never marked
truncated**, even when the plan was: the renderers' capped wording points at `--limit`, which
`explain` does not have. **A cell reading exactly `NULL` becomes a real null** — `QueryPlan`
holds display text, and MySQL's empty `key` and `ref` came out of `--format json` as the string
`"NULL"`; the function's doc rests on no engine's plan writing that word as a whole cell for
anything else (`a_plan_prints_as_rows_in_any_format`). Everything else is `plan_notes`, on
stderr, since stdout is data: a `possible issue: …` line per finding of `core::plan`'s
heuristics, then a warning when the plan was cut by the server read's own cap
(`QueryPlan::truncated`) that the issues cover only the rows shown — never naming `--limit`
(`a_plans_findings_and_its_cut_go_to_stderr`). **A plan with no rows prints nothing to stdout**,
not an empty table, and says "the server returned no plan" on stderr, still exit 0
(`an_empty_plan_is_said`). Unlike the MCP tool there is no row or cell cap of this command's
own: the whole plan the server read returned is printed.
**`dump` is `run_dump`, and it is the app's Export ▸ SQL dump, not a second one** — it builds a
`core::dump::DumpRequest` and calls `dump::run`, the driver the modal calls (`cli/dump.rs`).
The usage errors come first, before anything is dialled: an output whose folder does not exist
or that is itself a folder, `output_problem` as `run_export` refuses it, then `select_conn`,
then a database — `database_for`, so SQLite's `main`, else `-d` or the connection's own, and
none is a `warn` that a dump needs one and `Exit::Usage`. Then
`connect` under `query::DEFAULT_TIMEOUT`. Then it always lists the database through
`Db::fetch_table_list`, under `deadline::with_deadline` and `query::DEFAULT_TIMEOUT` (a failed
or timed-out listing is `Exit::Failed`). **With no `-t` it names every table itself**, passing
all of their display names. That is the command's default and not the request's
— to `core::dump::plan` an empty list still means nothing was chosen, and the modal's empty
selection is unchanged; the order is not taken from the listing either, the driver's own fresh
introspection deciding it. **A `-t` name is resolved against that listing before it reaches
`plan`** — the pure `resolve_tables`, shared with `import -t`, the way `cli::compare::resolve` resolves `compare -t`:
by label (`schema::display_name`), else `schema.name` (PostgreSQL's `public.orders`, which the
label leaves bare), else a bare name only one schema has (SQL Server's `orders` for
`dbo.orders`), exactly or ignoring case where `DbSchema::names_ignore_case` — which SQL
Server's table list now carries (`mssql::names_ignore_case`, the collation probe the full read
asks too): it was always `false` there, so `dump -t Orders` failed on a `_CI_` database where
`compare -t` found it (`introspection_reads_the_schema_as_declared`, live). A name that is not
there, or one two schemas share, is a `warn` and `Exit::Usage` before any file is written.
`plan` used to take `-t` at its word, matching display names exactly: SQL Server's documented
`-t orders` and PostgreSQL's `-t public.orders` found nothing (exit 4, "Nothing to export"), and
one missing name beside a found one wrote a dump a table short with exit 0
(`a_dump_table_is_found_by_label_qualified_or_bare_name`,
`a_dump_table_that_is_not_there_or_is_ambiguous_is_refused`). The resolved name only *selects*
— it never reaches the SQL — and one that has gone between the listing and the driver's
introspection still comes back in `missing`. `--schema-only` and `--data-only` are
`DumpOptions::structure`/`data` turned off, and clap makes them a conflict. **The whole driver
runs under `with_deadline`**, the dump's own `--timeout` (an hour by default, `export`'s figure) rather than the login's, and its token is the
run's, so the deadline is a cancel the driver honours and not a dropped future. Progress is a
`dump::Progress` that prints `i of n — table` to stderr, a line per streamed table. A finished
dump prints `dump::done_note`, the modal's sentence in English, over `export::export_note`'s tally
clause, and exits 0 — unless `missing` is not empty, which `exit_for_dump_done` makes
`Exit::Failed`, since a file a table short looks like a whole one to a script reading `$?`
(`a_dump_that_left_a_named_table_out_does_not_exit_ok`); a failure prints
`export::export_failure_note` over `dump::ExportFailure`'s `Display`, naming the `.part` only where `partial` says one exists, and a deadline says it was exceeded and adds
`dump::cancel_note` — both `Exit::Failed`. **The deadline's note names the `.part` only where
there is one** (`dump_timeout_note`): the run's own `DumpOutcome::Cancelled { partial }` when it
unwound in time, and past the unwind grace, where `with_deadline` returns `None` and the run has
no answer, whether `dump::part_of(output)` exists on disk. It always passed `true`, so a dump
timed out during its schema read — before any file is created — sent the user to look for a
fragment that was never opened (`a_timed_out_dump_names_a_fragment_only_when_there_is_one`). It asks no read gate and runs no `Enforce` session:
every statement it sends is one `core::dump::plan` built, through the driver's plain
`fetch_schema` and `stream_query`, exactly as the modal's dump does. Verified through the built
CLI (per the change's author): on SQL Server 2022 `-t orders -t customers` wrote `dbo.orders`
and `sales.customers`, exit 0, and `-t orders -t nope` exited 2 with no file; on PostgreSQL
`-t public.zz_d_orders` dumped it.
**`compare` is `run_compare`, the app's *Compare with* without the window**, and every refusal
comes before anything is dialled. Its first half — the two sides chosen, read and compared — is
`read_both(conns, sides, timeout, refuse)`, which `run_apply` shares (below). `CompareSides` carries the two databases as typed, the
source connection already defaulted to `-c`'s. Each side is `select_conn` over a `ConnArgs`
with `password_stdin: false` — so CLI access is asked of **both** connections, with exits 2
and 3 as everywhere — then `default_database` for each; a side with neither a flag nor a
connection default is a `warn` naming `-d` and `--source-database`, and `Exit::Usage`. **A
database compared with itself** — the same connection id and the same name — is `Exit::Usage`
too, the message naming the two flags that would make it a comparison. Then
`compare::comparable` over the two connections' dialects, so two engines are refused as the
app's overlay refuses them, before either round trip (exit 2). Only then are the two connected,
one after the other and each under the compare's own `--timeout` rather than
`query::DEFAULT_TIMEOUT`, and the two schemas read **concurrently** — `tokio::join!` over
`read_schema`, each `Db::fetch_schema` under `deadline::with_deadline` — a failure or a
deadline on either side being its `reading <db>: …` line and `Exit::Failed` (the target's,
when both fail). **A side naming a database that is not there is such a failure on every
engine** — on MySQL/MariaDB only since `mysql::require_database` (under `mysql.rs`'s
`collect_schema`), before which a typo read as an empty schema and the script dropped every
table in the target, exit 0. Verified through the built CLI against MariaDB 10.11 (per the
change's author): `reading shop_stagin: query failed: Unknown database 'shop_stagin'`, exit 4.
Then `SchemaComparison::of(&target, &source, dialect)`, the target's dialect,
and `cli::compare::report`, whose `Err` is a `warn` and `Exit::Usage`. **The script goes to
stdout, the notes after it to stderr**, and the exit is 0 whether or not the two differ.
`side_label` names each side by its
database, adding "on <connection>" only when the two sides are different connections.
**Nothing is run, so no guard is asked**: what reaches the servers is catalogue reads, as
`dump`'s are, and the plan leaves as text for a person — a comparison's plan is applied only
through the app's preview or `schemaic apply`, both on `Db::run_planned`. Verified live on MariaDB, two databases on one
connection: a table created, one altered, one dropped and a view re-addressed into the target
by `as_read_from`; and the three refusals — no database, the same database, two engines — each
exiting 2. `run_compare` itself has no unit test.
**`apply` is `run_apply`: `compare`'s reading, `compare`'s printing, then the guard and the
run.** First `read_expected` reads and decodes `--expect`'s file, before anything is dialled: a
missing one, or one that is not text, is a `warn` and exit 2 with nothing sent, being the command
line's mistake. It reads through `read_both` at compare's `COMPARE_TIMEOUT_SECS`, 120 s, whatever its own
`--timeout` says, with a `refuse` hook that turns a read-only target into
`NotApplied::ReadOnly`'s line and exit 3 after `select_conn` and before anything is dialled —
the guard asks it again, and this is what keeps the refusal from costing two catalogue reads.
`cli::compare::select` chooses the plan, the same call `report` makes, so `-t` covers the same
objects in both commands. **An empty plan is exit 0**, said as `compare` says it — "no
differences" when nothing in scope is left out, "nothing to apply … only in what is left out
below" when something is — with the disclosures under it — **unless `--expect` names a non-empty
script**, which is exit 8 after those lines: the plan was applied already, or the databases
converged, and neither is what was reviewed. **Otherwise the plan goes to stdout
first, always**: `plan.export_script()`, byte for byte what `compare` prints, so what a person
reviewed there is what is shown here; then on stderr the headline ("the plan makes X match Y: N
objects") and `compare::disclosures`. Then `expect_refusal`, where `--expect` was given: a plan
whose `apply::printed_text` is not the file's is a `warn` with `Divergence::message` and
`Exit::Differs`, **before the guard**, so a moved database answers 8 whatever `--yes` and
`--allow-destructive` say and a CI job is told the databases moved rather than that a flag was
missing — and a read-only target, refused in `read_both`, is still 3. Only then
`apply::ApplyRequest::approved`, whose refusal is
a `warn` and exit 3, or exit 2 for `UnknownAllowance` — so an `apply` without `--yes` is a dry
run that prints the plan and exits 3. The run connects afresh through `request.connection()`
under `query::DEFAULT_TIMEOUT`, and `Db::run_planned` takes the request's runner, database and
statements under `deadline::with_deadline_unwound` at `--timeout`, `EXPORT_TIMEOUT_SECS` (an hour)
by default, unwound because a plan stopped by its deadline still owes the caller whether anything
is in effect. The write is logged as a `Source::Cli` entry, statements newline-joined (each
already ends in its `;`), detail `apply: <subject>`, `Unknown` with `stopped after Ns` where the
deadline stopped it and statements may be in effect, and `apply::outcome`'s lines follow on
stderr. **Only on exit 0** does each `after_commit` batch run, through `Db::refresh_elsewhere` —
the refresh of other databases' `SELECT *` views the app's Apply runs after its commit — with
`ddl::elsewhere_notes`' lines after it. Each is wrapped in `with_deadline` at
`query::DEFAULT_TIMEOUT` because this crate's deadline gate requires every `db.` call in
`run.rs` to be; `refresh_elsewhere` takes no token, so the deadline abandons the batch rather
than cancelling it, and the plan stands either way. `run_apply` has no unit test; its decisions
are `cli/apply.rs`'s. `--expect` was verified live on MariaDB 10.11 (per the change's author):
after a column was added to the source, a run with `--yes` and the allowances exited 8 naming
line 3 and left the target untouched; a fresh review applied, exit 0, and the same review run
again exited 8, the plan being empty by then; an empty review against nothing to do exited 0;
a missing file exited 2.
**After a failure for want of a database, a `hint:` line on stderr names the way out** — `-d
<database>`, a default picked in Schemaic, and `schemaic databases -c <conn>` with the user's own
`-c` echoed back, quoted if it has whitespace (`shell_word`, which `mcp_notice` shares).
`hint` prints it on a line of its own after
`warn`'s, so the error line stays the driver's words, and no exit code changes. Whether a failure
is that one is `core::sql::no_database_failure(message, dialect)`, and `run.rs`'s
`no_database_failure` asks it only of a `NoRows::Failed` on a run `database_for` answered `None`,
because each half alone is wrong: an unscoped run fails for every other reason too, and on
PostgreSQL a scoped run's missing table reads exactly like the unscoped one
(`a_scoped_failure_gets_no_hint`). The engines say it differently and one does not say it.
MySQL/MariaDB refuse, `ERROR 1046 (3D000)`, matched on the code and SQLSTATE. PostgreSQL never
refuses — an unscoped connection lands in a maintenance database — so what it reports is
`relation "…" does not exist`, matched only where the message *is* about the relation, at its
start or after `: `, since `column "x" of relation "t" does not exist` names one that is there.
That match is on English text, because `DbError` carries no SQLSTATE for PostgreSQL: a server
with a translated `lc_messages` loses the hint, and nothing else. SQLite answers `None`, and the
`match` is exhaustive over the dialect, per the capability rule.
**`NoDatabaseFailure` has two arms because the hint must not say a statement ran when it did
not.** `RanElsewhere` adds that it ran in the server's maintenance database — without that,
"does not exist" reads as a typo in the table name — and `Refused` does not. The first cut keyed
that wording on the dialect, and so told `exec`'s refused PostgreSQL write it had run
(`only_a_statement_that_ran_is_told_where_it_ran`). That refusal is the guard's own
`Block(GuardReason::NoDatabase)`, reached through `needs_database`, and it gets the `Refused`
hint: `GuardReason::NoDatabase` is the one value `run_verdict` and `script_verdict` both block
with, and `refused_for_no_database` matches `NotRun::Blocked(GuardReason::NoDatabase)` by
variant. It used to keep that identity by comparing the text with
`core::sql::NO_DATABASE_SELECTED`, which is now only that variant's English
(`the_no_database_refusal_is_one_reason_on_both_paths`,
`the_guards_no_database_refusal_is_recognised_and_nothing_else_is`).
**An up-front refusal of an unscoped `query` was considered and rejected.** The CLI cannot tell
from the text whether a statement needs a database — `SELECT 1`, `SELECT … FROM app.t` and `SHOW
DATABASES` all run fine without one — and PostgreSQL never reports "no database" at all. So the
server decides and the CLI adds the hint; `exec`'s up-front `no_database` arm — a PostgreSQL
statement that `needs_database`, which no read is — is unchanged.
**`run_exec` appends to the write log the GUI keeps**, so `schemaic exec` is in the same record
as the editor (`core::write_log`). `log_entry` stamps a `Source::Cli` entry under the
connection's saved name only when `write_log::is_logged` answers for the statement, because
`exec` runs reads too and the log has no business holding them — though it errs toward a
write, a `SELECT` of a writing function included on PostgreSQL and SQL Server — not on the
MySQL family or SQLite (under `write_log.rs`). The statement it records is the bound one, so a
`text` or `number` `-p` is a literal there and masked as any literal is unless the user turned
values on; a `sql` value is recorded as the code it became.
It is stamped after
`connect`, so a refusal or a connection that failed leaves no line, nothing having been sent.
`log_exec` ends it through `Entry::landed`, `exec::run`'s answer mapped by `exec_ran` — rows
affected, the message on a failure, and **`Unknown` for `NoRows::Indeterminate`** — exit 5's
statement that may have been applied in whole or in part — and for `TimedOut` alike
(`an_indeterminate_exec_is_unknown`). Its `aborted_before` is always `false`: `exec` holds no
transaction across runs, so nothing it runs is inside an aborted one. It reads `ui_state.json`'s `write_log_values` on every
run, so the one file follows the setting the user chose in the GUI, and an append that fails is
a warning on stderr that **leaves the exit status alone**: the status is the statement's, and
the write has happened either way. That append is `append_to_write_log`, which `log_exec` and
the script path below both call.
**`exec --script` is `run_script`, the app's *Run SQL script* without the window: select,
approve, scan, then connect.** `select_conn` first; then the input, built by `script_input`:
`ScriptInput::File` for a `-f <path>` that is a regular file, `ScriptInput::Bytes` for
everything else — stdin (`-f -` or `-`), the argument, and **a `-f` path that is not a regular
file** (a pipe, `/dev/stdin`, a `<(…)`, a named FIFO), read whole, once, there. A regular file is
read twice, below, and a pipe read twice is empty the second time: the run reported "0 statements
ran" and exit 0 over a migration it never applied, or "changed on disk" while the producer was
still writing, and a FIFO's second open blocked outright. **Stdin is read as bytes**
(`read_stdin_bytes`), not through `read_stdin`'s UTF-8 `String`, so the script reader's own
decoding reaches it as it reaches a file — UTF-16 by its BOM, an invalid byte replaced, a leading
U+FEFF taken off by the `Splitter` — where `- < dump.sql` used to be refused as not valid UTF-8
while `-f dump.sql` ran. Stdin together with `--password-stdin` is `Exit::Usage`, as for a
statement, and **a script given as the argument is warned about when it carries a credential**,
through `credential_on_argv` as any statement is. The readers are parameters, so the composition
is tested without a file or a pipe (`a_scripts_input_is_read_once_unless_it_is_a_regular_file`).
Then `exec::ScriptRequest::approved` (`cli/exec.rs`), whose refusal is a `warn`, the
no-database hint where it applies, and exit 3. **Then the scan**: `script::database_switches`
over the **whole** input and `script::restore_refusal` against the request's database, so a
`USE other` or `\connect other` anywhere in the file — a `mysqldump --databases` dump writes one
half-way down — is refused with its lines named, exit 3, before anything is dialled. That is
*Restore from file*'s check (the write-guard invariant's restore paragraph), not the app's script
modal's, which does not scan — **deliberately, because the two consents differ**. The app's run
is confirmed by its panel, which shows what the probe read before a button marked Run, opened
from the database node the user right-clicked; `exec --script`'s only consent is `--yes`, given
against a database named on the command line with nothing showing the file first, so a `USE
other` or `\connect other` would carry the writes off the one database that consent named. The
scan is what makes `--yes` a statement about where the script writes. A file that cannot be opened or holds no terminator is
`Exit::Usage`. Only then `connect`, under `query::DEFAULT_TIMEOUT` rather than `--timeout`, whose
script default of an hour is the run's, not the login's.
**A file is read twice, and the second read checks it is the first.** The scan's open takes a
`FileStamp`, and the reader's open asks `script::probe_still_describes` of it before handing over
a statement, answering `ReadEnd::Changed` if the file moved between the two — the same check the
app's reader makes between its probe and its run, here guarding what the scan approved. Bytes
— from stdin, the argument or a `-f` that is no regular file — have nothing to change under them
and carry `FileStamp::default()`.
The run is the app's own pair: `schemaic_db::feed_script` on `spawn_blocking`, with no progress
callback, feeding a `SCRIPT_QUEUE` channel, and `Db::run_script` in the request's database on
the other end — which on SQLite is what found `block_in_place` panicking on this crate's
current-thread runtime (`sqlite.rs`'s entry). **The runner is under
`deadline::with_deadline_unwound`, not `with_deadline`**, because a script stopped by its
deadline still owes the caller how many statements ran: `Late(Some((end, ran)))` is folded like
an in-time answer, and only `Late(None)` — abandoned past the unwind grace — has no count, which
is logged `Outcome::Unknown` with `stopped after Ns` and exits 5 saying some of the script may
have been applied. Otherwise `script::run_outcome` folds the two endings, the entry is
`Entry::ended_script(&name, &outcome)` under `Source::Cli`, stamped after `connect` as
`run_exec`'s is, and `script_report` says it on stderr — stdout stays empty. **Every ending names
the count**, a failure the line and the first 200 characters of the statement the server
refused too, since a script is not transactional unless the file said so and the count is the
answer to how much of it happened. **On SQL Server the count is of batches**
(`script::pieces_are_batches`), which is what the runner sends one at a time — a script with no
`GO` is one — and a failed batch of several statements (`script::piece_is_batch`) is said as "the
batch starting on line L failed", followed by a line saying SQL Server carries on past an error
inside a batch, so statements of it before and after the error may have been applied. "0
statements ran before it" over a table the batch had created sent the reader back to re-run what
had landed (`a_failed_tsql_batch_is_said_as_a_batch`). The write log and the app's modal were not
changed with it. **A `ScriptFailure::Changed` gets the CLI's own sentence** — the file changed on
disk between the database check and the run, so none of it was run; run it again — because
core's is the modal's, which tells the user to choose again from a summary a command line does
not have (`a_changed_script_names_no_summary`). `script_exit` maps `Done` to 0, `Failed` to 4,
**a `Failed` whose failure is `ScriptFailure::Refused` to 3** — a connect refused by a rule that
stands, as every other command exits for it (`a_standing_refusal_exits_refused_on_a_script`) —
and `Cancelled` to **5**: the deadline is the only thing that cancels this run, so a cancel is a
timeout, and the statements before it may have been applied — exit 4's "retrying may work"
would repeat them (`a_scripts_exit_says_whether_retrying_is_safe`,
`a_scripts_report_counts_what_ran_and_names_the_failure`). **Its guard order is pinned**:
`the_write_paths_refuse_before_they_connect_or_read` drives `run_script` against a `--url` whose
host does not resolve, and a script that leaves its database, a read-only connection and a
missing `--yes` must each come back exit 3 — a guard moved after the connect would answer with
the connect's failure instead. The stamp check between the reads is still the code's alone.
**`import` is `run_import`, the app's *Import* without the window: select, refuse, read the
file's columns, connect, check, load.** `select_conn` first, with exits 2 and 3 as everywhere.
**A `read_only` connection is refused next, before the file is opened** — a `warn` in
`GuardReason::ReadOnly`'s words and exit 3, with no flag to answer it, the app offering no import
on such a connection either. It is asked of the saved `Connection` inline here, not through a
minted request: an import runs no SQL the user wrote, so neither `run_verdict` nor
`script_verdict` has a statement to judge. No database (`database_for`) is a `warn`, the
no-database `hint:`'s `Refused` arm, and **exit 3**, on purpose: an import is a write, and a
write with nowhere to go is a guard-shaped refusal, as `exec`'s `Block(GuardReason::NoDatabase)`
is — where the read commands' (`dump`, `tables`, `describe`) want of one is exit 2. Then the file, all before anything is dialled: the first 64 KiB
as the CSV sniffer's head, an unreadable file being exit 2; `import::read_config` (`cli/import.rs`),
whose refusals are exit 2; `core::import::xlsx_size_refusal`, exit 2, and `memory_warning`, a
warning only — both the modal's; and `import::file_columns` for the file's column names alone —
for JSON every record's keys, the check below reading every row anyway. **A file that cannot be
parsed, or holds no columns, is exit 7**, `Exit::Rejected`, through `file_rejected`: its
`FileProblem` line, then "<file> was not imported; nothing was written", the sentence a caller
branching on 7 reads. It was exit 2, a usage error, though the command line was right and the fix
is in the file; the check's and the reader's own read errors below end the same way. Then `connect` under `query::DEFAULT_TIMEOUT` and a fresh
`Db::fetch_schema` under `with_deadline` at the same bound (a failure or timeout exit 4); `-t`
resolved by `resolve_tables`, `dump -t`'s resolver, over that schema and then looked up with
`find_by_display` (`cli/import.rs` has why not the lenient lookup), a table that is not there, a
bare name two schemas share, or a view being exit 2. Then the mapping, `import::plan_mapping`'s
(`cli/import.rs` has its steps): `auto_map` over the file's columns, corrected by
`import::apply_overrides` (a refusal exit 2), and **nothing mapped is exit 2 naming `--map`**,
`insert_columns` being empty. A column left out is one of the plan's `notes` on stderr, and
`Mapping::missing_required` a warning that the load will likely fail — both warnings, the
modal's, not refusals. **Pass 1 is `validate` over the whole file on `spawn_blocking`**, collecting
up to `IMPORT_MAX_ISSUES` (200, the app's figure) and printing the first `IMPORT_SHOWN_ISSUES`
(20) through `import::issue_line`, then `issue_tail(shown, total, more_issues)` — `shown` being
the 20 printed and not the 200 collected, the composition `core::import`'s entry records the
modal getting wrong once — then "<file> was not imported; nothing was written" and
**`Exit::Rejected`, 7**. **Pass 2 is `row_iter` on `spawn_blocking` feeding `Db::import_rows`**,
one transaction, its `ImportTarget` the table's schema and name and `insert_columns`' names,
under `with_deadline_unwound` at the import's own `--timeout`. The ending is said on stderr —
stdout stays empty: **a commit, in time or inside the unwind grace, is success**,
`imported N rows into db.schema.table` and exit 0, since a load that committed while the cancel
was on its way did import and the report never claims less than the engine delivered; an error
in time is exit 4; a late error is exit 4 too, `DbError::Cancelled` said as "stopped after Ns and
rolled back; nothing was imported" and any other late error in its own words (it is
`import_rows`' own error that says when a rollback could not be made); and `Late(None)` —
abandoned past the grace with no answer — is **exit 5**, saying the server did not answer the
cancel and to check the table before importing again. **It writes the app's record**: a
`Source::Import` entry under the connection's saved name, no `sql`, detail `import <path> into
<db.schema.table>` — `import_run`'s own shape — stamped after the check and ended `ok` with the
row count, `failed` with the message, `cancelled` for either late error, and `unknown` for
`Late(None)`, appended through `append_to_write_log` with its exit-status-preserving warning.
The same test pins its first two refusals: a read-only connection and one with no database are
each exit 3 though the host does not resolve and the file does not exist, so neither the connect
nor the read came first. The rest of its order is the code's; what it decides between reading the
file and checking it is `file_columns` and `plan_mapping`, which `cli/import.rs`'s tests compose.
**`mcp` is `serve_mcp`, and it keeps the order that makes exit 3 true.** `select_conn` first, so
`cli_access` gates it like every subcommand: a connection the user never exposed is exit 3 and
an unknown one exit 2, before the keyring is read, and the MCP client shows a server that failed
to start, with that line as its log, rather than one with a tool list
(`mcp_refuses_a_connection_without_cli_access`). Then `connect` under `query::DEFAULT_TIMEOUT`,
which is where an SSH tunnel is opened — **once, and held (`tunnels`) for the server's
lifetime**; every tool call is still its own database connection, `Db` connecting per operation.
*Once* also means never reopened: after the tunnel drops, every tool call fails until the
client restarts the server — a known limit, left as it is. Then `mcp::Endpoint::standalone` over `default_database(-d, conn)` and the connection's
`ai_data`, `.audited_as(&conn.name)` so every tool call is recorded in the agent log under the
saved name (a `--url`'s suggested one, below) (`core::agent_log`, `cli/mcp.rs`), one line on stderr, and `mcp::serve_many` until the client closes stdin — exit 0. **No
database connection is made before the first tool call**, deliberately: a database that is down
right now is an error the model sees on that call and may retry, not a server that never
started. stdout is the protocol's, so the line goes to stderr, which MCP clients keep as the
server's log, and it is `mcp_notice`: which connection is served and — when the row-reading
tools are withheld — that `run_query`, `explain` and `sample_rows` are, the level the connection
is at and the one that allows it, because a model that finds no query tool reports it as a bug
and the reason has to be in the log beside it (`the_mcp_notice_explains_a_withheld_query_tool`;
it named `run_query` alone, though `explain` was withheld with it) — and, when the endpoint has no database, that
the tools run where the server puts them unless a call names one, with `-d` and the `schemaic
databases -c <name>` that lists what to give it. An agent that does not know that sees
`relation does not exist` for a table `list_schema` just showed it
(`the_mcp_notice_says_when_there_is_no_default_database`). `connect` is handed a `ConnArgs` with
`password_stdin: false`, `mcp` having no such flag.
**Several `-c`s are the same steps, phased so that exit 3 stays true of all of them.** **Every**
connection goes through `select_conn` before any is dialled, so an exposed one followed by an
unexposed one is exit 3 without the first being opened. Then the same connection given twice is
refused, exit 2 — compared by the selected connections' ids, not by spelling, so `-c open -c #2`
naming one connection by its name and its id is caught — and so are two connections that share a
**name**, since a tool call picks one by name and the second would be unreachable. Ids are
compared only when non-zero, a `--url` connection's being the parser's placeholder `0`. Only then is each `connect`ed in turn, its tunnel opened and pushed onto a `Vec`
held for the server's life, its endpoint built by `mcp_endpoint` (below) and its
own `mcp_notice` line written, and the lot handed to `mcp::serve_many` under the saved names — a
single `-c` takes the same path, as a list of one. `-d` is the first connection's; the others take
`default_database(None, conn)`. **The notice is told which of the two it is speaking for**
(`mcp_notice(conn, rows, database, first, several)`), because two of its sentences were true only
of a lone connection. With several, a connection below *Let it read data* has its row tools
"refused on it" rather than "withheld": the listing is the union, so another connection may still
have them listed. And the no-default-database hint offers `-d` only on the first line — `-d` is
the first connection's — telling a later one to name `database` per call or pick a default for it
in Schemaic (`the_mcp_notice_explains_a_withheld_query_tool`,
`the_mcp_notice_says_when_there_is_no_default_database`). **A `--url` connection (id `0`) gets the
URL's version of that hint** — `schemaic databases --url <the same URL>` where a saved one gets
`databases -c <name>`, and "put one in its URL" where a saved one is told to pick a default in
Schemaic — since it has neither a name `-c` knows nor settings in the app (release review
R2-L8-03, the same test). **With several, each connection is announced before it is opened**:
`mcp_connecting(conn, several)` is `schemaic mcp: connecting '<name>'` on stderr ahead of its
`connect`, `None` with one. What opening it says — a keyring notice, a tunnel that failed, worded
for a one-connection command — otherwise followed the *previous* connection's notice line and read
as being about it (release review S6-L1-05, pinned in
`the_mcp_notice_says_when_there_is_no_default_database`). The names a tool call's `connection`
picks by are the saved `conn.name`s, while `-c` also takes an id or `#<id>`: a server started with
`-c 3` is still addressed as its connection's name, which `list_connections` and the notice both
print. **Every tunnel opens at the start**, as one connection's always
did: a server that comes up has every connection it lists reachable, rather than one that fails a
connection on its first call. Any one failing to `connect` ends the start with its exit, as a lone
one's did, and the tunnels already opened drop with it. `mcp_refuses_a_connection_without_cli_access` covers the phasing — the
exposed-then-unexposed pair refused with the exposed one's host never dialled, and a duplicate
`-c` a usage error.
**A `--url` is one more connection in that list, after the `-c`s**, so with any of them it is not
the default — which is why a `-c` that came from an exported `SCHEMAIC_CONNECTION` never gets
here beside one, being refused at parse time (`cli/args.rs`). It becomes a `ConnArgs { url, stdin_is_protocol }` and goes through the same `select_conn`, so
`one_off_connection`'s rules hold here as everywhere — a secret in the URL, or a sign-in as the
user, refused, exit 2, and `cli_access` implied. Its password is `SCHEMAIC_PASSWORD`'s alone (`connect`'s URL branch),
stdin being the protocol's. **Its AI data level is `--ai-data`'s, else `AiData::SchemaOnly`** — a
level nobody chose is the narrowest, as a saved connection's never-chosen one sends no rows
either — set on the selected `Cow` before the duplicate check; `--ai-data` without a `--url` is
refused first, exit 2, because a saved connection's level is the app's to set. The name it is served, logged (`audited_as`) and picked by is the one
`parse_url` suggests, which is why the duplicate check compares names: a saved connection of that
name beside it would make one of the two unreachable. `mcp_notice` knows one by its id `0` and,
when its rows are withheld, says to pass `--ai-data full` rather than to change a setting in
Schemaic it does not have (`mcp_refuses_a_stray_level_and_a_url_that_shares_a_name`,
`the_mcp_notice_explains_a_withheld_query_tool`). **The per-call refusal says the same**:
`mcp_endpoint(db, flag, conn)` builds the endpoint served — `Endpoint::standalone`,
`audited_as`, and `with_level_from_flag(conn.id == 0)`, the id `0` being `parse_url`'s mark of a
`--url` connection as it is `mcp_notice`'s — so a withheld tool is refused with `mcp.rs`'s
`NO_DATA_ACCESS_URL`, which names `--ai-data full`, rather than `NO_DATA_ACCESS_STANDALONE`'s
connection settings (`an_mcp_endpoint_knows_where_its_level_is_set`). **And its password
refusal does not offer `--password-stdin`**: `mcp_conn_args(target)` builds the `ConnArgs` list
— the `-c`s in order, then the `--url` — with `stdin_is_protocol` set on every one, which
`select_conn` hands to `one_off_connection` (`mcp_marks_every_connection_as_having_no_stdin`; its
`select_conn` step asserts only the exit, the wording being `a_url_with_a_password_is_refused`'s).
Both were known leftovers until the change that added these two functions: the notice alone said
`--ai-data`, and the refusal offered a flag `mcp` refuses to parse.
Smoke-tested by the change's author against an empty profile: `mcp --url sqlite:<file> --ai-data
full` answered `run_query`, and without `--ai-data` refused it at *Schema only*.
