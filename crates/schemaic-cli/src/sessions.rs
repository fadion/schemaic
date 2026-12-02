//! `schemaic sessions` and `schemaic kill` — the server's sessions as rows,
//! and what a kill is refused for. Pure over what `schemaic-db` already
//! fetches for the app's *Server activity* ([`schemaic_core::activity`]), so
//! the decisions are tested without a server.
//!
//! **There is no MCP twin, deliberately.** The agent is told to send the user
//! to *Server activity* to end a session; only a person at a command line,
//! saying `--yes`, ends one from here.

use schemaic_core::activity::{
    KillKind, MAX_SESSIONS, SessionInfo, SessionState, kill_confirm, read_only_refusal,
    supports_activity, supports_kill_kind,
};
use schemaic_core::intel::SqlDialect;
use schemaic_core::model::{ResultSet, Value};

use crate::perf::{col, opt_text, text};

/// `sessions`' rows, in Server Activity's order ([`activity::prepare`] has
/// run): the id `kill` takes, the state, who and where, how long in that
/// state, who it waits for and who waits for it, and the statement it is
/// running — **running**, so an idle session's last statement is not shown as
/// though it were live ([`SessionInfo::running_sql`]).
///
/// [`activity::prepare`]: schemaic_core::activity::prepare
pub fn sessions_result(sessions: &[SessionInfo]) -> ResultSet {
    let ids = |v: &[i64]| v.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");
    ResultSet::from_rows(
        vec![
            col("id", "BIGINT"),
            col("state", "TEXT"),
            col("who", "TEXT"),
            col("database", "TEXT"),
            col("seconds", "BIGINT"),
            col("blocked_by", "TEXT"),
            col("blocks", "TEXT"),
            col("statement", "TEXT"),
        ],
        sessions
            .iter()
            .map(|s| {
                vec![
                    Value::Int(s.id),
                    text(s.state.label()),
                    text(s.who()),
                    opt_text(s.database.as_deref()),
                    // Whole seconds: a fraction adds nothing to "how long has
                    // this been sitting there", and `None` stays unknown.
                    s.seconds
                        .map_or(Value::Null, |f| Value::Int(f.max(0.0).round() as i64)),
                    text(ids(&s.blocked_by)),
                    text(ids(&s.blocks)),
                    opt_text(s.running_sql()),
                ]
            })
            .collect(),
    )
}

/// Why `sessions` (and `kill`) will not run, said before anything is dialled
/// (exit 2): an engine with no server sessions
/// ([`schemaic_core::activity::supports_activity`]). Pure.
pub fn sessions_refusal(dialect: SqlDialect) -> Option<&'static str> {
    (!supports_activity(dialect)).then_some("this engine has no server sessions")
}

/// Why `kill` stops before anything is dialled: the sentence for stderr, the
/// exit, and the hint that follows it, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KillStop {
    pub why: String,
    pub exit: crate::run::Exit,
    pub hint: Option<&'static str>,
}

/// **`kill`'s guard, in its order, before anything is dialled** — an engine
/// with no server sessions, then a kind of kill it lacks (both exit 2: the
/// command cannot mean anything here), then a read-only connection, refused
/// whatever `--yes` says, then the question `--yes` answers (both exit 3).
/// `read_only` is the connection's flag or `--read-only`. Pure.
pub fn kill_gate(
    dialect: SqlDialect,
    kind: KillKind,
    id: i64,
    read_only: bool,
    yes: bool,
) -> Result<(), KillStop> {
    use crate::run::Exit;
    let stop = |why: String, exit, hint| Err(KillStop { why, exit, hint });
    if let Some(why) = sessions_refusal(dialect) {
        return stop(why.into(), Exit::Usage, None);
    }
    if !supports_kill_kind(dialect, kind) {
        return stop(KIND_REFUSAL.into(), Exit::Usage, None);
    }
    if read_only {
        return stop(
            format!("refused: {}", read_only_refusal(kind)),
            Exit::Refused,
            None,
        );
    }
    if !yes {
        return stop(
            format!("refused: {}", kill_question(kind, id, dialect)),
            Exit::Refused,
            Some("add --yes to go ahead"),
        );
    }
    Ok(())
}

const KIND_REFUSAL: &str = "this engine cannot cancel a statement and keep its session; \
                            leave out --query to end the session";

