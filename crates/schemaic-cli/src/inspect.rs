//! What the CLI and the MCP server both say about a database's objects: one
//! table's definition, and a search over names, columns and definition bodies.
//!
//! **One copy, two front ends.** `schemaic describe --ddl` and the MCP
//! `describe_table` tool read a table through [`describe_lookup`] and lay it
//! out from [`table_ddl`]; `schemaic search` and `search_objects` both match
//! through [`search`]. Each was going to be written a second time for the CLI,
//! and two copies of a lookup drift: the one that learns to resolve
//! `public.orders` is the one somebody fixed.
//!
//! Only the reading and the matching live here. How the answer is laid out —
//! rows for a terminal, prose for a model — stays with each front end.

use std::time::Duration;

use schemaic_core::body_search::{BodyOwner, body_hits};
use schemaic_core::intel::SqlDialect;
use schemaic_core::schema::{DbSchema, TableInfo, object_name_matches};
use schemaic_db::Db;
use tokio_util::sync::CancellationToken;

/// Why a table could not be described.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// The catalogue was read and has no table or view by that name.
    NotFound,
    /// The catalogue could not be read. Carries the driver's words.
    Failed(String),
    /// Reading the catalogue passed its deadline and was cancelled.
    TimedOut(Duration),
}

/// A table found in a freshly read catalogue — the catalogue kept, since
/// whether names need their namespace spelled out is a question about the
/// whole database, not the one table.
#[derive(Debug)]
pub struct Described {
    pub schema: DbSchema,
    index: usize,
}

impl Described {
    /// The table that was asked for.
    pub fn table(&self) -> &TableInfo {
        &self.schema.tables[self.index]
    }

    /// Whether names in this database need their namespace ([`needs_qualifier`]).
    pub fn qualify(&self) -> bool {
        needs_qualifier(&self.schema)
    }

    /// The column read for **this** table — the one the catalogue found, by
    /// its own namespace and name ([`crate::catalog::describe_found_sql`]) —
    /// so `describe --ddl`'s rows and its CREATE statement cannot be two
    /// tables' when the server would resolve the typed name to another one.
    pub fn columns_sql(&self, dialect: SqlDialect, database: Option<&str>) -> Option<String> {
        let t = self.table();
        crate::catalog::describe_found_sql(dialect, database, t.schema.as_deref(), &t.name)
    }
}

/// Why `describe` will not run, said before anything is dialled (exit 2):
/// `--ddl` in CSV, which cannot hold the statement. Pure.
pub fn describe_refusal(ddl: bool, format: crate::format::Format) -> Option<&'static str> {
    (ddl && format == crate::format::Format::Csv).then_some(
        "--ddl adds a CREATE statement, which CSV cannot hold; use table, vertical, json or jsonl",
    )
}

/// Why `search` will not run, said before anything is dialled (exit 2):
/// blank text, which would read the whole catalogue to find nothing. Pure.
pub fn search_refusal(text: &str) -> Option<&'static str> {
    text.trim()
        .is_empty()
        .then_some("search for what? The text is empty")
}

/// Resolve `table` in a catalogue already read ([`find_described`]). Pure.
pub fn describe_in(schema: DbSchema, table: &str) -> Result<Described, Lookup> {
    let index = find_index(&schema, table).ok_or(Lookup::NotFound)?;
    Ok(Described { schema, index })
}

/// Read `database`'s catalogue under `timeout`, cancelled at the server when it
/// passes. `Err` is a [`Lookup::Failed`] or [`Lookup::TimedOut`].
pub async fn read_schema(db: &Db, database: &str, timeout: Duration) -> Result<DbSchema, Lookup> {
    let token = CancellationToken::new();
    match crate::deadline::with_deadline(db.fetch_schema(database, token.clone()), token, timeout)
        .await
    {
        Some(Ok(s)) => Ok(s),
        Some(Err(e)) => Err(Lookup::Failed(e.to_string())),
        None => Err(Lookup::TimedOut(timeout)),
    }
}

