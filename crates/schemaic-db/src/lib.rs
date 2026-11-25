//! Database access for Schemaic: the [`Db`] façade and the engine dispatch
//! behind it.
//!
//! **Three engines, and three modules.** Every public method here connects,
//! runs, disconnects (the one-connection-per-operation invariant, with its two
//! stated exceptions in [`session`] and [`Db::run_script`]), and dispatches on
//! [`Engine`]: MySQL to [`mysql`], PostgreSQL to [`pg`], SQLite to [`sqlite`].
//! **No `Engine::MySql` arm here runs a statement** — every one of them is a
//! call into [`mysql`]. Two things that sounds like and is not, both worth
//! stating so neither is over-read:
//!
//! *Not* "no arm builds SQL". SQLite's arm of [`Db::fetch_table`] still assembles
//! its `SELECT … LIMIT` inline and re-enters [`Db::fetch_query`]; `fetch_table`
//! is not one of `ENGINE_ENTRY_POINTS`' names, so the census below never looks
//! at it.
//!
//! *Not* "no statement text is left". `lock_wait_sql` writes MySQL's
//! `SET SESSION lock_wait_timeout`, and `TxScope` writes `BEGIN`, `COMMIT` and
//! `ROLLBACK TO SAVEPOINT` — both stay because more than one engine reads them,
//! and both are strings an engine module runs rather than statements this file
//! sends. **This file now sends none**, which is a property rather than a claim:
//! `the_dispatcher_executes_nothing_itself` scans it for the driver's own verbs.
//! `Db::kill_query` was the last one, a `query_drop` of `KILL QUERY <id>`, and it
//! is [`mysql::kill_query`] now — beside the `kill_session` that had been writing
//! the same statement a second time all along, which is the thing being in one
//! file buys.
//!
//! What is left of MySQL's here is [`Db`]'s **connection plumbing**: `open`,
//! `open_serverless`, `opts`, `opts_with_tls` and `dial` all speak `mysql_async`,
//! and nothing in `pg.rs` or `sqlite.rs` calls any of them — those two build their
//! own clients. That sits here because it belongs to the handle rather than to an
//! operation, and moving a type's constructor out of the module that defines the
//! type is a different question from moving its bodies.
//!
//! For most of the crate's life that was not true. MySQL had no module — its
//! bodies were inline below, so `pg.rs` and `sqlite.rs` were peers of each other
//! and of nothing else, and this paragraph had to open by warning about it. Both
//! tests that hold the convention could only ever check two engines out of
//! three, and the engine that ships most was the one they could not check.
//!
//! What makes the dispatch bearable is that [`Engine`] is an enum: a fourth
//! variant is a compiler error at every dispatch site. What it does not catch is
//! a fourth engine *module* that omits a function, since the engine interface
//! here is a **naming convention rather than a trait** — deliberately, because
//! the signatures genuinely differ (`sqlite::fetch_query` takes no database,
//! since there is one; `mysql::run_batch` takes a `USE` scope its peers have no
//! statement for). `ENGINE_ENTRY_POINTS` is that convention written down, and
//! `every_engine_module_answers_the_whole_interface` is what holds a module to
//! it.
//!
//! **What stays here is what more than one engine reads.** `assemble_schema`,
//! `ColRow`, `IdxRow`, `FkColRow`, `TxScope`, `DdlError`, `lock_wait_sql`,
//! `next_batch_off_executor`, `order_by_clause` and the `NumKind` / `num_kind` /
//! `parse_as` / `parse_typed` family are all called from `pg.rs` despite some of
//! them wearing MySQL-flavoured vocabulary, and moving any of them into an
//! engine module would make another engine depend on a module named for one it
//! is not. `ident_sqlite` is the mirror-image trap: it belongs to `sqlite.rs`
//! and sits here beside nothing in particular.
//!
//! A query runs on a **dedicated connection** whose id is captured up front, so
//! it can be cancelled server-side from a second connection — `KILL QUERY` on
//! MySQL, `pg_cancel_backend` on PostgreSQL, the interrupt handle on SQLite —
//! and stops at a row cap.
//!
//! # The MySQL backend
//!
//! Statements go over the **text protocol**. Built on [`mysql_async`] (not
//! sqlx): we need the per-column wire metadata — `org_table` / `org_name` / key
//! flags — that the MySQL protocol sends in every column-definition packet,
//! which is the foundation of the editing system. sqlx's MySQL driver parses
//! that packet but keeps only the alias name + type, so it can't tell which real
//! table/column a result cell came from.

mod cloud_iam;
pub mod duckdb;
mod entra;
pub mod mssql;
pub mod mysql;
pub mod pg;
pub mod session;
pub mod sqlite;
pub mod ssh;
mod tls;

pub use session::{Outcome, Session};

use std::collections::HashMap;

use mysql_async::{Conn, OptsBuilder};
use schemaic_core::activity::{self, KillKind, SessionInfo};
use schemaic_core::blob::{BlobRef, BlobValue};
use schemaic_core::import::RowError;
use schemaic_core::model::{
    ErrorSource, GridWrite, RefetchRow, RefetchTemplate, ResultBuilder, ResultSet, Value,
};

use schemaic_core::schema::{
    ColumnInfo, DbSchema, EventSource, ForeignKeyInfo, IndexInfo, TableInfo, TriggerSource,
};
use schemaic_core::server_vars;
use schemaic_core::stats::{SchemaStats, count_rows_sql};
use schemaic_core::users::{self, Grants, Principal};
use tokio_util::sync::CancellationToken;

/// [`DbError::Refused`]'s value, where every producer in this crate names it.
pub use schemaic_core::model::DbRefusal;
/// [`DbError::QueryFailed`]'s value.
pub use schemaic_core::model::QueryFailure;
/// [`DbError::ConnectFailed`]'s values.
pub use schemaic_core::model::{ConnectFailure, SshFailure, SshPhase, TlsFailure};

#[derive(Debug, Clone, thiserror::Error)]
pub enum DbError {
    #[error("connection failed: {0}")]
    Connect(String),
    /// A [`DbError::Connect`] in Schemaic's words around the driver's
    /// ([`schemaic_core::model::ConnectFailure`]): displayed the same way, and
    /// worded by the interface in its own language.
    #[error("connection failed: {0}")]
    ConnectFailed(schemaic_core::model::ConnectFailure),
    #[error("query failed: {0}")]
    Query(String),
    /// A [`DbError::Query`] the server **placed**: `at` is its 1-based
    /// character index into the statement text as sent — PostgreSQL's `P`
    /// field, and only that one (an `Internal` position indexes a query the
    /// server built itself, a function body's, never the user's text).
    /// Produced on the run path alone (`pg::run_err`), where the text sent is
    /// the editor's with its `:name` parameters substituted — the editor maps
    /// the position back through them (`params::template_position`);
    /// everything else is told as before.
    #[error("query failed: {message}")]
    QueryAt { message: String, at: usize },
    /// A [`DbError::Query`] in this crate's own words, some around the
    /// server's ([`schemaic_core::model::QueryFailure`]): displayed and sourced
    /// the same way, and worded by the interface in its own language.
    #[error("query failed: {0}")]
    QueryFailed(schemaic_core::model::QueryFailure),
    #[error("query cancelled")]
    Cancelled,
    /// **Schemaic's own sentence**, not the server's — a refusal written before
    /// anything was sent (`sqlite::open_target`, the SQLite manual-mode
    /// backstop, an `sql_mode` that would not pin), or this crate's account of
    /// what an operation did (a Commit that found the block aborted). Rendered
    /// as written: it is already the
    /// whole sentence, and "query failed:" in front of "Commit cancelled — …"
    /// named a failure that was the user's own act.
    ///
    /// The variant exists because [`DbError::modal_source`] reads provenance
    /// off it, and `Query`/`Connect` carried these sentences too — so the bar
    /// offered *AI fix* on a `SELECT 1` whose session set-up had refused, and
    /// the modal *Explain* on a Stop. The producer is the one place that knows
    /// whose words these are, so it says so here.
    ///
    /// A value ([`schemaic_core::model::DbRefusal`]), so the interface says it
    /// in its own language; `Display` is the English.
    #[error("{0}")]
    Refused(schemaic_core::model::DbRefusal),
    /// A write path failed — the grid's write-back, an import, a copy — and
    /// here is what its rollback achieved, as a value the interface can say in
    /// its own language. Displayed as the `Query` or `Refused` it replaced
    /// ([`schemaic_core::model::WriteFailure::message`]).
    #[error("{}", .0.message())]
    Write(schemaic_core::model::WriteFailure),
}

impl DbError {
    /// Whose words this error is, for the error modal and the editor's error
    /// bar ([`ErrorSource`]). A rejected statement is the statement's failure —
    /// "AI fix" has SQL to rewrite. A refused connection is the server's words
    /// but about no statement, so it is explained and never fixed. A cancel is
    /// the user's own act, or Schemaic's watchdog, and has nothing to explain;
    /// nor has a [`DbError::Refused`], which is Schemaic's own sentence.
    ///
    /// Not `source()`: `std::error::Error` already has one, and an inherent
    /// method shadowing it would answer a different question under the same
    /// name.
    pub fn modal_source(&self) -> ErrorSource {
        match self {
            DbError::Query(_) | DbError::QueryAt { .. } | DbError::QueryFailed(_) => {
                ErrorSource::Statement
            }
            DbError::Connect(_) | DbError::ConnectFailed(_) => ErrorSource::Server,
            DbError::Cancelled | DbError::Refused(_) => ErrorSource::App,
            DbError::Write(f) if f.cause.is_statements() => ErrorSource::Statement,
            DbError::Write(_) => ErrorSource::App,
        }
    }

    /// How a script run ends when its connection could not be opened for
    /// this reason: a refusal that stands ([`DbRefusal::stands`]) apart from
    /// a connect that failed, as every other path keeps them apart.
    pub(crate) fn script_connect_end(&self) -> schemaic_core::script::ExecEnd {
        use schemaic_core::script::ExecEnd;
        match self {
            DbError::Refused(r) if r.stands() => ExecEnd::Refused(self.to_string()),
            _ => ExecEnd::Connect(self.to_string()),
        }
    }

    /// A write path's failure with what its rollback achieved — see
    /// [`DbError::Write`].
    pub(crate) fn write(
        cause: schemaic_core::model::WriteCause,
        undone: Option<schemaic_core::model::Rollback>,
    ) -> DbError {
        DbError::Write(schemaic_core::model::WriteFailure { cause, undone })
    }

    /// Where the server placed the error, as [`DbError::QueryAt::at`] says.
    pub fn position(&self) -> Option<usize> {
        match self {
            DbError::QueryAt { at, .. } => Some(*at),
            DbError::Query(_)
            | DbError::QueryFailed(_)
            | DbError::Connect(_)
            | DbError::ConnectFailed(_)
            | DbError::Cancelled
            | DbError::Refused(_)
            | DbError::Write(_) => None,
        }
    }

    /// This error for the shared modal, raised by something that is **not** the
    /// editor's statement — a grid Commit, a Manual tab's `COMMIT`/`ROLLBACK`.
    /// Its SQL is Schemaic's, so a statement's failure is explained and never
    /// "fixed" into the buffer; a cancel or a refusal of Schemaic's own is
    /// offered neither.
    ///
    /// **One composition, where the commit arm restated it** as "`Cancelled` is
    /// `App`, everything else `Server`" — which offered *Explain* on "Commit
    /// cancelled — …", this crate's account of the user's own Stop.
    pub fn modal_about_another_statement(&self) -> schemaic_core::model::ModalError {
        schemaic_core::model::ModalError::new(self.to_string(), self.modal_source())
            .about_another_statement()
    }
}

#[cfg(test)]
mod modal_source_tests {
    use super::{DbError, DbRefusal};
    use schemaic_core::model::ErrorSource;

    /// **A script's connect refused by a rule that stands is a refusal**, so
    /// `exec --script` exits 3 for it as `exec` does — not a failed connect,
    /// whose 4 says retrying may work.
    #[test]
    fn a_standing_refusal_ends_a_script_as_refused() {
        use schemaic_core::script::ExecEnd;
        assert!(matches!(
            DbError::Refused(DbRefusal::BackupInTerminal).script_connect_end(),
            ExecEnd::Refused(_)
        ));
        assert!(matches!(
            DbError::Refused(DbRefusal::CommitAborted).script_connect_end(),
            ExecEnd::Connect(_)
        ));
        assert!(matches!(
            DbError::Connect("refused".into()).script_connect_end(),
            ExecEnd::Connect(_)
        ));
    }

    #[test]
    fn only_a_statements_failure_is_offered_a_fix() {
        assert_eq!(
            DbError::Query("x".into()).modal_source(),
            ErrorSource::Statement
        );
        assert_eq!(
            DbError::Connect("x".into()).modal_source(),
            ErrorSource::Server
        );
        assert_eq!(DbError::Cancelled.modal_source(), ErrorSource::App);
        assert_eq!(
            DbError::Refused(DbRefusal::CommitAborted).modal_source(),
            ErrorSource::App
        );
        // A write path's failure is the statement's when its cause is, and
        // Schemaic's account of a Stop or a refusal of its own otherwise —
        // the `Query` and `Refused` it replaced.
        use schemaic_core::model::{Rollback, WriteCause};
        for (cause, source) in [
            (WriteCause::Server("x".into()), ErrorSource::Statement),
            (
                WriteCause::Batch {
                    rows: 2,
                    wrote: 1,
                    affected: false,
                },
                ErrorSource::Statement,
            ),
            (WriteCause::CommitCancelled, ErrorSource::App),
            (WriteCause::ImportCancelled, ErrorSource::App),
            (
                WriteCause::Refused(DbRefusal::CommitAborted),
                ErrorSource::App,
            ),
        ] {
            let e = DbError::write(cause, Some(Rollback::Unknown));
            assert_eq!(e.modal_source(), source, "{e}");
        }
    }

    /// Off the editor, a statement's failure is the server's words about SQL
    /// Schemaic wrote, and Schemaic's own sentences stay its own.
    #[test]
    fn off_the_editor_nothing_is_fixed_and_schemaics_words_are_not_explained() {
        let src = |e: DbError| e.modal_about_another_statement().source;
        assert_eq!(src(DbError::Query("x".into())), ErrorSource::Server);
        assert_eq!(src(DbError::Connect("x".into())), ErrorSource::Server);
        assert_eq!(src(DbError::Cancelled), ErrorSource::App);
        assert_eq!(
            src(DbError::Refused(DbRefusal::CommitAborted)),
            ErrorSource::App
        );
    }

    /// A refusal is already the whole sentence; nothing is prefixed to it.
    #[test]
    fn a_refusal_renders_as_written() {
        assert_eq!(
            DbError::Refused(DbRefusal::BackupInTerminal).to_string(),
            "A server database is backed up by its own tools, in the terminal."
        );
    }
}

/// One block of an export on its way from the server to the file — or the reason
/// there will be no more.
///
/// The error rides the **channel** rather than only being returned from
/// [`Db::stream_query`], because the writer is on the other end of it and would
/// otherwise see a closed channel and call the file finished. A partial export
/// that reports success is the failure mode this whole path exists to avoid.
pub type ExportChunk = Result<ResultSet, String>;

/// Where a row loop puts the rows it reads.
///
/// The three engines each have one row loop, and each is the product of a long
/// argument with its driver — PostgreSQL's is `simple_query_raw` precisely so the
/// cap can apply before the result materialises, MySQL's chooses per caller
/// whether to abandon or drain the stream, SQLite's is the blocking half of a
/// `spawn_blocking`. **Streaming a whole table is a second destination for those
/// rows, not a second way to read them**, so it is a parameter here rather than
/// three more loops that would have to be kept in step with the originals.
pub(crate) enum RowDest {
    /// Accumulate into one [`ResultSet`], stopping at this many rows and
    /// reporting `truncated` — every ordinary query.
    Capped(usize),
    /// No cap: hand over every `chunk` rows as their own [`ResultSet`], so an
    /// export reaches the disk as it comes off the wire and memory stays bounded
    /// by one chunk. `sent` counts what went out.
    Chunked {
        chunk: usize,
        tx: tokio::sync::mpsc::Sender<ExportChunk>,
        sent: u64,
    },
}

/// How much **text** one streamed chunk may hold before it is handed over,
/// whatever its row count.
///
/// 32 MiB, and the figure is chosen against the pipeline rather than against a
/// row: up to four chunks are in flight at once (one filling, two queued on the
/// bounded channel, one rendering), so this is a ~128 MiB ceiling on the
/// export's own footprint — the "megabytes rather than gigabytes" the row budget
/// claimed and could not deliver. Well above any per-row cost, so an ordinary
/// narrow table still flushes on its row count and pays nothing for this.
///
/// It bounds the *arena* — the cell text — and not the whole `ResultSet`, which
/// also carries one offset word per cell. That part is proportional to
/// `rows × columns` and is already bounded by the row count.
pub(crate) const CHUNK_BYTE_BUDGET: usize = 32 * 1024 * 1024;

impl RowDest {
    /// The row cap to stop at. A stream has none — the point of it — and
    /// `usize::MAX` says so without every loop growing a second branch around
    /// the comparison it already makes.
    pub(crate) fn cap(&self) -> usize {
        match self {
            RowDest::Capped(cap) => *cap,
            RowDest::Chunked { .. } => usize::MAX,
        }
    }

    /// Has the builder filled a chunk — **by rows or by bytes**? Always false for
    /// [`RowDest::Capped`], which flushes nothing.
    ///
    /// The row count alone was a budget in the wrong unit. A chunk is
    /// `chunk × the row width` and nothing bounds a row's width: the channel
    /// holds two, the loop is filling a third and the writer is rendering a
    /// fourth, so a table of 1 MB documents put ~40 GB in flight against a
    /// constant whose own doc promised "megabytes rather than gigabytes". The
    /// only thing that stopped it was the per-column 512 MiB arena ceiling, and
    /// hitting *that* is the data loss `ExportTally::blanked` now reports.
    ///
    /// So a chunk also ends when its text passes [`CHUNK_BYTE_BUDGET`], which
    /// makes the promise true for any row width: the block goes out smaller and
    /// more often instead of larger.
    pub(crate) fn chunk_full(&self, rows: usize, bytes: usize) -> bool {
        matches!(
            self,
            RowDest::Chunked { chunk, .. } if rows >= *chunk || bytes >= CHUNK_BYTE_BUDGET
        )
    }

    /// How much room to give the next chunk's per-column buffers — the chunk
    /// size for a stream, nothing for a capped read, which never starts a second
    /// builder.
    pub(crate) fn chunk_capacity(&self) -> usize {
        match self {
            RowDest::Capped(_) => 0,
            RowDest::Chunked { chunk, .. } => *chunk,
        }
    }

    /// Rows handed to the channel so far.
    pub(crate) fn sent(&self) -> u64 {
        match self {
            RowDest::Capped(_) => 0,
            RowDest::Chunked { sent, .. } => *sent,
        }
    }

    /// Take the rows built so far and send them, from an **async** loop
    /// (MySQL, PostgreSQL). A no-op for [`RowDest::Capped`].
    ///
    /// The channel is bounded, so this is also the backpressure: a server faster
    /// than the disk waits here instead of queueing the table in memory.
    pub(crate) async fn flush(
        &mut self,
        builder: &mut ResultBuilder,
        next_capacity: usize,
    ) -> Result<(), DbError> {
        let RowDest::Chunked { tx, sent, .. } = self else {
            return Ok(());
        };
        let rs = builder.take_chunk(next_capacity);
        *sent += rs.row_count() as u64;
        tx.send(Ok(rs)).await.map_err(|_| writer_gone())
    }

    /// [`Self::flush`] from a **blocking** loop (SQLite, which runs inside
    /// `spawn_blocking`). `blocking_send` panics on a runtime thread, so the two
    /// cannot be one method.
    pub(crate) fn flush_blocking(
        &mut self,
        builder: &mut ResultBuilder,
        next_capacity: usize,
    ) -> Result<(), DbError> {
        let RowDest::Chunked { tx, sent, .. } = self else {
            return Ok(());
        };
        let rs = builder.take_chunk(next_capacity);
        *sent += rs.row_count() as u64;
        tx.blocking_send(Ok(rs)).map_err(|_| writer_gone())
    }
}

/// The receiver hung up: the file writer failed or the export was abandoned.
/// Reported as a query error so the row loop stops rather than reading a table
/// nobody is writing down.
fn writer_gone() -> DbError {
    DbError::QueryFailed(QueryFailure::ExportStopped)
}

/// What an engine module has to answer, by name.
///
/// **The engine interface is a convention, not a trait**, and this is the
/// convention. A trait is not obviously right here — `sqlite::fetch_query` takes
/// no `database` because there is only one, and `pg::run_script` and
/// `sqlite::run_script` differ in what a statement boundary is — so the shapes
/// are per engine on purpose. What that costs is the check a trait gives for
/// free: adding a fourth [`Engine`] variant is a compiler error at all ~25
/// dispatch sites, while adding a fourth engine *module* that simply omits
/// `fetch_blob` is no error at all until somebody writes that arm.
///
/// So the list is written down, and
/// `every_engine_module_answers_the_whole_interface` holds each module to it —
/// **all three of them.** MySQL was absent from that check for as long as it had
/// no module of its own, and joining the list was not a formality: it found
/// `mysql.rs` answering three fewer names than the list held. `commit_writes`,
/// `refetch_rows` and `fetch_blob` existed there only as `write_on`,
/// `refetch_on` and `blob_on` — the bodies a pinned `session` connection calls
/// directly — with the door itself still spelled out in the dispatcher. Both
/// convention tests named all three the moment MySQL was added to them, which is
/// exactly the omission they describe.
///
/// **And a list is only what somebody remembered to write in it.** Both those
/// tests measure the modules and the dispatcher *against* this list, so a name
/// that never reached it is a name neither of them asks about — and `run_batch`
/// had not, for as long as there have been three modules. It is
/// `pub(crate) async fn` in each and dispatched to each, and both gates were
/// green over one fewer name than the interface has. Putting SQLite's
/// `run_batch` back on the `fetch_query` loop that once cascade-emptied child
/// tables passes them both.
///
/// `the_entry_point_list_is_what_the_dispatcher_actually_dispatches` derives the
/// set the other way — every name called on all three modules is an entry point,
/// whatever this list says — so the list cannot be the only thing that knows.
/// **No count here on purpose**: this paragraph used to say "ten of thirteen"
/// and "twelve of thirteen" about a list that was already fourteen long.
///
/// Test-only: it is a statement *about* the code rather than something the code
/// reads, which is the same reason `source_gate`'s machinery next door is.
#[cfg(test)]
pub(crate) const ENGINE_ENTRY_POINTS: &[&str] = &[
    "fetch_query",
    "fetch_schema",
    "fetch_databases",
    "fetch_table_list",
    "fetch_blob",
    // `count_rows` left the list with release review S1-L5-04: it is
    // `fetch_query` on a read-only session now, and no engine has one of its own.
    "refetch_rows",
    "commit_writes",
    "import_rows",
    "run_ddl",
    "run_script",
    // Fourteenth, and it had been an entry point for as long as there have been
    // three modules: `pub(crate) async fn` in each, dispatched to each, and
    // named here by nobody — so both convention gates were green over thirteen
    // of fourteen. `the_entry_point_list_is_what_the_dispatcher_actually_
    // dispatches` is what found it and what stops a fifteenth doing the same.
    "run_batch",
    "prepare_check",
    "ping",
    // The Server variables viewer's list: every engine has settings to show,
    // SQLite's being its PRAGMAs, so all three modules answer it.
    "fetch_server_vars",
    // Joined when SQLite's sizes came from `dbstat`: until then its arm in
    // the dispatcher answered an empty set inline.
    "fetch_table_stats",
];

/// Which database engine a [`Db`] speaks. Selected from the saved connection's
/// `db_type` at [`Db::connect`] time; each public method dispatches to the
/// engine-specific backend — one module each now, MySQL in [`mysql`], Postgres
/// in [`pg`], SQLite in [`sqlite`], SQL Server in [`mssql`], DuckDB in
/// [`duckdb`]; MySQL's bodies were inline here until the
/// extraction, which is what this line used to say.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Engine {
    #[default]
    MySql,
    Postgres,
    Sqlite,
    /// Microsoft SQL Server and Azure SQL, in [`mssql`].
    MsSql,
    /// DuckDB, embedded like SQLite, in [`duckdb`].
    DuckDb,
}

impl Engine {
    /// The SQL dialect this engine speaks — the quoting and escaping rules any
    /// generated statement has to follow.
    pub fn dialect(self) -> schemaic_core::intel::SqlDialect {
        match self {
            Engine::MySql => schemaic_core::intel::SqlDialect::MySql,
            Engine::Postgres => schemaic_core::intel::SqlDialect::Postgres,
            Engine::Sqlite => schemaic_core::intel::SqlDialect::Sqlite,
            Engine::MsSql => schemaic_core::intel::SqlDialect::MsSql,
            Engine::DuckDb => schemaic_core::intel::SqlDialect::DuckDb,
        }
    }

    /// A stable lowercase tag for this engine — used to serialize the engine into
    /// the MCP endpoint JSON (round-trips through [`Engine::from_db_type`]).
    pub fn as_str(self) -> &'static str {
        match self {
            Engine::MySql => "mysql",
            Engine::Postgres => "postgres",
            Engine::Sqlite => "sqlite",
            Engine::MsSql => "mssql",
            Engine::DuckDb => "duckdb",
        }
    }

    /// Is this engine reached over the network — i.e. does a host, a port, a user,
    /// a password or an SSH tunnel mean anything for it?
    ///
    /// SQLite is the one that answers `false`, and it is worth a predicate rather
    /// than an `== Engine::Sqlite` at each site because the *question* is what the
    /// callers actually have: whether to open a tunnel, whether to show a port
    /// field, whether a credential is worth keyring space.
    ///
    /// Delegated to [`schemaic_core::connection::is_networked`], which the
    /// connection form can also reach — the two used to answer separately.
    pub fn is_networked(self) -> bool {
        schemaic_core::connection::is_networked(self.as_str())
    }

    /// [`Db::implied_database`]'s answer, asked of the engine alone — for a
    /// caller holding a saved connection and no handle yet: the CLI resolves
    /// its `-d` before it connects. `file` is the connection's file, which
    /// names DuckDB's database.
    pub fn implied_database(self, file: &str) -> Option<&str> {
        match self {
            Engine::Sqlite => Some(sqlite::MAIN),
            // The catalogue is named after the file
            // (`connection::duckdb_catalog_name`, measured). It was `None`,
            // "only an open can confirm", so `schemaic exec` refused a DuckDB
            // connection for want of a database its form has no field for.
            Engine::DuckDb => schemaic_core::connection::duckdb_catalog_name(file),
            // A SQL Server login lands in its default database, which is the
            // server's to name — `DB_NAME()` — not ours to assume.
            Engine::MySql | Engine::Postgres | Engine::MsSql => None,
        }
    }

    /// Map a saved connection's `db_type` label to an engine. Anything that isn't
    /// recognizably Postgres or SQLite falls back to MySQL (the historical
    /// default), so old saved connections and the "MySQL"/"MariaDB" labels keep
    /// working.
    ///
    /// Delegates to [`schemaic_core::connection`]'s predicates — they own the
    /// aliases, and a label that meant SQLite to the connection list and MySQL to
    /// the driver would open a TCP socket for a file path.
    pub fn from_db_type(db_type: &str) -> Engine {
        if schemaic_core::connection::is_postgres(db_type) {
            Engine::Postgres
        } else if schemaic_core::connection::is_sqlite(db_type) {
            Engine::Sqlite
        } else if schemaic_core::connection::is_mssql(db_type) {
            Engine::MsSql
        } else if schemaic_core::connection::is_duckdb(db_type) {
            Engine::DuckDb
        } else {
            Engine::MySql
        }
    }
}