/// Why `kill` will not run, once the server's list is read: the kind is not
/// one this engine has, there is no such session, or a cancel was asked of a
/// session running nothing. `None` lets it through. Pure.
///
/// **`truncated` is the list having been cut** at [`MAX_SESSIONS`], and then
/// an id missing from it proves nothing. Ending such a session is let through
/// — the server refuses an id that is not there itself (MySQL's 1094, SQL
/// Server's "not an active process ID", PostgreSQL's `false`, read by
/// `activity::kill_verdict`). A cancel is refused, since its one check — that
/// a statement is in flight — needs the row, and the server accepts a cancel
/// of an idle session and does nothing.
pub fn kill_refusal(
    dialect: SqlDialect,
    kind: KillKind,
    id: i64,
    sessions: &[SessionInfo],
    truncated: bool,
) -> Option<String> {
    if !supports_kill_kind(dialect, kind) {
        return Some(KIND_REFUSAL.to_string());
    }
    let Some(s) = sessions.iter().find(|s| s.id == id) else {
        return match (truncated, kind) {
            (false, _) => Some(format!(
                "no session {id} on this server; `schemaic sessions` lists them"
            )),
            (true, KillKind::Session) => None,
            (true, KillKind::Query) => Some(format!(
                "session {id} is not among the first {MAX_SESSIONS} sessions the server \
                 listed, and there are more, so whether it is running a statement could \
                 not be checked; leave out --query to end the session, or cancel it from \
                 Server activity"
            )),
        };
    };
    // The panel's own rule (`KillKind::applies_to`): the server accepts a
    // cancel for a session with no statement in flight and does nothing, and
    // `kill` would then report a cancel that never happened.
    if !kind.applies_to(s) {
        return Some(format!(
            "session {id} is not running a statement, so there is nothing to cancel; \
             leave out --query to end the session"
        ));
    }
    None
}