/// **The fetch behind `describe --ddl`, `sample`, `describe_table` and
/// `sample_rows`**: read `database`'s catalogue and resolve `table` in it as
/// [`find_described`] does.
pub async fn describe_lookup(
    db: &Db,
    database: &str,
    table: &str,
    timeout: Duration,
) -> Result<Described, Lookup> {
    describe_in(read_schema(db, database, timeout).await?, table)
}

/// [`find_described`]'s answer as a position in `schema.tables`.
fn find_index(schema: &DbSchema, table: &str) -> Option<usize> {
    let found = find_described(schema, table)?;
    schema.tables.iter().position(|t| std::ptr::eq(t, found))
}

/// Resolve the name a caller gave against the database's tables.
///
/// Every form the listings can print has to round-trip: `display_name`'s output
/// (`sales.orders`, or a bare name in `public`/MySQL), and — since a
/// multi-schema listing spells out `public.` — an explicitly qualified name that
/// `display_name` would never produce.
pub fn find_described<'a>(schema: &'a DbSchema, table: &str) -> Option<&'a TableInfo> {
    schema
        .find_by_display(table)
        .or_else(|| {
            let (ns, name) = table.split_once('.')?;
            schema.find_table(Some(ns), name)
        })
        .or_else(|| schema.find_table(None, table))
}

/// Does this database need its namespaces spelled out? True once more than one
/// is present — the same rule the schema tree uses to grow a namespace level.
/// `schemas()` is empty on MySQL, so those always render bare.
pub fn needs_qualifier(schema: &DbSchema) -> bool {
    schema.schemas().len() > 1
}

/// A table's name as a caller should write it.
pub fn table_label(t: &TableInfo, qualify: bool) -> String {
    namespaced(t.schema.as_deref(), &t.name, qualify)
}

/// `schema.table` when the database has several namespaces, else
/// [`schemaic_core::schema::display_name`]'s rule (bare in `public`, qualified
/// elsewhere). Spelling out `public.` matters only when something else could
/// be meant.
pub fn namespaced(schema: Option<&str>, table: &str, qualify: bool) -> String {
    match schema {
        Some(s) if qualify => format!("{s}.{table}"),
        _ => schemaic_core::schema::display_name(schema, table),
    }
}

/// A table's FK edges as `FK: col -> other.col` (or, for a composite key,
/// `FK: (a, b) -> other(x, y)`). ASCII arrows — read in a terminal or by a
/// model, never rendered.
pub fn fk_lines(t: &TableInfo, qualify: bool) -> Vec<String> {
    t.foreign_keys
        .iter()
        .map(|fk| {
            let target = namespaced(fk.ref_schema.as_deref(), &fk.ref_table, qualify);
            if fk.columns.len() == 1 && fk.ref_columns.len() == 1 {
                format!("FK: {} -> {target}.{}", fk.columns[0], fk.ref_columns[0])
            } else {
                format!(
                    "FK: ({}) -> {target}({})",
                    fk.columns.join(", "),
                    fk.ref_columns.join(", ")
                )
            }
        })
        .collect()
}

/// One index, as `describe --ddl --format json` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexPart {
    pub name: String,
    /// Key columns in order, an expression as its SQL text, ` DESC` appended
    /// where the key descends.
    pub columns: Vec<String>,
    pub unique: bool,
    pub primary: bool,
}

/// One foreign key, as `describe --ddl --format json` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeyPart {
    pub name: String,
    pub columns: Vec<String>,
    /// The referenced table, named as [`namespaced`] names it.
    pub references: String,
    pub ref_columns: Vec<String>,
    pub on_delete: Option<String>,
    pub on_update: Option<String>,
}

/// A table's definition in parts: the `CREATE` statement
/// ([`TableInfo::create_ddl`], which carries the indexes but, by design, no
/// foreign-key references), its indexes and its foreign keys. Pure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableDdl {
    pub create: String,
    pub indexes: Vec<IndexPart>,
    pub foreign_keys: Vec<ForeignKeyPart>,
    /// [`fk_lines`], for the front ends that print the keys as text.
    pub fk_lines: Vec<String>,
}

