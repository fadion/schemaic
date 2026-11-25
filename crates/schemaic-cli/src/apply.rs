//! `schemaic apply` — the plan `schemaic compare` prints, run — and the guard
//! that is the only way to run it.
//!
//! **No differ and no runner of its own.** The plan is `compare::select`'s,
//! over `core::compare` — the one *Compare with* builds — and it runs on the
//! runner the plan chose (`SchemaPlan::runner`), through `Db::run_planned`,
//! which is what the app's Apply goes through. So the headless path cannot
//! run a statement the app's preview would not have shown, nor run it another
//! way.
//!
//! **The guard mints the request**, on `exec`'s rule: [`ApplyRequest::approved`]
//! is the only constructor and its fields are private. "Generated DDL is never
//! run silently" is kept by what it asks for. The plan is always printed
//! before anything runs, `--yes` is always needed, and every object a
//! destructive step touches has to be named with `--allow-destructive`. A
//! read-only connection is refused whatever the flags say.

use schemaic_core::compare::{PlanRisk, SchemaPlan};
use schemaic_core::connection::Connection;
use schemaic_core::ddl::DdlRunner;

/// Why a plan was not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotApplied {
    /// The target connection is read-only. Nothing answers this.
    ReadOnly,
    /// The plan writes less than it lists — each line names the object and
    /// what this engine cannot express. The app's Apply refuses this too:
    /// running it would apply part of an edit.
    Withheld(Vec<String>),
    /// No order runs the plan through: a foreign-key cycle, or a name a
    /// dropped table holds that a created one needs. One statement would be
    /// refused part-way.
    Unorderable(Vec<String>),
    /// `--allow-destructive` named objects no destructive step touches — a
    /// typo, which must not read as consent to something else.
    UnknownAllowance(Vec<String>),
    /// Destructive steps on objects `--allow-destructive` did not name.
    Unnamed(Vec<String>),
    /// Everything else passed, and `--yes` was not given.
    NeedsYes,
}

impl NotApplied {
    /// What goes to stderr.
    pub fn message(&self) -> String {
        match self {
            NotApplied::ReadOnly => {
                "refused: the connection is read-only, and nothing unlocks that from here"
                    .to_string()
            }
            NotApplied::Withheld(lines) => format!(
                "refused: the plan cannot write everything it lists, so applying it would \
                 apply part of a change ({})",
                lines.join("; ")
            ),
            NotApplied::Unorderable(lines) => format!(
                "refused: no order runs this plan through ({}). Run compare's script by \
                 hand with `schemaic exec --script` once you have reordered it",
                lines.join("; ")
            ),
            NotApplied::UnknownAllowance(names) => format!(
                "--allow-destructive names {}, which no destructive step touches",
                names.join(", ")
            ),
            NotApplied::Unnamed(objects) => format!(
                "refused: the plan is destructive for {}. Name each one with \
                 --allow-destructive to apply it",
                objects.join(", ")
            ),
            NotApplied::NeedsYes => {
                "nothing was run. Read the plan above and pass --yes to apply it".to_string()
            }
        }
    }

    /// Is this the command line's mistake (exit 2) rather than a guard's
    /// refusal (exit 3)?
    pub fn is_usage(&self) -> bool {
        matches!(self, NotApplied::UnknownAllowance(_))
    }
}

/// What the guard reads off a plan — apart from the plan, so the decision
/// is tested on every combination without building a plan for each.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    /// [`SchemaPlan::unsupported`].
    pub withheld: Vec<String>,
    /// The cycle and the name clashes, worded.
    pub unorderable: Vec<String>,
    /// Each object a destructive step touches, once, in plan order.
    pub destructive: Vec<String>,
}

impl Facts {
    pub fn of(plan: &SchemaPlan) -> Facts {
        let mut facts = Facts {
            withheld: plan.unsupported(),
            ..Default::default()
        };
        for risk in plan.risk_lines() {
            match risk {
                PlanRisk::Of { subject, .. } => {
                    if !facts.destructive.contains(&subject) {
                        facts.destructive.push(subject);
                    }
                }
                other @ (PlanRisk::Cycle | PlanRisk::Clash(_)) => {
                    facts.unorderable.push(other.message())
                }
            }
        }
        facts
    }
}