/// A resolved connection target — server coordinates + credentials, already
/// pointed through any established SSH tunnel. Built once from a saved
/// [`schemaic_core::connection::Connection`]; every operation derives a fresh
/// `mysql_async` connection from it.
///
/// This is the app's single connection *identity* (review §3.1): the app threads
/// a `Db` (or a connection id resolving to one), never a `mysql://user:pass@…`
/// URL string. Credentials go to the driver through `OptsBuilder`, not a URL, so
/// a password containing `@ / # ? % :` needs no percent-encoding and can't break
/// parsing (review B7), and no plaintext URL is embedded anywhere as identity or
/// leaked on a command line (review C6).
#[derive(Clone)]
pub struct Db {
    pub(crate) engine: Engine,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) user: String,
    pub(crate) pass: String,
    /// The database file, for [`Engine::Sqlite`] — the whole target, since that
    /// engine has no server. Empty for every other engine, where the coordinates
    /// above are the target instead. See [`sqlite`].
    pub(crate) file: String,
    /// The database this endpoint opens in when no other is named, empty for
    /// none — already resolved through
    /// [`schemaic_core::connection::Connection::default_database`], so no driver
    /// here re-asks the engine whether one applies.
    pub(crate) database: String,
    /// How this endpoint's transport is secured, or `None` for plaintext —
    /// already resolved from the saved connection by
    /// [`schemaic_core::connection::Connection::tls_plan`], so no driver here
    /// re-reads a mode. See [`tls`].
    pub(crate) tls: Option<schemaic_core::connection::TlsPlan>,
    /// How this endpoint signs in — already resolved through
    /// [`schemaic_core::connection::Connection::effective_auth`], so a mode
    /// the engine does not offer never reaches a driver. Only SQL Server's
    /// reads anything but the password ([`mssql`]).
    pub(crate) auth: schemaic_core::connection::AuthMode,
    /// The connection's init SQL as saved (`Connection::init_sql`), run by
    /// every engine's connect function right after it connects and before
    /// anything else — an `Enforce` included. Checked there, per connect,
    /// through [`Db::init_statements`]: a connect whose init SQL is not all
    /// settings is refused before any of it runs.
    pub(crate) init_sql: String,
    /// The server's own `host:port` where it is not the dial address — a
    /// tunnelled endpoint dials `127.0.0.1:<local port>` — so a cloud IAM
    /// token is signed for the instance that checks it
    /// ([`Self::signing_target`]). `None` where the two are the same.
    pub(crate) signing: Option<(String, u16)>,
    /// Where the password comes from when `pass` is empty — the app's lazy
    /// keyring read ([`Self::with_password_source`]). `None` means `pass` is
    /// the whole answer.
    pub(crate) pass_source: Option<PasswordSource>,
    /// Open a DuckDB file **sealed** — read-only, external access off,
    /// configuration locked ([`duckdb`]) — for the paths that run SQL with
    /// nobody at the keyboard. Set by [`Self::sealed`]; inert on every other
    /// engine, whose read-only guards are their own.
    pub(crate) sealed: bool,
}

/// A password read **when a connect needs it**, rather than when the handle is
/// made: the app reads saved secrets from the OS keyring lazily, and a keychain
/// read can wait on a prompt, so it belongs on the worker that connects and not
/// on the UI thread that mints the handle.
///
/// Called at most once per sign-in, on Tokio's blocking pool. What it reads is
/// the caller's to cache; an `Err` is the connect's error.
#[derive(Clone)]
pub struct PasswordSource(std::sync::Arc<dyn Fn() -> Result<String, DbError> + Send + Sync>);

impl PasswordSource {
    /// Wrap the read.
    pub fn new(read: impl Fn() -> Result<String, DbError> + Send + Sync + 'static) -> Self {
        PasswordSource(std::sync::Arc::new(read))
    }
}

/// **Hand-written, because the derived one printed the password.**
///
/// No site formats a `Db` today — the whole workspace was checked — which is
/// what made the derive latent rather than live. But this type is threaded
/// through nearly everything (cloned into `McpEndpoint`, `StartAiParams`, the
/// dump and script runners), and the moment a struct that owns one gains a
/// `#[derive(Debug)]` and is logged, or anyone writes
/// `.expect(&format!("{db:?}"))`, the credential lands in
/// `%APPDATA%\Roaming\schemaic`'s log — the folder the Settings pane invites
/// the user to share for support.
///
/// The struct's own doc already claims the property: "no plaintext URL is
/// embedded anywhere as identity or leaked on a command line". A derived
/// `Debug` was an unguarded second spelling of the same leak, and the invariant
/// it belongs to is *no credential in a URL, argv or log* — all three.
///
/// Everything else prints, because the point of a `Debug` here is to say which
/// endpoint this is.
impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Db")
            .field("engine", &self.engine)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("pass", &"<redacted>")
            .field("file", &self.file)
            .field("database", &self.database)
            .field("tls", &self.tls)
            .field("auth", &self.auth)
            .field("init_sql", &self.init_sql)
            .field("signing", &self.signing)
            .field("pass_source", &self.pass_source.is_some())
            .finish()
    }
}

/// What database a MySQL/MariaDB connection opens in.
///
/// **The two readings of `open(None)`, given separate spellings.** Since a
/// connection gained a configured database, `None` has meant *"the caller named
/// none, so use the connection's"* — and eleven call sites were written when it
/// meant *"this operation needs no database scope"*. Most are harmless because
/// their SQL is fully qualified anyway; `run_server_ddl` is not, and it is the
/// one that emits `DROP DATABASE`.
#[derive(Clone, Copy, Debug)]
enum Scope<'a> {
    /// The named database, or the connection's own when none is named.
    Database(Option<&'a str>),
    /// **No database at all**, and the connection's own must not fill it in.
    Server,
}

impl Db {
    /// Resolve a saved connection into a `Db`. For an SSH connection, pass the
    /// established tunnel's local port and the target is rewritten to
    /// `127.0.0.1:<port>`. Infallible — no URL is parsed. The engine is derived
    /// from the connection's `db_type` (MySQL/MariaDB vs PostgreSQL).
    pub fn connect(conn: &schemaic_core::connection::Connection, tunnel_port: Option<u16>) -> Db {
        let engine = Engine::from_db_type(&conn.db_type);
        // A SQLite target is a local file, so a tunnel port is meaningless — and
        // rewriting the endpoint to `127.0.0.1:<port>` for one would be actively
        // wrong. The caller shouldn't open a tunnel for such a connection at all
        // (`Engine::is_networked`), but the rewrite is ignored here as well, so a
        // caller that does can't repoint the file.
        let file = conn.file.clone();
        // Asked once, through the connection rather than the mode: a SQLite file
        // plans no handshake however the picker left the TLS block.
        let tls = conn.tls_plan();
        // Asked through the connection, so a name left behind by an engine
        // switch never reaches a driver that has no databases to open.
        let database = conn.default_database().unwrap_or_default().to_string();
        let auth = conn.effective_auth();
        let init_sql = conn.init_sql.clone();
        match tunnel_port.filter(|_| engine.is_networked()) {
            // **The certificate is still the far end's.** Rewriting the endpoint
            // to `127.0.0.1` would have `verify-full` compare a perfectly good
            // certificate against the loopback address and reject it, so the
            // name to check is carried over in the same step that moves the
            // address — the two must not be able to drift apart.
            Some(port) => Db {
                engine,
                host: "127.0.0.1".to_string(),
                port,
                user: conn.user.clone(),
                pass: conn.password.clone(),
                file,
                database,
                // The name the tunnel dialled (`Connection::tcp_target`): a SQL
                // Server host's `tcp:` prefix and inline `,port` are not part
                // of the name its certificate carries.
                tls: tls.map(|p| schemaic_core::connection::TlsPlan {
                    hostname_override: Some(conn.tcp_target().0.to_string()),
                    ..p
                }),
                auth,
                init_sql,
                // And so is the token's: RDS checks an IAM token's presigned
                // `host:port` against its own endpoint, and reads no region
                // from a loopback address. Carried in the same step, for the
                // same reason as the certificate's name.
                signing: Some({
                    let (host, port) = conn.tcp_target();
                    (host.to_string(), port)
                }),
                pass_source: None,
                sealed: false,
            },
            None => Db {
                engine,
                host: conn.host.clone(),
                port: conn.port,
                user: conn.user.clone(),
                pass: conn.password.clone(),
                file,
                database,
                tls,
                auth,
                init_sql,
                signing: None,
                pass_source: None,
                sealed: false,
            },
        }
    }

    /// Reconstruct from raw parts + engine — used by the MCP subprocess, which
    /// receives the (already-tunnelled) endpoint (incl. engine) over its
    /// environment, so AI queries run against the right driver.
    ///
    /// `file` carries a SQLite connection's target and is empty for the other
    /// engines. It is part of the endpoint for the same reason `host` is: without
    /// it the subprocess has an engine it can't reach anything with.
    pub fn from_parts(
        engine: Engine,
        host: String,
        port: u16,
        user: String,
        pass: String,
        file: String,
    ) -> Db {
        Db {
            engine,
            host,
            port,
            user,
            pass,
            file,
            database: String::new(),
            tls: None,
            auth: schemaic_core::connection::AuthMode::Password,
            init_sql: String::new(),
            signing: None,
            pass_source: None,
            sealed: false,
        }
    }

    /// This handle, sealed for an unattended read: on DuckDB the file opens
    /// read-only with external access off, so no statement — whatever the text
    /// gate missed — reaches a file the database does not hold. Called by the
    /// one headless read path (`cli::query`), which both front ends use.
    pub fn sealed(mut self) -> Db {
        self.sealed = true;
        self
    }

    /// Read the password from `source` at connect time when this handle was
    /// made without one — the app's saved connections, whose secrets are read
    /// from the keyring on first use. A handle that has a password keeps it,
    /// and `source` is never called.
    pub fn with_password_source(mut self, source: PasswordSource) -> Db {
        if self.pass.is_empty() {
            self.pass_source = Some(source);
        }
        self
    }

    /// The password this handle signs in with: its own, or what its
    /// [`PasswordSource`] reads, on the blocking pool since that read can wait
    /// on a keychain prompt.
    pub(crate) async fn password(&self) -> Result<String, DbError> {
        let Some(source) = self.pass_source.clone() else {
            return Ok(self.pass.clone());
        };
        tokio::task::spawn_blocking(move || (source.0)())
            .await
            .map_err(|e| DbError::Connect(e.to_string()))?
    }

    /// This handle with its [`PasswordSource`] already read, for a method about
    /// to draw a deadline: **the clock is the server's, not the keychain's.**
    ///
    /// Every [`PING_TIMEOUT`]-bounded method draws its bound around `open`, and
    /// `open` is where the password is read — so on macOS, where that read
    /// waits on a keychain dialog until the user answers it, a dialog left open
    /// five seconds failed the schema load with "timed out" and had the health
    /// check say "Disconnected" about a server that was up. Read first, then
    /// start the clock. A handle with no source is returned as it is.
    pub(crate) async fn with_password_read(&self) -> Result<Db, DbError> {
        let mut db = self.clone();
        if db.pass_source.is_some() {
            db.pass = self.password().await?;
            db.pass_source = None;
        }
        Ok(db)
    }

    /// Attach the server's own `host:port` to a handle built by
    /// [`Self::from_parts`] from a tunnelled endpoint — the endpoint handoff's
    /// half of what [`Self::connect`] sets, so the MCP subprocess signs a cloud
    /// IAM token for the instance rather than for the app's tunnel.
    pub fn with_signing_target(mut self, target: Option<(String, u16)>) -> Db {
        self.signing = target;
        self
    }

    /// The server's own `host:port` where it differs from the dial address,
    /// for the endpoint handoff — `None` where they are the same.
    pub fn signing_override(&self) -> Option<(&str, u16)> {
        self.signing.as_ref().map(|(h, p)| (h.as_str(), *p))
    }

    /// Attach a connection's init SQL to a handle built by
    /// [`Self::from_parts`] — the endpoint handoff's half, as
    /// [`Self::with_database`] is: without it the assistant's queries would
    /// run without the `search_path` or role the user's own do.
    pub fn with_init_sql(mut self, init_sql: &str) -> Db {
        self.init_sql = init_sql.to_string();
        self
    }

    /// The init SQL as carried, for the endpoint handoff.
    pub fn init_sql(&self) -> &str {
        &self.init_sql
    }

    /// This handle for a session that **reads or writes rows for another
    /// session** — a dump's read, each end of a copy: the connection's init
    /// SQL, then `export::rows_session_sql` (MySQL's `SET time_zone =
    /// '+00:00'`), so a `TIMESTAMP` is the same instant on both ends. Last, so
    /// an init's own `time_zone` does not move it. The handle itself where
    /// the engine needs nothing.
    pub fn for_rows(&self) -> Db {
        match schemaic_core::export::rows_session_sql(self.engine.dialect()) {
            Some(sql) if self.init_sql.trim().is_empty() => self.clone().with_init_sql(sql),
            Some(sql) => {
                let init = format!("{}\n;\n{sql}", self.init_sql);
                self.clone().with_init_sql(&init)
            }
            None => self.clone(),
        }
    }

    /// The init SQL's statements, each checked by `init_sql::check` for this
    /// engine — or the refusal, as the connect's error. Asked by every
    /// engine's connect function before it runs any of them.
    pub(crate) fn init_statements(&self) -> Result<Vec<String>, DbError> {
        schemaic_core::init_sql::check(&self.init_sql, self.engine.dialect())
            .map_err(|why| DbError::Refused(DbRefusal::InitSql(why)))
    }

    /// A server's refusal of one of the init statements, as the connect's
    /// error: the connect cannot go on in a session missing a setting the
    /// user asked for (a `SET ROLE` that did not take would run as the
    /// login's own role).
    pub(crate) fn init_failed(stmt: &str, err: impl std::fmt::Display) -> DbError {
        DbError::ConnectFailed(ConnectFailure::InitFailed {
            statement: stmt.to_string(),
            error: err.to_string(),
        })
    }

    /// This endpoint, signing in as `auth` — for the MCP subprocess, which
    /// receives the mode in its endpoint alongside the parts
    /// [`Self::from_parts`] takes, and for tests. Asked through the engine
    /// here too, by the same `AuthMode::in_force` [`Self::connect`] asks
    /// through the connection, so an endpoint cannot carry a mode its engine
    /// does not offer.
    pub fn with_auth(mut self, auth: schemaic_core::connection::AuthMode) -> Db {
        // `as_str` is a label `connection::is_mssql` and its siblings read.
        self.auth = auth.in_force(self.engine.as_str());
        self
    }

    /// How this endpoint signs in.
    pub fn auth(&self) -> schemaic_core::connection::AuthMode {
        self.auth
    }

    /// What PostgreSQL and the MySQL family are handed where the password
    /// goes: the password, or under a cloud IAM sign-in a token from the
    /// cloud's CLI (`cloud_iam`).
    ///
    /// **The transport is asked first**, as SQL Server's Entra path asks it:
    /// a `Db` resolved from a `Connection` already carries the plan raised to
    /// the mode's floor, but one assembled from parts — the MCP endpoint
    /// handoff — is only as good as what it was handed, and a token must not
    /// be fetched for a plan that would send it in the clear.
    pub(crate) async fn sign_in_secret(&self) -> Result<String, DbError> {
        let Some(cloud) = self.auth.cloud() else {
            return self.password().await;
        };
        if self.auth.transport_refusal(self.tls.as_ref()).is_some() {
            return Err(DbError::Refused(DbRefusal::Transport(self.auth)));
        }
        let (host, port) = self.signing_target();
        cloud_iam::token(cloud, host, port, &self.user).await
    }

    /// The database this handle opens in when none is named, or `None`.
    pub fn database(&self) -> Option<&str> {
        (!self.database.is_empty()).then_some(self.database.as_str())
    }

    /// The database an engine is in by construction, where it has exactly one
    /// to be in — SQLite's [`sqlite::MAIN`], since each operation opens its own
    /// connection and nothing is ever attached, and a DuckDB file's catalogue,
    /// named after the file — or `None` where the connection has to be told.
    ///
    /// For a caller with no schema tree to have picked one: `schemaic mcp`'s
    /// `describe_table` asked for a `database` on a SQLite file that has one.
    /// Exhaustive, so a fourth engine answers here rather than defaulting.
    pub fn implied_database(&self) -> Option<&str> {
        self.engine.implied_database(&self.file)
    }

    /// Attach a default database to a handle built by [`Self::from_parts`] —
    /// the endpoint handoff's half of [`Self::database`], for the same reason
    /// [`Self::with_tls`] exists.
    ///
    /// Without it the MCP subprocess falls back to guessing, which on a provider
    /// that permits only its own database means the assistant cannot reach a
    /// server the app itself is connected to.
    pub fn with_database(mut self, database: Option<&str>) -> Db {
        self.database = database.unwrap_or_default().to_string();
        self
    }

    /// Attach a resolved TLS plan to a handle built by [`Self::from_parts`].
    ///
    /// Separate from `from_parts` because the endpoint handoff is a *string*
    /// channel (environment variables, for the MCP subprocess) while a plan is a
    /// structure: the caller rebuilds it on the far side and hangs it on here.
    /// Without it the subprocess would connect in plaintext to a server the user
    /// configured for TLS — the same query, quietly less protected, which is the
    /// one outcome this setting must never produce silently.
    pub fn with_tls(mut self, plan: Option<schemaic_core::connection::TlsPlan>) -> Db {
        self.tls = plan;
        self
    }

    /// The TLS plan this handle connects with, if any — for the endpoint handoff.
    pub fn tls_plan(&self) -> Option<&schemaic_core::connection::TlsPlan> {
        self.tls.as_ref()
    }

    /// The `host:port` a cloud IAM token is signed for: the server's own —
    /// through a tunnel the instance at the far end, not the loopback address
    /// the driver dials.
    pub fn signing_target(&self) -> (&str, u16) {
        self.signing_override().unwrap_or((&self.host, self.port))
    }

    /// Borrow the endpoint parts `(host, port, user, pass, file)` — used to
    /// serialize the endpoint for the MCP subprocess handoff.
    pub fn parts(&self) -> (&str, u16, &str, &str, &str) {
        (&self.host, self.port, &self.user, &self.pass, &self.file)
    }

    /// The database file this handle points at — empty unless it is SQLite.
    pub fn file(&self) -> &str {
        &self.file
    }

    /// The engine this handle speaks.
    pub fn engine(&self) -> Engine {
        self.engine
    }

    /// Build connection options for a fresh connection, optionally with a default
    /// database (`USE`d on connect so unqualified names resolve) and
    /// `CLIENT_FOUND_ROWS` (so `affected_rows()` counts *matched* rows, not
    /// *changed* ones — the commit path's exactly-one-row guard relies on it).
    ///
    /// The tests' door: a connect goes through `dial`, which fetches the
    /// sign-in secret first ([`Self::sign_in_secret`]) and hands it to
    /// [`Self::opts_with_tls`] itself.
    #[cfg(test)]
    fn opts(&self, scope: Scope<'_>, found_rows: bool) -> OptsBuilder {
        self.opts_with_tls(scope, found_rows, self.tls.as_ref(), &self.pass)
    }

    /// The connection options with the TLS plan named explicitly, so the `prefer`
    /// fallback can build the *same* options minus the handshake rather than a
    /// second, subtly different set.
    ///
    /// `secret` is what goes where the password does — the password, or a
    /// cloud IAM token ([`Self::sign_in_secret`]). A token reaches MySQL
    /// through the `mysql_clear_password` plugin, which RDS and Cloud SQL
    /// both ask for and the driver leaves off by default: enabled for those
    /// two modes alone, whose TLS floor (`AuthMode::tls_floor`) keeps the
    /// clear text inside an encrypted session.
    fn opts_with_tls(
        &self,
        scope: Scope<'_>,
        found_rows: bool,
        tls: Option<&schemaic_core::connection::TlsPlan>,
        secret: &str,
    ) -> OptsBuilder {
        let mut b = OptsBuilder::default()
            .ip_or_hostname(self.host.clone())
            .tcp_port(self.port)
            .user(Some(self.user.clone()))
            .pass(Some(secret.to_string()))
            .enable_cleartext_plugin(self.auth.cloud().is_some())
            .client_found_rows(found_rows)
            .ssl_opts(tls.map(tls::mysql_ssl_opts));
        // The connection's own database is a *fallback*, never an override: an
        // operation that named one is working in it, and quietly redirecting
        // that to the connection default would run a statement somewhere the
        // caller did not ask for.
        if let Scope::Database(named) = scope
            && let Some(db) = named.or_else(|| self.database())
        {
            b = b.db_name(Some(db));
        }
        b
    }

    /// Open one connection to this endpoint (optionally scoped to a database).
    ///
    /// **`prefer` retries in plaintext, and nothing else does.** A server with no
    /// TLS fails the handshake rather than declining it, so "encrypt if you can"
    /// can only be implemented as a second attempt — and offering that second
    /// attempt to `require` would turn the strongest half of this setting into
    /// the weakest while still reporting success.
    pub(crate) async fn open(
        &self,
        database: Option<&str>,
        found_rows: bool,
    ) -> Result<Conn, DbError> {
        self.open_scoped(Scope::Database(database), found_rows)
            .await
    }

    /// Open a connection that names **no database at all**.
    ///
    /// **`open(None)` is not this**, and the two readings were spelled
    /// identically until now. Since the connection gained a configured
    /// database, `open(None)` means *"no database was named, so use the
    /// connection's"* — which is right for a `SHOW DATABASES` and wrong for the
    /// one operation that must not be attached to a database: `DROP DATABASE`
    /// ran on a session pointed at its own target, so the statement failed or
    /// left the connection answering `ERROR 1049` to everything afterwards.
    ///
    /// `KILL QUERY` takes this door too. It names no object, and a connection
    /// whose configured database will not open should still be able to cancel
    /// its own query.
    pub(crate) async fn open_serverless(&self, found_rows: bool) -> Result<Conn, DbError> {
        self.open_scoped(Scope::Server, found_rows).await
    }

    async fn open_scoped(&self, scope: Scope<'_>, found_rows: bool) -> Result<Conn, DbError> {
        let out = self.dial(scope, found_rows).await;
        // **The configured database must not be able to break the listing that
        // would let the user fix it.**
        //
        // On MySQL/MariaDB the database is part of the *handshake*, so a
        // **Database** field naming something the server will not open fails
        // every `Db` method with `ERROR 1049` — `ping`, `fetch_databases`,
        // `fetch_schema`, `commit_writes`, `run_server_ddl`, all of them. One
        // typo and the tree cannot list the databases, so there is nothing on
        // screen to correct it from. PostgreSQL degrades deliberately here
        // (`maintenance_candidates`); MySQL had no retry anywhere.
        //
        // Narrow on purpose: only where the caller named **no** database and
        // the fallback supplied one. An operation that asked for `shop` by name
        // still fails, because silently running it somewhere else is worse than
        // failing.
        if let Scope::Database(None) = scope
            && self.database().is_some()
            && out.as_ref().err().is_some_and(unknown_database)
        {
            return self.dial(Scope::Server, found_rows).await;
        }
        out
    }

    async fn dial(&self, scope: Scope<'_>, found_rows: bool) -> Result<Conn, DbError> {
        // Before the driver gets a chance to report a mistyped path as an
        // anonymous I/O error.
        //
        // **It runs for every mode, `prefer` included, and that is the
        // decision.** The comment here used to say it was skipped when the plan
        // may fall back; it never was. Leaving it running means a `prefer`
        // connection whose client-certificate path is stale fails outright
        // rather than quietly connecting in plaintext — a refusal naming the
        // file, which the user can fix, instead of a silent downgrade of
        // something they deliberately configured. `prefer`'s promise is about
        // what the *server* offers, not about tolerating a broken local setup.
        if let Some(plan) = self.tls.as_ref() {
            tls::preflight(plan)?;
        }
        // Refused before the connect, so none of it runs.
        let init = self.init_statements()?;
        let secret = self.sign_in_secret().await?;
        let first =
            Conn::new(self.opts_with_tls(scope, found_rows, self.tls.as_ref(), &secret)).await;
        let mut conn = match first {
            Ok(conn) => conn,
            Err(e) => {
                if !self
                    .tls
                    .as_ref()
                    .is_some_and(|p| should_retry_plaintext(p, &e))
                {
                    return Err(DbError::Connect(e.to_string()));
                }
                // The plaintext error is the one worth reporting: having chosen
                // to fall back, the user's problem is whatever plaintext hit.
                Conn::new(self.opts_with_tls(scope, found_rows, None, &secret))
                    .await
                    .map_err(|e| DbError::Connect(e.to_string()))?
            }
        };
        // The connection's init SQL, before the caller sees the connection —
        // so before any `Enforce` it goes on to set.
        mysql::run_init(&mut conn, &init).await?;
        Ok(conn)
    }
}

/// Did this connect fail because the *database* could not be opened, rather
/// than because the server, the network or the credentials were wrong?
///
/// Read off the message because that is all a `DbError::Connect` carries. Both
/// spellings are checked: MySQL and MariaDB print the code, and the driver's
/// own `Display` for a server error puts the text beside it.
///
/// Free and pure so the classification can be asserted without a live server —
/// the sole thing that decides whether an unopenable configured database is a
/// recoverable mistake or a dead connection.
pub(crate) fn unknown_database(e: &DbError) -> bool {
    let DbError::Connect(msg) = e else {
        return false;
    };
    msg.contains("1049") || msg.to_ascii_lowercase().contains("unknown database")
}

/// Should a failed MySQL connect be retried in plaintext?
///
/// **Only when the server said it has no TLS.** The retry's condition used to be
/// `plan.fallback_to_plaintext` alone — the error was never looked at — so a
/// `prefer` connection retried after *any* failure: a wrong password produced
/// twelve connect attempts for ten pings, which doubles failed logins against
/// `max_connect_errors` and fail2ban on a path that runs once per operation.
/// The downgrade half is worse: one injected RST or malformed TLS record during
/// the handshake and the whole operation continues in cleartext, which is an
/// attacker-forceable downgrade rather than a server capability.
///
/// `DriverError::NoClientSslFlagFromServer` is the exact variant `prefer` exists
/// for: the server did not advertise `CLIENT_SSL`. PostgreSQL's side already
/// falls back only on the server's `N`, so this is also what stops the two
/// engines meaning different things by one word in the picker.
///
/// Free rather than a method so it can be asserted without a live server — the
/// whole decision is `(plan, error) -> bool`.
pub(crate) fn should_retry_plaintext(
    plan: &schemaic_core::connection::TlsPlan,
    e: &mysql_async::Error,
) -> bool {
    plan.fallback_to_plaintext
        && matches!(
            e,
            mysql_async::Error::Driver(mysql_async::DriverError::NoClientSslFlagFromServer)
        )
}

/// What the **session** is asked to enforce about a statement a text gate has
/// already judged — see [`Db::fetch_query_enforced`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Enforce {
    /// The server reads the statement's quotes the way the gate did, so where
    /// the gate saw one statement the server sees one. On MySQL/MariaDB that is
    /// a pinned `sql_mode` (`sql::mysql_mode_lexed_like_the_gate`); PostgreSQL
    /// pins its one such setting on every connection already, and SQLite has
    /// none.
    AsJudged,
    /// [`Enforce::AsJudged`], and the session refuses every write: a read-only
    /// transaction on the two servers, `PRAGMA query_only` on SQLite.
    ReadOnly,
    /// [`Enforce::ReadOnly`]'s session for a read **the app wrote itself** —
    /// a table's rows for a dump, a folder export, the Live Monitor, a copy, an
    /// AI sample — on any connection, writable or not. The session refuses
    /// every write as `ReadOnly`'s does, because the *object* is not the app's:
    /// a view can call a function that writes. What it is not asked is a check
    /// that exists only to make a text gate's judgement hold: PostgreSQL's
    /// refusal of a path where a builtin's name is shadowed
    /// (`pg::set_up_read_only`) keeps the gate's allowlist about the builtin,
    /// and a generated `SELECT *` passed no gate and names no function. Asked
    /// of these reads, it took `schemaic dump` and the monitor away from every
    /// writable database with a `public.round(double precision, integer)` add-on
    /// (release review S1-L1-02).
    Generated,
}

impl Enforce {
    /// Whether the session refuses every write — [`Enforce::ReadOnly`] and
    /// [`Enforce::Generated`]. **Ask this, never `== ReadOnly`**: a comparison
    /// with one variant sorts `Generated` onto the writable side and compiles.
    pub fn refuses_writes(self) -> bool {
        matches!(self, Enforce::ReadOnly | Enforce::Generated)
    }

    /// Whether a text gate judged the statement, so a check that keeps the
    /// gate's judgement true is asked as well ([`Enforce::Generated`] says why
    /// one read is not).
    pub fn was_gated(self) -> bool {
        !matches!(self, Enforce::Generated)
    }
}

impl Db {
    /// Connect (scoped to `database`), run `sql` (up to `row_cap` rows), and
    /// return the result. If `cancel` fires first, the running query is killed
    /// server-side and `DbError::Cancelled` is returned.
    pub async fn fetch_query(
        &self,
        database: Option<&str>,
        sql: &str,
        row_cap: usize,
        cancel: CancellationToken,
    ) -> Result<ResultSet, DbError> {
        self.run_to(database, sql, &mut RowDest::Capped(row_cap), cancel, None)
            .await
    }

