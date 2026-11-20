//! `schemaic sessions` and `schemaic kill` — the server's sessions as rows,
//! and what a kill is refused for. Pure over what `schemaic-db` already
//! fetches for the app's *Server activity* ([`schemaic_core::activity`]), so
//! the decisions are tested without a server.
//!
//! **There is no MCP twin, deliberately.** The agent is told to send the user
//! to *Server activity* to end a session; only a person at a command line,
//! saying `--yes`, ends one from here.

use schemaic_core::activity::{
    KillKind, SessionInfo, SessionState, kill_confirm, supports_kill_kind,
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

/// Why `kill` will not run: the kind is not one this engine has, there is no
/// such session, or a cancel was asked of a session running nothing. `None`
/// lets it through. Pure.
pub fn kill_refusal(
    dialect: SqlDialect,
    kind: KillKind,
    id: i64,
    sessions: &[SessionInfo],
) -> Option<String> {
    if !supports_kill_kind(dialect, kind) {
        return Some(
            "this engine cannot cancel a statement and keep its session; \
             leave out --query to end the session"
                .to_string(),
        );
    }
    let Some(s) = sessions.iter().find(|s| s.id == id) else {
        return Some(format!(
            "no session {id} on this server; `schemaic sessions` lists them"
        ));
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
        assert!(kill_refusal(SqlDialect::MySql, KillKind::Query, 7, &list).is_none());
        assert!(kill_refusal(SqlDialect::MySql, KillKind::Session, 7, &list).is_none());
        assert!(
            kill_refusal(SqlDialect::MsSql, KillKind::Query, 7, &list)
                .unwrap()
                .contains("--query")
        );
        assert!(kill_refusal(SqlDialect::MsSql, KillKind::Session, 7, &list).is_none());
        // A cancel needs a statement in flight: the server accepts one for an
        // idle session and does nothing, which `kill` would report as done.
        let idle = [session(9, SessionState::IdleInTx, Some("SELECT 1"))];
        assert!(
            kill_refusal(SqlDialect::Postgres, KillKind::Query, 9, &idle)
                .unwrap()
                .contains("not running a statement")
        );
        assert!(kill_refusal(SqlDialect::Postgres, KillKind::Session, 9, &idle).is_none());
        assert!(
            kill_refusal(SqlDialect::Postgres, KillKind::Session, 8, &list)
                .unwrap()
                .contains("no session 8")
        );
    }
}