/// What the command line said, for the guard.
#[derive(Debug, Clone, Copy)]
pub struct Consent<'a> {
    /// `--allow-destructive`, each an object as `compare` names it.
    pub allow: &'a [String],
    /// Whether the target folds names' case — `--allow-destructive Orders`
    /// names `orders` only where the database itself would.
    pub ignore_case: bool,
    pub yes: bool,
}

/// The decision itself: in order, a refusal nothing answers, then the
/// command line's mistakes, then the questions the flags answer.
pub fn verdict(read_only: bool, facts: &Facts, consent: Consent<'_>) -> Result<(), NotApplied> {
    if read_only {
        return Err(NotApplied::ReadOnly);
    }
    if !facts.withheld.is_empty() {
        return Err(NotApplied::Withheld(facts.withheld.clone()));
    }
    if !facts.unorderable.is_empty() {
        return Err(NotApplied::Unorderable(facts.unorderable.clone()));
    }
    let same = |a: &str, b: &str| {
        if consent.ignore_case {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };
    let unknown: Vec<String> = consent
        .allow
        .iter()
        .filter(|a| !facts.destructive.iter().any(|d| same(d, a)))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        return Err(NotApplied::UnknownAllowance(unknown));
    }
    let unnamed: Vec<String> = facts
        .destructive
        .iter()
        .filter(|d| !consent.allow.iter().any(|a| same(d, a)))
        .cloned()
        .collect();
    if !unnamed.is_empty() {
        return Err(NotApplied::Unnamed(unnamed));
    }
    if !consent.yes {
        return Err(NotApplied::NeedsYes);
    }
    Ok(())
}

/// A plan approved to run.
///
/// **Only [`ApplyRequest::approved`] builds one**, and it carries the target
/// its verdict judged, so the caller connects through
/// [`ApplyRequest::connection`] rather than pairing an approval with another
/// connection.
#[derive(Debug, Clone)]
pub struct ApplyRequest {
    conn: Connection,
    database: String,
    statements: Vec<String>,
    runner: DdlRunner,
    after_commit: Vec<(String, String)>,
    subject: String,
}

impl ApplyRequest {
    /// The guard and the request in one step.
    pub fn approved(
        conn: &Connection,
        database: &str,
        plan: &SchemaPlan,
        consent: Consent<'_>,
    ) -> Result<ApplyRequest, NotApplied> {
        verdict(conn.read_only, &Facts::of(plan), consent)?;
        Ok(ApplyRequest {
            conn: conn.clone(),
            database: database.to_string(),
            statements: plan.emit(),
            runner: plan.runner(),
            after_commit: plan.refresh_elsewhere(),
            subject: plan.subject_in(database),
        })
    }

    /// The saved connection the verdict judged — what the caller connects to.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// The database the plan runs in.
    pub fn database(&self) -> &str {
        &self.database
    }

    /// The statements that run, in order — `SchemaPlan::emit`, what the
    /// app's preview shows and its Apply sends.
    pub fn statements(&self) -> &[String] {
        &self.statements
    }

    /// The runner the plan chose.
    pub fn runner(&self) -> DdlRunner {
        self.runner
    }

    /// What runs once the plan has committed — `SchemaPlan::refresh_elsewhere`.
    pub fn after_commit(&self) -> &[(String, String)] {
        &self.after_commit
    }

    /// `2 objects in shop`, for the line that says it was applied.
    pub fn subject(&self) -> &str {
        &self.subject
    }
}

