//! The canned SQL behind `schemaic tables` and `schemaic describe`.
//!
//! **Text, run through the one headless read path**, rather than a `Db` method
//! of its own: what these print is rows like any query's, so they go through
//! `query::read_only_query` — its gate, its read-only session, its deadline
//! and its cap — and `--format` means what it means everywhere. Only the SQL
//! is per dialect, because the question is: PostgreSQL and SQLite have no
//! `DESCRIBE`, and MySQL's `SHOW` output names its columns after the database.
//! Every dialect answers under the **same column names**, so a script reading
//! one engine's output reads the others'.
//!
//! **A name from the command line reaches the SQL only as a literal**, through
//! `export::sql_literal`, never spliced as an identifier. MySQL's doubles a
//! backslash, which is right because the read path makes it right: the
//! session `read_only_query` runs on has `NO_BACKSLASH_ESCAPES` taken out of
//! its `sql_mode` and read back (`mysql::enforce_session`), or the statement
//! is refused.

use schemaic_core::export::{ident_sql, sql_literal};
use schemaic_core::intel::SqlDialect;
use schemaic_core::model::Value;

/// The column names `tables` prints — `schema` first on PostgreSQL alone,
/// the one engine whose database holds more than one namespace.
///
/// Each type is spelled one way on every engine: `table`, `view`, and on
/// PostgreSQL `materialized view` and `foreign table`, which the other two do
/// not have. Sequences are listed on none.
///
/// On SQLite `database` is ignored: the file is the database, and every
/// operation opens its own connection, so nothing else is ever attached.
pub fn tables_sql(dialect: SqlDialect, database: Option<&str>) -> Option<String> {
    let q = |n: &str| ident_sql(n, dialect);
    Some(match dialect {
        // `DATABASE()` rather than a literal of the name: it is the database
        // the statement runs in, which is the one `-d` named. Without one it
        // is NULL and the listing is empty, so a database is required.
        // MariaDB's `TABLE_TYPE` has two more spellings of the same two
        // things — a system-versioned table is a table — and a `SEQUENCE`,
        // left out as PostgreSQL's listing leaves its sequences out.
        SqlDialect::MySql => {
            database?;
            format!(
                "SELECT CAST(TABLE_NAME AS CHAR) AS {name}, \
                 CASE TABLE_TYPE WHEN 'BASE TABLE' THEN 'table' \
                 WHEN 'SYSTEM VERSIONED' THEN 'table' \
                 WHEN 'VIEW' THEN 'view' WHEN 'SYSTEM VIEW' THEN 'view' END AS {ty} \
                 FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() \
                 AND TABLE_TYPE IN ('BASE TABLE', 'SYSTEM VERSIONED', 'VIEW', 'SYSTEM VIEW') \
                 ORDER BY TABLE_NAME",
                name = q("name"),
                ty = q("type"),
            )
        }
        // The catalog rather than `information_schema.tables`, which has no
        // materialized views. Partitions are left out — their parent is the
        // table — and so are the system and per-session temporary schemas.
        // Without a database this would list the maintenance database's
        // tables as though they were the connection's. The bare `NOT LIKE` is
        // on purpose, unlike `pg::user_schema_filter`'s `OPERATOR(…)`: this
        // runs through `read_only_query`, whose gate refuses `OPERATOR(` and
        // whose session refuses any operator a path schema defines at all.
        SqlDialect::Postgres => {
            database?;
            format!(
                "SELECT n.nspname AS {schema}, c.relname AS {name}, \
                 CASE c.relkind WHEN 'r' THEN 'table' WHEN 'p' THEN 'table' \
                 WHEN 'v' THEN 'view' WHEN 'm' THEN 'materialized view' \
                 WHEN 'f' THEN 'foreign table' END AS {ty} \
                 FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND NOT c.relispartition \
                 AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
                 AND n.nspname NOT LIKE 'pg\\_toast%' AND n.nspname NOT LIKE 'pg\\_temp\\_%' \
                 ORDER BY 1, 2",
                schema = q("schema"),
                name = q("name"),
                ty = q("type"),
            )
        }
        // The file is the database, so there is always one: `main`.
        SqlDialect::Sqlite => format!(
            "SELECT name AS {name}, type AS {ty} FROM \"main\".sqlite_master \
             WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
             ORDER BY name",
            name = q("name"),
            ty = q("type"),
        ),
        // Schemas inside a database, as on PostgreSQL, so `schema` comes
        // first here too. Without a database the connection is in the
        // login's default one — usually `master` — whose tables are not the
        // connection's.
        SqlDialect::MsSql => {
            database?;
            format!(
                "SELECT s.name AS {schema}, o.name AS {name}, \
                 CASE o.type WHEN 'U' THEN 'table' WHEN 'V' THEN 'view' END AS {ty} \
                 FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0 \
                 ORDER BY 1, 2",
                schema = q("schema"),
                name = q("name"),
                ty = q("type"),
            )
        }
        // The file's own catalog, schemas inside it as on PostgreSQL. Like
        // SQLite's the file always is one, so `database` is not needed.
        SqlDialect::DuckDb => format!(
            "SELECT schema_name AS {schema}, table_name AS {name}, 'table' AS {ty} \
             FROM duckdb_tables() WHERE database_name = current_database() AND NOT internal \
             UNION ALL \
             SELECT schema_name, view_name, 'view' \
             FROM duckdb_views() WHERE database_name = current_database() AND NOT internal \
             ORDER BY 1, 2",
            schema = q("schema"),
            name = q("name"),
            ty = q("type"),
        ),
    })
}

