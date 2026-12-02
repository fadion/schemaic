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
**`sessions_refusal(dialect)` is "this engine has no server sessions" where
`activity::supports_activity` is false, else `None`** — SQLite and DuckDB — and is asked before
anything is dialled, exit 2, by `run.rs`'s `no_sessions_refusal` for `sessions` and as
`kill_gate`'s first rung, so the two commands refuse a file engine in one sentence
(`only_a_server_has_sessions`). It was inline in `run.rs` until the R2-L6-01 finding.
**`kill_gate(dialect, kind, id, read_only, yes)` is `kill`'s guard before anything is dialled,
in its order** — an engine with no server sessions (`sessions_refusal`), then a kind
the engine lacks (both `Exit::Usage`: the command cannot mean anything there), then a read-only
connection, `read_only` being the saved flag or `--read-only` (`Exit::Refused`, no hint), then no
`--yes`, `kill_question`'s sentence with the hint "add --yes to go ahead" (`Exit::Refused`). It
returns a `KillStop { why, exit, hint }` that `run.rs` prints and exits with, and is pure so the
order can be held by a test: the ladder was inline `if`s in `run::kill` before the S2-L6-01
finding, with nothing pinning it. **The read-only refusal must stay above the question** — a
read-only connection without `--yes` is told it is refused, not asked a question whose answer
would not help, which is `exec`'s rule that `--yes` answers a question and never a refusal
(`the_kill_gate_refuses_in_its_order_before_dialling`, which asserts that case equal to the
read-only refusal with `--yes`).
**`kill_refusal(dialect, kind, id, sessions, truncated)` says why `kill` will not run once the
live list is read, or `None`.** The kind is one the engine lacks — `activity::supports_kill_kind`,
which says no to `--query` on SQL Server, where no statement cancels another session's request and
leaves it standing (`db/mssql.md`) — and the sentence says to leave `--query` out (the same
`KIND_REFUSAL` text `kill_gate` gives before dialling); or the id is not in `sessions`, "no session
N on this server", pointing at `schemaic sessions`; or **a cancel is asked of a session with no
statement in flight**, `KillKind::applies_to`, the panel's own rule — the server accepts such a
cancel and does nothing, and `kill` would then report one that never happened
(`kill_refuses_a_kind_the_engine_lacks_and_a_session_that_is_not_there`). **`truncated` is the list
having been cut at `activity::MAX_SESSIONS`, and then an id it does not hold proves nothing.**
`kill` used to discard the flag `read_sessions` returns and called a live session past the first
500 "no session N on this server" (S2-L1-03). With a cut list, ending a session is let through,
the server being the judge of an id that is not there — MySQL's 1094, SQL Server's "not an active
process ID", PostgreSQL's `false` read by `activity::kill_verdict` — and `--query` is refused with
a sentence saying the id is not among the first 500 and whether it is running a statement could
not be checked, sending the user to leave out `--query` or cancel from *Server activity*: a
cancel's one check needs the row, and the server accepts a cancel of an idle session silently. An
id the cut list does hold is still judged by its row, and an uncut list keeps "no session N"
(`an_id_past_the_cut_is_not_called_absent`). **The list check catches an id that has gone, not
one the server has since handed to another connection** — PostgreSQL and SQL Server both reuse ids
(`core/activity.md`) — so the id stays the caller's word.
**`kill_question(kind, id, dialect)` is what `kill` without `--yes` says**: `activity::kill_confirm`'s
body for a `SessionInfo` carrying nothing but the id, since the question is asked before anything
is dialled and nothing else about the session is known. `kill_confirm` names such a session as
`session N` rather than through `who()`'s em dash, and its `ours` is `None`, a command line having
no Manual tab whose session it could be. It is the panel's sentence rather than a second one, so
it says what is lost in the engine's terms — a session's end rolls its transaction back, and a
PostgreSQL cancel leaves the transaction aborted
(`the_kill_question_is_the_panels_confirm_for_a_session_known_by_id`).
