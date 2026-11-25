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