/// What `kill` without `--yes` says: the panel's own confirm
/// ([`kill_confirm`]) for a session known only by its id — which, unlike the
/// panel, it is asked before anything is dialled, so nothing about the session
/// is known yet. Pure.
pub fn kill_question(kind: KillKind, id: i64, dialect: SqlDialect) -> String {
    let unknown = SessionInfo {
        id,
        user: String::new(),
        client: None,
        database: None,
        state: SessionState::Running,
        sql: None,
        seconds: None,
        blocked_by: Vec::new(),
        blocks: Vec::new(),
    };
    kill_confirm(kind, &unknown, dialect, None).1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: i64, state: SessionState, sql: Option<&str>) -> SessionInfo {
        SessionInfo {
            id,
            user: "app".to_string(),
            client: Some("10.0.0.5".to_string()),
            database: Some("shop".to_string()),
            state,
            sql: sql.map(str::to_string),
            seconds: Some(12.6),
            blocked_by: vec![],
            blocks: vec![],
        }
    }

    #[test]
    fn a_session_row_shows_only_a_statement_that_is_running() {
        let mut waiting = session(7, SessionState::Blocked, Some("UPDATE t SET a = 1"));
        waiting.blocked_by = vec![3, 4];
        let rs = sessions_result(&[
            waiting,
            session(3, SessionState::IdleInTx, Some("SELECT 1")),
        ]);
        let csv = crate::format::render_rows(&rs, crate::format::Format::Csv);
        assert!(
            csv.contains("7,Blocked,app@10.0.0.5,shop,13,\"3, 4\",\"\",UPDATE t SET a = 1"),
            "{csv}"
        );
        assert!(
            !csv.contains("SELECT 1"),
            "an idle session's last statement: {csv}"
        );
    }

    /// The question names the session and says what is lost, in the
    /// engine's terms: a PostgreSQL cancel leaves the transaction unusable.
    #[test]
    fn the_kill_question_is_the_panels_confirm_for_a_session_known_by_id() {
        let ended = kill_question(KillKind::Session, 42, SqlDialect::MySql);
        assert!(ended.contains("session 42"), "{ended}");
        assert!(ended.contains("rolled back"), "{ended}");
        let cancel = kill_question(KillKind::Query, 42, SqlDialect::Postgres);
        assert_eq!(
            cancel,
            kill_confirm(
                KillKind::Query,
                &SessionInfo {
                    id: 42,
                    user: String::new(),
                    client: None,
                    database: None,
                    state: SessionState::Running,
                    sql: None,
                    seconds: None,
                    blocked_by: vec![],
                    blocks: vec![],
                },
                SqlDialect::Postgres,
                None
            )
            .1
        );
    }

    #[test]
    fn kill_refuses_a_kind_the_engine_lacks_and_a_session_that_is_not_there() {
        let list = [session(7, SessionState::Running, Some("SELECT 1"))];
        assert!(kill_refusal(SqlDialect::MySql, KillKind::Query, 7, &list, false).is_none());
        assert!(kill_refusal(SqlDialect::MySql, KillKind::Session, 7, &list, false).is_none());
        assert!(
            kill_refusal(SqlDialect::MsSql, KillKind::Query, 7, &list, false)
                .unwrap()
                .contains("--query")
        );
        assert!(kill_refusal(SqlDialect::MsSql, KillKind::Session, 7, &list, false).is_none());
        // A cancel needs a statement in flight: the server accepts one for an
        // idle session and does nothing, which `kill` would report as done.
        let idle = [session(9, SessionState::IdleInTx, Some("SELECT 1"))];
        assert!(
            kill_refusal(SqlDialect::Postgres, KillKind::Query, 9, &idle, false)
                .unwrap()
                .contains("not running a statement")
        );
        assert!(kill_refusal(SqlDialect::Postgres, KillKind::Session, 9, &idle, false).is_none());
        assert!(
            kill_refusal(SqlDialect::Postgres, KillKind::Session, 8, &list, false)
                .unwrap()
                .contains("no session 8")
        );
    }

    /// **A cut list proves nothing about an id it does not hold.** Past the
    /// first 500 a live session was refused as "no session N on this server".
    /// Ending one is left to the server, which refuses an id that is not there
    /// itself; a cancel cannot be, since the server accepts one for an idle
    /// session and does nothing — so it is refused, saying why.
    #[test]
    fn an_id_past_the_cut_is_not_called_absent() {
        let list = [session(7, SessionState::Running, Some("SELECT 1"))];
        for d in [SqlDialect::MySql, SqlDialect::Postgres, SqlDialect::MsSql] {
            assert_eq!(
                kill_refusal(d, KillKind::Session, 91234, &list, true),
                None,
                "{d:?}"
            );
        }
        let cancel = kill_refusal(SqlDialect::Postgres, KillKind::Query, 91234, &list, true)
            .expect("a cancel cannot be checked");
        assert!(!cancel.contains("no session"), "{cancel}");
        assert!(cancel.contains("first 500"), "{cancel}");
        // An id the cut list does hold is still judged by its row.
        let idle = [session(9, SessionState::IdleInTx, None)];
        assert!(
            kill_refusal(SqlDialect::Postgres, KillKind::Query, 9, &idle, true)
                .unwrap()
                .contains("not running a statement")
        );
    }

    /// `sessions` on a file engine is exit 2 before anything is dialled.
    #[test]
    fn only_a_server_has_sessions() {
        for d in [SqlDialect::MySql, SqlDialect::Postgres, SqlDialect::MsSql] {
            assert_eq!(sessions_refusal(d), None, "{d:?}");
        }
        for d in [SqlDialect::Sqlite, SqlDialect::DuckDb] {
            assert_eq!(
                sessions_refusal(d),
                Some("this engine has no server sessions")
            );
        }
    }

    /// **The order before anything is dialled is the contract**: an engine
    /// with no sessions, then a kind it lacks (exit 2), then a read-only
    /// connection — which `--yes` does not answer — then the question (exit 3).
    #[test]
    fn the_kill_gate_refuses_in_its_order_before_dialling() {
        use crate::run::Exit;
        let gate = |d, kind, read_only, yes| kill_gate(d, kind, 42, read_only, yes);
        let s = KillKind::Session;
        let q = KillKind::Query;
        assert_eq!(gate(SqlDialect::MySql, s, false, true), Ok(()));
        assert_eq!(
            gate(SqlDialect::Sqlite, s, true, false).unwrap_err().exit,
            Exit::Usage
        );
        assert_eq!(
            gate(SqlDialect::DuckDb, q, false, true).unwrap_err().exit,
            Exit::Usage
        );
        let kind = gate(SqlDialect::MsSql, q, true, false).unwrap_err();
        assert_eq!(kind.exit, Exit::Usage);
        assert!(kind.why.contains("--query"), "{}", kind.why);
        let ro = gate(SqlDialect::Postgres, s, true, true).unwrap_err();
        assert_eq!(ro.exit, Exit::Refused);
        assert_eq!(ro.hint, None, "--yes cannot answer a read-only connection");
        // Both failing: the refusal, not the question --yes would answer.
        let both = gate(SqlDialect::Postgres, s, true, false).unwrap_err();
        assert_eq!(both, ro);
        let ask = gate(SqlDialect::Postgres, s, false, false).unwrap_err();
        assert_eq!(ask.exit, Exit::Refused);
        assert!(ask.why.contains("session 42"), "{}", ask.why);
        assert_eq!(ask.hint, Some("add --yes to go ahead"));
    }
}