/// [`TableDdl`] for `t` in `dialect`. Pure.
pub fn table_ddl(t: &TableInfo, dialect: SqlDialect, qualify: bool) -> TableDdl {
    TableDdl {
        create: t.create_ddl(dialect),
        indexes: t
            .indexes
            .iter()
            .map(|i| IndexPart {
                name: i.name.clone(),
                columns: i
                    .columns
                    .iter()
                    .map(|c| {
                        if c.descending {
                            format!("{} DESC", c.name)
                        } else {
                            c.name.clone()
                        }
                    })
                    .collect(),
                unique: i.unique,
                primary: i.is_primary(),
            })
            .collect(),
        foreign_keys: t
            .foreign_keys
            .iter()
            .map(|fk| ForeignKeyPart {
                name: fk.name.clone(),
                columns: fk.columns.clone(),
                references: namespaced(fk.ref_schema.as_deref(), &fk.ref_table, qualify),
                ref_columns: fk.ref_columns.clone(),
                on_delete: fk.on_delete.clone(),
                on_update: fk.on_update.clone(),
            })
            .collect(),
        fk_lines: fk_lines(t, qualify),
    }
}

/// A [`TableDdl`] as text: the `CREATE` statement, then a `Foreign keys:` list
/// when there are any — what `describe_table` hands the model and what
/// `describe --ddl` prints under the columns. Pure.
pub fn ddl_text(ddl: &TableDdl) -> String {
    let mut out = format!("{}\n", ddl.create);
    if !ddl.fk_lines.is_empty() {
        out.push_str("\nForeign keys:\n");
        for line in &ddl.fk_lines {
            out.push_str(&format!("- {}\n", line.trim_start_matches("FK: ")));
        }
    }
    out
}

/// `describe --ddl --format json`'s object: the columns as `describe` prints
/// them, then the statement, the indexes and the foreign keys as fields of
/// their own rather than one block of text. `columns` is the column rows
/// already rendered as a JSON array. Pure.
pub fn ddl_json(columns: serde_json::Value, ddl: &TableDdl) -> serde_json::Value {
    use serde_json::json;
    json!({
        "columns": columns,
        "create": ddl.create,
        "indexes": ddl.indexes.iter().map(|i| json!({
            "name": i.name,
            "columns": i.columns,
            "unique": i.unique,
            "primary": i.primary,
        })).collect::<Vec<_>>(),
        "foreign_keys": ddl.foreign_keys.iter().map(|f| json!({
            "name": f.name,
            "columns": f.columns,
            "references": f.references,
            "ref_columns": f.ref_columns,
            "on_delete": f.on_delete,
            "on_update": f.on_update,
        })).collect::<Vec<_>>(),
    })
}

/// The columns `schemaic search` prints.
pub const SEARCH_COLUMNS: [&str; 4] = ["kind", "name", "found_in", "snippet"];

/// A [`Search`] of one database as `schemaic search`'s rows: what the object
/// is, its name, whether the text was found in its `name`, a `column` name or
/// its `definition`, and the matching line of a definition. Pure.
pub fn search_result(s: &Search) -> schemaic_core::model::ResultSet {
    use crate::perf::{col, opt_text, text};
    let [kind, name, found_in, snippet] = SEARCH_COLUMNS;
    schemaic_core::model::ResultSet::from_rows(
        vec![
            col(kind, "TEXT"),
            col(name, "TEXT"),
            col(found_in, "TEXT"),
            col(snippet, "TEXT"),
        ],
        s.dbs
            .iter()
            .filter_map(|d| d.hits.as_ref().ok())
            .flatten()
            .map(|h| {
                vec![
                    text(h.kind),
                    text(h.name.clone()),
                    text(h.tier.word()),
                    opt_text(h.snippet.as_deref()),
                ]
            })
            .collect(),
    )
}

/// Where a search hit was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// The object's own name.
    Name,
    /// A column's name; the hit is named `table.column`.
    Column,
    /// The object's stored definition — a view's `SELECT`, a routine's,
    /// event's or trigger's body ([`schemaic_core::body_search`]).
    Body,
}

impl Tier {
    /// The word `schemaic search` prints for it.
    pub fn word(self) -> &'static str {
        match self {
            Tier::Name => "name",
            Tier::Column => "column",
            Tier::Body => "definition",
        }
    }
}