    /// [`Self::fetch_query`] for a statement a **text gate** has judged, with
    /// the session made to agree with the judgement — the headless paths
    /// (`schemaic query`/`exec`, the MCP server's `run_query`), where nobody is
    /// at the keyboard to notice the gate was wrong.
    ///
    /// **A gate that reads the text cannot see what a function does.**
    /// `SELECT setval('s', 1000)`, `SELECT lo_unlink(…)` and a `SELECT` of a
    /// user function whose body `DELETE`s all begin with a read head and name
    /// no denied keyword, and on an ordinary session they write. A read-only
    /// transaction is the one layer that sees the effect instead of the
    /// spelling, so [`Enforce::ReadOnly`] asks the server for it; the gate
    /// stays in front for what such a transaction allows (sleeps, locks,
    /// server-side file reads).
    ///
    /// Failing to put the session in the asked-for state fails the statement:
    /// it never runs on a session that was only *meant* to be guarded.
    pub async fn fetch_query_enforced(
        &self,
        database: Option<&str>,
        sql: &str,
        row_cap: usize,
        cancel: CancellationToken,
        enforce: Enforce,
    ) -> Result<ResultSet, DbError> {
        self.run_to(
            database,
            sql,
            &mut RowDest::Capped(row_cap),
            cancel,
            Some(enforce),
        )
        .await
    }

    /// Run `sql` with **no row cap**, handing the rows to `tx` in blocks of
    /// `chunk_rows` as they arrive. Returns how many rows went out.
    ///
    /// This is the whole-table export, and the row cap is the thing it exists to
    /// escape. A capped fetch answers "what is in this table" and a cap is the
    /// right answer for a grid nobody can scroll two million rows of; an export
    /// answers "give me the table", where a cap is not a kindness but a silently
    /// short file.
    ///
    /// **It is still one connection for one operation** — this connects, runs,
    /// and disconnects like every other `Db` method. What is new is only how long
    /// that takes, and the receiving end is what bounds it: the channel is
    /// bounded, so a server faster than the disk waits rather than queueing the
    /// table in memory. Nothing is cached and no second connection path is
    /// added — the rule that `Session` is the one exception still holds.
    ///
    /// **A failure goes down the channel as well as back to the caller.** The
    /// writer is on the other end and would otherwise read a closed channel as
    /// "the table ended", and call a half-written file finished.
    pub async fn stream_query(
        &self,
        database: Option<&str>,
        sql: &str,
        chunk_rows: usize,
        cancel: CancellationToken,
        tx: tokio::sync::mpsc::Sender<ExportChunk>,
    ) -> Result<u64, DbError> {
        self.stream_query_enforced(database, sql, chunk_rows, cancel, tx, None)
            .await
    }

    /// [`Self::stream_query`] on a session enforcing `enforce` — the grid's
    /// *All rows* export on a read-only connection, which re-runs the tab's
    /// statement and so must be refused a write the text gate passed exactly
    /// as the run that showed it was. See [`Self::fetch_query_enforced`].
    pub async fn stream_query_enforced(
        &self,
        database: Option<&str>,
        sql: &str,
        chunk_rows: usize,
        cancel: CancellationToken,
        tx: tokio::sync::mpsc::Sender<ExportChunk>,
        enforce: Option<Enforce>,
    ) -> Result<u64, DbError> {
        let mut dest = RowDest::Chunked {
            chunk: chunk_rows.max(1),
            tx: tx.clone(),
            sent: 0,
        };
        let outcome = self.run_to(database, sql, &mut dest, cancel, enforce).await;
        match outcome {
            // **A statement with no result set is not an empty export.** All
            // three engines return before their tail flush when the statement
            // returns no columns (a DML/DDL/utility outcome reports `affected`
            // instead), so nothing at all reaches the channel — and a writer
            // that saw no chunk would produce an empty file and call it done.
            // The export path never offers such a statement, but this is public
            // API and the next caller may not be gated the same way, so the
            // refusal lives here rather than in the caller that happens to be
            // careful.
            Ok(rs) if rs.columns.is_empty() && dest.sent() == 0 => {
                let e = DbError::QueryFailed(QueryFailure::NoRowsToExport);
                let _ = tx.send(Err(e.to_string())).await;
                Err(e)
            }
            Ok(_) => Ok(dest.sent()),
            Err(e) => {
                // Best effort: if the writer has already gone the send fails, and
                // then it is the writer's own error that reaches the user.
                let _ = tx.send(Err(e.to_string())).await;
                Err(e)
            }
        }
    }

    /// The engine dispatch both [`Self::fetch_query`] and [`Self::stream_query`]
    /// go through — one connection, one statement, one destination for its rows.
    async fn run_to(
        &self,
        database: Option<&str>,
        sql: &str,
        dest: &mut RowDest,
        cancel: CancellationToken,
        enforce: Option<Enforce>,
    ) -> Result<ResultSet, DbError> {
        // Stamped here, in the one place that knows what the connection was
        // actually scoped to, rather than by the caller from the tab it will land
        // in — see `ResultSet::database`.
        let mut rs = match self.engine {
            Engine::Postgres => pg::fetch_query(self, database, sql, dest, cancel, enforce).await?,
            Engine::Sqlite => sqlite::fetch_query(self, sql, dest, cancel, enforce).await?,
            Engine::MySql => mysql::fetch_query(self, database, sql, dest, cancel, enforce).await?,
            Engine::MsSql => mssql::fetch_query(self, database, sql, dest, cancel, enforce).await?,
            Engine::DuckDb => duckdb::fetch_query(self, sql, dest, cancel, enforce).await?,
        };
        // A SQLite connection has exactly one database and the caller passes none,
        // so the label comes from the engine rather than from a scope nobody set.
        rs.database = match self.engine {
            Engine::Sqlite => Some(sqlite::MAIN.to_string()),
            _ => database.map(str::to_string),
        };
        Ok(rs)
    }

    /// Fetch up to `limit` rows of a single table for the Live Monitor:
    /// `SELECT * FROM `db`.`table` [ORDER BY …] LIMIT n`. Bounded by construction
    /// — the monitor never polls an unbounded table. Column provenance is
    /// populated as for any query, so the caller derives the row-identity key via
    /// `analyze_edit`.
    ///
    /// **`order_by` is what makes the window comparable between polls.** Without
    /// it the engine may return any `limit` rows in any order, so a table over the
    /// limit produced insert/delete pairs that never happened — and on PostgreSQL
    /// an `UPDATE` moves its tuple to the end of the heap, so the next scan
    /// reorders and the updated row is logged as *deleted* while an untouched one
    /// is logged as *inserted*. Pass the row-identity key; `None` only when the
    /// table has none, where the monitor can't track changes anyway.
    ///
    /// **Read-only on every connection** (`Enforce::Generated`), writable or
    /// not: the monitor only reads, and the name it polls may be a view whose
    /// body calls a function that writes, which on an ordinary session would
    /// write every two seconds — on a read-only connection too, since this
    /// `SELECT` passes no text gate (security review S8).
    pub async fn fetch_table(
        &self,
        database: &str,
        schema: Option<&str>,
        table: &str,
        order_by: Option<&[String]>,
        limit: usize,
        cancel: CancellationToken,
    ) -> Result<ResultSet, DbError> {
        // **Bounded, because the Live Monitor calls this on a timer, forever.**
        // `fetch_sessions`' deadline was added under the claim that it was the
        // app's only such caller; `monitor_tick` re-arms this one every two
        // seconds for as long as its modal is open. The `CancellationToken` in
        // the signature is what admitted it to the "already bounded" set, and it
        // is bounded only if a caller *keeps* the token — the monitor built one
        // inline, stored it nowhere and cancelled it never. A dark host does not
        // refuse the connect, it swallows it, so every tick cost the OS TCP
        // timeout (21.0 s on MySQL, 63 s on PostgreSQL — see [`PING_TIMEOUT`])
        // under a modal still showing the last snapshot with no error.
        //
        // The deadline is over the whole dispatch, the shape the two activity
        // methods took, so it covers the engine arms as well as the connect —
        // but not the password read (`with_password_read`).
        let this = &self.with_password_read().await?;
        let fetch = async {
            match this.engine {
                Engine::Postgres => {
                    return pg::fetch_table(this, database, schema, table, order_by, limit, cancel)
                        .await;
                }
                Engine::Sqlite => {
                    // One file, one namespace: the table stands alone, and the
                    // `main.` qualifier would only be noise.
                    let sql = format!(
                        "SELECT * FROM {}{} LIMIT {}",
                        ident_sqlite(table),
                        order_by_clause(order_by, ident_sqlite),
                        limit
                    );
                    return this
                        .fetch_query_enforced(None, &sql, limit, cancel, Enforce::Generated)
                        .await;
                }
                Engine::MySql => {
                    mysql::fetch_table(this, database, schema, table, order_by, limit, cancel).await
                }
                Engine::DuckDb => {
                    let from = match schema.filter(|s| !s.is_empty()) {
                        Some(s) => format!("{}.{}", ident_duckdb(s), ident_duckdb(table)),
                        None => ident_duckdb(table),
                    };
                    let sql = format!(
                        "SELECT * FROM {from}{} LIMIT {limit}",
                        order_by_clause(order_by, ident_duckdb)
                    );
                    return self
                        .fetch_query_enforced(
                            Some(database),
                            &sql,
                            limit,
                            cancel,
                            Enforce::Generated,
                        )
                        .await;
                }
                Engine::MsSql => {
                    mssql::fetch_table(this, database, schema, table, order_by, limit, cancel).await
                }
            }
        };
        tokio::time::timeout(PING_TIMEOUT, fetch)
            .await
            .map_err(|_| DbError::ConnectFailed(ConnectFailure::TimedOut))?
    }
}

/// A plan's row count is tiny (classic EXPLAIN) or one big row (tree-format
/// `EXPLAIN ANALYZE`); this cap is only a backstop.
pub(crate) const EXPLAIN_ROW_CAP: usize = 10_000;

impl Db {
    /// Run `EXPLAIN sql` (or `EXPLAIN ANALYZE sql`) and return the plan as a
    /// result set (the caller parses it with `schemaic_core::plan`).
    ///
    /// Plain `EXPLAIN` only *plans* the statement — it never executes it, so it's
    /// safe even for `UPDATE`/`DELETE`. `analyze` is different: it **executes** the
    /// statement to measure it, so callers must gate it to read-only statements.
    ///
    /// **But planning is not inert.** MySQL and MariaDB run a stored function to
    /// materialise a derived table or fold a constant, and PostgreSQL evaluates
    /// an `IMMUTABLE` function's call, which may call a volatile one — each
    /// emptied a table through a plain `EXPLAIN`. So `read_only` reaches the
    /// plain form too, as an [`Enforce::ReadOnly`] session
    /// (`a_read_only_plan_refuses_a_write_its_planner_makes`). SQL Server's
    /// `SHOWPLAN_XML` compiles without running anything.
    ///
    /// MariaDB spells the analyzing form `ANALYZE <stmt>`, not `EXPLAIN ANALYZE`
    /// (which it rejects as a syntax error *before* running anything), so when the
    /// `EXPLAIN ANALYZE` attempt fails we retry with `ANALYZE`. On MySQL the reverse
    /// (`ANALYZE <select>`) is itself a syntax error, so the two servers never both
    /// match — the fallback can't double-execute.
    ///
    /// **The analyzing form runs inside a transaction that is always rolled
    /// back.** The UI gates the Analyze toggle on `sql::contains_write`, but that
    /// gate reads the statement and any reading of a statement can be wrong — a
    /// data-modifying CTE fooled it once already. Measuring must not be the thing
    /// that changes the data, so the rollback holds whether or not the gate above
    /// it was right. Note the limit this shares with every MySQL write path: on a
    /// non-transactional table (MyISAM) the rollback does nothing, and on a DDL
    /// statement the server commits implicitly.
    ///
    /// **`read_only` closes that limit for a read-only connection**: the
    /// measuring transaction is opened read-only, so the server refuses a write
    /// the rollback could not undo — a MyISAM row, or a PostgreSQL sequence,
    /// which `setval` moves outside any transaction. SQLite never executes the
    /// statement here, so it has nothing to refuse.
    pub async fn explain(
        &self,
        database: Option<&str>,
        sql: &str,
        analyze: bool,
        read_only: bool,
        cancel: CancellationToken,
    ) -> Result<ResultSet, DbError> {
        match self.engine {
            Engine::Postgres => {
                return pg::explain(self, database, sql, analyze, read_only, cancel).await;
            }
            Engine::Sqlite => {
                // SQLite's `EXPLAIN` disassembles the statement into VDBE opcodes,
                // which is a different artefact from the other two engines' plans
                // and useless to `core::plan`'s heuristics. `EXPLAIN QUERY PLAN` is
                // the one that answers the question the panel asks — which index,
                // which scan — so that is what runs.
                //
                // There is no analyzing form at all: SQLite will not execute a
                // statement to time it. `analyze` is therefore ignored rather than
                // refused, since the plan it falls back to is still the right
                // answer to "how will this run", and the caller has already gated
                // the toggle on the statement being read-only.
                let stmt = sql.trim().trim_end_matches(';').trim_end();
                let plan = format!("EXPLAIN QUERY PLAN {stmt}");
                // Nothing here executes, but `read_only` is honoured as on the
                // other engines rather than reasoned away.
                match read_only {
                    true => {
                        self.fetch_query_enforced(
                            database,
                            &plan,
                            EXPLAIN_ROW_CAP,
                            cancel,
                            Enforce::ReadOnly,
                        )
                        .await
                    }
                    false => {
                        self.fetch_query(database, &plan, EXPLAIN_ROW_CAP, cancel)
                            .await
                    }
                }
            }
            Engine::MySql => mysql::explain(self, database, sql, analyze, read_only, cancel).await,
            Engine::MsSql => mssql::explain(self, database, sql, analyze, read_only, cancel).await,
            // DuckDB plans with `EXPLAIN` (a tree, as text) and times with
            // `EXPLAIN ANALYZE`, which runs the statement — the caller gates the
            // toggle on the statement being a read, and `read_only` holds it in a
            // read-only transaction besides.
            Engine::DuckDb => {
                let stmt = sql.trim().trim_end_matches(';').trim_end();
                let plan = if analyze {
                    format!("EXPLAIN ANALYZE {stmt}")
                } else {
                    format!("EXPLAIN {stmt}")
                };
                match read_only {
                    true => {
                        self.fetch_query_enforced(
                            database,
                            &plan,
                            EXPLAIN_ROW_CAP,
                            cancel,
                            Enforce::ReadOnly,
                        )
                        .await
                    }
                    false => {
                        self.fetch_query(database, &plan, EXPLAIN_ROW_CAP, cancel)
                            .await
                    }
                }
            }
        }
    }

    /// Every trigger function in `database` — PostgreSQL only, and re-read on
    /// its own when the trigger or routine editor asks.
    ///
    /// The schema fetch carries most of the same list, so this is largely a
    /// **refresh**: the trigger editor calls it after the routine editor closes,
    /// because a function just created has to appear in the dropdown and nothing
    /// else would put it there before the next schema reload.
    ///
    /// **It is not the same query as the browse list, and the difference is
    /// deliberate.** `pg::routines` hides extension-owned routines, which is
    /// right for a Functions folder the user edits and wrong here: `moddatetime`
    /// and its kin are exactly what a trigger binds to, and the picker is a
    /// dropdown with no free-text entry, so a function missing from this list is
    /// a function no trigger can be pointed at. The narrowing this one does
    /// instead — to what actually returns `trigger` — happens on the server, so
    /// a database with hundreds of routines doesn't ship every body over the
    /// wire to have them filtered here.
    ///
    /// Empty on MySQL, whose triggers hold their own body and need no function
    /// at all, and on SQLite, which has no stored routines.
    pub async fn trigger_functions(
        &self,
        database: &str,
    ) -> Result<Vec<schemaic_core::schema::RoutineInfo>, DbError> {
        // PostgreSQL alone has trigger functions as objects of their own; a MySQL
        // trigger carries its body, and SQLite's carries a statement list.
        match self.engine {
            Engine::Postgres => pg::trigger_functions(self, database).await,
            // A T-SQL trigger carries its own body, as MySQL's does.
            Engine::MySql | Engine::Sqlite | Engine::MsSql | Engine::DuckDb => Ok(Vec::new()),
        }
    }

    /// The roles a database or namespace could be owned by — read lazily, when
    /// the database editor opens on PostgreSQL.
    ///
    /// The same shape [`Db::trigger_functions`] uses, and with the same
    /// standing: it feeds a *shortcut* beside a free-text field, so an empty
    /// list costs the user a menu and never a value. Empty on the two engines
    /// with no such concept — a MySQL database belongs to nobody (it is reached
    /// through grants) and SQLite has neither roles nor databases.
    pub async fn roles(&self) -> Result<Vec<String>, DbError> {
        match self.engine {
            Engine::Postgres => pg::roles(self).await,
            // SQL Server's owners wait on its principals — see
            // `ddl::supports_owners`, which answers no for it.
            Engine::MySql | Engine::Sqlite | Engine::MsSql | Engine::DuckDb => Ok(Vec::new()),
        }
    }

    /// The extensions the server could install into `database`
    /// (`pg_available_extensions`), each with whether that database already has
    /// it — the Create extension picker's list, which
    /// `schema::installable_extensions` narrows. The same standing as
    /// [`Db::roles`]: it feeds a shortcut beside a free-text field. Empty on the
    /// three engines that have no extensions (`ddl::supports_extensions`).
    pub async fn available_extensions(
        &self,
        database: &str,
    ) -> Result<Vec<schemaic_core::schema::AvailableExtension>, DbError> {
        match self.engine {
            Engine::Postgres => pg::available_extensions(self, database).await,
            Engine::MySql | Engine::Sqlite | Engine::MsSql | Engine::DuckDb => Ok(Vec::new()),
        }
    }

    /// A MySQL routine's body **as written**, plus the session state it was
    /// written under — read lazily, when the routine editor opens.
    ///
    /// The same shape [`Db::trigger_source`] uses, and **not an optimisation**:
    /// `information_schema.ROUTINES.ROUTINE_DEFINITION` resolves the body's
    /// escapes on MySQL 8, and every edit on this engine begins with a `DROP`
    /// that commits on its own — so a restate built from the resolved text can
    /// fail after the only copy is gone. See
    /// [`schemaic_core::schema::RoutineSource`].
    ///
    /// `Ok(None)` on PostgreSQL (whose `prosrc` is faithful) and on SQLite
    /// (which has no routines), and for a routine the connected role may not
    /// read the definition of — `SHOW CREATE` returns a NULL body without
    /// `SHOW_ROUTINE` or ownership, and a `None` leaves the editor on what the
    /// schema already carried rather than blanking the body.
    pub async fn routine_source(
        &self,
        database: Option<&str>,
        kind: schemaic_core::schema::RoutineKind,
        name: &str,
    ) -> Result<Option<schemaic_core::schema::RoutineSource>, DbError> {
        if self.engine != Engine::MySql {
            return Ok(None);
        }
        mysql::routine_source(self, database, kind, name).await
    }

    /// A MySQL event's body **as written**, plus the session state and the time
    /// zone it was written under — read lazily, when the event editor opens.
    ///
    /// The same shape [`Db::routine_source`] uses and for the same reason:
    /// `information_schema.EVENTS.EVENT_DEFINITION` resolves the body's escapes,
    /// so an edit restated from it can be refused over a quote the user never
    /// typed. Milder than the routine case — `ALTER EVENT` edits in place, so a
    /// refusal leaves the event standing rather than gone — and still the only
    /// faithful source.
    ///
    /// `Ok(None)` on the two engines that have no events, and for an event the
    /// connected account may not read the definition of.
    pub async fn event_source(
        &self,
        database: Option<&str>,
        name: &str,
    ) -> Result<Option<EventSource>, DbError> {
        if self.engine != Engine::MySql {
            return Ok(None);
        }
        mysql::event_source(self, database, name).await
    }

    /// A MySQL trigger's body **as written**, plus the session state it was
    /// written under — read lazily, when the trigger editor opens.
    ///
    /// The same shape [`Db::view_algorithm`] uses, and not part of
    /// `fetch_schema` for the same reason: one `SHOW CREATE TRIGGER` per trigger
    /// is far too many round trips for a schema refresh, and the answer is only
    /// needed for the trigger actually being edited.
    ///
    /// **This is not an optimisation — it is the only correct source.** See
    /// [`TriggerSource`] for what `information_schema` does to the body instead.
    /// `Ok(None)` on PostgreSQL (whose triggers have no body) and on SQLite
    /// (which stores the original `CREATE` text verbatim).
    ///
    /// **MariaDB reaches it too**, and this sentence used to say otherwise: the
    /// gate below is `engine != Engine::MySql` and both flavours are
    /// `Engine::MySql`, so "`Ok(None)` … on MariaDB" described no code. The
    /// second round trip is *redundant* there — `ACTION_STATEMENT` is faithful
    /// on MariaDB — rather than skipped, and a word-boundary defect in the
    /// parser this reaches was measured on MariaDB 10.11.14 precisely because
    /// it does run there.
    pub async fn trigger_source(
        &self,
        database: Option<&str>,
        trigger: &str,
    ) -> Result<Option<TriggerSource>, DbError> {
        // The lazy second round-trip exists for MySQL's escape-mangling alone —
        // PostgreSQL reports a faithful body already, and SQLite stores the
        // trigger's original `CREATE` text verbatim in `sqlite_master`, so neither
        // needs it.
        if self.engine != Engine::MySql {
            return Ok(None);
        }
        mysql::trigger_source(self, database, trigger).await
    }

    /// A MySQL view's `ALGORITHM`, which lives nowhere a bulk query can reach it.
    ///
    /// MariaDB reports it in `information_schema.VIEWS` and the schema fetch
    /// already carries it. **MySQL 8 has the column nowhere but `SHOW CREATE
    /// VIEW`**, one statement per view — too many round-trips to fold into a
    /// schema fetch, so this is called lazily, for the single view about to be
    /// edited.
    ///
    /// It matters because `CREATE OR REPLACE VIEW` replaces the whole view: a
    /// `MERGE` view redefined without the clause comes back `UNDEFINED`, letting
    /// the server pick a materialization the author had ruled out. The same class
    /// of silent loss as the `SQL SECURITY` bug, which is why it isn't left to
    /// the default.
    ///
    /// `Ok(None)` means the server didn't state one (`UNDEFINED`), which is also
    /// what PostgreSQL — with no such concept — returns without asking.
    pub async fn view_algorithm(
        &self,
        database: Option<&str>,
        view: &str,
    ) -> Result<Option<String>, DbError> {
        // `ALGORITHM` is MySQL's alone — neither other engine has the clause, so
        // there is nothing to fetch and nothing a replace would reset.
        if self.engine != Engine::MySql {
            return Ok(None);
        }
        mysql::view_algorithm(self, database, view).await
    }

    /// Validate `sql` against the server **without executing it**: prepare it via
    /// the binary protocol (`PREPARE`), then deallocate. The server checks syntax,
    /// object names, and types but runs nothing — safe even for `UPDATE`/`DELETE`.
    /// Returns the server's error text on failure, `Ok(())` on a clean prepare.
    ///
    /// Statements the prepared-statement protocol doesn't support (server error
    /// 1295 — e.g. some `SHOW`/admin forms) can't be validated this way, so they're
    /// treated as `Ok` rather than surfacing a spurious error. A trailing `;` is
    /// trimmed (the protocol prepares a single statement).
    pub async fn prepare_check(&self, database: Option<&str>, sql: &str) -> Result<(), DbError> {
        let stmt = sql.trim().trim_end_matches(';').trim_end();
        if stmt.is_empty() {
            return Ok(());
        }
        match self.engine {
            Engine::Postgres => pg::prepare_check(self, database, sql).await,
            Engine::Sqlite => sqlite::prepare_check(self, stmt).await,
            Engine::MySql => mysql::prepare_check(self, database, stmt).await,
            Engine::MsSql => mssql::prepare_check(self, database, stmt).await,
            Engine::DuckDb => duckdb::prepare_check(self, stmt).await,
        }
    }
}

/// Run several statements in order on ONE connection, so session state (`USE`,
/// `SET`, temp tables, transactions) carries across them exactly as a SQL script
/// would — unlike calling [`Db::fetch_query`] per statement, which reconnects each
/// time. Each statement's outcome is delivered through `on_result(index, …)` as
/// soon as it completes, so the UI can fill result tabs progressively.
///
/// Execution stops at the first failing statement (its index reports the error);
/// every statement after it reports [`DbError::Cancelled`], matching DataGrip's
/// default "stop on error". `cancel` is honored both between and during
/// statements (a mid-flight statement is killed server-side, as in `fetch_query`).
impl Db {
    pub async fn run_batch(
        &self,
        database: Option<&str>,
        stmts: &[String],
        row_cap: usize,
        cancel: CancellationToken,
        on_result: impl FnMut(usize, Result<ResultSet, DbError>),
    ) {
        self.run_batch_enforced(database, stmts, row_cap, cancel, on_result, None)
            .await
    }

    /// [`Self::run_batch`] with its one connection put in the state `enforce`
    /// asks for before the first statement — the editor's Run All on a
    /// read-only connection, whose statements a text gate has judged. See
    /// [`Self::fetch_query_enforced`]. A connection that cannot be put in that
    /// state fails the first statement and cancels the rest, as one that
    /// cannot connect does: nothing runs on a session only meant to be guarded.
    pub async fn run_batch_enforced(
        &self,
        database: Option<&str>,
        stmts: &[String],
        row_cap: usize,
        cancel: CancellationToken,
        on_result: impl FnMut(usize, Result<ResultSet, DbError>),
        enforce: Option<Enforce>,
    ) {
        // Wrap the sink once so the scope is stamped on every statement's result
        // whichever engine produced it — a per-engine stamp is one a new path
        // forgets. See `ResultSet::database`.
        //
        // **The scope follows a `USE`.** It was computed once before the loop, on
        // a method whose own doc advertises that a `USE` carries across
        // statements — so `USE sakila; SELECT * FROM actor;` from a tab scoped to
        // `world` really ran statement 2 in `sakila` and labelled its result
        // `world`, the stats line lying in exactly the case the label exists to
        // catch. `sql::use_target` is deliberately conservative: a `USE` it can't
        // read plainly drops the label to `None`, which prints nothing, rather
        // than carrying a name that is now certainly wrong.
        // `Arc<Mutex>` rather than `Rc<RefCell>`: this future is spawned onto the
        // multi-threaded runtime and must be `Send`.
        let dialect = self.engine.dialect();
        let scope = std::sync::Arc::new(std::sync::Mutex::new(database.map(str::to_string)));
        let stamp = scope.clone();
        let on_result = {
            let mut inner = on_result;
            move |i: usize, r: Result<ResultSet, DbError>| {
                inner(
                    i,
                    r.map(|mut rs| {
                        rs.database = stamp.lock().ok().and_then(|s| s.clone());
                        rs
                    }),
                )
            }
        };
        match self.engine {
            Engine::Postgres => {
                pg::run_batch(self, database, stmts, row_cap, cancel, on_result, enforce).await;
            }
            Engine::Sqlite => {
                // **One connection, like the other two arms and like this
                // method's own doc.** This was a loop over `fetch_query` — a
                // fresh connection per statement — on the reasoning that there
                // is no `USE` to carry and no session state to keep. A `PRAGMA`
                // is session state, and `sqlite_rebuild_sql` puts two of them in
                // the plan deliberately because that plan is also what Copy and
                // "Open in editor" hand the user. Both were inert here: the
                // rebuild's `PRAGMA foreign_keys = OFF` was gone by the
                // `DROP TABLE`, which then cascade-emptied child tables on a
                // plan that reported success, and `legacy_alter_table` was gone
                // by the shadow table's `RENAME TO`, which left the user's table
                // dropped. See `sqlite::run_batch`.
                //
                // The `scope` stamping above is still a no-op for an engine with
                // one database.
                sqlite::run_batch(self, stmts, row_cap, cancel, on_result, enforce).await;
            }
            // `scope` and the dialect go across because `USE` is MySQL's alone —
            // see `mysql::run_batch` for why one engine's arm takes two
            // arguments its peers do not.
            Engine::MySql => {
                mysql::run_batch(
                    self, database, stmts, row_cap, cancel, on_result, scope, dialect, enforce,
                )
                .await;
            }
            // `scope` goes across for the same reason: T-SQL has `USE` too.
            Engine::MsSql => {
                mssql::run_batch(
                    self, database, stmts, row_cap, cancel, on_result, scope, enforce,
                )
                .await;
            }
            // One connection, as on every engine; DuckDB's `USE` lasts only as
            // long as it, so `scope` has nothing to follow.
            Engine::DuckDb => {
                duckdb::run_batch(self, stmts, row_cap, cancel, on_result, enforce).await;
            }
        }
    }
}

