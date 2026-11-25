# Schemaic — working notes for coding agents

A native SQL editor (Rust + [Floem](https://github.com/lapce/floem) 0.2.0), MySQL/MariaDB-first,
Zed-inspired, aiming to replace DataGrip. Workspace crates: `schemaic-core` (models + the pure,
unit-tested SQL/edit/export/DDL logic), `schemaic-db` (MySQL/MariaDB + PostgreSQL + SQLite + SQL
Server + DuckDB + SSH tunnels), `schemaic-conn` (saved connections hydrated from the OS keyring — the seam a non-GUI
front end loads a connection through), `schemaic-cli` (the headless `schemaic query`/`exec` and their
siblings, and the MCP server both `schemaic mcp` and the AI panel run; no Floem), `schemaic-ai`,
`schemaic-term`, `schemaic-ui` (the Floem views), `schemaic-app` (signal wiring, the panel's
`--mcp-serve` branch, the CLI's argv branch).

**Five engines, and they are not equal.** MySQL/MariaDB, PostgreSQL and SQL Server are full;
**DuckDB** (`db::duckdb`, embedded like SQLite) has landed in full — it reads,
runs scripts and DDL plans, introspects, exports, plans, backs up, imports, dumps to `.sql`, writes
grid edits back (on provenance read from the statement, never keyed on `rowid`) and holds a Manual
tab's transaction — pinning the file's instance, and its lock, while it does — and edits
**tables** (in place where its `ALTER TABLE` can, through a rebuild where it cannot —
`ddl::duckdb_rebuild_sql`, decided per table by `ddl::alters_in_place`), **views** and
**macros** — the parameter defaults its catalogue hides read back from an export of the schema — compares two files' schemas (creating and dropping schemas and sequences on the way),
and opens a CSV, Parquet or JSON file as a view in an in-memory session that is never saved
(`db::duckdb::DataSession`, `Connection::is_data_session`).
SQLite reads, writes, imports and edits **tables** (through the twelve-step rebuild —
`ddl::sqlite_rebuild_sql`), **views** and **triggers**, but has **no manual-transaction mode** — a
statement about SQLite rather than unfinished work (`db::session::Session::open` carries the
reason). **SQL Server** (`db::mssql`, on a vendored `tiberius` — `vendor/tiberius/PATCHES.md`)
reads, introspects, runs scripts, writes grid edits back, imports files, designs tables, edits
views, holds a Manual tab's transaction, shows query plans, dumps to `.sql`, opens `sqlcmd`, edits
triggers and routines, manages logins and database users (on Azure SQL Database contained and Entra
users, its logins being `master`'s), and signs in with a SQL login, Windows (SSPI, in the Windows
build) or Microsoft Entra through the Azure CLI, and rebuilds a table for the column changes
T-SQL's `ALTER COLUMN` cannot make (`ddl::tsql_rebuild_sql`, as SQLite's twelve-step rebuild
does), creates and drops databases and schemas, and browses, creates, edits, drops and compares
its **sequences, alias types, synonyms and XML schema collections**. What differs between the
engines now lives in the *narrow* predicates that decide how an edit is performed rather than
whether it is offered: `ddl::supports_or_replace_view`, `supports_view_rename`,
`supports_column_reorder`, `rebuilds_tables`, `alters_in_place`, `counter_is_a_default`,
`renames_indexes_in_place`,
`constraint_takes_include`, `constraint_takes_filter`, `key_clusters_by_default`, `supports_change`, `alter_column_disturbs_checks`,
`alter_column_disturbs_dependents`, `refreshes_star_dependents`, `bare_reference_is_own_namespace`,
`ddl_is_transactional`, `replace_clears_comment`, `function_needs_return_type`, `catalogue_body_is_unescaped`, `users::revoke_cascades`, `supports_deny`,
`table_grant_lifts_column_denies`, `table_revoke_clears_columns`, `blank_password_signs_in`, `drop_user_cuts_off_sessions`,
`sql::SqlDialect::read_only_is_a_rollback`, `dump::drops_up_front`, `restates_foreign_keys`,
`drop_runs_referential_actions`, `ddl::replay_replaces_routine_in_place`,
`access::drop_resets_table_access`,
`copy_table::counter_follows_written_values`,
`export::client_substitutes_variables`, `reads_dates_by_language`,
`schema::unvalidated_check_waits_for_rows`, `writes_not_valid`, `partitions_are_tables`, `restates_partitioning`
— alongside them the few that do decide whether a control is offered, because the clause
behind it is one engine's alone:
`ddl::supports_trigger_not_for_replication`, `supports_trigger_execute_as`,
`supports_trigger_firing_rank`, `supports_view_triggers`, `supports_trigger_level_choice`,
`supports_trigger_when`, `supports_trigger_update_of`, `trigger_runs_function`,
`routine_takes_language`, `takes_table_options`, `supports_column_on_update`,
`supports_unenforced_check`, `supports_view_security`, `view_replace_can_refuse`,
`supports_fk_set_default`, `supports_fk_restrict`, `supports_extensions`,
`users::accounts_have_hosts`, `launch::backup_writes_server` — and, for the *comparison* rather than any editor,
`ddl::ref_schema_is_database` and `view_definition_is_qualified`, which ask whether a field the
differ reads names the object or the database it was read from, and
`namespace_comes_with_every_database`, which keeps a schema the target already has out of the
plan — and, for *Used by*, `ddl::rename_follows`, which says which dependents an in-place rename
carries along, and `body_qualifier_is_database`, which reads SQLite's `main.` in a body as MySQL's
database qualifier while its keys still carry none. Ask a **capability**, never an
engine: a `dialect == Postgres` or `!= MySql` compiles cleanly while silently sorting a third
engine onto whichever side it happens to fall — and a *constant* in place of a capability is the
same failure with no comparison to grep for, which is why the predicates that do answer the same
for all three engines today
(`supports_view_editing`, `supports_trigger_editing`, `supports_table_design`) *compute* that answer
from `supports_change` rather than returning `true`.

**The architecture document is the reference** — the module map (one entry per source file),
the architecture invariants, the UI conventions, the Floem hazards, and the data grid end to end.
`docs/architecture.md` is its index; the document itself is split under `docs/architecture/` —
module entries under `docs/architecture/<crate>/`, most in a file of their module's name
(`<module>.md`) and the rest in a group file or their crate's `overview.md` (the index links the
file each one lives in), and one file per cross-cutting section (`invariants.md`,
`ui-conventions.md`, `floem-gotchas.md`, `popup-menus.md`, `results-strip.md`, `data-grid.md`).
Open only the file you need. A source comment citing a section of
`docs/architecture.md` by name means the file of that name. This file holds only the working rules. Keep the two disjoint: a fact about the system goes there,
an instruction about how to work goes here.

**Keep it honest as you work, not afterwards.** It is the map every contributor and every session
reads, so silent drift from the code is the most damaging kind of bug there —
`core/tests/doc_coverage.rs` catches a module nobody wrote down, and nothing catches a paragraph
that has quietly become false. Write it as part of the change that made it stale, never in a
later pass.

**`docs/roadmap.md` is the planned work** — the larger features not started yet, each with the
decisions already taken, its non-goals, its phases and the traps worth knowing before starting.
Read a feature's entry before working on it, and follow what it has decided rather than
re-deciding it; a decision that turns out wrong is changed there, with the user, not worked around
in the code. When a phase lands, its facts move into the architecture files in the same change and
the phase is deleted from the roadmap rather than ticked off.

**`docs/guides/` is the user guide** — an mdBook for the people using the app, published under
`guide/` on the GitHub Pages site by `pages.yml` at every release, beside the package repositories
(one Pages site per repository, so it can't deploy on its own). It is not exhaustive by design: a
section's overview page and a sub-page per feature where people need help. **A change a user would
notice updates its guide page in the same change**, as with the architecture document — a new
menu entry, a renamed label, a feature that now works on another engine. Many changes need none.
Bold in the guide is reserved for interface labels spelled exactly as the `en-GB` catalogue spells
them, and `core/tests/guide_labels.rs` fails on one the interface doesn't have — it is what turns
a renamed label into a red test rather than a guide that quietly lies.

Keep the four disjoint: a fact about how the system works goes in `docs/architecture/`, how a user
does something goes in `docs/guides/`, an instruction about how to work goes in this file, planned
work goes in `docs/roadmap.md`.

## Delegate the reading

The largest architecture files (`invariants.md`, `floem-gotchas.md`, `data-grid.md`,
`core/ddl.md`, `core/intel.md`) run to thousands of lines, and so do the crate's largest modules
(`ui/grid.rs`, `ui/lib.rs`, `app/main.rs`), so paging them into the main context is what runs a
session out of room. **No figures here on purpose** — they were 40–70% under the real ones by the
time anyone checked, and the rule they support does not depend on the value. If your tool can
farm a search out to a sub-agent with its own context window, do that for any multi-file discovery
and for consulting `docs/architecture/`, and take back a conclusion with `file:line` citations
rather than a transcript. Read a section by hand only when you are about to edit it, or when the
citation isn't enough.

Editing a module you are actively designing in still belongs in the main loop.

## The invariants — don't regress these

Each is stated in full, with the bug that motivated it, in `docs/architecture/invariants.md`. This index exists so you know a rule is there to be read; it is **not** a
substitute for the statement, and none of these is a style preference.

- **The write guard lives on the run action**, not in a caller of it — every path executing user
  SQL goes through `TabsActions::run`/`run_all` and `sql::run_verdict`, or through a refusal
  *strictly stronger* than it. There are **four** such refusals now — the fourth,
  `init_sql::check`, is the allowlist a connection's init SQL (session `SET`s, SQLite
  `PRAGMA`s, nothing a guard rests on) must pass before any of it runs at a connect — and the three before it:
  `sql::rerunnable_for_export`, which has no `Confirm` arm; `sql::script_verdict`, which treats
  a whole `.sql` file as a write without reading it; and `sql::read_only_reason`, a per-dialect
  allowlist of read-only statement *heads* plus a keyword deny-list — and, on PostgreSQL and
  SQL Server, an allowlist of the functions a read may call — with no confirm arm at all,
  which is the gate for both paths that run SQL with nobody at the keyboard — the MCP server's
  `run_query` tool and `schemaic query`. **A head is a spelling, not a read**: `SELECT … INTO t`
  passes it and writes, so those paths also run on a session that refuses writes by their effect
  (`Db::fetch_query_enforced` with `Enforce::ReadOnly`), and the text gate stays in front for what
  such a session still allows. SQL Server has no such session: there it is a transaction that is
  always rolled back (`db::mssql::fetch_query`), so the gate also refuses by name what a rollback
  cannot undo. **So does the editor on a read-only connection** — its run, Run All,
  a Manual tab's pinned `Session`, EXPLAIN ANALYZE and the *All rows* export all take their `Enforce` from
  the app's `session_enforce`, since `run_verdict` is a text gate too. Never a second, laxer gate. **The requests its guard mints are a
  separate list from the refusals**: `ScriptRequest::approved` for the file,
  `RerunRequest::approved` for `apply_view`, `open_table_filtered` and the grid's post-commit
  re-fetch, `cli::exec::ExecRequest::approved` for `schemaic exec` — minted against
  `run_verdict` itself, whose `--yes` answers a `Confirm` and cannot answer a `Block` — and
  `cli::exec::ScriptRequest::approved` for `schemaic exec --script`, minted against
  `script_verdict` as the app's file request is, `--yes` standing where its script panel stands —
  and `cli::apply::ApplyRequest::approved` for `schemaic apply`, which runs generated DDL rather
  than user SQL and so is minted against `apply::verdict`: a read-only target refused outright,
  the plan printed first, `--yes`, and every object a destructive step touches named.
  `read_only_reason` has no request: it is enforced inside `cli::query::read_only_query`, the one
  headless read path, which both front ends call — inside its streaming sibling `read_only_export`
  behind `schemaic export`, on `stream_query_enforced(…, Enforce::ReadOnly)`, all three on a
  **sealed** handle (`Db::sealed` — on DuckDB, a read-only instance with external access off, since
  a DuckDB read can open any file on this machine) — and inside its plan sibling
  `read_only_explain`, behind the MCP server's `explain` and `schemaic explain`, whose plain `EXPLAIN` also runs on a
  read-only session, since planning can run a function that writes. That shape is the invariant, not a detail of
  it: the guard being a
  *step* the launcher had to remember is how one `return` came to be all that stood between a
  read-only connection and a file, and how three of the four re-run affordances came to rest on
  predicates that were not about writes — the post-commit re-fetch was the last of them, and the
  census meant to catch it could not see its call, which was spelled `(run)(sql)`.
- **One SQL boundary lexer** — everything scanning SQL for string/comment/quote boundaries builds
  on `core::sql::skip_noncode`, and it is dialect-aware — down to where a `--` comment ends
  (`sql::SqlDialect::cr_ends_line_comment`: a bare CR ends one where the server's scanner says
  so, and a gate that ends it later than the server lets the server run what the gate never saw).
- **Structure-aware SQL analysis goes through `core::intel`** (a real per-dialect AST), not a new
  hand-rolled scanner. The DB stays the semantic authority. Two stated exceptions: the read-only
  gate's PostgreSQL function scan, which has to fail closed where an AST visitor fails open; and
  `ddl::tsql_trigger_parts`, `tsql_routine_parts` and `tsql_view_parts`, a T-SQL trigger's,
  routine's and view's header walked over `sql::skip_noncode`, because sqlparser's T-SQL grammar
  does not carry their `WITH` options and would re-print the body an edit has to keep verbatim.
- **One connection per operation** — every `Db` method connects, runs, disconnects. **Two**
  exceptions, both because their statements are not independent: a `TxMode::Manual` tab's pinned
  `Session`, and `Db::run_script`, which holds one connection for a whole `.sql` file (a dump's
  `SET FOREIGN_KEY_CHECKS`, its own `BEGIN`, its `DELIMITER` — all session state). **DuckDB
  keeps the rule with one difference underneath it**: each operation still takes its own
  connection, but on a database *instance* shared per file while operations overlap
  (`db::duckdb::instance`), because DuckDB refuses a second instance on one file in one process.
  The instance closes, and the file's lock goes, when the last operation ends.
- **Connection identity is the `Db` handle / `conn_id`**, never a `mysql://user:pass@host` URL. No
  credential in a URL, argv or log.
- **Connection secrets persist to the OS keyring**, not `connections.json` — saves route through
  the app's `secrets::{load,save}_connections`.
- **Own per-entity signals in a child `Scope`, and dispose it *deferred*** (`exec_after(ZERO, …)`).
- **Themable colours reach reactive styles as `fn() -> Color`**, never a captured `Color`.
- **Pure logic lives in `schemaic-core` with unit tests**; the UI/app keep thin wrappers.
- **Generated DDL is never run silently, and never emitted from a second differ** — draft →
  `ddl::diff` → `emit` → the preview modal → `Db::run_ddl` (headless, `schemaic apply`: the plan
  printed first, `--yes`, every destructive object named — `apply::verdict`); `Db::run_server_ddl` for a plan that
  creates or drops a **database** (`ddl::is_server_level`), on a connection attached to no
  particular database (`master` on SQL Server) — a `CREATE`/`DROP SCHEMA` runs inside its database
  on the ordinary path; and `Db::run_ddl_piecewise` for the plan SQL Server refuses inside a
  transaction (`ChangeSet::runs_whole`). Which runner a plan takes is read off the change set
  (`ddl::DdlRunner`, from `ChangeSet::runner` or `SchemaPlan::runner`) and dispatched by
  `Db::run_planned`, never chosen by the caller.
- **Write-back is transactional with a 1-row safety net**, and the report never claims more than
  the engine delivered (`GridWrite::plan`, `one_row_verdict`, `Rollback::note`).
- **A destructive modal action guards its own launch**, in the same step that launches it
  (`widgets::accept_launch`) — not via the disabled button.
- **One identifier quoter** — `export::ident_sql` (executed SQL) or `ident_if_needed` (SQL the user
  reads). Don't write a fifth. **Quoting is not comment-safety**: `export::comment_text` is the
  second question's answer, and nothing server-supplied reaches a `--` or `/* */` line without it.
- **A string handed to a process launcher is validated in `core::launch`** — the one place, at the
  boundary where it stops being data; no shell is ever in between, and a refusal is a `Result` the
  caller cannot skip.
- **Every schema-search surface matches through one predicate** (`schema::object_name_matches`,
  which the ER diagram's find bar calls too), and Find-Anywhere searches names → objects → columns
  → bodies in that order, undebounced — the body tier (`core::body_search`) matches definition
  text, a different question from a name, so it is no second name predicate.
- **Identifier scanning treats bytes `>= 0x80` as word bytes** — `sql::is_word_byte`/`is_word_start`
  are the only definitions, and where a name *ends* per dialect (T-SQL's `#`/`@`/`$`) is
  `sql::continues_name`.
- **A Velopack channel name is app identity, like `--packId`** — add a name, never rename one;
  the names live only in `release.yml`, so the guard is a CI step there, not a `cargo test`. **The
  published package-repository identity is the same rule, second instance**: the Pages base URL,
  `Origin`/`Suite`, the `Signed-By` keyring path and the **published key fingerprint** are written
  into users' source lists — or checked against by hand — and moving one orphans every install just
  as silently. Its guards are CI steps in `pages.yml`, for the same reason. **The application id
  (`core::APP_ID`) is a third instance** — the Linux window's `app_id`/`WM_CLASS`, the desktop
  entry's file name and the macOS bundle id at once, and the Windows toast's AppUserModelID;
  renaming it orphans every installed entry and its taskbar icon. A crate names this one, so its guard is a `cargo test`
  (`the_app_id_names_the_desktop_entry_and_matches_every_packager`) that reads every packager's copy. They were added one
  value at a time and the list above ran ahead of them: for a while only the base URL was actually
  compared, while this sentence claimed all of it.
- **Splitting `lib.rs`/`main.rs`** has its own procedure; read it before starting one.

Two further sections are load-bearing and easy to regress by not knowing they exist: **Floem 0.2
gotchas** (`docs/architecture/floem-gotchas.md` — focus and Tab handling, scroll-sync, overlays,
transitions, `with` vs `get`) and **Data grid** (`docs/architecture/data-grid.md`). Consult them before touching either area — most entries are there because the obvious
spelling shipped a bug.

## Testing (TDD is the default)

**Test-driven development is the working approach for this project.** New behavior and bug fixes
start with a failing test, then the code that makes it pass.

- **Red → green → refactor.** For any new pure-logic behavior or bug fix, write the test first (it
  fails), then implement until it passes, then clean up with the test still green. When a bug is
  reported, first add a test that reproduces it (red), then fix it.
- **Watch the new test fail against the *unfixed* tree, and say so in the commit.** Not a
  formality — it is the one check that separates a test from a decoration. A pre-release review of
  a whole fix campaign found **thirteen** tests that were green against the very bug they were
  written to guard, three of them guarding fixes in that same range. The shared defect was always
  the same: the test was written against the fix's *description* rather than its *effect*, by the
  author who already knew the property held, while the bug sat at the seam they had not written
  down — nearly always **a pure function's composition with its caller**. `overlay_open_key`'s pin
  tested the memo in isolation and never a call site, so the High regression the memo introduced
  passed it; `a_superseded_check_still_answers_the_action_that_asked` tested two predicates
  separately while the revert sat between them. If the test cannot be made to fail — because the
  fix is a deletion, or the decision lives in a view — say *that* in the commit instead of implying
  coverage. Stage the fix, `git stash` it, run the test, unstash: three commands, and it would have
  caught all thirteen.
- **Where tests live.** Pure logic belongs in `schemaic-core` (or the owning crate's `src`) with an
  inline `#[cfg(test)] mod tests`; regression tests for a bug live next to the code they guard. The
  UI/app keep thin wrappers over `schemaic-core`, so push logic *down* into a testable core function
  rather than testing it through the UI.
- **Coverage bar.** Every public function that encodes a decision (parsing, analysis, formatting,
  export, diffing, key selection, gating) must have unit tests covering the happy path, empty/edge
  inputs, and known failure modes. Prefer many small, named tests over one broad one.
- **Keep the suite green + fast.** `cargo test --workspace` must pass before any commit; tests stay
  pure (no live DB / network / filesystem — model those at the boundary). **In-memory SQLite is
  allowed** and is not an exception to that rule: it needs no server, touches no file and is
  deterministic, which is why `db::sqlite` and `db::duckdb` are the backends whose DB layer is
  tested directly — DuckDB's through a `memory:<name>` target only a `cfg(test)` build may create
  unheld.
  Use SQLite's shared-cache memory URI (`file:name?mode=memory&cache=shared`, unique name per test)
  where several connections must reach one database, as the write paths do — a plain `:memory:` is
  private to one connection, and a temp file would break the rule for real. **Three cases are
  sanctioned to break it, each with the user's say-so**: `export::export_xlsx_chunks` (why, and what
  it costs, is in `docs/architecture/core/export.md`); `db::duckdb`'s
  `a_sealed_file_is_opened_read_only`, since `AccessMode::ReadOnly` needs a file to open and an
  in-memory instance has none; and `db::duckdb::read_macro_defaults`, whose `EXPORT DATABASE` of an
  empty schema copy writes a directory under the system temp directory — every DuckDB test that
  reads a macro with a parameter default goes through it, DuckDB 2.0.0 having no in-memory
  filesystem to export to (`docs/architecture/db/duckdb.md`). Read them as a closed list, not as
  licence for a fourth: anything else wanting a real file still models it at the boundary. Don't commit with failing
  or `#[ignore]`d tests unless the user asks. **Reading the repository's own source is the one
  exempt kind of filesystem access**, because there the thing under test *is* a file:
  `core/tests/doc_coverage.rs` asserts every `src/*.rs` module is named somewhere in the
  architecture files and that the index links every one of those files (a new module fails it
  until some architecture file names it — its own or its group's, linked from
  `docs/architecture.md`; the test checks the mention, not which file holds it), and the
  `ui::source_gate` family scans `.rs` files for a pattern an invariant forbids. That is a whole
  family, not one test — this line said "the single exception is `doc_coverage.rs`" while a
  couple of dozen source files were already doing it.
- **Architecture invariants are test-enforced where possible** — e.g. the single SQL boundary lexer,
  the 1-row write-back safety net, and edit-model key selection all have regression tests; extend
  them rather than working around them.

## Build & run

- `cargo build` / `cargo run -p schemaic-app`.
- **Windows:** if the app is running, the linker can't overwrite `target/debug/schemaic.exe`
  ("Access is denied"). Stop it first (`Get-Process schemaic | Stop-Process -Force`).
- Visual and interaction changes: **build only, and write the hand checks down where they will
  outlive the round.** A check names four things: the setup, the exact action, what should happen,
  and what would mean the fix is wrong. Put it **in the commit message** — that is the only place
  guaranteed to still exist when someone runs it. A review in progress may collect them in
  `review/` as well, but that directory is gitignored and goes away with the round, so it is a
  worklist, never the record. There is no screenshot harness in this repository.

- **The app may be launched from a session, but only sandboxed, and only when the desk is free.**
  A naive launch writes the user's real `%APPDATA%\Roaming\schemaic` — tabs, expansion set, active
  connection — and rewrites the `.bak` sibling in the same save, so there is no pre-agent restore
  point. That is a reason to redirect the profile, not a reason never to launch:
  `core::persist::config_dir` resolves it from the **`APPDATA` environment variable**, so
  `$env:APPDATA = "<scratch>\profile"` before `Start-Process` gives a wholly throwaway one.
  Copy `connections.json` in and the real connections come with it — the keyring is keyed on the
  constant service `schemaic` with per-connection accounts, so secrets resolve while every piece of
  throwaway state stays throwaway. Verify the isolation by mtime afterwards rather than assuming it.

  `PrintWindow(hwnd, hdc, PW_RENDERFULLCONTENT)` captures the Floem/wgpu window at full fidelity,
  needs no foreground, and catches in-window overlays (menus, the completion ring). `SendKeys`
  plus `SetCursorPos`/`mouse_event` drives it. **Two standing limits:** driving it takes the
  foreground, so ask before running while the user may be working; and the redirected `APPDATA`
  breaks AI-harness auto-detect and the DBeaver/HeidiSQL import, so anything behind Ctrl+K cannot
  be reached this way. Never type SQL through `SendKeys` — it eats `(`, `)`, `{`, `}`, `^`, `%`,
  `+` and `~` as metacharacters; put it on the clipboard and paste.

  **Prefer a test to a screenshot wherever one can fail.** This is for the tier where none can —
  floem focus, layout, placement — and for settling a finding whose fix sketch is a guess.

## Writing the UI's words

- **No ellipsis on a menu label.** `Create database`, never `Create database…` (or `...`). The
  convention that an entry opening a dialog trails three dots is a Windows-menu habit this app does
  not follow, and every label in it is written without one — a new entry that carries one is the
  odd one out, which is why it kept having to be corrected after the fact.
  `source_gate::no_menu_label_ends_in_an_ellipsis` now fails on a literal label that carries one;
  a label built at run time it cannot see.
- **Sentence case for every label, title and command name** — *Manage connections*, *Toggle
  word wrap*, *Find anywhere*, never Title Case. Only a proper noun or an acronym keeps its
  capitals (*AI*, *UI*, *SQL*, *Microsoft Entra*, *Azure CLI*), and an engine's own term keeps its
  spelling (*Verify CA*). The palette and the modal titles were in Title Case while every menu
  was not, and the mix was reported as inconsistent.
- **British spelling in everything a user reads** — labels, menus, hints, notices, prompts the app
  sends as the user's message, README: *colour*, *favourite*, *optimise*, *summarise*, *analysed*,
  *licence* (the noun). Mixed spelling was reported as confusing. Three things keep the US form on
  purpose: a **SQL keyword** (`ANALYZE`, `OPTIMIZE`, `MATERIALIZED`, and the plan modal's
  *Analyze* toggle that names `EXPLAIN ANALYZE`); **third-party text** quoted verbatim (PostgreSQL's
  function descriptions in `pg_builtins.rs`, which a live test compares to the server's; SQLite's
  *tokenizer*); and **persisted names** — serde keys and file names like `color`,
  `prominent_color`, `favorites.json`, `db_colors.json` — which saved data already uses.
  Identifiers are code, not prose, and keep whatever they have. As labels move into the string
  catalogue (`tr!`, `crates/schemaic-ui/i18n/en-GB/schemaic.ftl`), the rule moves with them:
  that file is British English, and it is the source every translation is made from.

## Never bulk-rewrite source with a script

**Do not use `sed -i`/`awk`/`perl -i` (or any generated script) to edit `.rs` files in place.** Use
the editor tools, one site at a time, driven by the compiler's error list. Adding a field to a
widely-constructed struct breaks 20+ literals and the temptation to "just script it" is exactly
when this goes wrong.

This is written down because it already destroyed ~900 lines across seven files in one command. The
awk had a line-buffering bug: it printed a held line only on *some* paths, so every branch that
didn't print silently dropped a line. The damage isn't localized to the intended matches — it's
scattered through whole files — and it compiles-ish, so the error list *shrinks* and looks like
progress. Recovery was only cheap because the tree happened to be committed a few minutes earlier.

If a mechanical edit really is unavoidable:

- **Commit (or stash) first.** A dirty tree plus an in-place script is how uncommitted work dies.
- Verify with `git diff --stat` **before** trusting the build: net line count should match what you
  intended. Mass deletions are the tell — a shrinking error count is not.
- Prefer a change that avoids the churn (a `Default` derive + `..Default::default()`, a constructor,
  a `From` impl) over a change that requires touching every call site.

Recovery, if it happens anyway: `git show HEAD:<path> > <path>` per file. Plain `git checkout --`
/`git restore` may be blocked as a destructive operation, and `git show` is read-only.

## Commits & releases

- **Sync with the remote before starting work and before every commit**, on whatever branch you
  are on: `git fetch`, then compare the branch with its upstream
  (`git rev-list --left-right --count HEAD...@{u}`). If it is behind, bring the remote in first. If
  it has diverged, stop and ask the user how to bring the two together, and do it before going on.
  Work goes on from more than one machine and session, so a local branch can fall behind without
  anyone here pushing. A release was once cut on another machine while 111 commits piled up here
  on the stale `main`, and the divergence, with its merge conflict, only came to light at release
  time.
- **Never commit unless the user explicitly asks.** Making edits does not imply committing — leave
  changes in the working tree. Same for `git tag`/`git push`. Amending is fine when the user is
  iterating on a commit.
- **Always run `cargo fmt --all` before a push.** CI (`ci.yml`) fails the build on an unformatted
  tree (`cargo fmt --all --check`), and it's historically the most common CI failure. Run it and
  commit any resulting changes *before* `git push` — verify with `cargo fmt --all --check` (exit 0).
- **Conventional Commits** — `type(scope): subject`, imperative, no trailing period, lower-case
  after the colon. Types: `feat`/`fix`/`refactor`/`perf`/`docs`/`test`/`chore`/`build`/`ci`. Scope
  = the crate/module the change centers on (`grid`, `editor`, `schema`, `ai`, `sql`, `theme`, `db`,
  `ci`…); omit only when cross-cutting. Optional body (blank line first) explains the *why*. **No
  attribution trailer** — no `Co-Authored-By:`, no "Generated with" line; the history was rewritten
  once to strip them and a new one puts it straight back. Example:
  `feat(grid): add row cloning via context menu`.
- **Version bumps are explicit-only.** Bump only when asked; never as a side effect of an unrelated
  commit. Edit **one** place — `[workspace.package].version` in the root `Cargo.toml` (all crates
  inherit via `version.workspace = true`; never a per-crate `version`). Commit as
  `chore: release vX.Y.Z`.
- **Releases are tag-driven.** Bump → commit → `git tag vX.Y.Z && git push origin vX.Y.Z` (keep tag
  and `Cargo.toml` in sync). The tag triggers `release.yml` (Linux + Windows binaries → GitHub
  Release); `ci.yml` runs fmt + clippy (`--features schemaic-db/live-tests -- -D warnings`) +
  **rustdoc (`RUSTDOCFLAGS=-D warnings cargo doc --workspace --no-deps --document-private-items`)**
  + `cargo deny` + build/test on push/PR, and clippy again on the Windows and macOS test legs,
  for the `#[cfg(...)]` code Linux never compiles. Keep the tree green before tagging. The rustdoc gate is
  the one no local habit runs, and a doc link pointing at a renamed item has failed a push on
  exactly it — in PowerShell that check is
  `$env:RUSTDOCFLAGS = '-D warnings'; cargo doc --workspace --no-deps --document-private-items`,
  since the POSIX env-var prefix is a parse error there.
