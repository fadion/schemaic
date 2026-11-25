# Schemaic — roadmap

The larger pieces of work that are planned but not started, each with the decisions already taken,
what is deliberately out of scope, and the order it should land in — several sessions, a design
choice or two, traps worth writing down before anyone walks into them.

Keep it disjoint from its neighbours: a fact about the system as it *is* belongs in
the architecture document (`architecture.md` and `architecture/`), an instruction about how to
work belongs in `AGENTS.md`. When a phase here lands, its facts move into the architecture files in
the same change and the phase is deleted from this file rather than ticked off.

The first section is the next release, decided; **Under consideration** is a list of
candidates with no decision taken yet. An item moves up only with the user's say-so.

## Next release: MCP and `schemaic apply`

The MCP half has landed: the server's resources and prompts are described in the architecture
files (`architecture/cli/`). What is left is `schemaic apply`, below. Nothing further is decided;
an item moves up from the list after it only with the user's say-so.

### `schemaic apply`

Apply what `schemaic compare` prints. This is the largest headless gap: nothing runs DDL without
the GUI today. Named `apply`, not `migrate`: it makes the target match the source, the
desired-state sense of `terraform apply`, and `migrate` promises versioned migration files it
will not have.

**Decided:**

- **It compares again and applies in one step.** `schemaic apply <source> <target>` reads both
  sides live, as `compare` does, prints the plan, and runs nothing without `--yes`.
- **A plan file is a check, not an input.** `--expect <file>` compares again and refuses if the
  fresh plan differs from the file by a byte, so review-now-apply-later runs exactly what was
  reviewed or nothing. No snapshot format to design or version, and no stale plan can run.
- **Destructive steps are named, one by one.** `--allow-drop <object>` per object, matched
  against `SchemaPlan::destructive`; an unnamed destructive step refuses the whole plan. No
  blanket `--force`.
- **Its own approved request** (`ApplyRequest::approved`), beside `ExecRequest` and the two
  `ScriptRequest`s, and it refuses a read-only target outright. What the plan left out (the
  comparison's omissions) is said on stderr, so a clean run is not read as "they now agree".
- **The runner is read off the plan, never chosen by the command** — the same function the
  GUI's preview uses, in `schemaic-core`.
- **Exit codes CI can branch on**: applied or nothing to do, the plan differs from `--expect`, an
  unnamed destructive step, a failed run. On an engine whose DDL is not transactional (MySQL), a
  failed run says which statements had already gone in.
- **No MCP tool.** The MCP server never runs DDL; an agent proposes, a person runs `apply`.

**Non-goals:** versioned migrations (a directory of numbered files and an applied-migrations
table, as Flyway has); a `.sql` file or a snapshot as the source side, which needs a parser or a
scratch database to introspect and is an item of its own if it is ever wanted.

**Phases:**

1. Move the runner choice into `schemaic-core`: the app's dispatch on the preview's scope and
   `whole` reads one core answer, and `schemaic-db` runs it.
2. `schemaic apply` with the printed plan, `--yes`, `--allow-drop` and the read-only refusal.
3. `--expect`.

## Under consideration

Each item is a candidate. Nothing below is decided, and each needs a design pass with the user
before it moves up.

### `schemaic backup` and `schemaic restore`

- The GUI's backup and restore logic is in `core::launch` (`backup_file_target`,
  `backup_writes_server`, `restore_runs_a_script`) and `Db::backup_to_file`.
- `restore` is a write, so it needs the script guard (`ScriptRequest::approved`, as
  `exec --script` has) and a `--yes`.

### Restore in the GUI for DuckDB and SQLite

- Today the guide's answer is to open the backup copy as a connection. Both are file engines, so
  a restore replaces or attaches a file. It doesn't run a script.
- Trap: DuckDB holds one instance per file per process (`db::duckdb::instance`). A restore over
  a file that an open tab or a Manual transaction still holds has to wait or refuse.

### PostgreSQL row-level security policies