/// How long any "is this connection up" check may take before it is a failure.
///
/// Named because **four** paths ask it — the health check through [`Db::ping`],
/// and all three database listings, each of which is a ping with a `SELECT`
/// after it. They used to disagree, and this used to say "two paths": the
/// listings were unbounded, so a host that stops answering at the packet level
/// (a dropped VPN, a laptop off the office network, a firewall `DROP`) left the
/// schema tree empty for the OS TCP connect timeout while the health check
/// beside it gave up at five seconds and painted "Disconnected".
///
/// Measured on this machine against an unroutable address: **21.0 s** on MySQL,
/// and **63 s** on PostgreSQL, where `pg::connect_maintenance` tries `postgres`,
/// the user's own name and `template1` in sequence. SQLite's is the same story
/// with a share that has gone away rather than a host.
///
/// **The deadline is on the listing, not on every `open`.** The obvious
/// alternative — a driver-level connect timeout, which would bound
/// `fetch_schema` and `fetch_query` too — is not available on both engines:
/// `tokio_postgres::Config` has `connect_timeout`, and the pinned
/// `mysql_async` 0.34 `OptsBuilder` has no TCP connect option at all. Doing it
/// on one engine only would put a five-second cap on PostgreSQL query connects
/// and nothing on MySQL's, which is a worse asymmetry than the one it fixes.
pub const PING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a **cancel** may take before it is given up on.
///
/// A cancel is best-effort by construction — its result is discarded on every
/// path — but "best-effort" and "unbounded" are not the same word. Both engines
/// cancel by opening a *second* connection (MySQL to send `KILL QUERY`,
/// PostgreSQL because that is what the cancellation protocol is), which is a
/// full TCP connect plus a TLS handshake to a host that, by the time anyone is
/// pressing Stop, may be gone.
///
/// Unbounded that hangs *inside a modal whose every exit maps to the same
/// Stop*, with the global shortcuts gated off behind `modal_up()`: there is no
/// way out but killing the process. Five seconds matches [`PING_TIMEOUT`],
/// which is the app's existing answer to "the server is not responding".
pub const CANCEL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The bound on a workload read — [`Db::fetch_top_statements`],
/// [`Db::fetch_missing_indexes`]. Longer than [`PING_TIMEOUT`] because these
/// are real reads over views that grow with the workload (Query Store's
/// runtime stats can run to millions of rows), and shorter than forever
/// because nobody is waiting on a timer for them to give up.
pub const WORKLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The file operations and questions a staged backup needs — a seam, so the
/// order they run in, and what refuses a target first, is tested without a
/// file ([`staged_backup`]).
trait StagingFs {
    /// `path`'s canonical form, or `None` where nothing is there to name.
    fn existing(&self, path: &std::path::Path) -> Option<std::path::PathBuf>;
    /// Does this process hold the file at `canonical` open — a DuckDB
    /// instance on it ([`duckdb::holds`])?
    fn held(&self, canonical: &std::path::Path) -> bool;
    /// The engines' sidecars beside `target` that exist: SQLite's `-wal` and
    /// `-journal`, DuckDB's `.wal`.
    fn sidecars(&self, target: &std::path::Path) -> Vec<std::path::PathBuf>;
    /// Remove whatever sits at the staging path: a fragment a failed backup
    /// left. The engines' copies refuse a target that exists.
    fn clear(&self, part: &std::path::Path) -> std::io::Result<()>;
    /// Rename the finished copy over the target.
    fn publish(&self, part: &std::path::Path, target: &std::path::Path) -> std::io::Result<()>;
    /// Remove a copy that failed part-way.
    fn discard(&self, part: &std::path::Path);
}

/// The filesystem itself.
struct RealFs;

impl StagingFs for RealFs {
    fn existing(&self, path: &std::path::Path) -> Option<std::path::PathBuf> {
        std::fs::canonicalize(path).ok()
    }
    fn held(&self, canonical: &std::path::Path) -> bool {
        duckdb::holds(canonical)
    }
    fn sidecars(&self, target: &std::path::Path) -> Vec<std::path::PathBuf> {
        sidecar_paths(target)
            .into_iter()
            .filter(|p| p.exists())
            .collect()
    }
    fn clear(&self, part: &std::path::Path) -> std::io::Result<()> {
        match std::fs::remove_file(part) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
    fn publish(&self, part: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
        // The engine made the copy, so it has the default mode, not the
        // `.part` policy every export writer keeps (`persist::create_part`,
        // security review S31): a replaced file's own permissions, else
        // owner-only. Set before the rename, so the copy is never under the
        // target's name with a mode wider than the file it replaced.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(target)
                .map(|m| m.permissions())
                .unwrap_or_else(|_| std::fs::Permissions::from_mode(0o600));
            std::fs::set_permissions(part, mode)?;
        }
        // Replaces an existing target, on Windows as elsewhere.
        std::fs::rename(part, target)
    }
    fn discard(&self, part: &std::path::Path) {
        let _ = std::fs::remove_file(part);
    }
}

/// The sidecars an embedded engine keeps beside a database file, whether or
/// not they exist: SQLite's `-wal` and `-journal`, DuckDB's `.wal`. A file
/// replaced while one stands beside it opens with the old one replayed into
/// it — the old tables in a "new" SQLite file, a DuckDB file refused with
/// *WAL does not match database file*.
fn sidecar_paths(target: &std::path::Path) -> Vec<std::path::PathBuf> {
    ["-wal", "-journal", ".wal"]
        .iter()
        .map(|s| {
            let mut name = target.as_os_str().to_os_string();
            name.push(s);
            std::path::PathBuf::from(name)
        })
        .collect()
}

/// Run `copy` into `target`'s `.part` sibling ([`schemaic_core::export::part_file`]),
/// then rename it over `target`.
///
/// **The user may have chosen to replace a file**, and the save dialog asked
/// them first; the engines' copies (`VACUUM INTO`, DuckDB's `ATTACH` and
/// `COPY FROM DATABASE`) refuse a target that exists, so a yes there used to
/// end in "already exists". Staging honours it without risking it: the
/// target is touched only by the rename of a whole copy, a failed copy is
/// removed and leaves the target as it was, and a copy that cannot be renamed
/// in — the target held open elsewhere — is kept and named in the error.
///
/// **Three targets are refused before anything is staged**: `source` itself
/// (a backup's own database), a file an instance in this process holds, and
/// one with an engine sidecar beside it ([`sidecar_paths`]) — see the checks
/// below for why each.
async fn staged_backup<F, Fut>(
    fs: &impl StagingFs,
    target: &str,
    source: Option<&str>,
    copy: F,
) -> Result<(), DbError>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<(), DbError>>,
{
    let target_path = std::path::Path::new(target);
    // **What the target is, before anything touches it.** A rename over the
    // source, or over a file an instance here holds, succeeds on Unix under
    // the open descriptor, and that connection's later commits go into a file
    // no path names; a sidecar left beside the replaced file is replayed into
    // the new one when it opens. Refused, not worked around: the sidecar may
    // hold another program's committed data.
    if let Some(canonical) = fs.existing(target_path) {
        if source.is_some_and(|s| fs.existing(std::path::Path::new(s)).as_ref() == Some(&canonical))
        {
            return Err(DbError::Refused(DbRefusal::StageOverSource(
                target.to_string(),
            )));
        }
        if fs.held(&canonical) {
            return Err(DbError::Refused(DbRefusal::StageTargetHeld(
                target.to_string(),
            )));
        }
    }
    if let Some(side) = fs.sidecars(target_path).first() {
        return Err(DbError::Refused(DbRefusal::StageSidecar {
            sidecar: side.display().to_string(),
            target: target.to_string(),
        }));
    }
    let part = schemaic_core::export::part_file(target_path);
    fs.clear(&part)
        .map_err(|e| DbError::Query(format!("{}: {e}", part.display())))?;
    if let Err(e) = copy(part.to_string_lossy().into_owned()).await {
        fs.discard(&part);
        return Err(e);
    }
    fs.publish(&part, target_path).map_err(|e| {
        DbError::Query(format!(
            "{} is complete, but it could not replace {target}: {e}",
            part.display()
        ))
    })
}

/// Create an **empty DuckDB database** at `path` — the connection form's *New
/// file*, since a connection never creates the file it names
/// (`duckdb::open_target` refuses a missing one, and an empty file is no
/// database). Through [`staged_backup`] for the reason a backup is: the save
/// dialog asks before replacing a file, and a yes there is honoured only once
/// the new database is whole, so a failed create leaves the old file as it was.
pub async fn create_duckdb_file(path: &str) -> Result<(), DbError> {
    staged_backup(&RealFs, path, None, duckdb::create_file).await
}

/// [`create_duckdb_file`] for SQLite — an **empty SQLite database** at `path`,
/// the SQLite form's *New file*. A connection never creates the file it names
/// (`sqlite::open` has no `SQLITE_OPEN_CREATE`), so this is the one way to
/// start a database from the form, staged for the same reason.
pub async fn create_sqlite_file(path: &str) -> Result<(), DbError> {
    staged_backup(&RealFs, path, None, sqlite::create_file).await
}

impl Db {
    /// Copy a SQLite or DuckDB database whole to the file `target`, replacing
    /// one already there only once the copy is whole ([`staged_backup`]). The
    /// server engines back up through their own tools, which the app runs in
    /// the terminal; asked of one, this refuses.
    pub async fn backup_to_file(&self, target: &str) -> Result<(), DbError> {
        match self.engine {
            Engine::Sqlite => {
                staged_backup(&RealFs, target, Some(&self.file), |part| {
                    sqlite::backup_to(self, part)
                })
                .await
            }
            Engine::DuckDb => {
                staged_backup(&RealFs, target, Some(&self.file), |part| {
                    duckdb::backup_to(self, part)
                })
                .await
            }
            Engine::MySql | Engine::Postgres | Engine::MsSql => {
                Err(DbError::Refused(DbRefusal::BackupInTerminal))
            }
        }
    }

    /// Lightweight reachability check: connect and run `SELECT 1`, all bounded by
    /// `timeout` so a dead host/tunnel can't hang the caller. `Ok(())` means the
    /// server answered. [`PING_TIMEOUT`] is the app's answer for `timeout`.
    pub async fn ping(&self, timeout: std::time::Duration) -> Result<(), DbError> {
        // The password first, so `timeout` times the server — `with_password_read`.
        let this = &self.with_password_read().await?;
        match this.engine {
            Engine::Postgres => return pg::ping(this, timeout).await,
            Engine::Sqlite => {
                // The timeout still applies: a file on a disconnected network
                // share can block in `open` for as long as the OS lets it.
                return match tokio::time::timeout(timeout, sqlite::ping(this)).await {
                    Ok(r) => r,
                    Err(_) => Err(DbError::ConnectFailed(ConnectFailure::TimedOut)),
                };
            }
            // Bounded inside, like its two neighbours — see `mysql::ping`.
            Engine::MySql => mysql::ping(this, timeout).await,
            Engine::MsSql => mssql::ping(this, timeout).await,
            // Bounded around the open, as SQLite's is: a file on a share that has
            // gone away can block in it for as long as the OS lets it.
            Engine::DuckDb => match tokio::time::timeout(timeout, duckdb::ping(this)).await {
                Ok(r) => r,
                Err(_) => Err(DbError::ConnectFailed(ConnectFailure::TimedOut)),
            },
        }
    }

    /// List the user databases on a server (excludes the built-in system schemas),
    /// sorted by name. Connects at the server level (no specific database needed).
    ///
    /// **Bounded by [`PING_TIMEOUT`], on every engine.** The schema sidebar lists
    /// a connection's databases the moment it is selected, so this is the first
    /// thing a dead host hangs — and the health check on the same connection
    /// gives up at the same five seconds and says "Disconnected". They have to
    /// agree, or the tree sits empty under a header that has already explained
    /// why and the user has nothing to do but wait out the OS.
    ///
    /// **The bound times the server, not the password read** — read first
    /// ([`Self::with_password_read`]), or a keychain dialog the user has not
    /// answered yet spends it.
    pub async fn fetch_databases(&self) -> Result<Vec<String>, DbError> {
        let this = &self.with_password_read().await?;
        match this.engine {
            // Both already bounded inside, and PostgreSQL's needs to be bounded
            // *around* the sequence rather than per attempt: `connect_maintenance`
            // tries three candidate databases in turn.
            Engine::Postgres => pg::fetch_databases(this).await,
            Engine::Sqlite => sqlite::fetch_databases(this).await,
            Engine::MySql => mysql::fetch_databases(this).await,
            Engine::MsSql => mssql::fetch_databases(this).await,
            Engine::DuckDb => duckdb::fetch_databases(this).await,
        }
    }

    /// [`Db::fetch_databases`] with what decides whether a schema load reads
    /// each one unasked (`schema::unasked_reads`): SQL Server says which are in
    /// single-user mode, a mode no other engine has, so theirs are the names
    /// with nothing set. Bounded the same way.
    pub async fn list_databases(
        &self,
    ) -> Result<Vec<schemaic_core::schema::ListedDatabase>, DbError> {
        use schemaic_core::schema::ListedDatabase;
        // Read before SQL Server's arm draws its bound — `with_password_read`.
        let this = &self.with_password_read().await?;
        match this.engine {
            Engine::MsSql => mssql::list_databases(this).await,
            _ => Ok(this
                .fetch_databases()
                .await?
                .into_iter()
                .map(ListedDatabase::open)
                .collect()),
        }
    }

    /// Introspect one database's schema (tables → columns + indexes) via
    /// `information_schema` (ARCHITECTURE §11). Everything is `CAST` to a known type
    /// so the protocol never surprises us with a width mismatch.
    ///
    /// **Takes a `CancellationToken` like every other unbounded operation.** This
    /// is every column, index, key, view, check and trigger of a whole database,
    /// so on a few hundred tables it runs for a long time — and the Export
    /// modal's `Reading the schema` phase is mounted over it behind a full
    /// backdrop whose only exit is a cancel. Without the token the press did
    /// nothing: the read ran to completion, and nothing else in the app was
    /// clickable meanwhile. [`Db::count_rows`]' own doc records the same failure
    /// once already.
    ///
    /// A caller with no cancel of its own passes `CancellationToken::new()`,
    /// which is never cancelled.
    pub async fn fetch_schema(
        &self,
        database: &str,
        cancel: CancellationToken,
    ) -> Result<DbSchema, DbError> {
        // At the door, before any engine opens anything: a token cancelled
        // before the call — Stop pressed while a queued dump was still waiting —
        // would otherwise pay for a full connection handshake and then a *second*
        // connection to KILL a query that was never issued.
        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }
        match self.engine {
            Engine::Postgres => pg::fetch_schema(self, database, cancel).await,
            Engine::Sqlite => sqlite::fetch_schema(self, cancel).await,
            Engine::MySql => mysql::fetch_schema(self, database, cancel).await,
            Engine::MsSql => mssql::fetch_schema(self, database, cancel).await,
            Engine::DuckDb => duckdb::fetch_schema(self, cancel).await,
        }
    }

    /// **What a dump's replay drops besides the objects** — the owners,
    /// grants and row security of `database`'s tables (PostgreSQL; owners and
    /// permissions on SQL Server), and every
    /// account's grant on its routines where the replay has to `DROP` them
    /// (MySQL 8, `flavour` saying which server this is) — for the file to put
    /// back ([`schemaic_core::access`]). Read by the dump runner only, for a
    /// file that drops, never by [`Db::fetch_schema`], whose every caller but
    /// that one would pay for it.
    ///
    /// **A half the account may not read is `None`**, not an error: the dump
    /// goes on and its header says what it could not put back. MySQL's
    /// `mysql.procs_priv` needs `SELECT` on the `mysql` schema, which an
    /// application account seldom has. An engine with nothing to read answers
    /// both `None`.
    pub async fn fetch_replay_access(
        &self,
        database: &str,
        flavour: schemaic_core::schema::ServerFlavour,
    ) -> Result<schemaic_core::access::ReplayAccess, DbError> {
        match self.engine {
            Engine::Postgres => pg::fetch_replay_access(self, database).await,
            Engine::MySql
                if !schemaic_core::ddl::replay_replaces_routine_in_place(
                    schemaic_core::intel::SqlDialect::MySql,
                    flavour,
                ) =>
            {
                mysql::fetch_replay_access(self, database).await
            }
            Engine::MsSql => mssql::fetch_replay_access(self, database).await,
            Engine::MySql | Engine::Sqlite | Engine::DuckDb => Ok(Default::default()),
        }
    }

    /// `database`'s table **list** — name, namespace and view flag, and nothing
    /// else. Every returned [`TableInfo`]'s columns, indexes and foreign keys are
    /// **empty**, so this is not a substitute for [`Db::fetch_schema`]; it shares
    /// the return type only so a name-listing caller needs no second formatter.
    ///
    /// It exists because `fetch_schema` was being used as a name list: the MCP
    /// server's no-argument `list_schema` introspected **every** database on the
    /// server in full — five catalogue queries each, every column of every table —
    /// and then printed the names. That is the assistant's usual first tool call,
    /// and the cost was unrelated to the answer.
    pub async fn fetch_table_list(&self, database: &str) -> Result<DbSchema, DbError> {
        match self.engine {
            Engine::Postgres => pg::fetch_table_list(self, database).await,
            // SQLite's names come from one `sqlite_master` scan, which is already
            // what the full introspection starts from; the saving this method
            // exists for is the *per-table* pragmas, so the list path skips those.
            Engine::Sqlite => sqlite::fetch_table_list(self).await,
            Engine::MySql => mysql::fetch_table_list(self, database).await,
            Engine::MsSql => mssql::fetch_table_list(self, database).await,
            Engine::DuckDb => duckdb::fetch_table_list(self).await,
        }
    }

    /// Size, row estimate and index usage for **every** table in `database`.
    ///
    /// Whole-database rather than per-table because it costs the same round trip
    /// either way, and having the set is what lets the schema tree put a size
    /// beside every table at once.
    ///
    /// **Deliberately not part of [`Db::fetch_schema`].** On MySQL, selecting
    /// `DATA_LENGTH` and friends from `information_schema.TABLES` makes the
    /// server materialize per-table statistics, and on a schema with thousands
    /// of tables with a cold stats cache that is slow enough to notice. The
    /// schema fetch runs on every connect; this one runs when someone asks to
    /// see the numbers.
    ///
    /// SQLite answers sizes from `dbstat` and no rows, and refuses a file over a
    /// gigabyte rather than walk every page of it on an expand — see
    /// `sqlite::table_stats`.
    pub async fn fetch_table_stats(&self, database: &str) -> Result<SchemaStats, DbError> {
        match self.engine {
            Engine::Postgres => pg::fetch_table_stats(self, database).await,
            Engine::Sqlite => sqlite::fetch_table_stats(self).await,
            Engine::MySql => mysql::fetch_table_stats(self, database).await,
            Engine::MsSql => mssql::fetch_table_stats(self, database).await,
            Engine::DuckDb => duckdb::fetch_table_stats(self).await,
        }
    }

    /// `SELECT COUNT(*)` — the exact row count, on demand.
    ///
    /// The one figure every engine can answer without qualification, and the
    /// answer to an estimate the user doesn't believe. Unbounded by nature: on a
    /// large table this is a full scan, which is why nothing calls it
    /// automatically.
    ///
    /// **And why it takes a token like every other unbounded operation here.** It
    /// was the one that didn't: closing the properties modal abandoned the *result*
    /// and left the scan running on the server for minutes, holding its connection,
    /// with nothing anywhere able to stop it — and reopening offered the button
    /// again, so N opens stacked N concurrent full scans on a production server.
    /// The token is [`Db::fetch_query_enforced`]'s, which stops the statement on
    /// the server.
    ///
    /// **On a session that refuses writes** (`Enforce::Generated`, release
    /// review S1-L5-04), on every connection: the properties modal offers it for
    /// a view, and a view's body can call a function that writes — which a
    /// plain session ran, on a connection marked read-only as on any other,
    /// since no text gate sees a view's body. Such a view now fails to count.
    pub async fn count_rows(
        &self,
        database: &str,
        schema: Option<&str>,
        table: &str,
        cancel: CancellationToken,
    ) -> Result<u64, DbError> {
        let sql = count_rows_sql(schema, table, self.engine.dialect());
        let rs = self
            .fetch_query_enforced(Some(database), &sql, 1, cancel, Enforce::Generated)
            .await?;
        let text = rs
            .cell(0, 0)
            .map(|c| c.text().to_string())
            .unwrap_or_default();
        text.parse()
            .map_err(|_| DbError::Query(format!("the count came back as {text:?}, not a number")))
    }

    /// Every session currently connected to this server, with the lock waits
    /// between them — the Server Activity panel's whole input.
    ///
    /// Unsorted and uncapped here: [`schemaic_core::activity::prepare`] owns the
    /// ordering and the cut, so the panel and its tests see one answer. The
    /// queries do ask for [`MAX_SESSIONS`](schemaic_core::activity::MAX_SESSIONS)
    /// `+ 1` rows so that cut has something to notice.
    ///
    /// **Never the caller's own connection.** Every operation here opens a fresh
    /// one (ARCHITECTURE §7), so the poller would otherwise report itself running
    /// `SELECT … FROM information_schema.PROCESSLIST` at the top of every refresh
    /// — a row that exists only because someone looked.
    ///
    /// An engine with no sessions errors rather than returning nothing, and the
    /// app is expected not to ask — the gate is
    /// [`supports_activity`](schemaic_core::activity::supports_activity), asked
    /// as a **capability** rather than spelled out as another `== Sqlite`. The
    /// `match` below dispatches to a query set, which is a different question:
    /// there is one catalogue per engine and no capability can paper over that.
    /// What the predicate buys is the arm that *doesn't* exist — a fourth engine
    /// added to [`Engine`] stops here with one honest error instead of falling
    /// through to `information_schema.PROCESSLIST` and failing three catalogue
    /// lookups deep.
    /// **Bounded by [`PING_TIMEOUT`], around the whole thing** — and it is the
    /// one method here that most needed it, because it is the only one that runs
    /// **on a timer, forever**.
    ///
    /// Every sibling in this file already bounds itself for a host that stops
    /// answering at the packet level: [`Db::ping`] and [`Db::fetch_databases`]
    /// take the same five seconds, [`mysql::kill_query`] takes [`CANCEL_TIMEOUT`],
    /// and the unbounded reads all take a `CancellationToken`. This took
    /// neither, so a poll against a black-holed host blocked for the OS TCP
    /// connect timeout — 21.0 s on MySQL, 63 s on PostgreSQL, this file's own
    /// measurement at [`PING_TIMEOUT`] — showing the previous snapshot with no
    /// error, beside a health check that had already said *Disconnected* at five
    /// seconds.
    ///
    /// **Hung polls stacked.** Regaining window focus re-runs the panel effect,
    /// which bumps the activity generation and then refreshes because it woke;
    /// the in-flight guard is keyed on that generation, so by construction it
    /// cannot suppress a refresh that follows a bump. Three alt-tabs inside one
    /// 21-second connect left three connects hanging at once, each holding a
    /// socket and a spawned task. A deadline is the fix that does not depend on
    /// the guard: a poll that has not answered inside the app's own "the server
    /// is not responding" window has nothing to add to a panel that will ask
    /// again in two seconds.
    ///
    /// Around the dispatch rather than inside each arm, for
    /// [`Db::fetch_databases`]' reason: PostgreSQL's `connect_maintenance` tries
    /// three candidate databases in turn, so a per-attempt bound is three times
    /// the deadline it claims.
    pub async fn fetch_sessions(&self) -> Result<Vec<SessionInfo>, DbError> {
        if !activity::supports_activity(self.engine.dialect()) {
            return Err(DbError::Query(NO_SESSIONS_MSG.to_string()));
        }
        // The bound times the server, not the password read.
        let this = &self.with_password_read().await?;
        let poll = async {
            match this.engine {
                Engine::Postgres => pg::fetch_sessions(this).await,
                Engine::MySql => mysql::fetch_sessions(this).await,
                Engine::MsSql => mssql::fetch_sessions(this).await,
                // Unreachable — `supports_activity` above is the gate.
                Engine::Sqlite => Err(DbError::Query(NO_SESSIONS_MSG.to_string())),
                Engine::DuckDb => Err(DbError::Query(NO_SESSIONS_MSG.to_string())),
            }
        };
        tokio::time::timeout(PING_TIMEOUT, poll)
            .await
            .map_err(|_| DbError::ConnectFailed(ConnectFailure::TimedOut))?
    }

    /// The locks this server's sessions hold and wait for — Server Activity's
    /// *Locks* view, beside [`Db::fetch_sessions`] and bounded the same way,
    /// for the same reason.
    ///
    /// One query per engine, over what each engine publishes: MySQL 8's
    /// `performance_schema.data_locks`, MariaDB's `INNODB_LOCKS` (contended
    /// locks only — [`activity::LockList::contended_only`]), PostgreSQL's
    /// `pg_locks` and SQL Server's `sys.dm_tran_locks`. Each leaves out its
    /// own session and the locks every session holds just by existing (a
    /// PostgreSQL transaction's own virtual xid, a SQL Server session's shared
    /// lock on its database), which would bury the rest.
    pub async fn fetch_locks(&self) -> Result<activity::LockList, DbError> {
        if !activity::supports_activity(self.engine.dialect()) {
            return Err(DbError::Query(NO_SESSIONS_MSG.to_string()));
        }
        // The bound times the server, not the password read.
        let this = &self.with_password_read().await?;
        let poll = async {
            match this.engine {
                Engine::Postgres => pg::fetch_locks(this).await,
                Engine::MySql => mysql::fetch_locks(this).await,
                Engine::MsSql => mssql::fetch_locks(this).await,
                // Unreachable — `supports_activity` above is the gate.
                Engine::Sqlite => Err(DbError::Query(NO_SESSIONS_MSG.to_string())),
                Engine::DuckDb => Err(DbError::Query(NO_SESSIONS_MSG.to_string())),
            }
        };
        let mut list = tokio::time::timeout(PING_TIMEOUT, poll)
            .await
            .map_err(|_| DbError::ConnectFailed(ConnectFailure::TimedOut))??;
        list.truncated |= activity::prepare_locks(&mut list.locks);
        Ok(list)
    }

    /// The statements this server has spent most on — the *Performance*
    /// view's and the MCP `top_statements` tool's input
    /// ([`schemaic_core::workload`]).
    ///
    /// `database` is where the source lives: PostgreSQL's extension is
    /// created per database (its view still holds every database's
    /// statements), SQL Server's Query Store is kept per database, and
    /// MySQL's `performance_schema` is server-wide and ignores it. `None` is
    /// the connection's own database, or the engine's maintenance one.
    ///
    /// **An absent source is an answer, not an error** — `StatementReport::
    /// Unavailable` names which source and why, so a view can say so rather
    /// than draw an empty list that reads as "nothing is slow". A failure to
    /// reach the server stays an error.
    ///
    /// Fixed catalogue SQL, so it runs on an ordinary session as
    /// [`Db::fetch_table_stats`] does: no user text reaches it, and the
    /// statement text it returns is data to show. Bounded by
    /// [`WORKLOAD_TIMEOUT`] around the whole dispatch, for
    /// [`Db::fetch_sessions`]' reason — a black-holed host otherwise holds the
    /// view for the OS connect timeout.
    pub async fn fetch_top_statements(
        &self,
        database: Option<&str>,
        order: schemaic_core::workload::StatementOrder,
        limit: usize,
    ) -> Result<schemaic_core::workload::StatementReport, DbError> {
        use schemaic_core::workload::{self as wl, StatementReport, Unavailable};
        if !wl::supports_statement_stats(self.engine.dialect()) {
            return Ok(StatementReport::Unavailable(Unavailable::NotSupported));
        }
        let limit = wl::statement_limit(Some(limit));
        let database = database.or(self.database());
        // The bound times the server, not the password read.
        let this = &self.with_password_read().await?;
        let read = async {
            match this.engine {
                Engine::Postgres => pg::fetch_top_statements(this, database, order, limit).await,
                Engine::MySql => mysql::fetch_top_statements(this, order, limit).await,
                Engine::MsSql => mssql::fetch_top_statements(this, database, order, limit).await,
                // Unreachable — `supports_statement_stats` above is the gate.
                Engine::Sqlite => Ok(StatementReport::Unavailable(Unavailable::NotSupported)),
                Engine::DuckDb => Ok(StatementReport::Unavailable(Unavailable::NotSupported)),
            }
        };
        tokio::time::timeout(WORKLOAD_TIMEOUT, read)
            .await
            .map_err(|_| DbError::ConnectFailed(ConnectFailure::TimedOut))?
    }

    /// The indexes SQL Server's optimiser looked for in `database` and did
    /// not find, ranked ([`schemaic_core::workload::MissingIndex`]). Empty on
    /// an engine that records none
    /// ([`schemaic_core::workload::supports_missing_index_hints`]) — the
    /// caller asks the capability first and says so rather than showing it.
    ///
    /// Suggestions only: turning one into DDL goes through `ddl::diff` and the
    /// preview, never through here.
    pub async fn fetch_missing_indexes(
        &self,
        database: Option<&str>,
        limit: usize,
    ) -> Result<Vec<schemaic_core::workload::MissingIndex>, DbError> {
        use schemaic_core::workload as wl;
        if !wl::supports_missing_index_hints(self.engine.dialect()) {
            return Ok(Vec::new());
        }
        let limit = wl::statement_limit(Some(limit));
        let database = database.or(self.database());
        // The bound times the server, not the password read.
        let this = &self.with_password_read().await?;
        let read = async {
            match this.engine {
                Engine::MsSql => mssql::fetch_missing_indexes(this, database, limit).await,
                // Unreachable — `supports_missing_index_hints` above is the gate.
                Engine::Postgres | Engine::MySql | Engine::Sqlite | Engine::DuckDb => {
                    Ok(Vec::new())
                }
            }
        };
        tokio::time::timeout(WORKLOAD_TIMEOUT, read)
            .await
            .map_err(|_| DbError::ConnectFailed(ConnectFailure::TimedOut))?
    }

    /// The server's settings — the Server variables viewer's list — or, where
    /// the engine publishes one, its status counters ([`VarKind::Status`]).
    ///
    /// One query per engine, over what each publishes: `SHOW GLOBAL
    /// VARIABLES`/`STATUS` on MySQL/MariaDB, `pg_settings` on PostgreSQL,
    /// `sys.configurations` on SQL Server, and on SQLite its version and the
    /// fixed, read-only list of PRAGMAs in
    /// [`server_vars::SQLITE_PRAGMAS`].
    ///
    /// Gated on [`server_vars::supports_server_vars`] and, for a status list, on
    /// [`server_vars::supports_status`] — asked as capabilities, for
    /// [`Db::fetch_sessions`]' reason; a status list asked of an engine without
    /// one is an error that says so rather than an empty list that would read
    /// as "no counters". **Bounded by [`PING_TIMEOUT`] around the dispatch**,
    /// beside its two siblings: a modal opened to look at a server that has
    /// stopped answering should say so in five seconds, not the OS connect
    /// timeout.
    ///
    /// [`VarKind::Status`]: schemaic_core::server_vars::VarKind::Status
    pub async fn fetch_server_vars(
        &self,
        kind: server_vars::VarKind,
    ) -> Result<Vec<server_vars::ServerVar>, DbError> {
        let dialect = self.engine.dialect();
        if !server_vars::supports_server_vars(dialect) {
            return Err(DbError::QueryFailed(QueryFailure::NoServerSettings));
        }
        if kind == server_vars::VarKind::Status && !server_vars::supports_status(dialect) {
            return Err(DbError::QueryFailed(QueryFailure::NoStatusList));
        }
        // The bound times the server, not the password read.
        let this = &self.with_password_read().await?;
        let fetch = async {
            match this.engine {
                Engine::MySql => mysql::fetch_server_vars(this, kind).await,
                Engine::Postgres => pg::fetch_server_vars(this).await,
                Engine::MsSql => mssql::fetch_server_vars(this).await,
                Engine::Sqlite => sqlite::fetch_server_vars(this).await,
                Engine::DuckDb => duckdb::fetch_server_vars(this).await,
            }
        };
        tokio::time::timeout(PING_TIMEOUT, fetch)
            .await
            .map_err(|_| DbError::ConnectFailed(ConnectFailure::TimedOut))?
    }

    /// Cancel a statement, or terminate a session outright, by server id.
    ///
    /// **A fresh connection, always.** The session being killed may be the one
    /// holding up everything else, and on MySQL a `KILL` issued from a connection
    /// that is itself waiting on that lock never gets sent — the same reason
    /// [`mysql::kill_query`] opens its own.
    ///
    /// Gated on [`supports_kill`](schemaic_core::activity::supports_kill), the
    /// capability the panel's own menu asks — see [`Db::fetch_sessions`] for why
    /// that is not the same thing as the engine `match` below it.
    ///
    /// **Bounded by [`CANCEL_TIMEOUT`]**, for the reason that constant exists and
    /// [`mysql::kill_query`] already cites: the whole premise of reaching this is
    /// that something on that server is not behaving, and the answer is to open
    /// a *fresh* connection to it — full TCP, a TLS handshake, possibly a second
    /// connect on `prefer`. Unbounded, a Kill against a host that has stopped
    /// answering hangs the modal button for the OS connect timeout with no way
    /// to say so.
    ///
    /// The timeout is reported as an error, which is the honest reading and not
    /// a claim the kill failed: the statement may well have landed. The panel
    /// polls, so the list settles the question within the interval — and
    /// `activity_kill_error` exists precisely so a refused or unanswered kill
    /// leaves the snapshot on screen rather than replacing it.
    pub async fn kill_session(&self, id: i64, kind: KillKind) -> Result<(), DbError> {
        if !activity::supports_kill(self.engine.dialect()) {
            return Err(DbError::Query(NO_SESSIONS_MSG.to_string()));
        }
        // The bound times the server, not the password read.
        let this = &self.with_password_read().await?;
        let kill = async {
            match this.engine {
                Engine::Postgres => pg::kill_session(this, id, kind).await,
                Engine::MySql => mysql::kill_session(this, id, kind).await,
                Engine::MsSql => mssql::kill_session(this, id, kind).await,
                // Unreachable — `supports_kill` above is the gate.
                Engine::Sqlite => Err(DbError::Query(NO_SESSIONS_MSG.to_string())),
                Engine::DuckDb => Err(DbError::Query(NO_SESSIONS_MSG.to_string())),
            }
        };
        tokio::time::timeout(CANCEL_TIMEOUT, kill)
            .await
            .map_err(|_| DbError::ConnectFailed(ConnectFailure::TimedOut))?
    }

    /// Every account the server will tell us about.
    ///
    /// Gated on [`supports_users`](schemaic_core::users::supports_users) for the
    /// same reason [`Db::fetch_sessions`] is gated on `supports_activity`: the
    /// `match` below picks a *catalogue*, and a fourth engine added to [`Engine`]
    /// should stop here with one honest sentence rather than fall through to
    /// `mysql.user` and fail a lookup deep inside a driver.
    ///
    /// `database` is where SQL Server's database users are read from — its
    /// logins are the server's, its users one database's — and is ignored by
    /// the two engines whose accounts are server-wide.
    pub async fn fetch_principals(
        &self,
        database: Option<&str>,
    ) -> Result<users::Principals, DbError> {
        if !users::supports_users(self.engine.dialect()) {
            return Err(DbError::Query(NO_USERS_MSG.to_string()));
        }
        match self.engine {
            Engine::Postgres => pg::fetch_principals(self).await,
            Engine::MySql => mysql::fetch_principals(self).await,
            Engine::MsSql => mssql::fetch_principals(self, database).await,
            // Unreachable — `supports_users` above is the gate.
            Engine::Sqlite => Err(DbError::Query(NO_USERS_MSG.to_string())),
            Engine::DuckDb => Err(DbError::Query(NO_USERS_MSG.to_string())),
        }
    }

    /// What one account is allowed to do, as `GRANT` statements.
    ///
    /// `database` is the database PostgreSQL's per-database privileges are read
    /// from — see [`users::GrantsNote::PgScope`] for why one connection can only ever
    /// answer for one — and is ignored on MySQL, whose grant tables are
    /// server-wide and answer for every database at once.
    pub async fn fetch_grants(
        &self,
        database: Option<&str>,
        principal: &Principal,
    ) -> Result<Grants, DbError> {
        if !users::supports_users(self.engine.dialect()) {
            return Err(DbError::Query(NO_USERS_MSG.to_string()));
        }
        match self.engine {
            Engine::Postgres => pg::fetch_grants(self, database, principal).await,
            // `database` is not passed on: MySQL's grant tables are server-wide
            // and answer for every database at once, which is what this method's
            // own doc says and what `mysql::fetch_grants` declines to take a
            // parameter for.
            Engine::MySql => mysql::fetch_grants(self, principal).await,
            // A login's server permissions, or a database user's or role's in
            // `database`.
            Engine::MsSql => mssql::fetch_grants(self, database, principal).await,
            // Unreachable — `supports_users` above is the gate.
            Engine::Sqlite => Err(DbError::Query(NO_USERS_MSG.to_string())),
            Engine::DuckDb => Err(DbError::Query(NO_USERS_MSG.to_string())),
        }
    }
}