/// The columns `describe` prints, on every engine.
pub const DESCRIBE_COLUMNS: [&str; 5] = ["column", "type", "nullable", "default", "key"];

/// One table's (or view's) columns, in their declared order: name, type as
/// the engine spells it, `YES`/`NO` for nullable, the default's expression,
/// and a key marker in MySQL's own `COLUMN_KEY` words. How much of it an
/// engine can say differs: MySQL gives its own `PRI`/`UNI`/`MUL`, PostgreSQL
/// `PRI` and `UNI` (a single-column unique index, not a partial one), and
/// SQLite `PRI` alone, since `pragma_table_xinfo` says nothing of unique
/// indexes. `None` when the dialect needs a database and there is none; on
/// SQLite `database` is ignored, as in [`tables_sql`].
///
/// **No rows means no such table**, which the caller reports; a relation with
/// no columns at all (PostgreSQL allows `CREATE TABLE t ()`) reads the same,
/// and is rare enough to take the wrong message.
pub fn describe_sql(dialect: SqlDialect, database: Option<&str>, table: &str) -> Option<String> {
    relation_sql(dialect, database, Relation::Typed(table))
}

/// [`describe_sql`] for a table a catalogue read already found: its own
/// namespace and name, read as exactly that relation rather than resolved
/// again by the server's rules. `describe --ddl` takes its columns from here,
/// so the rows and the CREATE statement under them are one table's.
pub fn describe_found_sql(
    dialect: SqlDialect,
    database: Option<&str>,
    schema: Option<&str>,
    name: &str,
) -> Option<String> {
    relation_sql(dialect, database, Relation::Found { schema, name })
}

/// How the table [`relation_sql`] reads was named.
#[derive(Clone, Copy)]
enum Relation<'a> {
    /// As the user typed it, resolved the way the server resolves a name.
    Typed(&'a str),
    /// As a catalogue read found it: matched exactly.
    Found {
        schema: Option<&'a str>,
        name: &'a str,
    },
}

