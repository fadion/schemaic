//! `schemaic vars`, `users` and `grants` — the server's settings and its
//! accounts, as rows. Pure over what `schemaic-db` already fetches for the
//! app's *Server variables* viewer and its account browser
//! ([`schemaic_core::server_vars`], [`schemaic_core::users`]): the decisions
//! here are which rows a pattern keeps and how an account is named, so they
//! are tested without a server.
//!
//! **Read-only by design.** Granting and revoking would go through `run_ddl`
//! and its preview, which has no headless form yet; nothing here writes.

use schemaic_core::model::ResultSet;
use schemaic_core::server_vars::{ServerVar, var_matches};
use schemaic_core::users::{Grants, Principal, PrincipalKind};

use crate::perf::{col, opt_text, text};

/// Why `vars` will not run, said before anything is dialled (exit 2):
/// `--status` on an engine with no status list
/// ([`schemaic_core::server_vars::supports_status`]). Pure.
pub fn vars_refusal(
    dialect: schemaic_core::intel::SqlDialect,
    status: bool,
) -> Option<&'static str> {
    (status && !schemaic_core::server_vars::supports_status(dialect))
        .then_some("only MySQL and MariaDB keep a status list; leave out --status for the settings")
}

/// Why `users` and `grants` will not run, said before anything is dialled
/// (exit 2): an engine with no accounts
/// ([`schemaic_core::users::supports_users`]). Pure.
pub fn accounts_refusal(dialect: schemaic_core::intel::SqlDialect) -> Option<&'static str> {
    (!schemaic_core::users::supports_users(dialect))
        .then_some("this engine has no accounts: whoever can open the file can do anything to it")
}

/// The settings matching `pattern` — [`var_matches`], the viewer's own search:
/// a case-insensitive substring of the name, the value or the description.
/// `None` keeps them all.
pub fn vars_result(vars: &[ServerVar], pattern: Option<&str>) -> ResultSet {
    ResultSet::from_rows(
        vec![
            col("name", "TEXT"),
            col("value", "TEXT"),
            col("description", "TEXT"),
        ],
        vars.iter()
            .filter(|v| pattern.is_none_or(|p| var_matches(v, p)))
            .map(|v| {
                vec![
                    text(v.name.clone()),
                    text(v.value.clone()),
                    opt_text(v.detail.as_deref()),
                ]
            })
            .collect(),
    )
}

/// What a kind of account is called on a row — the browser's word, lower case
/// as every other value the CLI prints is.
fn kind_word(k: PrincipalKind) -> &'static str {
    match k {
        PrincipalKind::User => "user",
        PrincipalKind::Role => "role",
        PrincipalKind::Login => "login",
    }
}

/// The accounts, in the browser's order: name (`app@%` on MySQL, where the
/// host is half the account), kind, whether the server owns it, and what the
/// engine says about it as `label: value` pairs.
pub fn users_result(list: &[Principal]) -> ResultSet {
    ResultSet::from_rows(
        vec![
            col("account", "TEXT"),
            col("kind", "TEXT"),
            col("system", "TEXT"),
            col("attributes", "TEXT"),
        ],
        list.iter()
            .map(|p| {
                let attributes = p
                    .attributes
                    .iter()
                    .map(|a| format!("{}: {}", a.label(), a.value()))
                    .collect::<Vec<_>>()
                    .join("; ");
                vec![
                    text(p.display()),
                    text(kind_word(p.kind)),
                    text(if p.system { "yes" } else { "no" }),
                    text(attributes),
                ]
            })
            .collect(),
    )
}

/// Which accounts `grants` reads: those `who` names, or with no name every
/// account the server does not own.
///
/// A name matches an account's display (`app@%`) exactly, or its bare name —
/// so `grants app` on MySQL answers for `app@%` and `app@localhost` both,
/// which are two accounts with two sets of privileges. `Err` is the sentence
/// for a name that matches nothing.
pub fn grant_subjects<'a>(
    list: &'a [Principal],
    who: Option<&str>,
) -> Result<Vec<&'a Principal>, String> {
    let Some(who) = who else {
        return Ok(list.iter().filter(|p| !p.system).collect());
    };
    let exact: Vec<_> = list.iter().filter(|p| p.display() == who).collect();
    if !exact.is_empty() {
        return Ok(exact);
    }
    let by_name: Vec<_> = list.iter().filter(|p| p.name == who).collect();
    if by_name.is_empty() {
        Err(format!(
            "no account named '{who}'; `schemaic users` lists them"
        ))
    } else {
        Ok(by_name)
    }
}

/// `grants`' rows: one per statement, each with the account it is for.
pub fn grants_result(grants: &[(&Principal, Grants)]) -> ResultSet {
    ResultSet::from_rows(
        vec![col("account", "TEXT"), col("statement", "TEXT")],
        grants
            .iter()
            .flat_map(|(p, g)| {
                g.statements
                    .iter()
                    .map(move |s| vec![text(p.display()), text(s.clone())])
            })
            .collect(),
    )
}