/// Why a connection has no accounts to browse. One sentence, one place, so the
/// two methods that raise it can't drift apart — and, like [`NO_SESSIONS_MSG`],
/// it names the capability rather than the engine because that is what the
/// caller asked. The browser checks `supports_users` itself and shows its own
/// explanation; this is the backstop for a caller that didn't.
///
/// Worded to be true of both engines it covers: SQLite has no accounts at
/// all, and SQL Server's are not browsable here yet (`users::supports_users`).
const NO_USERS_MSG: &str = "Schemaic cannot list this connection's user accounts";

/// Why a connection has no Server Activity to report. One sentence, one place,
/// so the two methods that raise it can't drift apart.
///
/// It names the *capability* rather than the engine, because that is what the
/// caller asked and because nothing renders this in the ordinary course: the app
/// checks `supports_activity` itself and shows the panel's own explanation
/// (`ActivityState::Unsupported`). This is the backstop for a caller that didn't.
const NO_SESSIONS_MSG: &str = "this connection's engine has no server sessions";

/// One introspected column, already turned into the model. A struct rather than
/// a widening tuple because a column now carries nine fields, and
/// `(String, String, String, String, String, Option<String>, bool, …)` at the
/// call site is unreadable and trivially mis-ordered.
///
/// Each engine's fetch does its own normalization (see
/// [`ColumnInfo::default`](schemaic_core::schema::ColumnInfo)) and hands the
/// finished column here, so [`assemble_schema`] stays pure grouping.
#[derive(Clone)]
pub(crate) struct ColRow {
    pub table: String,
    pub column: ColumnInfo,
}

/// One column of one index — a key column, or an included one
/// ([`IdxRow::included`]) — plus the index-level attributes carried on every
/// row of it (they repeat per column; the first row wins).
#[derive(Clone)]
pub(crate) struct IdxRow {
    pub table: String,
    pub index: String,
    pub unique: bool,
    pub column: schemaic_core::schema::IndexColumn,
    /// Access method, when the engine names one worth emitting.
    pub method: Option<String>,
    /// Partial-index predicate (PostgreSQL).
    pub predicate: Option<String>,
    /// This index holds something the model can't represent — see
    /// [`schemaic_core::schema::IndexInfo::lossy`]. On MySQL that is a
    /// **functional** key part or an index the DBA has **switched off**
    /// (`INVISIBLE` on MySQL 8, `IGNORED` on MariaDB 10.6+ — see
    /// [`schemaic_core::schema::index_disabled_sql`]): the index type is read
    /// and can be re-emitted, and a prefix and a direction always could be, but
    /// no emitter here can spell either of those two.
    pub lossy: bool,
    /// The server's own whole `CREATE INDEX`, where the engine publishes one —
    /// `pg_get_indexdef` on PostgreSQL, and `None` on MySQL, which has no such
    /// accessor. See [`schemaic_core::schema::IndexInfo::create_sql`] for the
    /// one job it does.
    pub create_sql: Option<String>,
    /// SQL Server's `CLUSTERED` — see
    /// [`schemaic_core::schema::IndexInfo::clustered`]. `None` elsewhere.
    pub clustered: Option<bool>,
    /// This row's column is **included** rather than keyed — it goes to
    /// [`schemaic_core::schema::IndexInfo::include`] by name. SQL Server and
    /// PostgreSQL only; always `false` on MySQL and SQLite.
    pub included: bool,
}

/// One `KEY_COLUMN_USAGE` row for a foreign key: `(table, constraint, column,
/// ref_schema, ref_table, ref_column)`. The referenced fields are `Option` since
/// the column is nullable in the catalogue (though non-null for the FK rows we
/// select). Aliased to keep [`assemble_schema`]'s signature readable.
pub(crate) type FkColRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// Bucket `(key, row)` pairs by key, keeping arrival order within each bucket.
///
/// **This is what keeps a schema fold linear.** The per-table folds after
/// [`assemble_schema`] — checks, triggers, FK rules, a PostgreSQL type's labels
/// — used to filter the whole row set once per table, which is O(tables ×
/// rows): 2400 PostgreSQL tables, each with one check, trigger and foreign key,
/// took 1.25 s, nearly all of it rescanning rows that belonged to other tables.
/// Grouping once and looking each table up is one pass, and the same database
/// loads in 0.24 s. Order within a bucket is **arrival order**: whatever ordered
/// the input orders the bucket — PostgreSQL's catalogue `ORDER BY`, the sort in
/// `mysql::mysql_triggers` for MySQL's triggers — and MySQL's check constraints
/// arrive in whatever order the server's `information_schema` scan yields, since
/// that query has no `ORDER BY`.
pub(crate) fn group_by<K: Eq + std::hash::Hash, T>(
    rows: impl IntoIterator<Item = (K, T)>,
) -> HashMap<K, Vec<T>> {
    let mut groups: HashMap<K, Vec<T>> = HashMap::new();
    for (k, row) in rows {
        groups.entry(k).or_default().push(row);
    }
    groups
}

/// Assemble the fetched `information_schema` rows into a [`DbSchema`]: group
/// columns onto their tables, fold each index's key columns (in `SEQ_IN_INDEX`
/// order) into one [`IndexInfo`], flag an index FOREIGN when its name matches a
/// FK constraint, mark views, and attach view definitions. Pure — the async
/// `collect_schema` just runs the queries and hands the rows here — so the
/// key/uniqueness/foreign detection that drives editing + DDL is unit-tested.
///
/// Rows referencing a table not in `table_rows` are dropped. `idx_rows` and
/// `col_rows` are consumed in order, so callers must sort by
/// `TABLE_NAME, SEQ_IN_INDEX` / `ORDINAL_POSITION` as the queries do.
///
/// All rows must belong to **one** namespace, which is stamped onto every
/// produced table as [`TableInfo::schema`]: MySQL passes `None` (a database *is*
/// its namespace), and PostgreSQL calls this once per schema and concatenates,
/// since every row here is keyed by table name alone and two schemas may hold
/// same-named tables.
pub(crate) fn assemble_schema(
    schema: Option<&str>,
    table_rows: &[(String, String)],
    col_rows: &[ColRow],
    fk_col_rows: &[FkColRow],
    idx_rows: &[IdxRow],
    view_rows: &[(String, String)],
) -> DbSchema {
    let mut tables: Vec<TableInfo> = Vec::with_capacity(table_rows.len());
    let mut index: HashMap<String, usize> = HashMap::with_capacity(table_rows.len());
    for (name, ty) in table_rows {
        index.insert(name.clone(), tables.len());
        tables.push(TableInfo {
            schema: schema.map(str::to_string),
            name: name.clone(),
            is_view: ty.eq_ignore_ascii_case("VIEW"),
            // **`TABLE_TYPE` has a third answer on MariaDB.** Only `VIEW` was
            // read, so a sequence — stored as a one-row table of internal
            // counters — arrived as an editable base table. See
            // `TableInfo::is_sequence` for what that cost.
            is_sequence: ty.eq_ignore_ascii_case("SEQUENCE"),
            // PostgreSQL's table list types `relkind = 'f'` so (`pg`'s
            // `table_list_sql`); no MySQL `TABLE_TYPE` is spelled this way.
            is_foreign: ty.eq_ignore_ascii_case("FOREIGN TABLE"),
            ..Default::default()
        });
    }

    for c in col_rows {
        let Some(&ti) = index.get(&c.table) else {
            continue;
        };
        tables[ti].columns.push(c.column.clone());
    }

    // Fold the FK key-column rows into one `ForeignKeyInfo` per (table,
    // constraint), preserving column order. Rows missing a referenced table/
    // column are skipped (can't form a usable target).
    let mut fk_slot: HashMap<(usize, String), usize> = HashMap::new();
    for (t, cn, col, rs, rt, rc) in fk_col_rows {
        let Some(&ti) = index.get(t) else { continue };
        let (Some(rt), Some(rc)) = (rt.as_ref(), rc.as_ref()) else {
            continue;
        };
        match fk_slot.get(&(ti, cn.clone())) {
            Some(&fi) => {
                let fk = &mut tables[ti].foreign_keys[fi];
                fk.columns.push(col.clone());
                fk.ref_columns.push(rc.clone());
            }
            None => {
                let fi = tables[ti].foreign_keys.len();
                tables[ti].foreign_keys.push(ForeignKeyInfo {
                    name: cn.clone(),
                    columns: vec![col.clone()],
                    ref_schema: rs.clone(),
                    ref_table: rt.clone(),
                    ref_columns: vec![rc.clone()],
                    ..Default::default()
                });
                fk_slot.insert((ti, cn.clone()), fi);
            }
        }
    }

    for r in idx_rows {
        let Some(&ti) = index.get(&r.table) else {
            continue;
        };
        let table = &mut tables[ti];
        let at = match table.indexes.iter().position(|x| x.name == r.index) {
            Some(at) => at,
            None => {
                table.indexes.push(IndexInfo {
                    name: r.index.clone(),
                    unique: r.unique,
                    foreign: false, // set by the column-match pass below
                    method: r.method.clone(),
                    predicate: r.predicate.clone(),
                    lossy: r.lossy,
                    // Constraint-backed indexes are tagged by the engine's own
                    // fetch afterwards (PostgreSQL only); the catalogue rows
                    // folded here don't carry it.
                    constraint: None,
                    // MySQL keeps no statement per index and leaves this
                    // `None`; PostgreSQL's `pg_get_indexdef` is a real one, and
                    // is what lets an index the model only partly read be
                    // emitted whole.
                    create_sql: r.create_sql.clone(),
                    clustered: r.clustered,
                    ..Default::default()
                });
                table.indexes.len() - 1
            }
        };
        let ix = &mut table.indexes[at];
        if r.included {
            ix.include.push(r.column.name.clone());
        } else {
            ix.columns.push(r.column.clone());
        }
    }

    // Tag each index FOREIGN when its columns are exactly a FK's referencing
    // columns — matched by *columns*, not name. A FK's backing index is often
    // named after the column (e.g. classicmodels `customerNumber`), not the
    // constraint (`orders_ibfk_1`), so a name match misses it. Done after folding
    // so an index's full column list is known.
    for table in tables.iter_mut() {
        let fk_cols: Vec<&[String]> = table
            .foreign_keys
            .iter()
            .map(|fk| fk.columns.as_slice())
            .filter(|cols| !cols.is_empty())
            .collect();
        for ix in table.indexes.iter_mut() {
            let names: Vec<&str> = ix.column_names().collect();
            ix.foreign = fk_cols
                .iter()
                .any(|&cols| cols.len() == names.len() && cols.iter().eq(names.iter()));
        }
    }

    for (t, def) in view_rows {
        let Some(&ti) = index.get(t) else { continue };
        if !def.is_empty() {
            tables[ti].view_definition = Some(def.clone());
        }
    }

    DbSchema {
        tables,
        ..Default::default()
    }
}

/// Why a DDL run stopped, and — the part that matters — **how much of it
/// already happened**.
///
/// The two engines differ in a way no amount of wrapping can hide. PostgreSQL
/// has transactional DDL, so a failure rolls the whole plan back and `applied`
/// is 0. MySQL commits implicitly around every DDL statement, so a plan that
/// fails halfway has genuinely half-applied — and the honest thing is to say
/// which statement failed and how many are already in effect, not to pretend the
/// table is untouched.
#[derive(Debug, Clone)]
pub struct DdlError {
    /// Why the statement at `at` failed, as a value the interface can say in
    /// its own language; [`DdlCause::message`] is the English.
    pub cause: DdlCause,
    /// 0-based index of the statement that failed, **counted over the whole
    /// emitted plan** — including its session scaffolding, because the script the
    /// user is reading in the preview panel includes it too, and an ordinal that
    /// disagreed with what is on screen would be a second wrong number rather
    /// than a fix for the first.
    pub at: usize,
    /// Statements that are in effect on the server despite the failure — the ones
    /// that changed something outliving the connection, which is not the same as
    /// the ones that succeeded (`ddl::alters_the_database`). Always 0 on
    /// PostgreSQL.
    pub applied: usize,
}

impl DdlError {
    /// Why it failed, in English — the server's words with whatever this
    /// crate said around them.
    pub fn message(&self) -> String {
        self.cause.message()
    }
}

/// Why a DDL statement failed — [`DdlError::cause`].
///
/// A value rather than the sentence because the DDL modal says it in the
/// interface's language while the write log, the CLI and the tests keep
/// [`DdlCause::message`]'s English: a `DbError` flattened to text in this
/// crate could only ever say *query failed:* in English.
#[derive(Debug, Clone)]
pub enum DdlCause {
    /// The server's or the driver's own words, as they came (on SQLite with
    /// the rebuild's shadow table named back, `ddl::unshadow`).
    Server(String),
    /// A [`DbError`], its own prefix and all — MySQL's every failure, and
    /// PostgreSQL's connect.
    Db(DbError),
    /// The user's Stop, on an engine whose runner says so itself.
    Cancelled,
    /// SQLite's foreign-key check after the plan found a row the plan left
    /// pointing at nothing; `row` is the check's own description of it.
    DanglingForeignKey { row: String },
    /// SQLite's check after the plan found `view` no longer reads, `why`
    /// being the engine's words.
    BreaksView { view: String, why: String },
    /// A server-level plan on SQLite, where a database is a file.
    NoDatabases,
    /// The plan failed with `cause`, and the rollback then failed with the
    /// engine's words `rollback`.
    RollbackFailed {
        cause: Box<DdlCause>,
        rollback: String,
    },
}

impl DdlCause {
    /// The English.
    pub fn message(&self) -> String {
        match self {
            DdlCause::Server(m) => m.clone(),
            DdlCause::Db(e) => e.to_string(),
            DdlCause::Cancelled => "the plan was cancelled".to_string(),
            DdlCause::DanglingForeignKey { row } => {
                format!("the plan leaves a foreign key pointing at nothing: {row}")
            }
            DdlCause::BreaksView { view, why } => format!(
                "the plan would break the view {view}, which reads a column it \
                 renames or drops ({why}). Nothing was changed. Edit or drop the \
                 view first."
            ),
            DdlCause::NoDatabases => "SQLite has no databases to create or drop — a database \
                                      there is a file, which Schemaic does not create or \
                                      delete for you."
                .to_string(),
            DdlCause::RollbackFailed { cause, rollback } => {
                format!(
                    "{} — and the rollback failed too: {rollback}",
                    cause.message()
                )
            }
        }
    }
}

impl std::fmt::Display for DdlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "statement {} failed: {}", self.at + 1, self.message())?;
        if self.applied > 0 {
            write!(
                f,
                " — {} earlier statement{} already applied and cannot be rolled back",
                self.applied,
                if self.applied == 1 { "" } else { "s" }
            )?;
        }
        Ok(())
    }
}

/// How long a DDL statement may wait for a lock before giving up.
///
/// Short on purpose: this bounds *acquiring* the lock, not holding it, so a
/// legitimately long `ALTER` on a large table is unaffected — only one that never
/// starts because something else holds the table. Ten seconds is the point past
/// which a modal that refuses every exit while it works has stopped being a
/// progress indicator.
const DDL_LOCK_WAIT_SECS: u32 = 10;

// Zero doesn't mean "fail immediately" on either engine: PostgreSQL reads
// `lock_timeout = 0` as *disabled*, which would silently restore the unbounded
// wait this exists to prevent, and MySQL rejects it outright. Retuning the
// constant to 0 is a compile error rather than a quiet regression.
const _: () = assert!(DDL_LOCK_WAIT_SECS >= 1);

/// The statement that applies [`DDL_LOCK_WAIT_SECS`] to a DDL connection.
///
/// Without it, Apply can hang forever with no diagnosis and no way out: MySQL's
/// `lock_wait_timeout` defaults to a year (a day on MariaDB) and PostgreSQL's
/// `lock_timeout` defaults to *disabled*, so a plan queued behind a lock — the
/// user's own uncommitted transaction, another session's long read — simply never
/// returns. Bounded, it comes back as a server error the preview can show.
///
/// MySQL's variable is `lock_wait_timeout`, not `innodb_lock_wait_timeout`: what
/// an `ALTER TABLE` waits on is the **metadata** lock, and the InnoDB one covers
/// row locks (and is already bounded at 50s by default).
/// SQLite's answer is the empty string, and the caller skips an empty statement.
/// It has no lock-timeout *setting* — waiting is configured per connection as a
/// busy timeout, which `sqlite::open` sets — and it takes a single write lock over
/// the whole file, so the failure mode this bounds (a plan queued behind someone
/// else's metadata lock) has no analogue: the write either starts, or waits out
/// that busy timeout and returns `SQLITE_BUSY`.
fn lock_wait_sql(engine: Engine) -> String {
    match engine {
        Engine::MySql => format!("SET SESSION lock_wait_timeout = {DDL_LOCK_WAIT_SECS}"),
        Engine::Postgres => format!("SET lock_timeout = '{DDL_LOCK_WAIT_SECS}s'"),
        Engine::Sqlite => String::new(),
        // DuckDB waits on no lock: a conflicting write fails at once.
        Engine::DuckDb => String::new(),
        // In milliseconds, and `-1` (the default) waits forever.
        Engine::MsSql => format!("SET LOCK_TIMEOUT {}", DDL_LOCK_WAIT_SECS * 1000),
    }
}

/// Did this DDL run leave the database different from how the caller last read
/// it — and so must the schema be re-introspected?
///
/// The only outcome that changed nothing is a plan that stopped before its first
/// statement took effect. Every other outcome did: a success obviously, and a
/// half-applied MySQL plan because [`DdlError::applied`] statements are in force
/// on the server and cannot be rolled back.
///
/// This exists as a function rather than an `is_ok()` at the call site because
/// the caller sees the error as a display string by then, where "nothing was
/// applied" and "half the plan was applied" look identical — and `db_nodes` is
/// what the schema tree, the grid's key icons, the completion index and
/// `intel`'s catalog all read.
pub fn ddl_changed_schema(res: &Result<(), DdlError>) -> bool {
    match res {
        Ok(()) => true,
        Err(e) => e.applied > 0,
    }
}

impl Db {
    /// Run a generated DDL plan against `database`.
    ///
    /// The statements come from [`ChangeSet::emit`](schemaic_core::ddl::ChangeSet::emit),
    /// which has already put them in an order that works; this only decides how
    /// much atomicity the engine can actually give:
    ///
    /// * **PostgreSQL** — one transaction. `ALTER TABLE`/`CREATE INDEX` are
    ///   transactional there, so a failure anywhere leaves nothing behind.
    /// * **MySQL** — sequential, stopping at the first failure. Every DDL
    ///   statement commits implicitly, so a transaction here would be theatre
    ///   (`tx::implicit_commit` models the same truth for the manual-transaction
    ///   path). The caller is told which statement failed and how many stuck.
    /// * **SQL Server** and **SQLite** — one transaction, as PostgreSQL. A plan
    ///   SQL Server refuses inside one (a natively compiled module) takes
    ///   [`Db::run_ddl_piecewise`] instead.
    ///
    /// Runs on a fresh connection, like every other operation — a designer's
    /// Apply must not ride inside a tab's transaction. It can still *queue*
    /// behind one, which is what [`lock_wait_sql`] bounds: the app asks about
    /// open transactions before applying, but nothing can ask about the locks
    /// another client holds.
    pub async fn run_ddl(
        &self,
        database: &str,
        stmts: &[String],
        cancel: CancellationToken,
    ) -> Result<(), DdlError> {
        let fail = |at: usize, applied: usize, e: DbError| DdlError {
            cause: DdlCause::Db(e),
            at,
            applied,
        };
        if stmts.is_empty() {
            return Ok(());
        }
        match self.engine {
            Engine::Postgres => pg::run_ddl(self, database, stmts, cancel).await,
            // **SQLite runs the plan**, whether that plan is a drop it performs
            // directly or the twelve-step rebuild a designer edit compiles to
            // (`ddl::sqlite_rebuild_sql`). What may reach here is decided
            // upstream, by `ddl::supports_change` and by `diff` — both can see
            // the `Change`, where this function has only strings.
            //
            // Unlike the MySQL path below, that arm also suspends foreign-key
            // enforcement for the transaction and checks it before committing;
            // the reason is in `sqlite::run_ddl`, and it is not an optimisation.
            Engine::Sqlite => sqlite::run_ddl(self, stmts, cancel).await,
            Engine::DuckDb => duckdb::run_ddl(self, stmts, cancel).await,
            Engine::MySql => mysql::run_ddl(self, database, stmts, cancel, fail).await,
            // One transaction around the plan, as on PostgreSQL.
            Engine::MsSql => mssql::run_ddl(self, database, stmts, true, cancel).await,
        }
    }

