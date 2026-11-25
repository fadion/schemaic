# `cli/apply.rs`

`cli/apply.rs` — `schemaic apply`'s guard, apart from the reading and the run so it is tested
without a server: the plan `schemaic compare` prints, and the only way to run it. **No differ and
no runner of its own.** The plan is `cli::compare::select`'s, over `core::compare` — the
comparison the app's *Compare with* builds — so `-t` covers what it covers in `compare`, and the
lines under the headline are `compare::disclosures`, the same list (`cli/compare.md`). It runs on
the runner the plan chose (`SchemaPlan::runner`) through `Db::run_planned`, the dispatch the
app's Apply goes through, so the headless path cannot run a statement the app's preview would
not have shown, nor run it another way. Where it reads, prints and runs is `run.rs`'s
`run_apply` (`cli/run.md`).
**The guard mints the request, on `exec`'s rule.** `ApplyRequest::approved(conn, database, plan,
consent)` is the only constructor and its fields are private. It carries the connection and
database its verdict judged, read back through `connection()` and `database()`, so the run
connects through the request rather than pairing an approval with another target, and with
them what the plan would run: `plan.emit()` — what the app's preview shows and its Apply sends —
`plan.runner()`, `plan.refresh_elsewhere()` as `after_commit`, and `plan.subject_in(database)`
for the line that says it was applied. It reads `read_only` off the connection itself, so no
caller says whether the target is (`approved_reads_the_connections_read_only_flag`,
`an_approved_request_runs_the_plans_statements_on_its_runner`). What it asks is
`verdict(read_only, &facts, Consent { allow, ignore_case, yes })`, over `Facts` read off the plan
by `Facts::of` and kept apart from it, so the decision is tested on every combination without
building a plan for each: `withheld` is `SchemaPlan::unsupported()`, `unorderable` the
`PlanRisk::Cycle` and `PlanRisk::Clash` among `risk_lines()`, worded, and `destructive` each
`PlanRisk::Of`'s subject, once, in plan order
(`a_drop_makes_its_table_destructive_and_a_create_does_not`, `a_cycle_is_unorderable`).
**The verdict asks in a fixed order, and each refusal is a `NotApplied`**: a read-only
connection (`ReadOnly`), said before anything else; a plan that writes less than it lists
(`Withheld`), which the app's Apply refuses too, running it being to apply part of an edit; a plan
no order runs through (`Unorderable` — a foreign-key cycle, or a name a dropped table holds that
a created one needs), where one statement would be refused part-way, its message pointing at
`schemaic exec --script` once the script has been reordered by hand; an `--allow-destructive`
naming an object no destructive step touches (`UnknownAllowance`); a destructive object it did
not name (`Unnamed`); and last, no `--yes` (`NeedsYes`). No flag answers the first three
(`a_read_only_connection_refuses_whatever_the_flags_say`, `a_plan_with_withheld_steps_is_refused`,
`an_unorderable_plan_is_refused`). **`UnknownAllowance` is the one `is_usage`, exit 2**, where the
rest are exit 3: `--allow-destructive oders` beside a plan that drops `orders` — or beside one
that drops nothing — would otherwise read as consent given and used
(`an_allowance_for_nothing_destructive_is_a_usage_error`). An allowance matches its object
case-insensitively only where the target's names are (`Consent::ignore_case`, which `run.rs`
fills from the comparison's `names_ignore_case`;
`an_allowance_matches_case_as_the_target_does`).
**`--yes` does not reach a destructive step, and naming one is not `--yes`.** Each object a
destructive step touches is named on its own, so consenting to one drop is not consenting to all
(`a_destructive_step_needs_its_object_named`), and the two answer different questions
(`named_objects_still_need_yes`). **A plan that destroys nothing still needs `--yes`**: what runs
is DDL nobody typed, and the printed plan is only read if the command stops to be asked
(`a_harmless_plan_needs_yes_and_yes_gives_it`). The object is spelt as the plan's
`destructive:` lines spell it, the subject before the dash. The flag was planned as
`--allow-drop` and renamed before it landed, because a plan's risks include rebuilds and
narrowings as well as drops, and `compare` already prints every one of them as a `destructive:`
line. Those lines also carry the cycle and clash sentences (`SchemaPlan::destructive` is every
`risk_lines()` message), which no allowance names — `Unorderable` refuses first.
**`outcome(ran, request, timeout)` maps how the run ended to stderr lines and an `Exit`**, `ran`
being `deadline::with_deadline_unwound`'s `Deadlined`. An `Ok`, in time or inside the unwind
grace, is exit 0 and "applied N statements to <subject>". A failure in time is exit 4 with the
`DdlError`'s own sentence — which carries the count already in effect on an engine whose DDL
commits statement by statement, MySQL's — and "nothing was applied" when `applied` is 0. A run
the deadline stopped is exit 4 when the runner's late answer says nothing was applied, and exit
5 when it says statements are in effect or never answered the cancel (`Late(None)`, "some of the
plan may have been applied"). **Every failure ends with the line that running `apply` again
compares afresh and plans only what is still missing** — the property a plan file read back
would not have (`each_ending_has_its_exit_and_says_how_much_is_in_effect`,
`every_failure_says_running_again_is_safe`).
**`--expect FILE` holds the run to a script reviewed earlier.** `apply` plans afresh from both
databases, so without it what runs is whatever the plan is by the time the command does; with
it, a plan that is not the file's script is refused, exit 8 (`Exit::Differs`, `cli/run.md`).
`reviewed_text(bytes)` decodes the file by its byte-order mark — UTF-8 with or without one,
UTF-16 LE or BE with one — and `printed_text(plan)` is what `apply` prints, `plan.export_script()`,
or the empty string for an empty plan, which is what `compare` printed for two databases that
agreed; both go through `normalised`, which turns CRLF into LF, trims the trailing newlines, and
does nothing else. **It is not byte for byte, though that is what the roadmap decided**: a byte
check would refuse every plan reviewed on Windows, since PowerShell 5.1's `>` writes UTF-16 with a
BOM and CRLF (UTF-8 with a BOM in some configurations) and PowerShell 7 adds a final newline.
Encoding, line endings and trailing newlines are the transport's; every character of the script,
indentation included, still has to match (`a_reviewed_script_reads_the_same_whatever_the_shell_wrote`,
`a_changed_line_is_named_by_its_number`). A file that does not decode is refused as the wrong
file rather than compared (`a_file_that_is_not_text_is_refused`). Verified live on MariaDB 10.11
(per the change's author): a plan saved with PowerShell 5.1's `>` (UTF-8 with a BOM there) and
one saved with `Out-File -Encoding Unicode` (UTF-16 LE) both matched.
`first_difference(reviewed, now)` compares line by line and answers a `Divergence { line,
reviewed, now }` — the 1-based line and each side's text on it, `None` for a side that has ended
(`a_plan_that_grew_or_shrank_differs_where_one_ends`). **An empty reviewed file matches only an
empty plan**: a plan against it means the databases moved apart, and an empty plan against a
reviewed script means it was applied already or the two converged — neither is the state that was
reviewed (`an_empty_review_matches_only_nothing_to_do`). `Divergence::message(file)` names the
file, the line and both lines ("nothing" for a side that has ended), says nothing was run, and
says to compare again and review the new plan
(`the_mismatch_message_says_where_and_that_nothing_ran`). **A reviewed plan is not consent**: the
check stands in front of `ApplyRequest::approved`, never in place of it, so a match still needs
`--yes` and every `--allow-destructive`, and a mismatch is 8 whatever those say. One consequence
for the failure endings above: after a run that left statements in effect, the plan made again
is the remainder, so the same `--expect` refuses it — running again is still safe, but under
`--expect` it needs a fresh review. **Not covered, deliberately**: versioned migrations — a
directory of numbered files and a table of those applied, as Flyway keeps — and a `.sql` file or a
snapshot as the *source* side, which would need a parser or a scratch database to read into a
schema; the source is always a live database, read afresh.
