# `cli/inspect.rs`

`cli/inspect.rs` — what the CLI and the MCP server both say about a database's objects: one
table's definition, and a search over names, columns and definition bodies. **One copy, two front
ends**: `schemaic describe --ddl` and `schemaic sample`, and the `describe_table` and `sample_rows`
tools, all resolve their table through `describe_lookup`, and `schemaic search` and
`search_objects` both match through `search`. Each was about to be written a second time for the
CLI, and two copies of a lookup drift — the one that learns to resolve `public.orders` is the one
somebody fixed. Only the reading and the matching live here; how the answer is laid out — rows for
a terminal (`cli/run.md`), prose for a model (`cli/mcp.md`) — stays with each front end.
**`describe_lookup(db, database, table, timeout)` is `read_schema`, then `describe_in`** — the
pure half, `find_described` over a catalogue already read, which a test can drive without a
server.
`read_schema` is `Db::fetch_schema` under `deadline::with_deadline` with a token of its own, so a
read past its deadline is cancelled at the server rather than abandoned (`cli/deadline.md`); the
timeout is the caller's — the server's `QUERY_TIMEOUT`, the CLI's `--timeout`. The answer is a
`Described`, which keeps the whole `DbSchema` beside the table's position, because whether a name
needs its namespace spelled out (`needs_qualifier`: more than one schema present, the schema
tree's rule for growing a namespace level) is a question about the database, not the one table.
**`Described::columns_sql(dialect, database)` is the column read for the table it found** —
`catalog::describe_found_sql` over that table's own namespace and name (`cli/catalog.md`) —
which is what `describe --ddl` prints as its rows. Reading them by the typed name instead let the
server resolve it a second time by its own rules: with `app.orders` and `public.orders`, a bare
`orders` is `public.orders` here and could be `app.orders` to `to_regclass`, and the command
printed one table's columns over the other's `CREATE`
(`the_column_read_names_the_table_the_catalogue_found`).
The failure is `Lookup::{NotFound, Failed, TimedOut}`, and each front end words it: `mcp.rs`'s
`lookup_table` in the sentences `describe_table` and `sample_rows` always used, `run.rs`'s
`lookup_table` as a `warn` and exit 2 for a name that is not there and exit 4 for the other two
(`schema_read_failed`). `find_described` and the naming helpers beside it — `needs_qualifier`,
`table_label`, `namespaced`, `fk_lines` — moved here from `mcp.rs` unchanged. `find_described`
round-trips every form a listing prints: `display_name`'s output, then an explicit `schema.name`
(a multi-schema listing spells out `public.`, which `display_name` never produces), then a bare
name. `find_index` turns its answer into a position by pointer identity rather than by matching
again, so the lookup and `find_described` cannot disagree about which table was meant
(`the_lookup_resolves_qualified_and_bare_names`).
**`table_ddl(t, dialect, qualify)` is the definition in parts, and pure.** `create` is
`TableInfo::create_ddl` — which carries the indexes but, by design, no foreign-key references —
then `indexes` (key columns in order, ` DESC` where one descends, `unique`, `primary`),
`foreign_keys` (the referenced table named by `namespaced`, the actions as read) and `fk_lines`,
for the front ends that print the keys as text. `ddl_text` is the statement and then a
`Foreign keys:` list: `describe_table`'s detail (`mcp.rs`'s `format_table_detail` is now this and
nothing else) and what `describe --ddl` prints under the columns. `ddl_json` is the one object
`describe --ddl --format json` prints — `columns`, then a field per part, never the whole as one
block of text (`a_table_ddl_carries_its_indexes_and_keys_as_parts`,
`the_ddl_json_has_a_field_per_part`, `the_ddl_text_lists_the_keys_under_the_statement`).
**`search(query, dbs, full, cap)` is Find Anywhere's order over one catalogue or several, and
pure.** Per database: the tables' and views' names; then, only when `full` — the catalogue read
in full rather than `list_schema`'s name list — the routines' and events' names, the columns'
names as `table.column`, and last the definition bodies through `core::body_search::body_hits`
(views, routines, events and triggers, for a term of `MIN_TERM_CHARS`, three, or more; a trigger
hit is named `name on table`). Names match through `schema::object_name_matches` over the
lowercased term — the one predicate every schema search uses (`invariants.md`) — and bodies get the
term as typed, which `body_hits` folds itself. **The routines' and events' names are in the name
tier because the body tier would otherwise lose them**: `body_hits` skips a view, routine or event
whose own name matches, on the ground that a name tier already lists it, so with no routine name
tier a routine called `customer_total` would be reported by neither
(`a_routine_found_by_name_is_listed_once_as_a_name`). A name search (`full` false) reads neither
columns nor bodies, there being none in a name list
(`a_name_only_search_reads_no_columns_or_bodies`). `body_hits` is asked with no filter, so it
keeps what the palette's `keep` drops — a routine the editor cannot open, such as a C function
whose body is a link symbol — the palette's filter being about what it can open, and neither front
end here opens anything.
**The cap is over every tier and every database.** Hits past `cap` are cut and `capped` set; the
body tier is asked for one more than the room left, so a tier that would overflow is known to
have rather than guessed; the search stops at the database that filled it; and exactly the cap is
not past it (`the_cap_stops_every_tier_and_says_so`, `a_body_tier_past_the_cap_is_capped`). A
database whose catalogue could not be read keeps its error in its `DbHits`, so a front end can say
so and still count where it looked (`a_database_that_could_not_be_read_keeps_its_error`).
`search_result` is `schemaic search`'s rows — `kind`, `name`, `found_in` (`Tier::word`: `name`,
`column` or `definition`) and `snippet`, the matching line of a definition — built with
`cli/perf.rs`'s cell helpers (`a_search_becomes_one_row_per_hit`).
**`describe_refusal(ddl, format)` and `search_refusal(text)` are the CLI's two refusals before
anything is dialled**, both exit 2 in `run.rs`: `--ddl` with `--format csv`, since a CSV cannot
hold a `CREATE` statement, and a blank search text, which would read a whole catalogue to find
nothing. They were inline in `run.rs` until the R2-L6-01 finding; now each returns the sentence or
`None` and is pinned (`describe_and_search_refuse_what_cannot_mean_anything_before_dialling`).
The MCP tools do not ask them.
**This module's catalogue read is under `deadline.rs`'s gate.** `read_schema` is wrapped, and
`inspect.rs` is in the list `no_database_read_in_this_crate_is_awaited_without_a_deadline`
scans beside `query.rs`, `exec.rs` and `run.rs`: the `fetch_schema` reads `describe_table`,
`sample_rows` and `search_objects` made in `mcp.rs` left `source_gate`'s `mcp_deadline_gate` when
they moved here, and the gate followed them. `mcp_deadline_gate`'s floor of six still holds
without them, which is why no floor had to be lowered to make the move.