    /// Run a generated DDL plan against `database` **a statement at a time,
    /// with no transaction around it** — for the plan that cannot run inside
    /// one, which `ddl::ChangeSet::runs_whole` answers off the changes.
    ///
    /// SQL Server refuses every `CREATE`, `ALTER` and `DROP` of a natively
    /// compiled module inside a user transaction (Msg 12331), so a plan
    /// touching one, wrapped as [`Db::run_ddl`] wraps every plan, could never
    /// be applied. Here each statement commits as it runs and a failure reports
    /// how many are already in effect ([`DdlError::applied`]), as MySQL's
    /// plans always do — which is what the preview says before Apply.
    ///
    /// Only SQL Server has such a plan. MySQL's runner is already this one;
    /// PostgreSQL's and SQLite's keep their transaction, which is strictly
    /// more than a caller asking for this is owed.
    pub async fn run_ddl_piecewise(
        &self,
        database: &str,
        stmts: &[String],
        cancel: CancellationToken,
    ) -> Result<(), DdlError> {
        if stmts.is_empty() {
            return Ok(());
        }
        match self.engine {
            Engine::MsSql => mssql::run_ddl(self, database, stmts, false, cancel).await,
            Engine::Postgres | Engine::Sqlite | Engine::MySql | Engine::DuckDb => {
                self.run_ddl(database, stmts, cancel).await
            }
        }
    }

    /// Run a plan's **after-commit batch** —
    /// [`ChangeSet::refresh_elsewhere`](schemaic_core::ddl::ChangeSet::refresh_elsewhere),
    /// the refresh of other databases' `SELECT *` views — on a connection of
    /// its own to `database`, once the plan itself is in, and read back what it
    /// refreshed and what it could not. [`schemaic_core::ddl::elsewhere_report`]
    /// turns that into the sentence the applied plan shows.
    ///
    /// No transaction and no cancel: the plan is already committed, and the
    /// batch's own `TRY`s keep one failure from stopping the rest. Only SQL
    /// Server has such a batch; on the other engines there is nothing to run.
    pub async fn refresh_elsewhere(
        &self,
        database: &str,
        sql: &str,
    ) -> Result<Vec<schemaic_core::ddl::ElsewhereRefresh>, DbError> {
        match self.engine {
            Engine::MsSql => mssql::refresh_elsewhere(self, database, sql).await,
            Engine::Postgres | Engine::Sqlite | Engine::MySql | Engine::DuckDb => Ok(Vec::new()),
        }
    }

    /// Run a **server-level** DDL plan — `CREATE DATABASE` / `DROP DATABASE`,
    /// the two changes `ddl::is_server_level` marks.
    ///
    /// Separate from [`Db::run_ddl`] because neither statement can take that
    /// function's two commitments:
    ///
    /// - It connects **without** naming the target. A database being created
    ///   cannot be connected to, and one being dropped must not be — PostgreSQL
    ///   refuses outright, and MySQL leaves the session pointed at a database
    ///   that no longer exists. `avoid` is the target, so the PostgreSQL arm can
    ///   keep it out of the maintenance candidates; SQL Server's attaches to
    ///   `master`, which is never one.
    /// - There is **no transaction**. PostgreSQL and SQL Server refuse
    ///   `CREATE DATABASE` inside one, which is precisely what `run_ddl` wraps
    ///   every plan in. Nothing is
    ///   lost: a server-level plan is one statement, so there is no second one
    ///   for a rollback to protect.
    ///
    /// SQLite has no such statement at all — a database there is a file — and
    /// `ddl::supports_database_editing` refuses the change long before this, so
    /// its arm reports that rather than inventing a filesystem action.
    pub async fn run_server_ddl(
        &self,
        avoid: Option<&str>,
        stmts: &[String],
        cancel: CancellationToken,
    ) -> Result<(), DdlError> {
        let fail = |at: usize, applied: usize, e: DbError| DdlError {
            cause: DdlCause::Db(e),
            at,
            applied,
        };
        if stmts.is_empty() {
            return Ok(());
        }
        match self.engine {
            Engine::Postgres => pg::run_server_ddl(self, avoid, stmts, cancel).await,
            Engine::Sqlite => Err(DdlError {
                cause: DdlCause::NoDatabases,
                at: 0,
                applied: 0,
            }),
            Engine::MySql => mysql::run_server_ddl(self, stmts, cancel, fail).await,
            // One file, one catalog: there is no database to create or drop.
            Engine::DuckDb => Err(DdlError {
                cause: DdlCause::NoDatabases,
                at: 0,
                applied: 0,
            }),
            Engine::MsSql => mssql::run_server_ddl(self, avoid, stmts, cancel).await,
        }
    }

    /// Run a generated DDL plan on the runner **the plan chose** —
    /// [`ChangeSet::runner`](schemaic_core::ddl::ChangeSet::runner) or
    /// `SchemaPlan::runner`. The one dispatch every front end goes through, so
    /// the GUI's Apply and the headless `apply` cannot pick differently.
    ///
    /// `database` is what the plan is about. Under
    /// [`DdlRunner::Server`](schemaic_core::ddl::DdlRunner::Server) that is
    /// the database the run must **avoid** connecting to (the one a drop
    /// removes), and empty for a create, which has nothing to avoid yet.
    pub async fn run_planned(
        &self,
        runner: schemaic_core::ddl::DdlRunner,
        database: &str,
        stmts: &[String],
        cancel: CancellationToken,
    ) -> Result<(), DdlError> {
        use schemaic_core::ddl::DdlRunner;
        match runner {
            DdlRunner::Server => {
                let avoid = Some(database).filter(|d| !d.is_empty());
                self.run_server_ddl(avoid, stmts, cancel).await
            }
            DdlRunner::Whole => self.run_ddl(database, stmts, cancel).await,
            DdlRunner::Piecewise => self.run_ddl_piecewise(database, stmts, cancel).await,
        }
    }
}

/// How many statements the driver may run ahead of the server.
///
/// The bound is the whole progress design: with the reader unable to get more
/// than this far in front, `script::Splitter::consumed` is within a few
/// statements of what the server has actually applied, so the driver can report
/// progress from the file position alone and no second channel is needed. It is
/// also the backpressure — reading a 2 GB file as fast as the disk allows, into
/// a queue the server drains one statement at a time, is how a load comes to
/// hold the whole file in memory after all.
///
/// **It bounds statements, not bytes, and the real ceiling is the product.**
/// Sixty-four `mysqldump` extended `INSERT`s is a few tens of megabytes, which
/// is the case this was sized for; sixty-four statements from a dump written at
/// a 16 MB `max_allowed_packet` is a gigabyte, and the reader's own
/// `MAX_PENDING_BYTES` (256 MB) bounds one *unfinished* statement rather than
/// the queue behind it. So "cannot pile up in memory" is true of the files this
/// meets and not a guarantee. Bounding the queue in bytes instead is the honest
/// fix and needs a real large-packet dump to size; until then this says what it
/// actually promises.
pub const SCRIPT_QUEUE: usize = 64;

impl Db {
    /// Run a `.sql` script: execute every statement the reader hands over, in
    /// order, on **one connection**, stopping at the first the server refuses.
    ///
    /// Returns how the executing half ended and how many statements ran; the
    /// driver folds that together with how the *reading* half ended through
    /// [`schemaic_core::script::run_outcome`], which is where the precedence
    /// between the two lives.
    ///
    /// **One pinned connection, and this is the second exception to
    /// one-connection-per-operation** (the first being a Manual-mode tab's
    /// `Session`). A script's statements are not independent: a dump opens with
    /// `SET FOREIGN_KEY_CHECKS = 0`, may carry its own `BEGIN` … `COMMIT`, and
    /// on MySQL switches the terminator around a routine — every one of those is
    /// *session* state, so a fresh connection per statement would apply the
    /// guard to a connection that is already gone and then fail the load on the
    /// first child row.
    ///
    /// **Nothing is wrapped in a transaction here, deliberately.** `run_ddl`
    /// wraps on all three engines, which is why it cannot be reused: the file
    /// decides. `dump.rs`'s *Replaying → One transaction* already writes
    /// `BEGIN`/`COMMIT` into the file when the user asked for it, and a second
    /// `BEGIN` around that is not what any of the three engines does with a
    /// nested one. `script::Probe::own_transaction` is what lets the UI say
    /// which kind of file this is before the run starts.
    pub async fn run_script(
        &self,
        database: &str,
        rx: tokio::sync::mpsc::Receiver<schemaic_core::script::Statement>,
        cancel: CancellationToken,
    ) -> (schemaic_core::script::ExecEnd, usize) {
        match self.engine {
            Engine::Postgres => pg::run_script(self, database, rx, cancel).await,
            Engine::Sqlite => sqlite::run_script(self, rx, cancel).await,
            Engine::MySql => mysql::run_script(self, database, rx, cancel).await,
            Engine::MsSql => mssql::run_script(self, database, rx, cancel).await,
            Engine::DuckDb => duckdb::run_script(self, rx, cancel).await,
        }
    }
}

/// The reading half of a script run: `r` → statements → `tx`, on a blocking
/// thread, with `progress` told how many bytes the splitter has consumed after
/// each block. [`Db::run_script`] is the other half, and the two front ends —
/// the app's script modal and `schemaic exec --script` — both drive this one.
///
/// `tx` is moved in and dropped when this returns, which is how the executor
/// learns the input is finished — so every exit from this function, including
/// the failures, closes the channel.
///
/// **The read grows with what is still unfinished** ([`schemaic_core::script::next_read`]),
/// and that is what keeps the splitter's cost linear. `Splitter::split` re-scans
/// its buffer from the start on every block, so a statement spanning *m* blocks
/// costs O(m²·block) — nothing for a dump, whose statements are far smaller than
/// one block, but a file with *no* terminator in it (a CSV renamed `.sql`, a dump
/// truncated inside a string) grows the buffer to `MAX_PENDING_BYTES` and would
/// re-scan a quarter of a gigabyte a thousand times before being refused.
/// Doubling the read makes the number of re-scans logarithmic instead.
pub fn feed_script<R: std::io::Read>(
    mut r: R,
    dialect: schemaic_core::intel::SqlDialect,
    tx: tokio::sync::mpsc::Sender<schemaic_core::script::Statement>,
    token: CancellationToken,
    mut progress: impl FnMut(u64),
) -> schemaic_core::script::ReadEnd {
    use schemaic_core::script::{MAX_PENDING_BYTES, READ_BLOCK, ReadEnd, Splitter, next_read};
    let mut splitter = Splitter::new(dialect);
    let mut block = vec![0u8; READ_BLOCK];
    loop {
        if token.is_cancelled() {
            return ReadEnd::Cancelled;
        }
        let want = next_read(splitter.pending());
        if block.len() < want {
            block.resize(want, 0);
        }
        let n = match r.read(&mut block[..want]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return ReadEnd::Failed(e.to_string()),
        };
        for stmt in splitter.push(&block[..n]) {
            // The executor has gone. It holds the reason; this half must not
            // invent one (`ReadEnd::Stopped` carries no message on purpose).
            if tx.blocking_send(stmt).is_err() {
                return ReadEnd::Stopped;
            }
        }
        // Checked after the push, so a statement that merely *reaches* the
        // ceiling and then ends is not refused for it.
        if splitter.pending() > MAX_PENDING_BYTES {
            return ReadEnd::NoTerminator;
        }
        progress(splitter.consumed());
    }
    // The last statement need not carry a terminator.
    for stmt in splitter.finish() {
        if tx.blocking_send(stmt).is_err() {
            return ReadEnd::Stopped;
        }
    }
    progress(splitter.consumed());
    ReadEnd::Eof
}

/// Apply a batch of staged grid mutations — `UPDATE`s then `INSERT`s — in a
/// single transaction. Every statement must affect **exactly one row**; if any
/// affects zero or more than one (a stale/ambiguous UPDATE identity, or an
/// INSERT that didn't add exactly one row), the whole transaction is rolled back
/// and an error returned, so nothing is half-applied. On success the transaction
/// commits and the total number of affected rows is returned.
///
/// UPDATE identity comes from each edit's `key` (typically the primary key);
/// INSERT columns not listed take their server default (auto-increment /
/// `DEFAULT` / `NULL`). All values are bound parameters, coerced by the server to
/// the column type.
///
/// **A cancel is an exit like any other, and leaves through an explicit
/// `ROLLBACK`.** The MySQL arm used to `kill_query`, disconnect, and return
/// `DbError::Cancelled` — relying on the drop to undo the transaction, and
/// reporting the one verdict the modal renders as "nothing was written" without
/// ever asking whether that was true. On a `MyISAM`/`MEMORY`/`ARCHIVE`/`CSV`
/// table every statement already executed is durable, so a cancelled commit of
/// three staged `INSERT`s that got two in reported "nothing was written", left
/// all three staged, and a second Commit landed the two again. That is
/// `mysql::cancelled_import`'s documented contract read backwards, and
/// `mysql::import_on` and `pg::commit_writes` both already did it the other way.
impl Db {
    pub async fn commit_writes(
        &self,
        write: &GridWrite,
        cancel: CancellationToken,
    ) -> Result<u64, DbError> {
        if write.is_empty() {
            return Ok(0);
        }
        match self.engine {
            Engine::Postgres => pg::commit_writes(self, write, cancel).await,
            Engine::Sqlite => sqlite::commit_writes(self, write, cancel).await,
            Engine::MySql => mysql::commit_writes(self, write, cancel).await,
            Engine::MsSql => mssql::commit_writes(self, write, cancel).await,
            Engine::DuckDb => duckdb::commit_writes(self, write, cancel).await,
        }
    }
}

impl Db {
    /// Re-`SELECT` the given just-edited rows by their (post-edit) key, so the
    /// grid can splice DB truth back in without re-running the whole query. Runs
    /// one `SELECT … LIMIT 1` per row on a fresh connection — the commit already
    /// committed, so a new connection sees the new data. Rows that no longer match
    /// (e.g. concurrently deleted) are silently skipped. Returns `(data_row,
    /// cells)` pairs, the cells aligned to `template.columns` (i.e. the result
    /// columns). Never mutates data — read-only, so it's safe outside the
    /// transactional write path.
    pub async fn refetch_rows(
        &self,
        template: &RefetchTemplate,
        rows: &[RefetchRow],
        cancel: CancellationToken,
    ) -> Result<Vec<(usize, Vec<Value>)>, DbError> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        match self.engine {
            Engine::Postgres => pg::refetch_rows(self, template, rows, cancel).await,
            Engine::Sqlite => sqlite::refetch_rows(self, template, rows, cancel).await,
            Engine::MySql => mysql::refetch_rows(self, template, rows, cancel).await,
            Engine::MsSql => mssql::refetch_rows(self, template, rows, cancel).await,
            Engine::DuckDb => duckdb::refetch_rows(self, template, rows, cancel).await,
        }
    }
}

impl Db {
    /// Read one binary cell's bytes — the query behind the grid's binary-cell
    /// panel.
    ///
    /// The bytes of a `BLOB` never reach a `ResultSet` on any engine (see
    /// [`schemaic_core::blob`]), so looking at one is a second, *targeted* query
    /// rather than a lookup in the loaded result. It is aimed by the same row
    /// identity a write of that row would carry, which is why a result whose
    /// binary column has no keyed base table never gets here at all —
    /// `blob_source` answers `None` and the panel is not offered.
    ///
    /// **"Never reach a `ResultSet`" is not "dropped at the wire", and the
    /// difference is a MySQL limit worth knowing.** PostgreSQL and SQLite really
    /// do leave the bytes on the server — the `SELECT` behind a grid asks for a
    /// placeholder. MySQL's does not: `convert_row` receives the whole value and
    /// *then* substitutes [`binary_display`](schemaic_core::model::binary_display), so the row still has to cross the
    /// wire whole. A row whose blob exceeds the server's `max_allowed_packet`
    /// (16 MiB by default on MariaDB — a **quarter** of
    /// [`schemaic_core::blob::FETCH_CAP`]) therefore fails the ordinary grid
    /// read, and this panel's 64 MiB promise is still unreachable on that engine
    /// however large the cap here is: the bound is the server's setting, not
    /// ours, and nothing here can raise it. What it is no longer is a *failure*.
    /// `PACKET_ROOM` caps this panel's own `SUBSTRING` at what one packet
    /// holds, so a value over that arrives truncated beside its true
    /// `OCTET_LENGTH` — which [`BlobValue::truncated`] already knows how to
    /// describe — rather than dropping the connection mid-row.
    ///
    /// `Ok(None)` means the cell is SQL `NULL` **or** the row is gone (someone
    /// else deleted it since the result loaded); both are "there are no bytes to
    /// show", and the caller says so rather than inventing an error.
    pub async fn fetch_blob(
        &self,
        r: &BlobRef,
        cancel: CancellationToken,
    ) -> Result<Option<BlobValue>, DbError> {
        match self.engine {
            Engine::Postgres => pg::fetch_blob(self, r, cancel).await,
            Engine::Sqlite => sqlite::fetch_blob(self, r, cancel).await,
            Engine::MySql => mysql::fetch_blob(self, r, cancel).await,
            Engine::MsSql => mssql::fetch_blob(self, r, cancel).await,
            Engine::DuckDb => duckdb::fetch_blob(self, r, cancel).await,
        }
    }
}

/// Where an import is writing, and what its `INSERT`s name.
///
/// `columns` are bare names (unquoted); the quoting is the export path's, applied
/// when the statement is built, so it can't drift from the SQL export that reads
/// the same table back out.
#[derive(Default)]
pub struct ImportTarget<'a> {
    pub database: &'a str,
    /// The PostgreSQL namespace, when the table has one. On MySQL a database *is*
    /// the namespace, so this is `None`.
    pub schema: Option<&'a str>,
    pub table: &'a str,
    pub columns: &'a [String],
    /// How each column's cells arrive, in `columns`' order — empty for a
    /// file's rows, which are all values. A copy's read carries a blob as
    /// text (`core::copy_table::rows_read`), and this says which.
    pub forms: &'a [schemaic_core::import::CellForm],
    /// Write an identity the server numbers itself, through
    /// `import::overriding_clause` — a copy keeping a PostgreSQL
    /// `GENERATED ALWAYS` key.
    pub overriding: bool,
}

impl ImportTarget<'_> {
    /// One batch's `INSERT` into this target, in `dialect` —
    /// `import::build_insert_as` over the target's columns and forms, its
    /// refusal of a cell that is not its form's shape as a `DbError`.
    pub(crate) fn insert_sql(
        &self,
        rows: &[Vec<Value>],
        dialect: schemaic_core::intel::SqlDialect,
    ) -> Result<Option<String>, DbError> {
        let cols: Vec<&str> = self.columns.iter().map(String::as_str).collect();
        schemaic_core::import::build_insert_as(
            self.database,
            self.schema,
            self.table,
            &cols,
            rows,
            dialect,
            self.forms,
            self.overriding,
        )
        .map_err(|stop| row_failure(RowError::Copy(stop)))
    }
}

/// A source of rows to import. Errors are the reader's — a malformed record or a
/// value that wouldn't coerce — and abort the transaction.
///
/// `Send` because the import runs on the tokio runtime: the reader is pulled
/// between `await`s, so it crosses whatever thread the task resumes on.
pub type RowSource<'a> = &'a mut (dyn Iterator<Item = Result<Vec<Value>, RowError>> + Send);

/// A row source's error as the write path's failure — a statement's, so
/// "query failed:" as the `DbError::Query` it used to be — with no rollback
/// yet: the engine adds what its rollback achieved.
pub(crate) fn row_failure(e: RowError) -> DbError {
    DbError::write(schemaic_core::model::WriteCause::Row(e), None)
}

impl Db {
    /// Bulk-load rows into one table in a single transaction, as batched
    /// multi-row `INSERT`s.
    ///
    /// Deliberately **not** [`Db::commit_writes`], though it borrows its
    /// discipline. That path runs one statement per row with an exactly-one-row
    /// check, which is right for a handful of grid edits and ruinous for a file:
    /// 100k rows would be 100k round-trips inside one transaction. Here each
    /// statement carries up to `import::INSERT_BATCH_ROWS` rows and the check
    /// becomes "this batch affected exactly as many rows as it had" — same
    /// guarantee that nothing landed half-applied, at a thousandth of the
    /// round-trips.
    ///
    /// All-or-nothing: any reader error, any batch whose count doesn't match, or
    /// a cancellation rolls the whole thing back — **as far as the engine allows**.
    /// A MySQL table on `MyISAM`/`MEMORY`/`ARCHIVE`/`CSV` ignores `BEGIN` and
    /// `ROLLBACK`, so the batches already inserted stay; the error then says so
    /// (`rollback` reads the server's warning 1196) rather than reporting an undo
    /// that didn't happen, and
    /// the import modal warns before the load starts.
    ///
    /// Rows are pulled from `rows` in
    /// batches between statements, so the file is never held in memory — and
    /// since a reader that parses a batch does so between two awaits, the work it
    /// does there should stay small.
    pub async fn import_rows(
        &self,
        target: ImportTarget<'_>,
        rows: RowSource<'_>,
        cancel: CancellationToken,
    ) -> Result<u64, DbError> {
        if target.columns.is_empty() {
            return Err(DbError::QueryFailed(QueryFailure::NoImportColumns));
        }
        match self.engine {
            Engine::Postgres => pg::import_rows(self, target, rows, cancel).await,
            Engine::Sqlite => sqlite::import_rows(self, target, rows, cancel).await,
            Engine::MySql => mysql::import_rows(self, target, rows, cancel).await,
            Engine::MsSql => mssql::import_rows(self, target, rows, cancel).await,
            Engine::DuckDb => duckdb::import_rows(self, target, rows, cancel).await,
        }
    }

    /// **Copy the rows `select` reads here into `target` on `to`** — the data
    /// half of *Copy to* (`core::copy_table`), after the preview created the
    /// table. The read streams on a read-only session (`Enforce::Generated`:
    /// the `SELECT` is generated, but a copy writes nothing on its source by
    /// any route); the write is [`Db::import_rows`], one transaction with every
    /// batch's count checked, so a copy that stops part-way leaves the target
    /// table empty rather than holding the first rows as if they were all.
    ///
    /// **The read is a task of its own**, feeding a bounded channel the write
    /// pulls from under `block_in_place`. Joined on one task instead, the
    /// write's blocking pull would hold the very thread the read needs to make
    /// the next chunk. And **the read's failure arrives down the channel**,
    /// which [`Db::stream_query_enforced`] guarantees by sending it there as
    /// well as returning it: the write ends when the channel closes, so a read
    /// that stopped on an error and merely dropped its sender would have read
    /// as the end of the rows and committed what had arrived
    /// (`a_copy_whose_read_fails_writes_nothing`).
    ///
    /// `progress` is called with the rows handed to the writer so far, a chunk
    /// at a time. Needs the multi-threaded runtime the app runs; on another it
    /// refuses rather than block the only thread the read could run on.
    pub async fn copy_rows(
        &self,
        database: Option<&str>,
        select: &str,
        to: &Db,
        target: ImportTarget<'_>,
        cancel: CancellationToken,
        progress: &(dyn Fn(u64) + Send + Sync),
    ) -> Result<u64, DbError> {
        use tokio::runtime::{Handle, RuntimeFlavor};
        if !matches!(
            Handle::try_current().map(|h| h.runtime_flavor()),
            Ok(RuntimeFlavor::MultiThread)
        ) {
            return Err(DbError::Query(
                "A copy needs the multi-threaded runtime".to_string(),
            ));
        }
        let (tx, rx) = tokio::sync::mpsc::channel::<ExportChunk>(2);
        let read_cancel = cancel.child_token();
        // Both ends in one zone — see `for_rows`.
        let reader = {
            let db = self.for_rows();
            let database = database.map(str::to_string);
            let select = select.to_string();
            let read_cancel = read_cancel.clone();
            tokio::spawn(async move {
                db.stream_query_enforced(
                    database.as_deref(),
                    &select,
                    COPY_CHUNK_ROWS,
                    read_cancel,
                    tx,
                    Some(Enforce::Generated),
                )
                .await
            })
        };
        let mut rows = ChunkRows {
            rx,
            chunk: None,
            at: 0,
            handed: 0,
            progress,
        };
        let written = to.for_rows().import_rows(target, &mut rows, cancel).await;
        // Whatever the write did, the read has nothing left to feed: a write
        // that failed stops it, and one that finished found its end.
        read_cancel.cancel();
        drop(rows);
        let read = reader
            .await
            .map_err(|e| DbError::QueryFailed(QueryFailure::ReadStopped(e.to_string())))?;
        match (written, read) {
            (Ok(n), Ok(_)) => Ok(n),
            (Err(e), _) => Err(e),
            (Ok(_), Err(e)) => Err(e),
        }
    }
}

/// How many rows a copy's read hands over at a time — `Db::copy_rows`. The
/// import's writer batches them again, by rows and bytes, on its own terms.
pub const COPY_CHUNK_ROWS: usize = 2_000;

/// A copy's read, as the import's [`RowSource`]: the streamed chunks, a row at
/// a time, pulled with a blocking receive — which `next_batch_off_executor`
/// makes legal by pulling under `block_in_place`.
struct ChunkRows<'a> {
    rx: tokio::sync::mpsc::Receiver<ExportChunk>,
    chunk: Option<ResultSet>,
    at: usize,
    handed: u64,
    progress: &'a (dyn Fn(u64) + Send + Sync),
}

impl Iterator for ChunkRows<'_> {
    type Item = Result<Vec<Value>, RowError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(rs) = &self.chunk
                && self.at < rs.row_count()
            {
                let r = self.at;
                self.at += 1;
                self.handed += 1;
                // **A value the read does not have is never written**: a cell
                // still the `<n bytes>` placeholder, or blank past an arena's
                // cap. Asked once per chunk, at its first row.
                if r == 0
                    && let Some(why) = schemaic_core::copy_table::chunk_refusal(rs)
                {
                    return Some(Err(RowError::Copy(why)));
                }
                let row = (0..rs.columns.len())
                    .map(|c| rs.cell(r, c).map_or(Value::Null, |v| v.to_value()))
                    .collect();
                return Some(Ok(row));
            }
            (self.progress)(self.handed);
            match self.rx.blocking_recv()? {
                Ok(rs) => {
                    self.chunk = Some(rs);
                    self.at = 0;
                }
                Err(e) => return Some(Err(RowError::Read(e))),
            }
        }
    }
}

/// ` ORDER BY a, b` for the Live Monitor's window, or `""` when there is no key
/// to order by. `quote` is the engine's identifier quoter, so the two callers
/// can't drift on quoting.
pub(crate) fn order_by_clause(cols: Option<&[String]>, quote: fn(&str) -> String) -> String {
    match cols.filter(|c| !c.is_empty()) {
        Some(cols) => format!(
            " ORDER BY {}",
            cols.iter().map(|c| quote(c)).collect::<Vec<_>>().join(", ")
        ),
        None => String::new(),
    }
}

/// A DuckDB identifier, quoted — `export::ident_sql` as a `fn` pointer, for
/// [`order_by_clause`], and for `duckdb.rs`'s write paths.
pub(crate) fn ident_duckdb(name: &str) -> String {
    schemaic_core::export::ident_sql(name, schemaic_core::intel::SqlDialect::DuckDb)
}

/// Pull the next batch **off the executor**. `Ok(None)` at the end.
///
/// The source is a `std::io::BufReader` over the import file, so every pull is a
/// blocking `read` — and it happens between awaited DB round-trips, inside an
/// async task. Without this the read stalls a runtime worker for its duration,
/// and every unrelated task scheduled on that worker (the health ping, a schema
/// fetch, another tab's query) waits behind file IO on a slow disk or a network
/// share. That is exactly what `export_file` and `import_probe` use
/// `spawn_blocking` to avoid; this path is the one that reads the most and runs
/// the longest.
///
/// `block_in_place` rather than a reader thread feeding a channel: it is the
/// interleaved shape here (blocking pull, awaited write, repeat), and it doesn't
/// restructure the bulk-write loop. It **panics** on a current-thread runtime,
/// and the `--mcp-serve` mode builds one, so the flavour is checked rather than
/// assumed — the MCP server has no import path today, and this stays correct if
/// it ever gets one.
fn next_batch_off_executor(
    rows: RowSource<'_>,
    held: &mut Option<Vec<Value>>,
) -> Result<Option<Vec<Vec<Value>>>, DbError> {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current().map(|h| h.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(|| next_batch(rows, held)),
        _ => next_batch(rows, held),
    }
}