/// What `apply` says on stderr once the plan has run, and the exit it ends
/// with — off how the run ended (`ran`), bounded by `timeout`.
///
/// **A failure says how much is in effect**, because MySQL's DDL commits
/// statement by statement and the count is the one thing the caller needs.
/// And it says that running `apply` again is safe: it compares afresh, so it
/// plans only what is still missing — the property a plan file read back
/// would not have.
pub fn outcome(
    ran: &crate::deadline::Deadlined<Result<(), schemaic_db::DdlError>>,
    request: &ApplyRequest,
    timeout: std::time::Duration,
) -> (Vec<String>, crate::run::Exit) {
    use crate::deadline::Deadlined;
    use crate::run::Exit;
    let applied = || {
        let n = request.statements.len();
        format!(
            "applied {n} {} to {}",
            schemaic_core::text::plural(n, "statement", "statements"),
            request.subject
        )
    };
    let again = "running apply again compares afresh and plans only what is still missing";
    let secs = timeout.as_secs().max(1);
    match ran {
        Deadlined::InTime(Ok(())) | Deadlined::Late(Some(Ok(()))) => (vec![applied()], Exit::Ok),
        Deadlined::InTime(Err(e)) => {
            let mut lines = vec![e.to_string()];
            if e.applied == 0 {
                lines.push("nothing was applied".to_string());
            }
            lines.push(again.to_string());
            (lines, Exit::Failed)
        }
        // The cancel landed, and the runner says what is in effect.
        Deadlined::Late(Some(Err(e))) if e.applied == 0 => (
            vec![
                format!("stopped after {secs}s; nothing was applied"),
                again.to_string(),
            ],
            Exit::Failed,
        ),
        Deadlined::Late(Some(Err(e))) => (
            vec![format!("stopped after {secs}s: {e}"), again.to_string()],
            Exit::Unknown,
        ),
        Deadlined::Late(None) => (
            vec![
                format!(
                    "stopped after {secs}s and the server did not answer the cancel; \
                     some of the plan may have been applied"
                ),
                again.to_string(),
            ],
            Exit::Unknown,
        ),
    }
}

// ── --expect ────────────────────────────────────────────────────────────────

/// The script `--expect` names, as text to compare with what `apply` prints.
///
/// **What the shell did to the file is undone; nothing else is.** PowerShell
/// 5.1's `>` writes UTF-16 with a byte-order mark and CRLF, 7 writes UTF-8 and
/// adds a final newline, and an editor may add a BOM — so a byte comparison
/// would refuse every plan reviewed on Windows. The encoding (read off the
/// BOM), CRLF and the trailing newlines are transport; every character of the
/// script itself still has to match. Bytes that are not UTF-8 or UTF-16
/// text are the wrong file, and are refused; an empty file is not refused —
/// it is what `compare` printed for two databases that agree.
pub fn reviewed_text(bytes: &[u8]) -> Result<String, String> {
    let text = match bytes {
        [0xEF, 0xBB, 0xBF, rest @ ..] => utf8(rest)?,
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes)?,
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes)?,
        _ => utf8(bytes)?,
    };
    // No SQL script holds a NUL, and UTF-16 written without a byte-order
    // mark decodes as UTF-8 with one after every ASCII character — the wrong
    // file, not a script that differs.
    if text.contains('\0') {
        return Err(
            "it holds NUL characters — UTF-16 with no byte-order mark, or not a \
                    script at all"
                .to_string(),
        );
    }
    Ok(normalised(&text))
}

fn utf8(bytes: &[u8]) -> Result<String, String> {
    String::from_utf8(bytes.to_vec()).map_err(|_| "it is not UTF-8 or UTF-16 text".to_string())
}

fn utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> Result<String, String> {
    let (pairs, rest) = bytes.as_chunks::<2>();
    if !rest.is_empty() {
        return Err("it ends half-way through a UTF-16 character".to_string());
    }
    let units: Vec<u16> = pairs.iter().map(|&pair| unit(pair)).collect();
    String::from_utf16(&units).map_err(|_| "it is not valid UTF-16 text".to_string())
}

/// CRLF to LF, and the trailing newlines off — the two things a shell adds.
fn normalised(text: &str) -> String {
    text.replace("\r\n", "\n")
        .trim_end_matches('\n')
        .to_string()
}

/// What `apply` printed for `plan`, normalised as [`reviewed_text`]
/// normalises the file — the empty string for a plan with nothing in it,
/// which is what `compare` printed for two databases that agreed.
pub fn printed_text(plan: &SchemaPlan) -> String {
    if plan.is_empty() {
        String::new()
    } else {
        normalised(&plan.export_script())
    }
}

/// Where a reviewed script and the plan made now first part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Divergence {
    /// 1-based.
    pub line: usize,
    /// That line of the reviewed script; `None` where it had ended.
    pub reviewed: Option<String>,
    /// That line of the plan now; `None` where it has ended.
    pub now: Option<String>,
}

impl Divergence {
    /// The refusal, naming the file and the line.
    pub fn message(&self, file: &str) -> String {
        let side = |l: &Option<String>| match l {
            Some(l) => format!("`{l}`"),
            None => "nothing".to_string(),
        };
        format!(
            "refused: the plan is no longer the one in {file}, so nothing was run. At line {}, \
             the file has {} and the plan now has {}. The databases have changed since it was \
             reviewed: compare them again and review the new plan",
            self.line,
            side(&self.reviewed),
            side(&self.now)
        )
    }
}