- `pg_policy` is already read, and dumps already restate it. `ddl` has no policy change type,
  so an editor needs one: create, alter and drop, plus `ENABLE`/`FORCE ROW LEVEL SECURITY` on the
  table. Offered through a capability, not a check for PostgreSQL.

### More inline inspections

- Each is a small, pure `core::intel` check, unit-tested like the ones already there:
  - an unused CTE or alias
  - a predicate that is always true
  - a non-sargable `WHERE` (a function wrapped around an indexed column)
  - an implicit type conversion in a comparison
  - `UPDATE`/`DELETE` without `WHERE`, shown as a diagnostic while typing as well as the confirm
    bar at run time

### Column profile popup

- For one result column: distinct count, null count and the top N values with their share.
  `core::aggregate` already computes distinct and nulls for a selection.
- Still to decide: whether it profiles only the rows already fetched (cheap, partial) or runs a
  query on the server (complete, and then it is a read that needs the read guard).

### Geometry columns as WKT or GeoJSON

- Spatial columns (MySQL's geometry types, PostGIS, SQL Server's `geometry`/`geography`) show as
  opaque binary today. Decode them to WKT in the cell and GeoJSON in the row panel. The decoding
  is pure and belongs in core. A map view is a later step, if ever.

### MariaDB sequence editing

- MariaDB sequences are listed but not editable. `RESTART` doesn't parse there and renaming isn't
  supported yet (`docs/architecture/core/ddl.md`, `supports_sequence_rename`,
  `supports_sequence_restart`). Answer those predicates from what MariaDB actually accepts.

### PostgreSQL publications, event triggers and tablespaces

- None of the three has a browse surface. `pg_publication`, `pg_event_trigger` and
  `pg_tablespace` aren't read anywhere. Browsing comes first. Editing waits until someone asks.

## Test against the hosted services

Every engine has been tested only against a self-hosted server. Each service below gets a free tier.
Fix whatever introspection trips on, and answer the `supports_*` predicates from what the server
actually offers. Don't assume it behaves like the engine it is compatible with.

- **PostgreSQL-compatible:** Supabase, Neon, CockroachDB, YugabyteDB, TimescaleDB, Aurora
  PostgreSQL.
- **MySQL-compatible:** PlanetScale, TiDB, Vitess, Aurora MySQL.
- **Cloud IAM sign-in:** verify AWS RDS IAM and GCP IAM against a real cloud account. There is
  none here yet, which is what blocks it.

A service that differs from its engine is answered by a capability, never by a check of which
service it is (`AGENTS.md`).

## Keep the DuckDB compile out of every build

The bundled DuckDB (`duckdb` with `bundled`, root `Cargo.toml`) compiles its C++ amalgamation on
every cold build, and cold builds are now what makes CI and releases slow. Measured on the
v0.40.0 runs:

| | Cold | Warm |
|---|---|---|
| CI, Windows build & test | 43 min | 9 min |
| CI, live `Build (live)` step | 19.5 min | 38 s |
| Release, Windows / Linux / macOS | 50 / 38 / 34 min | never warm |