/// Pull the next batch of rows from the source. `Ok(None)` at the end.
///
/// **Bounded in bytes as well as rows** ([`schemaic_core::import::batch_is_full`]).
/// A row count alone let 500 rows of a 40 KiB text column build a 20 MB
/// statement, and MariaDB at its default `max_allowed_packet` answers that by
/// closing the connection — taking with it the `ROLLBACK` the caller's error arm
/// needs. The row that would cross the ceiling is **held back**, never split.
///
/// `held` is where it waits. The source is a bare `dyn Iterator`, so a row once
/// pulled cannot be put back on it; the caller owns the slot and passes it to
/// every call, which is also what makes a held row impossible to drop between
/// batches.
fn next_batch(
    rows: RowSource<'_>,
    held: &mut Option<Vec<Value>>,
) -> Result<Option<Vec<Vec<Value>>>, DbError> {
    let mut batch = Vec::with_capacity(schemaic_core::import::INSERT_BATCH_ROWS);
    let mut bytes = 0usize;
    // `next()` in a loop rather than `by_ref().take(..)`: `by_ref` isn't callable
    // on a `dyn Iterator`, and the source has to stay borrowed for the next batch.
    loop {
        let row = match held.take() {
            Some(row) => row,
            None => match rows.next() {
                Some(row) => row.map_err(row_failure)?,
                None => break,
            },
        };
        let size = schemaic_core::import::row_bytes(&row);
        if schemaic_core::import::batch_is_full(batch.len(), bytes, size) {
            *held = Some(row);
            break;
        }
        bytes += size;
        batch.push(row);
    }
    Ok(if batch.is_empty() { None } else { Some(batch) })
}
/// How a batch of writes gets its atomicity.
///
/// A fresh connection owns the whole transaction ([`TxScope::Own`]). Inside a
/// user's **manual** transaction the batch must be atomic *without* ending that
/// transaction, so it nests under a savepoint ([`TxScope::Savepoint`]) — the
/// 1-row guard then rolls back only its own batch and leaves the surrounding
/// transaction intact and usable. (On PostgreSQL the savepoint is what makes a
/// failed batch recoverable at all: a bare error aborts the whole transaction.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TxScope {
    Own,
    Savepoint,
}

/// The savepoint is named `schemaic_w` throughout. A fixed name is safe because
/// batches never overlap on one connection — the session serialises them behind
/// its mutex — and it keeps these strings `&'static`.
impl TxScope {
    pub(crate) fn begin_sql(self) -> &'static str {
        match self {
            TxScope::Own => "BEGIN",
            TxScope::Savepoint => "SAVEPOINT schemaic_w",
        }
    }

    /// Make the batch permanent — for a savepoint that means releasing it, which
    /// merges it into the enclosing transaction rather than committing anything.
    pub(crate) fn commit_sql(self) -> &'static str {
        match self {
            TxScope::Own => "COMMIT",
            TxScope::Savepoint => "RELEASE SAVEPOINT schemaic_w",
        }
    }

    /// Undo the batch, and nothing beyond it.
    pub(crate) fn rollback_sql(self) -> &'static str {
        match self {
            TxScope::Own => "ROLLBACK",
            TxScope::Savepoint => "ROLLBACK TO SAVEPOINT schemaic_w",
        }
    }
}

/// Double-quote an identifier for SQLite, doubling any embedded double-quote.
///
/// The same thin delegation as [`crate::mysql::ident`], pinned to the other engine this file
/// builds statements for. SQLite would also accept backticks or brackets, but
/// what it *emits* is the standard form for the reason
/// [`schemaic_core::export::ident_sql`] gives: `"` is the only one of the three
/// with a defined escape.
pub(crate) fn ident_sqlite(name: &str) -> String {
    schemaic_core::export::ident_sql(name, schemaic_core::intel::SqlDialect::Sqlite)
}

/// Which numeric variant a column's text cells parse into — the whole of
/// [`parse_typed`]'s decision, and a **per-column** fact.
///
/// Split out so a row loop can ask the type name once per column instead of once
/// per cell. The question is a `to_ascii_uppercase()` (a heap allocation), six
/// `starts_with` probes and, for integers, a `contains("UNSIGNED")` scan — which
/// is nothing at all per column and 100M allocations on a 5M × 20 export. The
/// neighbouring per-column answer was hoisted for exactly this reason
/// (`pg::cell_kinds`' doc, and `type_is_binary` before it); this is the other
/// half of the same `match`, and `f115e51` removed the row cap that used to bound
/// it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NumKind {
    Int,
    UInt,
    Float,
    /// Not numeric — the cell keeps its exact text, which is most columns.
    Text,
}

/// [`NumKind`] for a column's declared type. Called once per column.
pub(crate) fn num_kind(type_name: &str) -> NumKind {
    let t = type_name.to_ascii_uppercase();
    // **A `ZEROFILL` column's text *is* its value.** The server pads it to the
    // declared display width — `INT(4) UNSIGNED ZEROFILL` holding 7 arrives as
    // `0007` — and parsing that as a number drops the padding in the grid and
    // in every export. `Text` keeps the server's own rendering, the way
    // `DECIMAL` already does; the column still right-aligns, because
    // `Column::is_numeric` reads the leading type token and ignores the
    // suffixes.
    if t.contains("ZEROFILL") {
        return NumKind::Text;
    }
    let is_integer = ["TINYINT", "SMALLINT", "MEDIUMINT", "INT", "BIGINT", "YEAR"]
        .iter()
        .any(|k| t.starts_with(k));
    if is_integer {
        return if t.contains("UNSIGNED") {
            NumKind::UInt
        } else {
            NumKind::Int
        };
    }
    if t.starts_with("FLOAT") || t.starts_with("DOUBLE") {
        return NumKind::Float;
    }
    NumKind::Text
}

/// Parse a text-protocol cell into a typed [`Value`], given its column's
/// [`NumKind`]. Any parse failure falls back to the string — never lossy.
pub(crate) fn parse_as(kind: NumKind, s: String) -> Value {
    match kind {
        NumKind::UInt => s.parse::<u64>().map(Value::UInt).unwrap_or(Value::Str(s)),
        NumKind::Int => s.parse::<i64>().map(Value::Int).unwrap_or(Value::Str(s)),
        NumKind::Float => s.parse::<f64>().map(Value::Float).unwrap_or(Value::Str(s)),
        NumKind::Text => Value::Str(s),
    }
}