/// The first line on which `reviewed` and `now` differ, or `None` if they
/// are the same script. Both are [`reviewed_text`]/[`printed_text`] output.
pub fn first_difference(reviewed: &str, now: &str) -> Option<Divergence> {
    if reviewed == now {
        return None;
    }
    // `"".lines()` is empty, which is the right reading: an empty script has
    // no first line, so anything against it differs at line 1.
    let (mut r, mut n) = (reviewed.lines(), now.lines());
    let mut line = 0;
    loop {
        line += 1;
        match (r.next(), n.next()) {
            (Some(a), Some(b)) if a == b => continue,
            (None, None) => {
                // Same lines, different text: only a trailing difference
                // `lines` hides, which normalisation has already removed.
                // Said at the last line rather than claimed equal.
                return Some(Divergence {
                    line: line - 1,
                    reviewed: reviewed.lines().last().map(str::to_string),
                    now: now.lines().last().map(str::to_string),
                });
            }
            (a, b) => {
                return Some(Divergence {
                    line,
                    reviewed: a.map(str::to_string),
                    now: b.map(str::to_string),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use schemaic_core::compare::SchemaComparison;
    use schemaic_core::intel::SqlDialect;
    use schemaic_core::schema::{ColumnInfo, DbSchema, TableInfo};

    fn table(name: &str) -> TableInfo {
        TableInfo {
            name: name.to_string(),
            columns: vec![ColumnInfo {
                name: "id".to_string(),
                type_name: "integer".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// The plan that makes a database holding `target` match one holding
    /// `source`.
    fn plan(target: &[&str], source: &[&str]) -> SchemaPlan {
        let db = |names: &[&str]| DbSchema {
            tables: names.iter().map(|n| table(n)).collect(),
            ..Default::default()
        };
        SchemaComparison::of(&db(target), &db(source), SqlDialect::Sqlite).plan(|_| true)
    }

    fn conn(read_only: bool) -> Connection {
        let mut c: Connection = serde_json::from_str(
            r#"{"id":1,"name":"c","host":"h","port":3306,"user":"u","password":"","database":"app"}"#,
        )
        .expect("a minimal saved connection parses");
        c.read_only = read_only;
        c.cli_access = true;
        c
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn consent(allow: &[String], yes: bool) -> Consent<'_> {
        Consent {
            allow,
            ignore_case: false,
            yes,
        }
    }

    fn destructive(objects: &[&str]) -> Facts {
        Facts {
            destructive: names(objects),
            ..Default::default()
        }
    }

    /// **A plan that destroys nothing still needs `--yes`** — what runs is
    /// DDL nobody typed, and the printed plan is only read if the command
    /// stops to be asked.
    #[test]
    fn a_harmless_plan_needs_yes_and_yes_gives_it() {
        let f = Facts::default();
        assert_eq!(
            verdict(false, &f, consent(&[], false)),
            Err(NotApplied::NeedsYes)
        );
        assert_eq!(verdict(false, &f, consent(&[], true)), Ok(()));
    }

    /// **`--yes` does not reach a destructive step**: each object it
    /// touches is named, so consenting to one drop is not consenting to all.
    #[test]
    fn a_destructive_step_needs_its_object_named() {
        let f = destructive(&["old", "logs"]);
        assert_eq!(
            verdict(false, &f, consent(&[], true)),
            Err(NotApplied::Unnamed(names(&["old", "logs"])))
        );
        let one = names(&["old"]);
        assert_eq!(
            verdict(false, &f, consent(&one, true)),
            Err(NotApplied::Unnamed(names(&["logs"])))
        );
        let both = names(&["logs", "old"]);
        assert_eq!(verdict(false, &f, consent(&both, true)), Ok(()));
    }

    /// Naming the objects is not `--yes`: the two answer different questions.
    #[test]
    fn named_objects_still_need_yes() {
        let allow = names(&["old"]);
        assert_eq!(
            verdict(false, &destructive(&["old"]), consent(&allow, false)),
            Err(NotApplied::NeedsYes)
        );
    }

    /// **A typo is refused, not ignored** — `--allow-destructive oders` beside
    /// a harmless plan would otherwise read as consent given and used.
    #[test]
    fn an_allowance_for_nothing_destructive_is_a_usage_error() {
        let allow = names(&["oders"]);
        let got = verdict(false, &destructive(&["orders"]), consent(&allow, true));
        assert_eq!(got, Err(NotApplied::UnknownAllowance(names(&["oders"]))));
        assert!(got.unwrap_err().is_usage());
        assert_eq!(
            verdict(false, &Facts::default(), consent(&allow, true)),
            Err(NotApplied::UnknownAllowance(names(&["oders"])))
        );
    }

    /// Case folds where the database's own names do, and only there.
    #[test]
    fn an_allowance_matches_case_as_the_target_does() {
        let allow = names(&["ORDERS"]);
        let f = destructive(&["orders"]);
        assert!(matches!(
            verdict(false, &f, consent(&allow, true)),
            Err(NotApplied::UnknownAllowance(_))
        ));
        let folded = Consent {
            ignore_case: true,
            ..consent(&allow, true)
        };
        assert_eq!(verdict(false, &f, folded), Ok(()));
    }

    /// **A read-only connection has no override** — neither `--yes` nor any
    /// allowance reaches it, and it is said before anything else.
    #[test]
    fn a_read_only_connection_refuses_whatever_the_flags_say() {
        let allow = names(&["old"]);
        for f in [Facts::default(), destructive(&["old"])] {
            assert_eq!(
                verdict(true, &f, consent(&allow, true)),
                Err(NotApplied::ReadOnly)
            );
        }
    }

    /// **A plan that writes less than it lists is refused**, as the app's
    /// Apply refuses it, and no flag answers it.
    #[test]
    fn a_plan_with_withheld_steps_is_refused() {
        let f = Facts {
            withheld: names(&["t — cannot be expressed"]),
            ..Default::default()
        };
        assert!(matches!(
            verdict(false, &f, consent(&[], true)),
            Err(NotApplied::Withheld(_))
        ));
    }

    /// A cycle or a name clash means one statement will be refused part-way,
    /// so the plan does not run at all.
    #[test]
    fn an_unorderable_plan_is_refused() {
        let f = Facts {
            unorderable: names(&["a cycle"]),
            ..Default::default()
        };
        let got = verdict(false, &f, consent(&[], true)).unwrap_err();
        assert!(matches!(got, NotApplied::Unorderable(_)));
        assert!(got.message().contains("exec --script"), "{}", got.message());
    }

    /// **The facts come off the real plan**: a drop is destructive for the
    /// table it drops, a create is not, and each object is listed once.
    #[test]
    fn a_drop_makes_its_table_destructive_and_a_create_does_not() {
        let f = Facts::of(&plan(&["keep", "old"], &["keep", "new"]));
        assert_eq!(f.destructive, names(&["old"]));
        assert!(f.withheld.is_empty() && f.unorderable.is_empty(), "{f:?}");
    }

    /// A plan's cycle reaches `unorderable`, not `destructive`: no allowance
    /// answers it.
    #[test]
    fn a_cycle_is_unorderable() {
        let mut p = plan(&[], &["a"]);
        p.cycles = true;
        let f = Facts::of(&p);
        assert_eq!(f.unorderable.len(), 1, "{f:?}");
        assert!(f.destructive.is_empty(), "{f:?}");
    }

    /// **The request carries what the app's Apply would run** — the plan's
    /// own statements, its runner, and the target the verdict judged.
    #[test]
    fn an_approved_request_runs_the_plans_statements_on_its_runner() {
        let p = plan(&["old"], &["new"]);
        let allow = names(&["old"]);
        let r = ApplyRequest::approved(&conn(false), "shop", &p, consent(&allow, true))
            .expect("approved");
        assert_eq!(r.statements(), p.emit().as_slice());
        assert_eq!(r.runner(), p.runner());
        assert_eq!(r.database(), "shop");
        assert!(!r.connection().read_only);
        assert!(r.subject().ends_with("in shop"), "{}", r.subject());
    }

    fn ddl_error(applied: usize) -> schemaic_db::DdlError {
        schemaic_db::DdlError {
            cause: schemaic_db::DdlCause::Server("no such table".to_string()),
            at: applied,
            applied,
        }
    }

    fn request() -> ApplyRequest {
        let allow = names(&["old"]);
        ApplyRequest::approved(
            &conn(false),
            "shop",
            &plan(&["old"], &["new"]),
            consent(&allow, true),
        )
        .unwrap()
    }

    /// The exits a script branches on: 0 applied; 4 failed, or stopped by
    /// the deadline with nothing in effect; 5 stopped by the deadline with
    /// statements in effect, or with no answer at all.
    #[test]
    fn each_ending_has_its_exit_and_says_how_much_is_in_effect() {
        use crate::deadline::Deadlined;
        use crate::run::Exit;
        let t = std::time::Duration::from_secs(9);
        let r = request();

        let (lines, exit) = outcome(&Deadlined::InTime(Ok(())), &r, t);
        assert_eq!(exit, Exit::Ok);
        assert!(
            lines[0].starts_with("applied ") && lines[0].ends_with("in shop"),
            "{lines:?}"
        );

        let (lines, exit) = outcome(&Deadlined::InTime(Err(ddl_error(0))), &r, t);
        assert_eq!(exit, Exit::Failed);
        assert!(
            lines.iter().any(|l| l == "nothing was applied"),
            "{lines:?}"
        );

        // MySQL half-way: the count is in the error's own sentence.
        let (lines, exit) = outcome(&Deadlined::InTime(Err(ddl_error(2))), &r, t);
        assert_eq!(exit, Exit::Failed);
        assert!(lines[0].contains("2 earlier statements"), "{lines:?}");
        assert!(
            !lines.iter().any(|l| l == "nothing was applied"),
            "{lines:?}"
        );

        let (lines, exit) = outcome(&Deadlined::Late(Some(Err(ddl_error(0)))), &r, t);
        assert_eq!(exit, Exit::Failed);
        assert!(
            lines[0].contains("9s") && lines[0].contains("nothing"),
            "{lines:?}"
        );

        let (_, exit) = outcome(&Deadlined::Late(Some(Err(ddl_error(1)))), &r, t);
        assert_eq!(exit, Exit::Unknown);

        let (lines, exit) = outcome(&Deadlined::Late(None), &r, t);
        assert_eq!(exit, Exit::Unknown);
        assert!(lines[0].contains("may have been applied"), "{lines:?}");
    }

    /// **Every failure says a retry is safe**, since a retry compares afresh.
    #[test]
    fn every_failure_says_running_again_is_safe() {
        use crate::deadline::Deadlined;
        let t = std::time::Duration::from_secs(9);
        let r = request();
        for ran in [
            Deadlined::InTime(Err(ddl_error(0))),
            Deadlined::InTime(Err(ddl_error(1))),
            Deadlined::Late(Some(Err(ddl_error(0)))),
            Deadlined::Late(Some(Err(ddl_error(1)))),
            Deadlined::Late(None),
        ] {
            let (lines, _) = outcome(&ran, &r, t);
            assert!(
                lines.iter().any(|l| l.contains("compares afresh")),
                "{lines:?}"
            );
        }
    }

    fn utf16(text: &str, little: bool) -> Vec<u8> {
        let mut out = if little {
            vec![0xFF, 0xFE]
        } else {
            vec![0xFE, 0xFF]
        };
        for unit in text.encode_utf16() {
            let b = if little {
                unit.to_le_bytes()
            } else {
                unit.to_be_bytes()
            };
            out.extend(b);
        }
        out
    }

    /// **What the shell did to the file is not a difference.** PowerShell 5.1's
    /// `>` writes UTF-16 with a byte-order mark and CRLF; 7 writes UTF-8 and
    /// adds a final newline; an editor may add a BOM. Each of those is the
    /// same reviewed script.
    #[test]
    fn a_reviewed_script_reads_the_same_whatever_the_shell_wrote() {
        let script = "CREATE TABLE \"fresh\" (\n  \"id\" INTEGER\n);\n\nDROP TABLE \"old\";\n";
        let want = "CREATE TABLE \"fresh\" (\n  \"id\" INTEGER\n);\n\nDROP TABLE \"old\";";
        let crlf = script.replace('\n', "\r\n");
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend(script.as_bytes());
        for (label, bytes) in [
            ("plain", script.as_bytes().to_vec()),
            ("no final newline", want.as_bytes().to_vec()),
            ("extra final newlines", format!("{script}\n\n").into_bytes()),
            ("crlf", crlf.clone().into_bytes()),
            ("utf-8 bom", bom),
            ("utf-16 le, crlf", utf16(&crlf, true)),
            ("utf-16 be", utf16(script, false)),
        ] {
            assert_eq!(reviewed_text(&bytes).as_deref(), Ok(want), "{label}");
        }
    }

    /// A file that is no text at all is refused, not compared — it can only
    /// be the wrong file.
    #[test]
    fn a_file_that_is_not_text_is_refused() {
        assert!(reviewed_text(&[0xC3, 0x28]).is_err(), "invalid UTF-8");
        assert!(
            reviewed_text(&[0xFF, 0xFE, 0x41]).is_err(),
            "half a UTF-16 unit"
        );
        // UTF-16 with no byte-order mark is valid UTF-8 with a NUL after
        // every ASCII character, and was read as a script that differs (8)
        // rather than refused as the wrong file (2). No script has a NUL.
        let unmarked: Vec<u8> = "DROP TABLE old;"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert!(reviewed_text(&unmarked).is_err(), "UTF-16 with no BOM");
    }

    /// **Everything inside the script still counts**: one character changed
    /// on one line is a difference, named by line so it can be found.
    #[test]
    fn a_changed_line_is_named_by_its_number() {
        let reviewed = "CREATE TABLE a (\n  id INT\n);";
        let now = "CREATE TABLE a (\n  id BIGINT\n);";
        let d = first_difference(reviewed, now).expect("they differ");
        assert_eq!(d.line, 2);
        assert_eq!(d.reviewed.as_deref(), Some("  id INT"));
        assert_eq!(d.now.as_deref(), Some("  id BIGINT"));
        assert_eq!(first_difference(reviewed, reviewed), None);
        // Indentation is part of the line.
        assert!(first_difference("a\n  b", "a\n b").is_some());
    }

    /// A plan that grew or shrank differs where one of them ends.
    #[test]
    fn a_plan_that_grew_or_shrank_differs_where_one_ends() {
        let d = first_difference("a;\nb;", "a;\nb;\nc;").unwrap();
        assert_eq!(
            (d.line, d.reviewed, d.now.as_deref()),
            (3, None, Some("c;"))
        );
        let d = first_difference("a;\nb;", "a;").unwrap();
        assert_eq!(
            (d.line, d.reviewed.as_deref(), d.now),
            (2, Some("b;"), None)
        );
    }

    /// **An empty reviewed file matches only an empty plan** — what `compare`
    /// printed for two databases that agreed. A plan against it means they
    /// moved apart since; an empty plan against a reviewed script means
    /// someone applied it already. Both are "not what was reviewed".
    #[test]
    fn an_empty_review_matches_only_nothing_to_do() {
        assert_eq!(first_difference("", ""), None);
        let d = first_difference("", "DROP TABLE old;").unwrap();
        assert_eq!((d.line, d.reviewed), (1, None));
        let d = first_difference("DROP TABLE old;", "").unwrap();
        assert_eq!((d.line, d.now), (1, None));
    }

    /// The script compared is the one printed, normalised as the file is.
    #[test]
    fn the_printed_script_is_compared_as_the_file_is() {
        let p = plan(&["old"], &["new"]);
        assert_eq!(
            printed_text(&p),
            p.export_script()
                .replace("\r\n", "\n")
                .trim_end_matches('\n')
        );
        assert_eq!(printed_text(&plan(&["a"], &["a"])), "");
    }

    /// The refusal says which file, where, and that nothing ran.
    #[test]
    fn the_mismatch_message_says_where_and_that_nothing_ran() {
        let d = first_difference("a;\nb;", "a;\nc;").unwrap();
        let m = d.message("plan.sql");
        assert!(m.contains("plan.sql") && m.contains("line 2"), "{m}");
        assert!(m.contains("b;") && m.contains("c;"), "{m}");
        assert!(m.contains("nothing was run"), "{m}");
        // A side that has ended has nothing on that line.
        let d = first_difference("a;", "").unwrap();
        assert!(
            d.message("p.sql").contains("the plan now has nothing"),
            "{}",
            d.message("p.sql")
        );
    }

    /// `approved` reads the connection's own flag: no caller gets to say
    /// whether it is read-only.
    #[test]
    fn approved_reads_the_connections_read_only_flag() {
        let p = plan(&[], &["new"]);
        assert!(matches!(
            ApplyRequest::approved(&conn(true), "shop", &p, consent(&[], true)),
            Err(NotApplied::ReadOnly)
        ));
    }
}