/// One search hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub tier: Tier,
    /// `table`, `view`, `function`, `procedure`, `event`, `trigger`, or
    /// `column`.
    pub kind: &'static str,
    /// As the caller should write it: namespace-qualified where the database
    /// needs it, `table.column` for a column, `trigger on table` for a trigger.
    pub name: String,
    /// The matching line of a [`Tier::Body`] hit.
    pub snippet: Option<String>,
}

/// One database's part of a [`Search`]: its hits, or why it could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbHits {
    pub database: String,
    pub hits: Result<Vec<Hit>, String>,
}

/// What [`search`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Search {
    /// Every database searched, in the order given — those with no hit too, so
    /// a front end can say how many it looked in.
    pub dbs: Vec<DbHits>,
    /// Hits across every database.
    pub total: usize,
    /// The cap stopped the search before the end.
    pub capped: bool,
}

/// Search `dbs` for `query`, at most `cap` hits: per database, the names of its
/// tables and views, then — when `full`, which means the catalogue was read in
/// full rather than as a name list — its routines' and events' names, its
/// columns' names, and last the definition bodies, the order Find Anywhere
/// searches in.
///
/// Names match through [`object_name_matches`], the one predicate every
/// schema search uses; bodies through [`body_hits`], which skips an object a
/// name tier has already listed — which is why the routines' and events' names
/// are searched here too: a routine whose name matched would otherwise be
/// reported by neither tier. Pure.
pub fn search(
    query: &str,
    dbs: &[(String, Result<DbSchema, String>)],
    full: bool,
    cap: usize,
) -> Search {
    let needle = query.to_lowercase();
    let hit = |name: &str| object_name_matches(name, &needle);
    let mut out = Search {
        dbs: Vec::with_capacity(dbs.len()),
        total: 0,
        capped: false,
    };
    for (database, schema) in dbs {
        let s = match schema {
            Ok(s) => s,
            Err(e) => {
                out.dbs.push(DbHits {
                    database: database.clone(),
                    hits: Err(e.clone()),
                });
                continue;
            }
        };
        let qualify = needs_qualifier(s);
        let mut hits = Vec::new();
        for t in s.tables.iter().filter(|t| hit(&t.name)) {
            hits.push(Hit {
                tier: Tier::Name,
                kind: if t.is_view { "view" } else { "table" },
                name: table_label(t, qualify),
                snippet: None,
            });
        }
        if full {
            for r in s.routines.iter().filter(|r| hit(&r.name)) {
                hits.push(Hit {
                    tier: Tier::Name,
                    kind: r.kind.label(),
                    name: namespaced(r.schema.as_deref(), &r.name, qualify),
                    snippet: None,
                });
            }
            for e in s.events.iter().filter(|e| hit(&e.name)) {
                hits.push(Hit {
                    tier: Tier::Name,
                    kind: "event",
                    name: namespaced(e.schema.as_deref(), &e.name, qualify),
                    snippet: None,
                });
            }
            for t in &s.tables {
                for c in t.columns.iter().filter(|c| hit(&c.name)) {
                    hits.push(Hit {
                        tier: Tier::Column,
                        kind: "column",
                        name: format!("{}.{}", table_label(t, qualify), c.name),
                        snippet: None,
                    });
                }
            }
        }
        let room = cap.saturating_sub(out.total);
        if hits.len() > room {
            hits.truncate(room);
            out.capped = true;
        }
        // One more than there is room for, so a body tier that would overflow
        // the cap is known to have done so.
        if full && !out.capped {
            let left = room - hits.len();
            let mut bodies = body_hits(s, query, left + 1);
            if bodies.len() > left {
                bodies.truncate(left);
                out.capped = true;
            }
            hits.extend(bodies.into_iter().map(|b| body_hit(b, qualify)));
        }
        out.total += hits.len();
        out.dbs.push(DbHits {
            database: database.clone(),
            hits: Ok(hits),
        });
        if out.capped {
            break;
        }
    }
    out
}

