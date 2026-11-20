# `cli/sessions.rs`

`cli/sessions.rs` — `schemaic sessions` and `schemaic kill`: the server's sessions as rows, and
what a kill is refused for, over what `schemaic-db` already fetches for the app's *Server
activity* panel (`core/activity.md`). Like `cli/admin.rs` it reads nothing itself — the runners
are `run.rs`'s (`cli/run.md`) — and what is decided here is pure, so it is tested without a
server. **There is no MCP twin, deliberately**: the `current_locks` tool's description sends the
model to the user and the panel's *Kill session* (`cli/mcp.md`), and only a person at a command
line, saying `--yes`, ends a session from this crate.
**`sessions_result(sessions)` is one row per session, in the panel's order** — `activity::prepare`
has run in `run.rs`'s `read_sessions` — with `id`, the number `kill` takes; `state`,
`SessionState::label`'s word (`Running`, `Blocked`, `Idle in txn`, `Idle`); `who`,
`SessionInfo::who` (`user@host`, whichever half the server gave, or an em dash for neither);
`database`, `NULL` where there is none; `seconds`; `blocked_by` and `blocks` as comma-separated
ids; and `statement`. **`seconds` is whole** — the engine's figure rounded, a negative held at
zero — since a fraction adds nothing to "how long has this been sitting there", and `NULL` where
the engine did not say, never a substitute, `age`'s rule (`core/activity.md`). **`statement` is
`SessionInfo::running_sql`, not `sql`**: `pg_stat_activity.query` keeps an idle or
idle-in-transaction backend's last statement indefinitely, and a row printing it reads as though
that statement were still running — on exactly the rows a lock wait points at, the
idle-in-transaction holders (`a_session_row_shows_only_a_statement_that_is_running`, which holds
a `Blocked` session's statement in and an `Idle in txn` one's out). The cells are `cli/perf.rs`'s
`col`, `text` and `opt_text`.
**`kill_refusal(dialect, kind, id, sessions)` says why `kill` will not run, or `None`.** The kind
is one the engine lacks — `activity::supports_kill_kind`, which says no to `--query` on SQL Server,
where no statement cancels another session's request and leaves it standing (`db/mssql.md`) — and
the sentence says to leave `--query` out; or the id is not in `sessions`, "no session N on this
server", pointing at `schemaic sessions`; or **a cancel is asked of a session with no statement in
flight**, `KillKind::applies_to`, the panel's own rule — the server accepts such a cancel and does
nothing, and `kill` would then report one that never happened
(`kill_refuses_a_kind_the_engine_lacks_and_a_session_that_is_not_there`). `run.rs` asks the
capability itself before dialling, borrowing this function's sentence with an empty list, and
asks the whole of it after reading the live list. **The list check catches an id that has gone,
not one the server has since handed to another connection** — PostgreSQL and SQL Server both
reuse ids (`core/activity.md`) — so the id stays the caller's word.
**`kill_question(kind, id, dialect)` is what `kill` without `--yes` says**: `activity::kill_confirm`'s
body for a `SessionInfo` carrying nothing but the id, since the question is asked before anything
is dialled and nothing else about the session is known. `kill_confirm` names such a session as
`session N` rather than through `who()`'s em dash, and its `ours` is `None`, a command line having
no Manual tab whose session it could be. It is the panel's sentence rather than a second one, so
it says what is lost in the engine's terms — a session's end rolls its transaction back, and a
PostgreSQL cancel leaves the transaction aborted
(`the_kill_question_is_the_panels_confirm_for_a_session_known_by_id`).