/// The notes the grant lists carry, each once — `SHOW GRANTS` says the same
/// thing about every MySQL account, and saying it per account is noise.
pub fn grant_notes(grants: &[(&Principal, Grants)]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (_, g) in grants {
        if let Some(n) = &g.note {
            let m = n.message();
            if !out.contains(&m) {
                out.push(m);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use schemaic_core::users::{AccountAttribute, GrantsNote};

    /// **Asked before anything is dialled**, so each is exit 2 with nothing
    /// sent: `--status` where no status list exists, and accounts on a file.
    #[test]
    fn the_pre_dial_refusals_answer_by_capability() {
        use schemaic_core::intel::SqlDialect as D;
        assert_eq!(vars_refusal(D::MySql, true), None);
        for d in [D::Postgres, D::MsSql, D::Sqlite, D::DuckDb] {
            assert!(vars_refusal(d, true).unwrap().contains("--status"), "{d:?}");
        }
        for d in D::ALL {
            assert_eq!(vars_refusal(d, false), None, "{d:?}");
        }
        for d in [D::MySql, D::Postgres, D::MsSql] {
            assert_eq!(accounts_refusal(d), None, "{d:?}");
        }
        for d in [D::Sqlite, D::DuckDb] {
            assert!(
                accounts_refusal(d).unwrap().contains("no accounts"),
                "{d:?}"
            );
        }
    }

    fn account(name: &str, host: Option<&str>, system: bool) -> Principal {
        Principal {
            name: name.to_string(),
            host: host.map(str::to_string),
            kind: PrincipalKind::User,
            system,
            attributes: vec![],
            role_ambiguous: false,
            login: None,
            database_password: false,
            external_sign_in: false,
        }
    }

    fn var(name: &str, value: &str, detail: Option<&str>) -> ServerVar {
        ServerVar {
            name: name.to_string(),
            value: value.to_string(),
            detail: detail.map(str::to_string),
        }
    }

    #[test]
    fn a_vars_pattern_matches_the_name_the_value_or_the_description() {
        let vars = [
            var("max_connections", "151", None),
            var("character_set_server", "utf8mb4", None),
            var(
                "cost threshold for parallelism",
                "5",
                Some("parallel query cost"),
            ),
        ];
        assert_eq!(vars_result(&vars, None).row_count(), 3);
        assert_eq!(vars_result(&vars, Some("CONNECT")).row_count(), 1);
        assert_eq!(vars_result(&vars, Some("utf8")).row_count(), 1);
        assert_eq!(vars_result(&vars, Some("parallel query")).row_count(), 1);
        assert_eq!(vars_result(&vars, Some("nothing")).row_count(), 0);
    }

    #[test]
    fn a_users_row_names_the_host_and_lists_the_attributes() {
        let mut p = account("app", Some("%"), false);
        p.attributes = vec![
            AccountAttribute::Authentication("mysql_native_password".to_string()),
            AccountAttribute::Locked(false),
        ];
        let rs = users_result(&[p, account("mysql.sys", Some("localhost"), true)]);
        let rendered = crate::format::render_rows(&rs, crate::format::Format::Csv);
        assert!(
            rendered.contains("app@%,user,no,Authentication: mysql_native_password; Locked: No"),
            "{rendered}"
        );
        assert!(
            rendered.contains("mysql.sys@localhost,user,yes,"),
            "{rendered}"
        );
    }

    #[test]
    fn grants_without_a_name_read_every_account_the_server_does_not_own() {
        let list = [
            account("app", Some("%"), false),
            account("mysql.sys", Some("localhost"), true),
        ];
        let got = grant_subjects(&list, None).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].name, "app");
    }

    /// `app` is two MySQL accounts when it has two hosts; `app@%` is one.
    #[test]
    fn a_bare_name_reads_every_host_and_a_full_one_reads_one() {
        let list = [
            account("app", Some("%"), false),
            account("app", Some("localhost"), false),
            account("other", Some("%"), false),
        ];
        assert_eq!(grant_subjects(&list, Some("app")).unwrap().len(), 2);
        let one = grant_subjects(&list, Some("app@localhost")).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].host.as_deref(), Some("localhost"));
        // A system account named outright is read: the caller asked for it.
        let sys = [account("mysql.sys", Some("localhost"), true)];
        assert_eq!(grant_subjects(&sys, Some("mysql.sys")).unwrap().len(), 1);
        assert!(
            grant_subjects(&list, Some("nobody"))
                .unwrap_err()
                .contains("nobody")
        );
    }

    #[test]
    fn grants_are_one_row_per_statement_and_each_note_is_said_once() {
        let a = account("a", Some("%"), false);
        let b = account("b", Some("%"), false);
        let g = |stmts: &[&str]| Grants {
            statements: stmts.iter().map(|s| s.to_string()).collect(),
            note: Some(GrantsNote::MyScope),
        };
        let both = [
            (
                &a,
                g(&["GRANT USAGE ON *.* TO a", "GRANT SELECT ON d.* TO a"]),
            ),
            (&b, g(&["GRANT USAGE ON *.* TO b"])),
        ];
        assert_eq!(grants_result(&both).row_count(), 3);
        assert_eq!(grant_notes(&both).len(), 1);
    }
}