/// A [`schemaic_core::body_search::BodyHit`] as a [`Hit`].
fn body_hit(b: schemaic_core::body_search::BodyHit, qualify: bool) -> Hit {
    let (kind, name) = match &b.owner {
        BodyOwner::View { schema, name } => ("view", namespaced(schema.as_deref(), name, qualify)),
        BodyOwner::Routine(r) => (
            r.kind.label(),
            namespaced(r.schema.as_deref(), &r.name, qualify),
        ),
        BodyOwner::Event(e) => ("event", namespaced(e.schema.as_deref(), &e.name, qualify)),
        BodyOwner::Trigger {
            schema,
            table,
            name,
        } => (
            "trigger",
            format!(
                "{name} on {}",
                namespaced(schema.as_deref(), table, qualify)
            ),
        ),
    };
    Hit {
        tier: Tier::Body,
        kind,
        name,
        snippet: Some(b.snippet),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use schemaic_core::schema::{ColumnInfo, ForeignKeyInfo, IndexColumn, IndexInfo, RoutineInfo};

    fn col(name: &str) -> ColumnInfo {
        ColumnInfo {
            name: name.to_string(),
            type_name: "int".to_string(),
            ..Default::default()
        }
    }

    fn table(name: &str, cols: &[&str]) -> TableInfo {
        TableInfo {
            name: name.to_string(),
            columns: cols.iter().map(|c| col(c)).collect(),
            ..Default::default()
        }
    }

    fn view(name: &str, body: &str) -> TableInfo {
        TableInfo {
            is_view: true,
            view_definition: Some(body.to_string()),
            ..table(name, &[])
        }
    }

    fn routine(name: &str, body: &str) -> std::sync::Arc<RoutineInfo> {
        std::sync::Arc::new(RoutineInfo {
            name: name.to_string(),
            body: body.to_string(),
            ..Default::default()
        })
    }

    fn one(schema: DbSchema) -> Vec<(String, Result<DbSchema, String>)> {
        vec![("shop".to_string(), Ok(schema))]
    }

    fn names(s: &Search) -> Vec<(Tier, &str, String)> {
        s.dbs
            .iter()
            .flat_map(|d| d.hits.as_ref().map(|h| h.as_slice()).unwrap_or(&[]))
            .map(|h| (h.tier, h.kind, h.name.clone()))
            .collect()
    }

    /// **Refused before anything is dialled**: a statement has no place in a
    /// CSV — which printed the rows as CSV with a raw CREATE after them in the
    /// same stream, exit 0 — and a blank search would read a whole catalogue
    /// to find nothing.
    #[test]
    fn describe_and_search_refuse_what_cannot_mean_anything_before_dialling() {
        use crate::format::Format;
        assert!(describe_refusal(true, Format::Csv).unwrap().contains("CSV"));
        for f in [Format::Table, Format::Vertical, Format::Json, Format::Jsonl] {
            assert_eq!(describe_refusal(true, f), None, "{f:?}");
        }
        assert_eq!(describe_refusal(false, Format::Csv), None);
        for blank in ["", "   ", "\t\n"] {
            assert!(search_refusal(blank).is_some(), "{blank:?}");
        }
        assert_eq!(search_refusal(" orders "), None);
    }

    /// **`describe --ddl` reads the columns of the table it prints the DDL
    /// of.** With `app.orders` and `public.orders` both there, a bare
    /// `orders` resolves to `public.orders` in the catalogue — and the column
    /// read names that one exactly, where `to_regclass('orders')` could take
    /// `app.orders` off the search path.
    #[test]
    fn the_column_read_names_the_table_the_catalogue_found() {
        let in_schema = |s: &str| TableInfo {
            schema: Some(s.to_string()),
            ..table("orders", &["id"])
        };
        let schema = DbSchema {
            tables: vec![in_schema("app"), in_schema("public")],
            ..Default::default()
        };
        let found = describe_in(schema, "orders").unwrap();
        assert_eq!(found.table().schema.as_deref(), Some("public"));
        let sql = found
            .columns_sql(SqlDialect::Postgres, Some("shop"))
            .unwrap();
        assert!(
            sql.contains("to_regclass('\"public\".\"orders\"')"),
            "{sql}"
        );
        assert!(matches!(
            describe_in(DbSchema::default(), "orders"),
            Err(Lookup::NotFound)
        ));
    }

    /// Names, then columns, then bodies — and a body is found where no name
    /// says the word.
    #[test]
    fn a_full_search_goes_names_then_columns_then_bodies() {
        let schema = DbSchema {
            tables: vec![
                table("orders", &["customer_id"]),
                table("customers", &["id"]),
                view("v_big", "SELECT * FROM customers WHERE total > 100"),
            ],
            routines: vec![routine("refresh", "UPDATE customers SET seen = 1")],
            ..Default::default()
        };
        let s = search("customer", &one(schema), true, 200);
        assert_eq!(
            names(&s),
            vec![
                (Tier::Name, "table", "customers".to_string()),
                (Tier::Column, "column", "orders.customer_id".to_string()),
                (Tier::Body, "view", "v_big".to_string()),
                (Tier::Body, "function", "refresh".to_string()),
            ]
        );
        assert_eq!(s.total, 4);
        assert!(!s.capped);
        let body = &s.dbs[0].hits.as_ref().unwrap()[2];
        assert!(
            body.snippet.as_deref().unwrap().contains("customers"),
            "{body:?}"
        );
    }

    /// A routine whose name matches is a name hit — and so not lost, since the
    /// body tier skips what a name tier lists.
    #[test]
    fn a_routine_found_by_name_is_listed_once_as_a_name() {
        let schema = DbSchema {
            routines: vec![routine("customer_total", "RETURN customer_id")],
            ..Default::default()
        };
        let s = search("customer", &one(schema), true, 200);
        assert_eq!(
            names(&s),
            vec![(Tier::Name, "function", "customer_total".to_string())]
        );
    }

    /// A name list — the whole server's overview — has no columns and no
    /// bodies, so neither tier is searched.
    #[test]
    fn a_name_only_search_reads_no_columns_or_bodies() {
        let schema = DbSchema {
            tables: vec![
                table("orders", &["customer_id"]),
                view("v", "FROM customers"),
            ],
            routines: vec![routine("customer_total", "")],
            ..Default::default()
        };
        assert!(
            search("customer", &one(schema), false, 200).dbs[0]
                .hits
                .as_ref()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn the_cap_stops_every_tier_and_says_so() {
        let schema = DbSchema {
            tables: (0..5).map(|i| table(&format!("log_{i}"), &[])).collect(),
            ..Default::default()
        };
        let s = search("log", &one(schema.clone()), true, 3);
        assert_eq!(s.total, 3);
        assert!(s.capped);
        let s = search("log", &one(schema), true, 5);
        assert_eq!(s.total, 5);
        assert!(!s.capped, "exactly the cap is not past it");
    }

    #[test]
    fn a_body_tier_past_the_cap_is_capped() {
        let schema = DbSchema {
            tables: vec![
                view("a", "x_marker"),
                view("b", "x_marker"),
                view("c", "x_marker"),
            ],
            ..Default::default()
        };
        let s = search("marker", &one(schema), true, 2);
        assert_eq!(s.total, 2);
        assert!(s.capped);
    }

    #[test]
    fn a_database_that_could_not_be_read_keeps_its_error() {
        let dbs = vec![
            ("locked".to_string(), Err("access denied".to_string())),
            ("shop".to_string(), Ok(DbSchema::default())),
        ];
        let s = search("x", &dbs, false, 10);
        assert_eq!(s.dbs[0].hits, Err("access denied".to_string()));
        assert_eq!(s.dbs.len(), 2);
    }

    #[test]
    fn a_trigger_hit_names_its_table() {
        use schemaic_core::schema::TriggerInfo;
        let mut t = table("orders", &[]);
        t.triggers = vec![TriggerInfo {
            name: "audit".to_string(),
            action: schemaic_core::schema::TriggerAction::Body(
                "INSERT INTO log VALUES (NEW.marker_col)".to_string(),
            ),
            ..Default::default()
        }];
        let s = search(
            "marker_col",
            &one(DbSchema {
                tables: vec![t],
                ..Default::default()
            }),
            true,
            10,
        );
        assert_eq!(
            names(&s),
            vec![(Tier::Body, "trigger", "audit on orders".to_string())]
        );
    }

    #[test]
    fn a_table_ddl_carries_its_indexes_and_keys_as_parts() {
        let mut t = table("orders", &["id", "customer_id"]);
        t.indexes = vec![IndexInfo {
            name: "ix_customer".to_string(),
            columns: vec![IndexColumn {
                descending: true,
                ..IndexColumn::plain("customer_id")
            }],
            ..Default::default()
        }];
        t.foreign_keys = vec![ForeignKeyInfo {
            name: "fk_customer".to_string(),
            columns: vec!["customer_id".to_string()],
            ref_table: "customers".to_string(),
            ref_columns: vec!["id".to_string()],
            on_delete: Some("CASCADE".to_string()),
            ..Default::default()
        }];
        let ddl = table_ddl(&t, SqlDialect::MySql, false);
        assert!(ddl.create.starts_with("CREATE TABLE"), "{}", ddl.create);
        assert!(ddl.create.contains("ix_customer"), "{}", ddl.create);
        assert_eq!(ddl.indexes.len(), 1);
        assert_eq!(ddl.indexes[0].columns, vec!["customer_id DESC".to_string()]);
        assert!(!ddl.indexes[0].primary);
        assert_eq!(ddl.foreign_keys[0].references, "customers");
        assert_eq!(ddl.foreign_keys[0].on_delete.as_deref(), Some("CASCADE"));
        assert_eq!(
            ddl.fk_lines,
            vec!["FK: customer_id -> customers.id".to_string()]
        );
    }

    /// JSON carries each part as a field, never the whole as one text blob.
    #[test]
    fn the_ddl_json_has_a_field_per_part() {
        let mut t = table("orders", &["id"]);
        t.foreign_keys = vec![ForeignKeyInfo {
            name: "fk".to_string(),
            columns: vec!["id".to_string()],
            ref_table: "customers".to_string(),
            ref_columns: vec!["id".to_string()],
            ..Default::default()
        }];
        let ddl = table_ddl(&t, SqlDialect::Postgres, false);
        let v = ddl_json(serde_json::json!([{"column": "id"}]), &ddl);
        assert_eq!(v["columns"][0]["column"], "id");
        assert!(v["create"].as_str().unwrap().starts_with("CREATE TABLE"));
        assert!(v["indexes"].as_array().unwrap().is_empty());
        assert_eq!(v["foreign_keys"][0]["references"], "customers");
        assert_eq!(v["foreign_keys"][0]["on_delete"], serde_json::Value::Null);
    }

    #[test]
    fn the_ddl_text_lists_the_keys_under_the_statement() {
        let ddl = TableDdl {
            create: "CREATE TABLE t (a int);".to_string(),
            indexes: vec![],
            foreign_keys: vec![],
            fk_lines: vec!["FK: a -> u.id".to_string()],
        };
        assert_eq!(
            ddl_text(&ddl),
            "CREATE TABLE t (a int);\n\nForeign keys:\n- a -> u.id\n"
        );
        let bare = TableDdl {
            fk_lines: vec![],
            ..ddl
        };
        assert_eq!(ddl_text(&bare), "CREATE TABLE t (a int);\n");
    }

    #[test]
    fn a_search_becomes_one_row_per_hit() {
        let schema = DbSchema {
            tables: vec![table("orders", &["order_id"]), view("v", "FROM orders o")],
            ..Default::default()
        };
        let rs = search_result(&search("order", &one(schema), true, 10));
        let names: Vec<_> = rs.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, SEARCH_COLUMNS);
        assert_eq!(rs.row_count(), 3);
        let rows = format!("{:?}", rs);
        assert!(rows.contains("definition"), "{rows}");
    }

    /// The lookup's position is the table `find_described` resolves, so the
    /// two cannot disagree about which one was meant.
    #[test]
    fn the_lookup_resolves_qualified_and_bare_names() {
        let mut sales = table("orders", &[]);
        sales.schema = Some("sales".to_string());
        let mut public = table("orders", &[]);
        public.schema = Some("public".to_string());
        let schema = DbSchema {
            tables: vec![sales, public],
            ..Default::default()
        };
        assert_eq!(find_index(&schema, "sales.orders"), Some(0));
        assert_eq!(find_index(&schema, "orders"), Some(1));
        assert_eq!(find_index(&schema, "public.orders"), Some(1));
        assert_eq!(find_index(&schema, "nope"), None);
    }
}