/// Parse a text-protocol cell into a typed [`Value`] using the column's SQL
/// type. Integers/floats become compact numeric variants; anything else stays
/// an exact string. Any parse failure falls back to the string — never lossy.
///
/// The composition of [`num_kind`] and [`parse_as`], and *only* that: the two
/// cannot drift apart from the answer this function gives, because this function
/// is them. What a row loop should call is `parse_as` with a kind it computed
/// once; this spelling is for the callers with one cell to convert.
pub(crate) fn parse_typed(s: String, type_name: &str) -> Value {
    parse_as(num_kind(type_name), s)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The file operations a staged backup asks for, recorded in order, with
    /// the ones told to fail failing.
    #[derive(Default)]
    struct FakeFs {
        calls: std::sync::Mutex<Vec<String>>,
        publish_fails: bool,
        /// Paths that exist, each with its canonical form.
        files: Vec<(&'static str, &'static str)>,
        /// Canonical paths an instance in this process holds.
        held: Vec<&'static str>,
        /// Sidecars standing beside the target.
        sidecars: Vec<&'static str>,
    }

    impl StagingFs for FakeFs {
        fn existing(&self, path: &std::path::Path) -> Option<std::path::PathBuf> {
            self.files
                .iter()
                .find(|(p, _)| std::path::Path::new(p) == path)
                .map(|(_, c)| std::path::PathBuf::from(c))
        }
        fn held(&self, canonical: &std::path::Path) -> bool {
            self.held
                .iter()
                .any(|h| std::path::Path::new(h) == canonical)
        }
        fn sidecars(&self, _target: &std::path::Path) -> Vec<std::path::PathBuf> {
            self.sidecars.iter().map(std::path::PathBuf::from).collect()
        }
        fn clear(&self, part: &std::path::Path) -> std::io::Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("clear {}", part.display()));
            Ok(())
        }
        fn publish(&self, part: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
            self.calls.lock().unwrap().push(format!(
                "publish {} -> {}",
                part.display(),
                target.display()
            ));
            if self.publish_fails {
                Err(std::io::Error::other("in use"))
            } else {
                Ok(())
            }
        }
        fn discard(&self, part: &std::path::Path) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("discard {}", part.display()));
        }
    }

    /// **A backup onto a file the user chose to replace replaces it — only
    /// once the copy is whole.** Windows' save dialog asked "Replace?", and
    /// after a yes the backup refused with "already exists". The copy goes to
    /// the `.part` sibling, which is renamed over the target on success; on a
    /// failed copy the sibling is removed and the target never touched.
    #[tokio::test]
    async fn a_backup_replaces_its_target_only_with_a_whole_copy() {
        let fs = FakeFs::default();
        let wrote = std::sync::Mutex::new(None);
        // A bare name, so the expected paths carry no separator to differ by
        // platform.
        staged_backup(&fs, "shop.duckdb", None, |part| {
            *wrote.lock().unwrap() = Some(part.clone());
            async { Ok(()) }
        })
        .await
        .unwrap();
        assert_eq!(wrote.lock().unwrap().as_deref(), Some("shop.duckdb.part"));
        assert_eq!(
            *fs.calls.lock().unwrap(),
            [
                "clear shop.duckdb.part",
                "publish shop.duckdb.part -> shop.duckdb"
            ]
        );

        let fs = FakeFs::default();
        let r = staged_backup(&fs, "shop.duckdb", None, |_| async {
            Err(DbError::Query("disk full".into()))
        })
        .await;
        assert!(matches!(r, Err(DbError::Query(m)) if m == "disk full"));
        assert_eq!(
            *fs.calls.lock().unwrap(),
            ["clear shop.duckdb.part", "discard shop.duckdb.part"],
            "a failed copy must not reach the target"
        );
    }

    /// A whole copy that cannot be renamed into place — the target held open
    /// elsewhere — is kept, and the error says where.
    #[tokio::test]
    async fn a_copy_that_cannot_replace_its_target_is_kept_and_named() {
        let fs = FakeFs {
            publish_fails: true,
            ..Default::default()
        };
        let r = staged_backup(&fs, "shop.duckdb", None, |_| async { Ok(()) }).await;
        let Err(DbError::Query(m)) = r else {
            panic!("{r:?}")
        };
        assert!(
            m.contains("shop.duckdb.part") && m.contains("in use"),
            "{m}"
        );
        assert!(
            !fs.calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.starts_with("discard"))
        );
    }

    /// Staged with `fs`, for a target the copy must never reach: the refusal
    /// comes first, so nothing is cleared, copied or published.
    async fn refused(fs: &FakeFs, target: &str, source: Option<&str>) -> String {
        let copied = std::sync::atomic::AtomicBool::new(false);
        let r = staged_backup(fs, target, source, |_| {
            copied.store(true, std::sync::atomic::Ordering::SeqCst);
            async { Ok(()) }
        })
        .await;
        assert!(!copied.load(std::sync::atomic::Ordering::SeqCst), "copied");
        assert!(fs.calls.lock().unwrap().is_empty(), "{:?}", fs.calls);
        // **Schemaic's own sentence, not a failed query**: as a `Query` the
        // form read "Couldn't create old.db: query failed: old.db-wal stands
        // beside …", naming a query nothing had sent.
        match r {
            Err(e @ DbError::Refused(_)) => {
                let m = e.to_string();
                assert!(!m.starts_with("query failed"), "{m}");
                m
            }
            other => panic!("{other:?}"),
        }
    }

    /// **A backup never replaces the database it copies**, however the two
    /// paths are spelled: on Unix the rename succeeds under the open file,
    /// and the source's later writes go into a file no path names.
    #[tokio::test]
    async fn a_backup_onto_its_own_source_is_refused() {
        let fs = FakeFs {
            files: vec![
                ("shop.duckdb", "/d/shop.duckdb"),
                ("./shop.duckdb", "/d/shop.duckdb"),
            ],
            ..Default::default()
        };
        let m = refused(&fs, "./shop.duckdb", Some("shop.duckdb")).await;
        assert!(m.contains("./shop.duckdb"), "{m}");
    }

    /// **Nor a file an instance in this process holds** — a Manual tab's
    /// pinned DuckDB connection, or another connection's operation: *New
    /// file* and a backup alike.
    #[tokio::test]
    async fn a_target_this_process_holds_open_is_refused() {
        let fs = FakeFs {
            files: vec![("app.duckdb", "/d/app.duckdb")],
            held: vec!["/d/app.duckdb"],
            ..Default::default()
        };
        let m = refused(&fs, "app.duckdb", None).await;
        assert!(m.contains("app.duckdb"), "{m}");
    }

    /// **Nor a file with a sidecar beside it**: the replaced file's `-wal`
    /// would be replayed into the new one. Named, and never deleted — a live
    /// one can hold another program's committed data.
    #[tokio::test]
    async fn a_target_with_a_sidecar_is_refused_and_the_sidecar_named() {
        let fs = FakeFs {
            files: vec![("old.db", "/d/old.db")],
            sidecars: vec!["old.db-wal"],
            ..Default::default()
        };
        let m = refused(&fs, "old.db", None).await;
        assert!(m.contains("old.db-wal"), "{m}");
    }

    #[test]
    fn the_sidecars_are_each_engines_own() {
        let p = sidecar_paths(std::path::Path::new("a.db"));
        assert_eq!(
            p,
            ["a.db-wal", "a.db-journal", "a.db.wal"].map(std::path::PathBuf::from)
        );
    }

    #[test]
    fn a_rejected_statement_is_the_statements_failure() {
        assert_eq!(
            DbError::Query("Unknown column 'x'".into()).modal_source(),
            ErrorSource::Statement
        );
    }

    #[test]
    fn a_refused_connection_is_the_servers_words_but_no_statement_to_fix() {
        assert_eq!(
            DbError::Connect("Access denied".into()).modal_source(),
            ErrorSource::Server
        );
    }

    #[test]
    fn a_cancel_is_nobody_elses_words() {
        assert_eq!(DbError::Cancelled.modal_source(), ErrorSource::App);
    }

    /// **A fourth engine variant is a compiler error; a fourth engine module is
    /// not.** [`ENGINE_ENTRY_POINTS`] is the interface the dispatcher expects by
    /// name, and this is the only thing that notices a module answering thirteen
    /// of it — the case the crate doc names is a `sqlite.rs` peer with no
    /// `fetch_blob`, which compiles until somebody writes that dispatch arm.
    ///
    /// Reading the source is the subject because the thing under test is a
    /// *file*, exactly as `core/tests/doc_coverage.rs` reads `src/*.rs`.
    ///
    /// **MySQL was absent from this for most of the crate's life**, not as an
    /// omission but because there was no `mysql.rs` for it to name — which meant
    /// the engine that ships most was the one engine this could never be about.
    /// Adding it found three doors it answered only from the inside.
    #[test]
    fn every_engine_module_answers_the_whole_interface() {
        // **Three, at last.** `mysql.rs` was absent from this list for most of
        // the crate's life, not as an omission but because there was no such
        // module — MySQL's bodies were inline below, so the one test that
        // notices a module answering one name short could only ever check two
        // engines out of three, and the engine that ships most was the one it
        // could not check.
        //
        // Four now: SQL Server's module answers every name too, several of them
        // with a refusal until they are written — which is the point of
        // answering, since the alternative is a dispatch arm with nothing to call.
        for (name, src) in [
            ("mysql.rs", include_str!("mysql.rs")),
            ("pg.rs", include_str!("pg.rs")),
            ("sqlite.rs", include_str!("sqlite.rs")),
            ("mssql.rs", include_str!("mssql.rs")),
            ("duckdb.rs", include_str!("duckdb.rs")),
        ] {
            for f in ENGINE_ENTRY_POINTS {
                let sync = format!("\npub(crate) fn {f}(");
                let asyn = format!("\npub(crate) async fn {f}(");
                assert!(
                    src.contains(&sync) || src.contains(&asyn),
                    "{name} does not answer `{f}` — the engine interface is a \
                     naming convention (see `ENGINE_ENTRY_POINTS`), so a module \
                     that omits one compiles cleanly until the dispatch arm for \
                     it is written"
                );
            }
        }
    }

    /// **The dispatcher dispatches; it does not run statements.**
    ///
    /// The thing the three-module extraction was for, stated as a property
    /// rather than left to the crate doc's word. `lib.rs` still *holds*
    /// statement text — `lock_wait_sql`, `TxScope`'s `BEGIN`/`COMMIT`/`ROLLBACK
    /// TO SAVEPOINT` — and that is deliberate: more than one engine reads them,
    /// and they are strings an engine module runs. What must not come back is
    /// this file **executing** one, which is what `Db::kill_query` did with a
    /// `query_drop` of `KILL QUERY <id>` until it moved to `mysql::kill_query`,
    /// next to the `kill_session` that had been spelling the same statement a
    /// second time all along.
    ///
    /// Named for the driver verbs rather than for SQL, because a scan for
    /// keywords cannot tell a statement from a doc comment about one, and these
    /// are the only ways a `mysql_async` connection is made to do anything.
    #[test]
    fn the_dispatcher_executes_nothing_itself() {
        // Comments stripped — doc comments and ordinary ones talk about these
        // by name, and this file is one long argument about which statement
        // lives where. Through the shared helper rather than a fourth copy of
        // the same filter, which is what the other two do.
        let body = dispatcher_code();
        // **Assembled, not written out**, the way the timeout census next door
        // assembles its `stop` marker: a test that names the thing it forbids
        // trips on its own source, and the first spelling of this one did.
        //
        // **Two shapes, because the verbs are two shapes.** A suffixed verb
        // (`query_drop`, `exec_map`) can only be the driver's, so the name
        // alone is the needle. A short one (`query`, `exec`, `prep`, `batch`)
        // is a word this file uses in other senses all day — `fetch_query`,
        // `run_batch`, `ENGINE_ENTRY_POINTS` — so it is matched with the method
        // dot that makes it a call rather than a name.
        //
        // `_map` is here because it is the pair this gate was written without
        // and the pair the extraction actually carried out of the file:
        // `Db::fetch_grants` and `Db::fetch_table_list` were `query_map` at
        // `v0.25.0`, and both still are, in `mysql.rs`. Putting either back
        // here left the gate green.
        let mut verbs = Vec::new();
        for kind in ["query", "exec"] {
            for tail in ["_drop(", "_iter(", "_first(", "_map("] {
                verbs.push(format!("{kind}{tail}"));
            }
        }
        verbs.push(format!("query{}internal(", '_'));
        for kind in ["query", "exec", "prep", "batch"] {
            verbs.push(format!(".{kind}("));
        }
        // **Pinned, because this gate cannot be made to fail without putting a
        // call back.** The list is the whole of what it checks, so its length
        // is the only thing that says a verb was dropped from it — which is
        // exactly how `_map` went missing.
        assert_eq!(
            verbs.len(),
            13,
            "the driver-verb list changed size — every way to make a \
             `mysql_async` connection do something belongs in it"
        );
        for verb in &verbs {
            assert!(
                !body.contains(verb),
                "`lib.rs` calls `{verb}` — it is the dispatcher, and a \
                 statement it runs itself is one no engine module owns. \
                 Put it in `mysql.rs` beside the others"
            );
        }
    }

    /// And the dispatcher reaches all three engines for each of them, so the
    /// convention is not a list of names nothing calls.
    ///
    /// **Over the code, not the raw file.** This scanned `include_str!` whole
    /// while its three siblings stripped comments, and it is the one that most
    /// needed to: a rustdoc link with parens — `[`sqlite::run_batch`]` — reads
    /// exactly like a call, so a doc mention could stand in for a deleted arm
    /// and this gate would say the dispatch was there (`S1-L6-04`).
    #[test]
    fn the_dispatcher_calls_every_engine_module_for_every_entry_point() {
        let me = dispatcher_code();
        for f in ENGINE_ENTRY_POINTS {
            for module in ["mysql", "pg", "sqlite", "mssql", "duckdb"] {
                assert!(
                    me.contains(&format!("{module}::{f}(")),
                    "nothing in the dispatcher calls `{module}::{f}` — either the \
                     arm is missing or `ENGINE_ENTRY_POINTS` has a name the \
                     interface no longer has"
                );
            }
        }
    }

    /// **And the list is the dispatcher's, not a second opinion about it.**
    ///
    /// `ENGINE_ENTRY_POINTS` is thirteen hand-written strings, and the two
    /// tests above measure the modules and the dispatcher *against the list* —
    /// so a name that never reaches the list is a name neither of them is
    /// asking about. One already had: **`run_batch`** is
    /// `pub(crate) async fn` in all three engine modules and dispatched to all
    /// three, and both convention gates were green over thirteen of fourteen.
    /// Putting SQLite's `run_batch` back on the `fetch_query` loop that once
    /// cascade-emptied child tables passes them.
    ///
    /// So this derives the set the other way — every name the dispatcher calls
    /// on **all three** modules is an entry point, whatever the list says — and
    /// asserts the two agree. A fourteenth arrives with its dispatch arms and
    /// fails here by name until it is written down.
    ///
    /// Comments stripped, for `the_dispatcher_executes_nothing_itself`'s
    /// reason: this file is one long argument about which statement lives
    /// where, and a rustdoc link naming `sqlite::run_batch` would otherwise
    /// count as an arm.
    #[test]
    fn the_entry_point_list_is_what_the_dispatcher_actually_dispatches() {
        use std::collections::HashSet;
        let me = dispatcher_code();
        // Every `<module>::<name>(` the dispatcher calls, per module.
        let called = |module: &str| -> HashSet<String> {
            let needle = format!("{module}::");
            let mut out = HashSet::new();
            let mut rest = me.as_str();
            while let Some(at) = rest.find(&needle) {
                rest = &rest[at + needle.len()..];
                let end = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(rest.len());
                if rest.as_bytes().get(end) == Some(&b'(') {
                    out.insert(rest[..end].to_string());
                }
            }
            out
        };
        let mysql = called("mysql");
        let dispatched: HashSet<String> = mysql
            .intersection(&called("pg"))
            .cloned()
            .collect::<HashSet<String>>()
            .intersection(&called("sqlite"))
            .cloned()
            .collect::<HashSet<String>>()
            .intersection(&called("mssql"))
            .cloned()
            .collect::<HashSet<String>>()
            .intersection(&called("duckdb"))
            .cloned()
            .collect();
        let listed: HashSet<String> = ENGINE_ENTRY_POINTS.iter().map(|s| s.to_string()).collect();

        let unlisted: Vec<&String> = dispatched.difference(&listed).collect();
        assert!(
            unlisted.is_empty(),
            "the dispatcher calls these on all three engine modules and \
             `ENGINE_ENTRY_POINTS` does not name them, so both convention gates \
             are silent about them: {unlisted:?}"
        );
        let phantom: Vec<&String> = listed.difference(&dispatched).collect();
        assert!(
            phantom.is_empty(),
            "`ENGINE_ENTRY_POINTS` names these and the dispatcher does not call \
             them on all three modules: {phantom:?}"
        );
        // The scan found something — an empty intersection would satisfy the
        // first assertion having read nothing.
        assert!(
            dispatched.len() >= ENGINE_ENTRY_POINTS.len(),
            "only {} name(s) came back from the dispatcher scan, so this gate \
             is not reading it",
            dispatched.len()
        );
    }

    /// This file with comments stripped — the dispatcher's *code*.
    ///
    /// Shared by every gate that reads the dispatcher — the three that scan
    /// this file — because the one that did *not* strip comments was the odd
    /// one out: a rustdoc link with parens reads exactly like a call, so a doc
    /// mention could stand in for a deleted arm.
    ///
    /// (`every_engine_module_answers_the_whole_interface` is the fourth
    /// convention gate and reads the three engine modules instead, so it has no
    /// use for this.)
    fn dispatcher_code() -> String {
        include_str!("lib.rs")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// **A `Db` must not print its password**, in any formatting, ever.
    ///
    /// The derive did, and no site formats one today — which is what made it
    /// latent rather than live. This type is cloned into `McpEndpoint`,
    /// `StartAiParams`, the dump and script runners, so the day a struct owning
    /// one gains a `#[derive(Debug)]` and is logged, the credential lands in
    /// `%APPDATA%\Roaming\schemaic`'s log — the folder the Settings pane
    /// invites the user to share for support. The struct's own doc already
    /// claimed "no plaintext URL is embedded anywhere as identity or leaked on
    /// a command line"; the invariant behind it says *URL, argv or log*.
    ///
    /// It is also the test a future field keeps honest: a hand-written `Debug`
    /// has to be extended for a new secret, and this says what happens if it is
    /// not.
    #[test]
    fn a_db_never_prints_its_password() {
        let db = Db::from_parts(
            Engine::MySql,
            "db.internal".into(),
            3306,
            "app".into(),
            "hunter2".into(),
            String::new(),
        );
        let shown = format!("{db:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
        // Everything a reader needs to say *which* endpoint this is still
        // prints — a `Debug` that redacted the host would be no use at all.
        assert!(shown.contains("db.internal"), "{shown}");
        assert!(shown.contains("3306"), "{shown}");
        assert!(shown.contains("app"), "{shown}");
    }

    // ── Cloud IAM sign-in ─────────────────────────────────────────────────

    /// **A token is never fetched for a session that would send it in the
    /// clear.** A `Db` assembled from parts — the MCP endpoint handoff — with
    /// an IAM mode and no TLS plan is refused before any CLI runs; the same
    /// endpoint signing in with its password is handed the password.
    #[tokio::test]
    async fn an_iam_sign_in_without_tls_is_refused_before_any_token_is_asked() {
        use schemaic_core::connection::AuthMode;
        let db = || {
            Db::from_parts(
                Engine::Postgres,
                "db.x.eu-west-1.rds.amazonaws.com".into(),
                5432,
                "app".into(),
                "secret".into(),
                String::new(),
            )
        };
        for mode in [AuthMode::AwsIam, AuthMode::GcpIam] {
            let err = db()
                .with_auth(mode)
                .sign_in_secret()
                .await
                .expect_err("no TLS, no token");
            assert!(matches!(err, DbError::Refused(_)), "{mode:?}: {err}");
        }
        assert_eq!(db().sign_in_secret().await.unwrap(), "secret");
    }

    /// **Run All reports a failed connect as the connect reported it**, on
    /// every networked engine. PostgreSQL and SQL Server re-wrapped the
    /// error's Display in a fresh `Connect`, so statement 1 read "connection
    /// failed: connection failed: …" and a typed refusal — here an init SQL
    /// `init_sql::check` refuses, which every engine answers before any I/O —
    /// became a server failure offering *Explain*.
    #[tokio::test]
    async fn run_all_keeps_a_refused_connect_typed_on_every_networked_engine() {
        for engine in [Engine::MySql, Engine::Postgres, Engine::MsSql] {
            let db = Db::from_parts(engine, "h".into(), 1, "u".into(), "p".into(), String::new())
                .with_init_sql("DELETE FROM t");
            let mut got = Vec::new();
            db.run_batch(
                None,
                &["SELECT 1".to_string(), "SELECT 2".to_string()],
                10,
                CancellationToken::new(),
                |i, r| got.push((i, r)),
            )
            .await;
            assert_eq!(got.len(), 2, "{engine:?}");
            let first = got[0].1.as_ref().expect_err("the connect was refused");
            assert!(matches!(first, DbError::Refused(_)), "{engine:?}: {first}");
            assert!(
                !first.to_string().contains("connection failed"),
                "{engine:?}: {first}"
            );
            assert!(
                matches!(got[1].1, Err(DbError::Cancelled)),
                "{engine:?}: the rest is cancelled"
            );
        }
    }

    // ── The server-level DDL runner ───────────────────────────────────────

    /// The runner for the two most destructive statements this app emits had
    /// **no test at all**. Two of its decisions need no server and are three
    /// lines each under the house rule, so they are here.
    ///
    /// The SQLite arm returns before any I/O: a database there is a file, and
    /// the refusal has to be a message rather than an invented filesystem
    /// action. `supports_database_editing` refuses the change long before this,
    /// so reaching here at all means something upstream let it through — which
    /// is exactly when a backstop earns its place.
    #[tokio::test]
    async fn sqlite_refuses_server_level_ddl_without_touching_anything() {
        let db = Db::from_parts(
            Engine::Sqlite,
            String::new(),
            0,
            String::new(),
            String::new(),
            "file:server_ddl_test?mode=memory&cache=shared".to_string(),
        );
        let err = db
            .run_server_ddl(
                None,
                &["CREATE DATABASE shop;".to_string()],
                CancellationToken::new(),
            )
            .await
            .expect_err("SQLite has no databases to create");
        assert!(err.message().contains("file"), "{err}");
        assert_eq!(err.applied, 0, "nothing ran");
    }

    /// And an empty plan is a no-op on every engine — it must not open a
    /// connection to find that out. Asserted on SQLite, where a connect would
    /// otherwise be the one thing that *could* succeed and so would hide the
    /// early return.
    #[tokio::test]
    async fn an_empty_server_level_plan_runs_nothing() {
        let db = Db::from_parts(
            Engine::Sqlite,
            String::new(),
            0,
            String::new(),
            String::new(),
            "/nonexistent/path/that/cannot/be/opened.db".to_string(),
        );
        assert!(
            db.run_server_ddl(None, &[], CancellationToken::new())
                .await
                .is_ok()
        );
    }

    /// **`run_planned` goes where the plan says**, which is the whole of it:
    /// the GUI and the headless `apply` both reach a runner only through it.
    /// On SQLite the server runner refuses before any I/O and the in-database
    /// one runs, so one engine tells the two routes apart.
    ///
    /// **On a current-thread runtime**, the headless front ends' — where
    /// SQLite's runner once called `block_in_place` and panicked, which a
    /// multi-thread test of this would not have seen.
    #[tokio::test]
    async fn run_planned_dispatches_on_the_plans_runner() {
        use schemaic_core::ddl::DdlRunner;
        let db = Db::from_parts(
            Engine::Sqlite,
            String::new(),
            0,
            String::new(),
            String::new(),
            "file:run_planned_test?mode=memory&cache=shared".to_string(),
        );
        let create = ["CREATE TABLE t (id INTEGER PRIMARY KEY);".to_string()];
        let err = db
            .run_planned(DdlRunner::Server, "", &create, CancellationToken::new())
            .await
            .expect_err("the server runner has no databases on SQLite");
        assert!(matches!(err.cause, DdlCause::NoDatabases), "{err}");
        for runner in [DdlRunner::Whole, DdlRunner::Piecewise] {
            let stmts = [format!(
                "CREATE TABLE t_{runner:?} (id INTEGER PRIMARY KEY);"
            )];
            db.run_planned(runner, "main", &stmts, CancellationToken::new())
                .await
                .unwrap_or_else(|e| panic!("{runner:?}: {e}"));
        }
    }

    // ── The connection's own database ─────────────────────────────────────

    /// **`open(None)` and "no database at all" must not be the same
    /// spelling.** A `DROP DATABASE shop` on a connection configured for `shop`
    /// went out on a session pointed at its own target; every later operation
    /// then answered `ERROR 1049`.
    ///
    /// Asserted through the options builder, which is where the two readings
    /// diverge — the connect itself needs a server.
    #[test]
    fn a_server_level_connection_names_no_database_even_when_one_is_configured() {
        let db = Db::from_parts(
            Engine::MySql,
            "h".into(),
            3306,
            "u".into(),
            "p".into(),
            String::new(),
        )
        .with_database(Some("shop"));

        let named = mysql_async::Opts::from(db.opts(Scope::Database(None), false));
        assert_eq!(
            named.db_name(),
            Some("shop"),
            "an unnamed database still falls back to the connection's"
        );

        let server = mysql_async::Opts::from(db.opts(Scope::Server, false));
        assert_eq!(
            server.db_name(),
            None,
            "a server-level connection must not be filled in from the connection"
        );

        // And a caller that named one is never redirected.
        let explicit = mysql_async::Opts::from(db.opts(Scope::Database(Some("other")), false));
        assert_eq!(explicit.db_name(), Some("other"));
    }

    /// **The endpoint handoff downgrades as the connection does**: a mode the
    /// engine does not offer signs in with the password, by the same
    /// `AuthMode::in_force` `Connection::effective_auth` asks — so the MCP
    /// subprocess cannot sign in differently from the app.
    #[test]
    fn a_handoff_mode_the_engine_does_not_offer_signs_in_with_the_password() {
        use schemaic_core::connection::AuthMode;
        let on = |engine| {
            Db::from_parts(
                engine,
                "h".into(),
                1,
                String::new(),
                String::new(),
                String::new(),
            )
        };
        for engine in [
            Engine::MySql,
            Engine::Postgres,
            Engine::Sqlite,
            Engine::MsSql,
        ] {
            for m in [AuthMode::Password, AuthMode::Windows, AuthMode::AzureCli] {
                assert_eq!(
                    on(engine).with_auth(m).auth(),
                    m.in_force(engine.as_str()),
                    "{engine:?} {m:?}"
                );
            }
        }
        assert_eq!(
            on(Engine::MySql).with_auth(AuthMode::AzureCli).auth(),
            AuthMode::Password
        );
    }

    /// The other end of the same conflation: an unopenable configured database
    /// must not take out the listing that would let the user fix it. This is
    /// the classification the retry hangs on — narrow enough that a real
    /// credential or network failure is still reported.
    #[test]
    fn only_an_unopenable_database_is_worth_a_second_connect() {
        assert!(unknown_database(&DbError::Connect(
            "Server error: `ERROR 1049 (42000): Unknown database 'wolrd''".into()
        )));
        assert!(unknown_database(&DbError::Connect(
            "Unknown database 'wolrd'".into()
        )));

        assert!(!unknown_database(&DbError::Connect(
            "Access denied for user 'app'@'localhost' (using password: YES)".into()
        )));
        assert!(!unknown_database(&DbError::Connect(
            "Connection refused (os error 111)".into()
        )));
        // Only a *connect* failure; a query that mentions the words is not one.
        assert!(!unknown_database(&DbError::Query(
            "Unknown database 'x'".into()
        )));
    }

    // ── The plaintext retry ───────────────────────────────────────────────

    fn plan(mode: schemaic_core::connection::SslMode) -> schemaic_core::connection::TlsPlan {
        schemaic_core::connection::Tls {
            mode,
            ..Default::default()
        }
        .plan()
        .expect("every mode above Disable handshakes")
    }

    /// **The retry is for a server with no TLS, not for any failure at all.**
    /// Its only condition was `plan.fallback_to_plaintext`, so `prefer` retried
    /// after a wrong password (twelve connect attempts for ten pings, measured)
    /// and after anything an attacker can provoke mid-handshake — one injected
    /// RST and the whole operation continues in cleartext.
    #[test]
    fn prefer_falls_back_only_when_the_server_says_it_has_no_tls() {
        use mysql_async::{DriverError, Error};
        let prefer = plan(schemaic_core::connection::SslMode::Prefer);

        assert!(should_retry_plaintext(
            &prefer,
            &Error::Driver(DriverError::NoClientSslFlagFromServer)
        ));

        // Everything else is a real failure to report, not a reason to
        // downgrade. `ConnectionClosed` stands in for the whole class an
        // attacker can force by cutting the handshake.
        assert!(!should_retry_plaintext(
            &prefer,
            &Error::Driver(DriverError::ConnectionClosed)
        ));
        assert!(!should_retry_plaintext(
            &prefer,
            &Error::Io(mysql_async::IoError::Io(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "reset"
            )))
        ));
    }

    /// And no mode above `prefer` retries at all, whatever the error — offering
    /// the second attempt to `require` would turn the strongest half of the
    /// setting into the weakest while still reporting success.
    #[test]
    fn no_verifying_mode_ever_retries_in_plaintext() {
        use mysql_async::{DriverError, Error};
        use schemaic_core::connection::SslMode;
        for mode in [SslMode::Require, SslMode::VerifyCa, SslMode::VerifyFull] {
            assert!(
                !should_retry_plaintext(
                    &plan(mode),
                    &Error::Driver(DriverError::NoClientSslFlagFromServer)
                ),
                "{mode:?}"
            );
        }
    }

    /// **The keyring is read at sign-in, not when the handle is made** — the
    /// app mints handles on its UI thread, and a keychain read can wait on a
    /// prompt. A handle that already has a password never asks.
    #[tokio::test]
    async fn a_password_source_is_read_at_sign_in_and_only_when_needed() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let source = {
            let calls = calls.clone();
            PasswordSource::new(move || {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok("from-keyring".to_string())
            })
        };
        let lazy = Db::from_parts(
            Engine::MySql,
            "h".into(),
            3306,
            "u".into(),
            String::new(),
            String::new(),
        )
        .with_password_source(source.clone());
        assert_eq!(calls.load(Ordering::SeqCst), 0, "not read when minted");
        assert_eq!(lazy.sign_in_secret().await.unwrap(), "from-keyring");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            !format!("{lazy:?}").contains("from-keyring"),
            "and a debug print reads nothing"
        );

        let given = Db::from_parts(
            Engine::MySql,
            "h".into(),
            3306,
            "u".into(),
            "typed".into(),
            String::new(),
        )
        .with_password_source(source);
        assert_eq!(given.sign_in_secret().await.unwrap(), "typed");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a given password is not re-read"
        );
    }

    /// A keyring that will not answer fails the connect with its own refusal,
    /// rather than signing in with an empty password and reporting the
    /// server's *Access denied*.
    #[tokio::test]
    async fn an_unreadable_password_source_fails_the_sign_in() {
        let db = Db::from_parts(
            Engine::Postgres,
            "h".into(),
            5432,
            "u".into(),
            String::new(),
            String::new(),
        )
        .with_password_source(PasswordSource::new(|| {
            Err(DbError::Refused(
                schemaic_core::model::DbRefusal::KeyringUnreadable("locked".into()),
            ))
        }));
        let err = db.sign_in_secret().await.unwrap_err();
        assert!(err.to_string().contains("locked"), "{err}");
    }

    #[test]
    fn db_connect_rewrites_endpoint_for_tunnel() {
        let conn = schemaic_core::connection::Connection {
            id: 1,
            name: "c".to_string(),
            db_type: "MySQL".to_string(),
            host: "remote.example".to_string(),
            port: 3306,
            user: "u".to_string(),
            password: "p".to_string(),
            file: String::new(),
            database: String::new(),
            ssh: Default::default(),
            tls: Default::default(),
            color: None,
            prominent_color: false,
            read_only: false,
            cli_access: false,
            environment: Default::default(),
            ai_data: None,
            folder: String::new(),
            auth: Default::default(),
            statement_timeout_secs: None,
            init_sql: String::new(),
        };
        // No tunnel → direct host/port passthrough.
        let direct = Db::connect(&conn, None);
        assert_eq!(direct.parts(), ("remote.example", 3306, "u", "p", ""));
        // Tunnel → rewritten to 127.0.0.1:<local port>, credentials preserved.
        let tunneled = Db::connect(&conn, Some(55001));
        assert_eq!(tunneled.parts(), ("127.0.0.1", 55001, "u", "p", ""));
    }

    /// **The name a tunnelled connection verifies against is still the far
    /// end's**, and this test exists because the one above could not see it:
    /// it builds `tls: Default::default()`, which is `Disable`, so `tls_plan()`
    /// is `None` and the mapping branch is never entered. Deleting
    /// `hostname_override` left the whole suite green while `verify-full`
    /// through a tunnel compared a perfectly good certificate against
    /// `127.0.0.1` and rejected it — the mode that most wants to work through a
    /// bastion being the one that cannot.
    ///
    /// Asserted for **every mode that handshakes**, because the override rides
    /// on the plan and a mode-specific answer here would be a mode-specific
    /// failure at a customer's bastion.
    #[test]
    fn a_tunnel_moves_the_address_and_keeps_the_name_to_verify() {
        use schemaic_core::connection::{SslMode, Tls};
        for mode in SslMode::ALL {
            let conn = schemaic_core::connection::Connection {
                id: 1,
                name: "c".to_string(),
                db_type: "PostgreSQL".to_string(),
                host: "remote.example".to_string(),
                port: 5432,
                user: "u".to_string(),
                password: "p".to_string(),
                file: String::new(),
                database: String::new(),
                ssh: Default::default(),
                tls: Tls {
                    mode,
                    ..Tls::default()
                },
                color: None,
                prominent_color: false,
                read_only: false,
                cli_access: false,
                environment: Default::default(),
                ai_data: None,
                folder: String::new(),
                auth: Default::default(),
                statement_timeout_secs: None,
                init_sql: String::new(),
            };

            let direct = Db::connect(&conn, None);
            assert!(
                direct
                    .tls_plan()
                    .is_none_or(|p| p.hostname_override.is_none()),
                "{mode:?}: an untunnelled connection dials the name it verifies"
            );

            let tunneled = Db::connect(&conn, Some(55001));
            assert_eq!(tunneled.parts().0, "127.0.0.1", "{mode:?}");
            match tunneled.tls_plan() {
                // `Disable` never handshakes, so there is nothing to verify.
                None => assert_eq!(mode, SslMode::Disable, "{mode:?} should have a plan"),
                Some(plan) => assert_eq!(
                    plan.hostname_override.as_deref(),
                    Some("remote.example"),
                    "{mode:?}: the address moved and the name did not come with it"
                ),
            }
        }
        // A SQL Server host's `tcp:` and inline port are not the
        // certificate's name (`Connection::tcp_target`, S5-L1-02).
        let ms = schemaic_core::connection::Connection {
            id: 2,
            name: "ms".to_string(),
            db_type: "SQL Server".to_string(),
            host: "tcp:remote.example,1500".to_string(),
            port: 1433,
            user: "u".to_string(),
            password: "p".to_string(),
            file: String::new(),
            database: String::new(),
            ssh: Default::default(),
            tls: Tls {
                mode: SslMode::VerifyFull,
                ..Tls::default()
            },
            color: None,
            prominent_color: false,
            read_only: false,
            cli_access: false,
            environment: Default::default(),
            ai_data: None,
            folder: String::new(),
            auth: Default::default(),
            statement_timeout_secs: None,
            init_sql: String::new(),
        };
        let tunneled = Db::connect(&ms, Some(55001));
        let plan = tunneled.tls_plan().unwrap();
        assert_eq!(plan.hostname_override.as_deref(), Some("remote.example"));
    }

    /// **An RDS token through a tunnel is signed for the instance, not the
    /// tunnel.** RDS checks the token's presigned `host:port` against its own
    /// endpoint, and the tunnel rewrites the dial address to
    /// `127.0.0.1:<local port>` — a token minted for that is refused, and
    /// without the instance's name the CLI cannot read the region from it
    /// either. A direct connection signs for what it dials.
    #[test]
    fn a_tunnelled_iam_sign_in_signs_for_the_instance() {
        use schemaic_core::cloud_iam::{Cloud, token_args};
        use schemaic_core::connection::{AuthMode, Connection, SslMode, Tls};
        let conn = Connection {
            id: 1,
            name: "rds".to_string(),
            db_type: "PostgreSQL".to_string(),
            host: "app.abc123.eu-west-2.rds.amazonaws.com".to_string(),
            port: 5432,
            user: "app".to_string(),
            password: String::new(),
            file: String::new(),
            database: String::new(),
            ssh: Default::default(),
            tls: Tls {
                mode: SslMode::VerifyFull,
                ..Tls::default()
            },
            color: None,
            prominent_color: false,
            read_only: false,
            cli_access: false,
            environment: Default::default(),
            ai_data: None,
            folder: String::new(),
            auth: AuthMode::AwsIam,
            statement_timeout_secs: None,
            init_sql: String::new(),
        };
        let tunnelled = Db::connect(&conn, Some(54321));
        assert_eq!(
            tunnelled.parts().0,
            "127.0.0.1",
            "it still dials the tunnel"
        );
        assert_eq!(
            tunnelled.signing_target(),
            ("app.abc123.eu-west-2.rds.amazonaws.com", 5432)
        );
        let (host, port) = tunnelled.signing_target();
        let args = token_args(Cloud::Aws, host, port, "app").unwrap();
        let region = args
            .iter()
            .position(|a| a == "--region")
            .map(|i| &args[i + 1]);
        assert_eq!(region.map(String::as_str), Some("eu-west-2"));
        let direct = Db::connect(&conn, None);
        assert_eq!(
            direct.signing_target(),
            ("app.abc123.eu-west-2.rds.amazonaws.com", 5432)
        );
    }

    /// A SQLite connection's target is its file, and **a tunnel port must not
    /// repoint it**. Nothing should open a tunnel for one in the first place
    /// (`Engine::is_networked`), but a rewrite to `127.0.0.1:<port>` there would
    /// silently swap which database the app is talking to, so the rewrite is
    /// skipped by engine rather than by trusting every caller.
    #[test]
    fn a_tunnel_port_cannot_repoint_a_sqlite_file() {
        let conn = schemaic_core::connection::Connection {
            id: 1,
            name: "c".to_string(),
            db_type: "SQLite".to_string(),
            host: "ignored".to_string(),
            port: 0,
            user: String::new(),
            password: String::new(),
            file: "/data/app.db".to_string(),
            database: String::new(),
            ssh: Default::default(),
            tls: Default::default(),
            color: None,
            prominent_color: false,
            read_only: false,
            cli_access: false,
            environment: Default::default(),
            ai_data: None,
            folder: String::new(),
            auth: Default::default(),
            statement_timeout_secs: None,
            init_sql: String::new(),
        };
        let db = Db::connect(&conn, Some(55001));
        assert_eq!(db.engine(), Engine::Sqlite);
        assert_eq!(db.file(), "/data/app.db");
        assert!(!db.engine().is_networked());
        // The coordinates are carried untouched rather than rewritten.
        assert_eq!(db.parts().0, "ignored");
    }

    #[test]
    fn db_from_parts_roundtrips() {
        let db = Db::from_parts(
            Engine::Postgres,
            "h".into(),
            3307,
            "user".into(),
            "pass".into(),
            String::new(),
        );
        assert_eq!(db.parts(), ("h", 3307, "user", "pass", ""));
        assert_eq!(db.engine(), Engine::Postgres);
        // The file rides the endpoint too, or the MCP subprocess gets an engine
        // it can't reach anything with.
        let lite = Db::from_parts(
            Engine::Sqlite,
            String::new(),
            0,
            String::new(),
            String::new(),
            "/data/app.db".into(),
        );
        assert_eq!(lite.parts().4, "/data/app.db");
    }

    fn s(x: &str) -> String {
        x.to_string()
    }

    /// A plain introspected column, for the grouping tests.
    fn cr(table: &str, name: &str, ty: &str, nullable: bool, pk: bool) -> ColRow {
        ColRow {
            table: s(table),
            column: ColumnInfo {
                name: s(name),
                type_name: s(ty),
                nullable,
                primary_key: pk,
                ..Default::default()
            },
        }
    }

    /// One key column of an index, as a fetch produces it (`non_unique` is the
    /// catalogue's sense: 1 means not unique).
    ///
    /// **`cr` and `ir` stay here because `assemble_schema` does**, and it does
    /// because `pg.rs` calls it: a test for a function two engines share belongs
    /// beside the function, not in one engine's module, where the next reader
    /// would take it for MySQL's. They travelled to `mysql.rs` with the
    /// introspection and came back; the compiler is what noticed, by reporting
    /// them unused at both ends. Only `s` is genuinely wanted in both places,
    /// and a four-line `to_string` wrapper is cheaper twice than as API.
    fn ir(table: &str, index: &str, non_unique: i64, col: &str) -> IdxRow {
        IdxRow {
            table: s(table),
            index: s(index),
            unique: non_unique == 0,
            column: schemaic_core::schema::IndexColumn::plain(col),
            method: None,
            predicate: None,
            lossy: false,
            create_sql: None,
            clustered: None,
            included: false,
        }
    }

    /// Rows `(namespace, table, name)` in the order the catalogue sorts them.
    fn keyed(rows: &[(&str, &str, &str)]) -> Vec<((String, String), String)> {
        rows.iter()
            .map(|(ns, t, n)| ((ns.to_string(), t.to_string()), n.to_string()))
            .collect()
    }

    /// The schema folds hand each table its checks and triggers out of these
    /// groups, and the catalogue query's `ORDER BY … conname` / `tgname` is the
    /// only thing ordering them — so a group must keep arrival order, even when
    /// another key's rows arrive between two of its own.
    #[test]
    fn group_by_keeps_arrival_order_within_a_key() {
        let groups = group_by(keyed(&[
            ("public", "orders", "b_check"),
            ("public", "items", "x_check"),
            ("public", "orders", "a_check"),
        ]));
        assert_eq!(
            groups[&("public".into(), "orders".into())],
            vec!["b_check".to_string(), "a_check".to_string()],
        );
        assert_eq!(
            groups[&("public".into(), "items".into())],
            vec!["x_check".to_string()],
        );
    }

    /// The collision every namespace rule has to survive: `public.orders` and
    /// `sales.orders` are two tables, and one's checks must not reach the other.
    #[test]
    fn group_by_keeps_same_named_tables_in_two_schemas_apart() {
        let groups = group_by(keyed(&[
            ("public", "orders", "public_check"),
            ("sales", "orders", "sales_check"),
        ]));
        assert_eq!(groups.len(), 2);
        assert_eq!(
            groups[&("sales".into(), "orders".into())],
            vec!["sales_check".to_string()],
        );
    }

    /// A table with no rows has no entry — callers read it as an empty list.
    #[test]
    fn group_by_of_nothing_is_empty() {
        let groups: HashMap<(String, String), Vec<String>> = group_by(Vec::new());
        assert!(groups.is_empty());
    }

    #[test]
    fn assemble_schema_groups_columns_and_flags_pk() {
        let tables = [(s("users"), s("BASE TABLE"))];
        let cols = [
            cr("users", "id", "int", false, true),
            cr("users", "email", "varchar(255)", true, false),
        ];
        let schema = assemble_schema(None, &tables, &cols, &[], &[], &[]);
        assert_eq!(schema.tables.len(), 1);
        let t = &schema.tables[0];
        assert!(!t.is_view);
        assert_eq!(t.columns.len(), 2);
        assert!(t.columns[0].primary_key);
        assert!(!t.columns[0].nullable); // IS_NULLABLE = "NO"
        assert!(!t.columns[1].primary_key);
        assert!(t.columns[1].nullable); // "YES"
    }

    #[test]
    fn assemble_schema_stamps_the_namespace_on_every_table() {
        let tables = [(s("orders"), s("BASE TABLE")), (s("v"), s("VIEW"))];
        // MySQL: no namespace level at all.
        let mysql = assemble_schema(None, &tables, &[], &[], &[], &[]);
        assert!(mysql.tables.iter().all(|t| t.schema.is_none()));
        // Postgres: every table in the batch belongs to the one namespace it was
        // fetched for — views included.
        let pg = assemble_schema(Some("sales"), &tables, &[], &[], &[], &[]);
        assert!(
            pg.tables
                .iter()
                .all(|t| t.schema.as_deref() == Some("sales"))
        );
    }

    #[test]
    fn assemble_schema_folds_composite_index_in_order() {
        let tables = [(s("t"), s("BASE TABLE"))];
        // Two rows for the same index name → one IndexInfo, columns in row order.
        let idx = [
            ir("t", "idx_ab", 1, "a"),
            ir("t", "idx_ab", 1, "b"),
            ir("t", "PRIMARY", 0, "id"),
        ];
        let schema = assemble_schema(None, &tables, &[], &[], &idx, &[]);
        let t = &schema.tables[0];
        assert_eq!(t.indexes.len(), 2);
        let ab = t.indexes.iter().find(|i| i.name == "idx_ab").unwrap();
        assert_eq!(ab.column_names().collect::<Vec<_>>(), vec!["a", "b"]);
        assert!(!ab.unique); // NON_UNIQUE = 1
        let pk = t.indexes.iter().find(|i| i.name == "PRIMARY").unwrap();
        assert!(pk.unique); // NON_UNIQUE = 0
        assert!(pk.is_primary());
    }

    /// **An included column's row joins the include list, not the key** — in
    /// arrival order, the readers sorting key rows first. Folded into the key,
    /// a covering index `(a) INCLUDE (b)` would read as `(a, b)`: a different
    /// index, which a rebuild or an edit would then create.
    #[test]
    fn assemble_schema_folds_included_columns_apart_from_the_key() {
        let tables = [(s("t"), s("BASE TABLE"))];
        let included = |col: &str| IdxRow {
            included: true,
            ..ir("t", "ix_cover", 1, col)
        };
        let idx = [ir("t", "ix_cover", 1, "a"), included("c"), included("b")];
        let schema = assemble_schema(None, &tables, &[], &[], &idx, &[]);
        let ix = &schema.tables[0].indexes[0];
        assert_eq!(ix.column_names().collect::<Vec<_>>(), vec!["a"]);
        assert_eq!(ix.include, vec!["c".to_string(), "b".to_string()]);
    }

    #[test]
    fn assemble_schema_flags_foreign_index_by_columns_not_name() {
        let tables = [(s("orders"), s("BASE TABLE"))];
        // The FK's backing index is named after the column (`customerNumber`), not
        // the constraint (`orders_ibfk_1`) — the classicmodels case. Matching by
        // name misses it; matching by columns flags it.
        let idx = [
            ir("orders", "customerNumber", 1, "customerNumber"),
            ir("orders", "idx_plain", 1, "total"),
        ];
        let fks = [(
            s("orders"),
            s("orders_ibfk_1"),
            s("customerNumber"),
            Some(s("shop")),
            Some(s("customers")),
            Some(s("customerNumber")),
        )];
        let schema = assemble_schema(None, &tables, &[], &fks, &idx, &[]);
        let t = &schema.tables[0];
        assert!(
            t.indexes
                .iter()
                .find(|i| i.name == "customerNumber")
                .unwrap()
                .foreign,
            "FK-backing index flagged FOREIGN by columns despite name != constraint"
        );
        assert!(
            !t.indexes
                .iter()
                .find(|i| i.name == "idx_plain")
                .unwrap()
                .foreign
        );
    }

    #[test]
    fn assemble_schema_builds_foreign_keys_with_targets() {
        let tables = [(s("orders"), s("BASE TABLE"))];
        // One single-column FK and one composite FK (two ordered rows).
        let fks = [
            (
                s("orders"),
                s("fk_customer"),
                s("customer_id"),
                Some(s("shop")),
                Some(s("customers")),
                Some(s("id")),
            ),
            (
                s("orders"),
                s("fk_line"),
                s("order_id"),
                Some(s("shop")),
                Some(s("lines")),
                Some(s("order_id")),
            ),
            (
                s("orders"),
                s("fk_line"),
                s("line_no"),
                Some(s("shop")),
                Some(s("lines")),
                Some(s("no")),
            ),
        ];
        let schema = assemble_schema(None, &tables, &[], &fks, &[], &[]);
        let t = &schema.tables[0];
        assert_eq!(t.foreign_keys.len(), 2);

        let single = t.fk_for_column("customer_id").unwrap();
        assert_eq!(single.ref_table, "customers");
        assert_eq!(single.ref_schema.as_deref(), Some("shop"));
        assert_eq!(single.ref_columns, vec!["id".to_string()]);

        // Composite FK: both columns fold into one FK, in ORDINAL_POSITION order.
        let composite = t.fk_for_column("line_no").unwrap();
        assert_eq!(composite.ref_table, "lines");
        assert_eq!(
            composite.columns,
            vec!["order_id".to_string(), "line_no".to_string()]
        );
        assert_eq!(
            composite.ref_columns,
            vec!["order_id".to_string(), "no".to_string()]
        );
    }

    #[test]
    fn assemble_schema_marks_views_and_attaches_definition() {
        let tables = [(s("v"), s("VIEW")), (s("base"), s("BASE TABLE"))];
        let views = [(s("v"), s("SELECT 1"))];
        let schema = assemble_schema(None, &tables, &[], &[], &[], &views);
        let v = schema.tables.iter().find(|t| t.name == "v").unwrap();
        assert!(v.is_view);
        assert_eq!(v.view_definition.as_deref(), Some("SELECT 1"));
        let base = schema.tables.iter().find(|t| t.name == "base").unwrap();
        assert!(!base.is_view);
        assert!(base.view_definition.is_none());
    }

    #[test]
    fn assemble_schema_drops_rows_for_unknown_tables() {
        let tables = [(s("known"), s("BASE TABLE"))];
        // Column/index rows referencing a table absent from `tables` are ignored.
        let cols = [cr("ghost", "x", "int", false, true)];
        let idx = [ir("ghost", "idx", 1, "x")];
        let schema = assemble_schema(None, &tables, &cols, &[], &idx, &[]);
        assert_eq!(schema.tables.len(), 1);
        assert!(schema.tables[0].columns.is_empty());
        assert!(schema.tables[0].indexes.is_empty());
    }

    #[test]
    fn assemble_schema_empty_view_definition_stays_none() {
        // A view whose VIEW_DEFINITION came back empty (e.g. privileges) → None,
        // so create_ddl falls back to its placeholder.
        let tables = [(s("v"), s("VIEW"))];
        let views = [(s("v"), s(""))];
        let schema = assemble_schema(None, &tables, &[], &[], &[], &views);
        assert!(schema.tables[0].view_definition.is_none());
    }

    #[test]
    fn lock_wait_sql_bounds_the_wait_on_both_engines() {
        assert_eq!(
            lock_wait_sql(Engine::MySql),
            "SET SESSION lock_wait_timeout = 10"
        );
        assert_eq!(lock_wait_sql(Engine::Postgres), "SET lock_timeout = '10s'");
    }

    #[test]
    fn a_successful_plan_changed_the_schema() {
        assert!(ddl_changed_schema(&Ok(())));
    }

    #[test]
    fn a_half_applied_mysql_plan_changed_the_schema() {
        // The whole reason `applied` exists: statement 2 failed, statement 1 is
        // in effect and cannot be rolled back, so the introspected model is now
        // wrong and the caller must re-read it.
        let err = DdlError {
            cause: DdlCause::Server("Duplicate key name 'ix'".to_string()),
            at: 1,
            applied: 1,
        };
        assert!(ddl_changed_schema(&Err(err)));
    }

    #[test]
    fn a_plan_that_failed_on_its_first_statement_changed_nothing() {
        // Also PostgreSQL's every failure — the transaction rolled the plan back,
        // so `applied` is 0 whichever statement failed.
        let err = DdlError {
            cause: DdlCause::Server("syntax error".to_string()),
            at: 3,
            applied: 0,
        };
        assert!(!ddl_changed_schema(&Err(err)));
    }
}
