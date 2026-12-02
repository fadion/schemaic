# `cli/admin.rs`

`cli/admin.rs` — `schemaic vars`, `users` and `grants` as tables, over what `schemaic-db` already
fetches for the app's *Server variables* viewer and its account browser (`core/server_vars.md`,
`core/users.md`). It reads nothing itself — the runners are `run.rs`'s (`cli/run.md`) — and what
is decided here, which rows a pattern keeps, how an account is named on a row and which accounts
`grants` reads, is pure, so it is tested without a server. **It is read-only by design.** Granting
and revoking would go through `Db::run_ddl` and the preview every generated statement is shown in
before it runs (`invariants.md`), and that preview has no headless form; nothing here writes, and
no flag on the three commands asks to.
**`vars_refusal(dialect, status)` and `accounts_refusal(dialect)` are what the runners refuse
before anything is dialled**, each a sentence or `None` that `run.rs` prints as a `warn` and exit
2: `--status` where `server_vars::supports_status` is false — every engine but MySQL and MariaDB —
and `users` or `grants` where `users::supports_users` is, SQLite and DuckDB having no accounts
(`the_pre_dial_refusals_answer_by_capability`). Both ask a capability of the dialect, never the
engine. They were inline in `run.rs` until the R2-L6-01 finding, untested.
**`vars_result(vars, pattern)` filters through `server_vars::var_matches`, the viewer's own
search** — a case-insensitive substring of the name, the value or the description — rather than a
second predicate, so `schemaic vars utf8` finds what typing *utf8* in the viewer finds; `None`
keeps every row. Its columns are `name`, `value` and `description`, the last `NULL` where the
engine describes nothing (MySQL) rather than `""`
(`a_vars_pattern_matches_the_name_the_value_or_the_description`).
**`users_result(list)` names an account as `Principal::display` does** — `app@%` on MySQL and
MariaDB, where the host is half the account and `app` alone would be two rows that look the same —
then `kind` (`user`, `role` or `login`, lower case as every value the CLI prints), `system`
(`yes`/`no`, whether the server owns it) and `attributes`, each `AccountAttribute` as
`label: value`, joined by `; ` (`a_users_row_names_the_host_and_lists_the_attributes`). The order
is the caller's: `run.rs` sorts with `users::sort_principals` first.
**`grant_subjects(list, who)` decides which accounts `grants` reads.** With no name, every account
the server does not own (`!system`). With one, an exact match on `display()` first, else every
account whose bare name it is — so `grants app` on MySQL answers for `app@%` and `app@localhost`
both, which are two accounts with two sets of privileges — and a system account named outright is
read, the caller having asked for it. A name matching nothing is `Err`, the sentence pointing at
`schemaic users` (`grants_without_a_name_read_every_account_the_server_does_not_own`,
`a_bare_name_reads_every_host_and_a_full_one_reads_one`). `grants_result` is one row per
statement, `account` and `statement`, the statements as `Db::fetch_grants` returned them — on
MySQL already through `users::redact_secrets` at the database layer's boundary
(`db/overview.md`) — and **`grant_notes` says each distinct `GrantsNote` once**: `SHOW GRANTS`
carries the same note for every MySQL account, and saying it per account would be noise
(`grants_are_one_row_per_statement_and_each_note_is_said_once`). The cells are `cli/perf.rs`'s
`col`, `text` and `opt_text`.