fn relation_sql(dialect: SqlDialect, database: Option<&str>, rel: Relation) -> Option<String> {
    let q = |n: &str| ident_sql(n, dialect);
    let lit = |s: &str| sql_literal(&Value::Str(s.to_string()), dialect);
    // What `to_regclass`/`OBJECT_ID` are handed: the typed text as it is, or
    // the found relation as quoted identifiers, which they read exactly.
    let server_name = |rel: Relation| match rel {
        Relation::Typed(t) => lit(t),
        Relation::Found { schema, name } => lit(&match schema {
            Some(s) => format!("{}.{}", q(s), q(name)),
            None => q(name),
        }),
    };
    // MySQL and SQLite compare the bare name: the schema is the database.
    let bare = match rel {
        Relation::Typed(t) => t,
        Relation::Found { name, .. } => name,
    };
    let [column, ty, nullable, default, key] = DESCRIBE_COLUMNS.map(q);
    Some(match dialect {
        SqlDialect::MySql => {
            database?;
            format!(
                "SELECT CAST(COLUMN_NAME AS CHAR) AS {column}, \
                 CAST(COLUMN_TYPE AS CHAR) AS {ty}, \
                 CAST(IS_NULLABLE AS CHAR) AS {nullable}, \
                 CAST(COLUMN_DEFAULT AS CHAR) AS {default}, \
                 CAST(COLUMN_KEY AS CHAR) AS {key} \
                 FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = {table} \
                 ORDER BY ORDINAL_POSITION",
                table = lit(bare),
            )
        }
        // `to_regclass` reads the name the way the server reads one: through
        // the search path when bare, `schema.table` when qualified, and
        // case-folded unless double-quoted — so `describe public.orders` and
        // `describe '"Mixed"'` both mean what they would in a query. A name it
        // cannot find is NULL, which matches no row. It also finds an index
        // or a sequence, so the relation has to be of a kind `tables` lists.
        SqlDialect::Postgres => {
            database?;
            format!(
                "SELECT a.attname AS {column}, \
                 pg_catalog.format_type(a.atttypid, a.atttypmod) AS {ty}, \
                 CASE WHEN a.attnotnull THEN 'NO' ELSE 'YES' END AS {nullable}, \
                 pg_catalog.pg_get_expr(d.adbin, d.adrelid) AS {default}, \
                 CASE WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_index i \
                   WHERE i.indrelid = a.attrelid AND i.indisprimary \
                   AND a.attnum = ANY (i.indkey)) THEN 'PRI' \
                 WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_index i \
                   WHERE i.indrelid = a.attrelid AND i.indisunique AND i.indnatts = 1 \
                   AND i.indpred IS NULL AND i.indkey[0] = a.attnum) THEN 'UNI' \
                 ELSE '' END AS {key} \
                 FROM pg_catalog.pg_attribute a \
                 JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
                 LEFT JOIN pg_catalog.pg_attrdef d \
                   ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                 WHERE a.attrelid = pg_catalog.to_regclass({table}) \
                 AND c.relkind IN ('r', 'p', 'v', 'm', 'f') \
                 AND a.attnum > 0 AND NOT a.attisdropped \
                 ORDER BY a.attnum",
                table = server_name(rel),
            )
        }
        // `pragma_table_xinfo` as a table-valued function, so it can be a
        // `SELECT` — the only head the read gate lets through — and take the
        // same aliases as the other two. `xinfo`, not `info`: only it reports
        // a generated column (`hidden` 2 or 3), and `hidden = 1` is a virtual
        // table's hidden column, which is no column of the table's rows (as
        // `db::sqlite`'s own column read has it). Its `pk` is the column's
        // position in the primary key, `0` when it is not in one.
        SqlDialect::Sqlite => format!(
            "SELECT name AS {column}, type AS {ty}, \
             CASE WHEN \"notnull\" THEN 'NO' ELSE 'YES' END AS {nullable}, \
             dflt_value AS {default}, \
             CASE WHEN pk > 0 THEN 'PRI' ELSE '' END AS {key} \
             FROM pragma_table_xinfo({table}, 'main') WHERE hidden <> 1 ORDER BY cid",
            table = lit(bare),
        ),
        // `OBJECT_ID` reads the name as the server reads one — through the
        // login's default schema when bare, `schema.table` when qualified —
        // and the object has to be a table or a view, as `tables` lists. The
        // type is spelled as it was declared, from `sys.types` and the
        // column's sizes (`max_length` is in bytes, so an `n` type's length is
        // half of it); `UNI` is a single-column unfiltered unique index, as on
        // PostgreSQL.
        SqlDialect::MsSql => {
            database?;
            format!(
                "SELECT c.name AS {column}, \
                 CASE WHEN t.name IN ('varchar', 'char', 'varbinary', 'binary') \
                   THEN t.name + '(' + CASE WHEN c.max_length = -1 THEN 'max' \
                     ELSE CAST(c.max_length AS varchar(10)) END + ')' \
                 WHEN t.name IN ('nvarchar', 'nchar') \
                   THEN t.name + '(' + CASE WHEN c.max_length = -1 THEN 'max' \
                     ELSE CAST(c.max_length / 2 AS varchar(10)) END + ')' \
                 WHEN t.name IN ('decimal', 'numeric') \
                   THEN t.name + '(' + CAST(c.precision AS varchar(3)) + ',' \
                     + CAST(c.scale AS varchar(3)) + ')' \
                 WHEN t.name IN ('datetime2', 'datetimeoffset', 'time') \
                   THEN t.name + '(' + CAST(c.scale AS varchar(3)) + ')' \
                 ELSE t.name END AS {ty}, \
                 CASE WHEN c.is_nullable = 1 THEN 'YES' ELSE 'NO' END AS {nullable}, \
                 OBJECT_DEFINITION(c.default_object_id) AS {default}, \
                 CASE WHEN EXISTS (SELECT 1 FROM sys.index_columns ic \
                   JOIN sys.indexes i ON i.object_id = ic.object_id AND i.index_id = ic.index_id \
                   WHERE i.is_primary_key = 1 AND ic.object_id = c.object_id \
                   AND ic.column_id = c.column_id) THEN 'PRI' \
                 WHEN EXISTS (SELECT 1 FROM sys.index_columns ic \
                   JOIN sys.indexes i ON i.object_id = ic.object_id AND i.index_id = ic.index_id \
                   WHERE i.is_unique = 1 AND i.has_filter = 0 AND ic.object_id = c.object_id \
                   AND ic.column_id = c.column_id AND ic.is_included_column = 0 \
                   AND (SELECT COUNT(*) FROM sys.index_columns k \
                        WHERE k.object_id = i.object_id AND k.index_id = i.index_id \
                        AND k.is_included_column = 0) = 1) THEN 'UNI' \
                 ELSE '' END AS {key} \
                 FROM sys.columns c \
                 JOIN sys.types t ON t.user_type_id = c.user_type_id \
                 JOIN sys.objects o ON o.object_id = c.object_id \
                 WHERE c.object_id = OBJECT_ID({table}) AND o.type IN ('U', 'V') \
                 ORDER BY c.column_id",
                table = server_name(rel),
            )
        }
        // `duckdb_columns()` over the file's catalog. DuckDB matches a name
        // whatever its case, so the comparison does too; `schema.table` names
        // a schema, and a bare name is the session's current one. `PRI` and
        // `UNI` from `duckdb_constraints()`, as on PostgreSQL.
        SqlDialect::DuckDb => {
            let (schema, name) = match rel {
                Relation::Typed(table) => match table.split_once('.') {
                    Some((s, t)) => (lit(s), lit(t)),
                    None => ("current_schema()".to_string(), lit(table)),
                },
                Relation::Found { schema, name } => (
                    schema.map_or_else(|| "current_schema()".to_string(), lit),
                    lit(name),
                ),
            };
            format!(
                "SELECT c.column_name AS {column}, c.data_type AS {ty}, \
                 CASE WHEN c.is_nullable THEN 'YES' ELSE 'NO' END AS {nullable}, \
                 c.column_default AS {default}, \
                 CASE WHEN EXISTS (SELECT 1 FROM duckdb_constraints() k \
                   WHERE k.database_name = c.database_name AND k.schema_name = c.schema_name \
                   AND k.table_name = c.table_name AND k.constraint_type = 'PRIMARY KEY' \
                   AND list_contains(k.constraint_column_names, c.column_name)) THEN 'PRI' \
                 WHEN EXISTS (SELECT 1 FROM duckdb_constraints() k \
                   WHERE k.database_name = c.database_name AND k.schema_name = c.schema_name \
                   AND k.table_name = c.table_name AND k.constraint_type = 'UNIQUE' \
                   AND k.constraint_column_names = [c.column_name]) THEN 'UNI' \
                 ELSE '' END AS {key} \
                 FROM duckdb_columns() c \
                 WHERE c.database_name = current_database() \
                 AND lower(c.schema_name) = lower({schema}) \
                 AND lower(c.table_name) = lower({name}) \
                 ORDER BY c.column_index",
            )
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [SqlDialect; 5] = SqlDialect::ALL;

    /// **What these run is a read the gate lets through**, on every engine —
    /// the same gate a typed `query` meets, so a canned statement it refused
    /// would fail every `tables` before it reached a server.
    #[test]
    fn every_canned_statement_passes_the_read_gate() {
        for d in ALL {
            let tables = tables_sql(d, Some("app")).unwrap();
            assert_eq!(crate::query::gate(&tables, d), Ok(tables.as_str()), "{d:?}");
            let describe = describe_sql(d, Some("app"), "orders").unwrap();
            assert_eq!(
                crate::query::gate(&describe, d),
                Ok(describe.as_str()),
                "{d:?}"
            );
        }
    }

    /// **Without a database MySQL and PostgreSQL have no answer** — MySQL's
    /// would be empty and PostgreSQL's the maintenance database's — while a
    /// SQLite file always is one.
    #[test]
    fn only_a_file_database_needs_no_database_named() {
        for d in [SqlDialect::MySql, SqlDialect::Postgres, SqlDialect::MsSql] {
            assert!(tables_sql(d, None).is_none(), "{d:?}");
            assert!(describe_sql(d, None, "t").is_none(), "{d:?}");
        }
        let sqlite = tables_sql(SqlDialect::Sqlite, None).unwrap();
        assert!(sqlite.contains("\"main\".sqlite_master"), "{sqlite}");
        let sqlite = describe_sql(SqlDialect::Sqlite, None, "t").unwrap();
        assert!(
            sqlite.contains("pragma_table_xinfo('t', 'main')"),
            "{sqlite}"
        );
    }

    /// **A table name is a literal, never an identifier spliced in** — a
    /// quote in it is doubled, so it cannot end the string and begin a
    /// statement.
    #[test]
    fn a_table_name_reaches_the_sql_only_as_a_literal() {
        for d in ALL {
            let sql = describe_sql(d, Some("app"), "o'; DROP TABLE x; --").unwrap();
            assert!(sql.contains("'o''; DROP TABLE x; --'"), "{d:?}: {sql}");
            assert_eq!(crate::query::gate(&sql, d), Ok(sql.as_str()), "{d:?}");
        }
    }

    /// **A table the catalogue found is read as exactly that table** — its
    /// namespace and name quoted as identifiers inside the literal, so neither
    /// the search path, the login's default schema nor case folding can pick
    /// another one. `describe --ddl` printed `app.orders`' columns over
    /// `public.orders`' CREATE statement when the two resolvers disagreed.
    #[test]
    fn a_found_table_is_read_by_its_own_namespace_and_name() {
        let pg = describe_found_sql(SqlDialect::Postgres, Some("shop"), Some("public"), "orders")
            .unwrap();
        assert!(pg.contains("to_regclass('\"public\".\"orders\"')"), "{pg}");
        let pg =
            describe_found_sql(SqlDialect::Postgres, Some("shop"), Some("app"), "Or'ders").unwrap();
        assert!(pg.contains("to_regclass('\"app\".\"Or''ders\"')"), "{pg}");
        let ms =
            describe_found_sql(SqlDialect::MsSql, Some("shop"), Some("dbo"), "orders").unwrap();
        assert!(ms.contains("OBJECT_ID(N'[dbo].[orders]')"), "{ms}");
        let my = describe_found_sql(SqlDialect::MySql, Some("shop"), None, "Orders").unwrap();
        assert!(my.contains("TABLE_NAME = 'Orders'"), "{my}");
        for d in ALL {
            let sql =
                describe_found_sql(d, Some("app"), Some("s"), "o'; DROP TABLE x; --").unwrap();
            assert_eq!(crate::query::gate(&sql, d), Ok(sql.as_str()), "{d:?}");
        }
    }

    /// A found name holding a dot is one name, not a namespace and a name —
    /// what the typed form's split would make of it — on the linked engine.
    #[test]
    fn a_found_duckdb_table_with_a_dot_in_its_name_is_that_table() {
        let setup = [
            "CREATE SCHEMA a",
            "CREATE TABLE a.b (wrong INTEGER)",
            "CREATE TABLE main.\"a.b\" (right_one INTEGER)",
        ];
        let typed = duckdb_rows(
            &setup,
            &describe_sql(SqlDialect::DuckDb, None, "a.b").unwrap(),
        );
        assert_eq!(typed[0][0], "wrong");
        let found = duckdb_rows(
            &setup,
            &describe_found_sql(SqlDialect::DuckDb, None, Some("main"), "a.b").unwrap(),
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0][0], "right_one");
    }

    /// Every engine answers under one set of names, quoted, since `default`,
    /// `key` and `column` are reserved words on at least one of them.
    #[test]
    fn every_engine_answers_under_the_same_column_names() {
        for d in ALL {
            let sql = describe_sql(d, Some("app"), "t").unwrap();
            for name in DESCRIBE_COLUMNS {
                assert!(sql.contains(&ident_sql(name, d)), "{d:?} {name}: {sql}");
            }
            let sql = tables_sql(d, Some("app")).unwrap();
            for name in ["name", "type"] {
                assert!(sql.contains(&ident_sql(name, d)), "{d:?} {name}: {sql}");
            }
        }
    }

    /// Run a canned SQLite statement against an in-memory database built by
    /// `setup`, and return its rows as text.
    fn sqlite_rows(setup: &str, sql: &str) -> Vec<Vec<String>> {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(setup).unwrap();
        let mut stmt = db.prepare(sql).unwrap();
        let n = stmt.column_count();
        stmt.query_map([], |r| {
            (0..n)
                .map(|i| {
                    Ok(match r.get_ref(i)? {
                        rusqlite::types::ValueRef::Null => "NULL".to_string(),
                        rusqlite::types::ValueRef::Integer(v) => v.to_string(),
                        v => v.as_str().unwrap_or("?").to_string(),
                    })
                })
                .collect()
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    }

    /// **The file is the database.** Every operation opens its own connection,
    /// so nothing but `main` is ever attached, and a `-d` (or a
    /// `SCHEMAIC_DATABASE` meant for another engine) is ignored as `query`
    /// ignores it — it read as a schema name and failed with exit 4, "retry
    /// may work", on a command line that never could.
    #[test]
    fn a_sqlite_listing_ignores_the_database_it_is_given() {
        let setup = "CREATE TABLE t (id INTEGER PRIMARY KEY); CREATE VIEW v AS SELECT 1;";
        for db in [None, Some("shop"), Some("a\"b")] {
            let tables = sqlite_rows(setup, &tables_sql(SqlDialect::Sqlite, db).unwrap());
            assert_eq!(tables, [["t", "table"], ["v", "view"]], "{db:?}");
            let columns = sqlite_rows(setup, &describe_sql(SqlDialect::Sqlite, db, "t").unwrap());
            assert_eq!(columns.len(), 1, "{db:?}");
        }
    }

    /// **A generated column is a column.** `pragma_table_info` leaves it out
    /// — only `table_xinfo` reports one — so `describe` answered a different
    /// column set on SQLite than on the servers, successfully.
    #[test]
    fn a_sqlite_describe_lists_generated_columns() {
        let rows = sqlite_rows(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INT NOT NULL, \
             b INT GENERATED ALWAYS AS (a * 2) VIRTUAL, \
             c INT GENERATED ALWAYS AS (a + 1) STORED, s TEXT DEFAULT 'x');",
            &describe_sql(SqlDialect::Sqlite, None, "t").unwrap(),
        );
        let names: Vec<&str> = rows.iter().map(|r| r[0].as_str()).collect();
        assert_eq!(names, ["id", "a", "b", "c", "s"]);
        assert_eq!(rows[0][4], "PRI");
        assert_eq!(rows[1][2], "NO");
        assert_eq!(rows[4][3], "'x'");
    }

    /// `sql` run on a DuckDB [`schemaic_db::duckdb::DataSession`] — in memory,
    /// no file — after each statement of `setup`, as the grid shows its cells.
    fn duckdb_rows(setup: &[&str], sql: &str) -> Vec<Vec<String>> {
        let session = schemaic_db::duckdb::DataSession::open().unwrap();
        let db = schemaic_db::Db::from_parts(
            schemaic_db::Engine::DuckDb,
            String::new(),
            0,
            String::new(),
            String::new(),
            session.target().to_string(),
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let token = tokio_util::sync::CancellationToken::new;
            for s in setup {
                db.fetch_query(None, s, 1, token()).await.unwrap();
            }
            let rs = db.fetch_query(None, sql, 100, token()).await.unwrap();
            (0..rs.row_count())
                .map(|r| {
                    (0..rs.columns.len())
                        .map(|c| {
                            rs.cell(r, c)
                                .map_or_else(String::new, |v| v.display().to_string())
                        })
                        .collect()
                })
                .collect()
        })
    }

    /// **DuckDB's catalogue SQL runs on the linked engine** — its column
    /// names and its list-valued `constraint_column_names` are the kind a
    /// release renames, and only the read gate had seen this text. A key, a
    /// single-column unique, a default, a view, and a `Schema.Table` looked up
    /// in another case.
    #[test]
    fn duckdb_tables_and_describe_run_on_the_linked_engine() {
        let setup = [
            "CREATE SCHEMA \"Sales\"",
            "CREATE TABLE \"Sales\".\"Orders\" (id INTEGER PRIMARY KEY, code VARCHAR UNIQUE, \
             note VARCHAR DEFAULT 'x', a INTEGER, b INTEGER, UNIQUE (a, b))",
            "CREATE VIEW main.recent AS SELECT 1 AS n",
        ];
        let tables = duckdb_rows(&setup, &tables_sql(SqlDialect::DuckDb, None).unwrap());
        assert_eq!(
            tables,
            vec![
                vec!["Sales".to_string(), "Orders".into(), "table".into()],
                vec!["main".to_string(), "recent".into(), "view".into()],
            ]
        );
        let cols = duckdb_rows(
            &setup,
            &describe_sql(SqlDialect::DuckDb, None, "sales.orders").unwrap(),
        );
        let names: Vec<&str> = cols.iter().map(|r| r[0].as_str()).collect();
        assert_eq!(names, ["id", "code", "note", "a", "b"]);
        assert_eq!(cols[0][4], "PRI");
        assert_eq!(cols[0][2], "NO");
        assert_eq!(cols[1][4], "UNI");
        assert_eq!(cols[2][2], "YES");
        assert!(cols[2][3].contains('x'), "{:?}", cols[2]);
        // A unique pair is no uniqueness of either column.
        assert_eq!(cols[3][4], "");
        assert_eq!(cols[4][4], "");
        // A bare name is the session's current schema.
        let view = duckdb_rows(
            &setup,
            &describe_sql(SqlDialect::DuckDb, None, "recent").unwrap(),
        );
        assert_eq!(view.len(), 1);
        assert_eq!(view[0][0], "n");
    }

    /// **PostgreSQL describes what `tables` lists**, and nothing else:
    /// `to_regclass` finds an index or a sequence too, which was printed as a
    /// table. And a partial unique index is no uniqueness of the column.
    #[test]
    fn a_postgres_describe_is_of_a_listed_relation_only() {
        let sql = describe_sql(SqlDialect::Postgres, Some("app"), "orders").unwrap();
        assert!(
            sql.contains("c.relkind IN ('r', 'p', 'v', 'm', 'f')"),
            "{sql}"
        );
        let tables = tables_sql(SqlDialect::Postgres, Some("app")).unwrap();
        assert!(tables.contains("c.relkind IN ('r', 'p', 'v', 'm', 'f')"));
        assert!(sql.contains("i.indpred IS NULL"), "{sql}");
    }

    /// **One spelling per type on MySQL and MariaDB too.** MariaDB's
    /// `TABLE_TYPE` also says `SYSTEM VERSIONED` (a table) and `SYSTEM VIEW`,
    /// and lists sequences, which PostgreSQL's listing leaves out; each went
    /// through as its own lower-cased word.
    #[test]
    fn a_mysql_listing_spells_every_type_one_way() {
        let sql = tables_sql(SqlDialect::MySql, Some("app")).unwrap();
        assert!(
            sql.contains("WHEN 'SYSTEM VERSIONED' THEN 'table'"),
            "{sql}"
        );
        assert!(sql.contains("WHEN 'SYSTEM VIEW' THEN 'view'"), "{sql}");
        assert!(!sql.contains("LOWER("), "no type passes through: {sql}");
        assert!(
            sql.contains("TABLE_TYPE IN ('BASE TABLE', 'SYSTEM VERSIONED', 'VIEW', 'SYSTEM VIEW')"),
            "{sql}"
        );
    }
}