**CI is already fine once warm.** rust-cache keeps `target/`, the C++ object comes with it, and
nothing needs adding for the steady state. Two things make CI cold: a new stable `rustc` (the
cache key carries the compiler's hash, so roughly every six weeks), and eviction.

**Releases are always cold, for a structural reason.** A tag-triggered run can restore caches from
the default branch but saves only under its own tag ref, which no later tag can read. `main`
never builds the `release` profile, so a release finds nothing to restore. (`release.yml` no
longer saves at all, and `ci.yml` saves from `main` only, which keeps the repository's 10 GB of
cache for the caches CI actually restores. The workflow comments say why.)

The first cold run after a new `rustc` costs more than the table: Rust 1.100's first run on
`main` took an hour.

### Status: parked, with one open recommendation

**The plan this section used to hold doesn't work, and an attempt at it was closed unmerged.**
It was to share DuckDB's object files through sccache, with its GitHub Actions cache backend,
so a release could reuse what `main`'s CI compiled. It rested on `[profile.dev.package."*"]`
building dependencies at `opt-level = 3` with `debug = false`, the same as `release`, so the
compiler would be invoked identically. Two facts sink it:

- **`bundled` compiles DuckDB with the `cc` crate, not CMake.** CMake is `libduckdb-sys`'s other
  route, behind its `bundled-cmake` feature, and is what forwards
  `CMAKE_C_COMPILER_LAUNCHER`/`CMAKE_CXX_COMPILER_LAUNCHER`. Under `bundled` those two variables do
  nothing. The `cc` route is wrapped through `CXX` (`sccache cl`, `sccache c++`) or
  `RUSTC_WRAPPER`, and the second also wraps every Rust crate.
- **Even wrapped, the `cc` route misses where it matters.** It unpacks DuckDB's sources into the
  build script's `OUT_DIR` and compiles them from there. That path carries a hash that changes
  with the profile (dev vs release) and with the `rustc` version, and the paths go into
  sccache's key. `SCCACHE_BASEDIRS` strips only a fixed prefix, and the hash sits below it. So a
  release would miss CI's objects every time, and so would the first build after a new `rustc`.
  Those are the only two cases rust-cache doesn't already cover.

**Open recommendation: `bundled-cmake` plus sccache.** CMake compiles from the crate's own
`duckdb-sources` directory in the cargo registry, a path that is the same across profiles and
`rustc` versions. That makes cross-profile hits plausible, though nobody has measured them. It
changes how DuckDB is built everywhere, not only in CI:

- CMake becomes a build requirement on every machine, contributors' included.
- jemalloc is on by default on Linux (`DUCKDB_DISABLE_JEMALLOC` turns it off).
- Extensions are configured differently.
- The Linux zigbuild release has to work through CMake.

Weigh those before trying it. Then measure on a branch: a cold dev build followed by a cold
`--release` build of `schemaic-db` with rust-cache off, comparing sccache's stats, on all three
OSes. The objects go in the same 10 GB of cache, so check the total stays under it.

### Non-goals

- **A prebuilt shared `libduckdb`** (`libduckdb-sys`'s download option, or a `.dll`/`.so`/`.dylib`
  shipped beside the binary). It would change every installer, add a library to sign and
  notarise on macOS, and give up the reason for `bundled` in the first place: the extensions
  linked in statically, and nothing fetched over the network.
- **A scheduled job that builds `release` on `main`** only to warm the cache. It costs three
  release builds of runner time, and another ~3 GB of a 10 GB limit.

### Traps

- **Check which route `libduckdb-sys` takes before wrapping anything.** Its features choose
  between `build_bundled_cc.rs` and `build_bundled_cmake.rs`, and a variable the other one reads
  is silently ignored. Reading the CMake route while the workspace used `cc` is how the last
  attempt went wrong.
- **`libduckdb-sys`'s `cc` build script can't re-run over a restored `OUT_DIR`.** Unpacking its
  sources panics with "directory is not empty". Anything that makes the script re-run on a cache
  restored from `main` triggers it, for example a change to an environment variable it watches
  (`CXX`, or the MSVC developer environment's variables). Change rust-cache's `key` in the same
  change, so the first run after it starts cold instead of failing.
- **On Windows, bash steps find Git's `link.exe` before MSVC's** once the MSVC developer
  environment is loaded, and Rust's linking fails. Steps that run cargo there belong in the
  default PowerShell shell.
- **The Linux release links through `cargo zigbuild`** (glibc 2.31), so it compiles with
  `zig cc` rather than CI's `gcc`. zigbuild also sets its own target-specific `CC`/`CXX`, which
  take precedence over a generic one, so sccache will miss on it, or not be used at all, unless
  the compiler it wraps is the same. Linux may stay cold even if Windows and macOS hit.
- **Check sccache's hit rate, not the wall-clock time.** A run that took less time may just have
  landed on a faster runner.

