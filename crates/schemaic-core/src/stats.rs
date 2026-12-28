//! Table statistics — the numbers behind *"is this table big enough to worry
//! about"*, and how much of each one to believe.
//!
//! Every field here is an [`Option`], and that is the whole design. The three
//! engines do not publish the same facts, do not refresh them on the same
//! schedule, and SQLite publishes sizes and nothing else; a struct of plain `u64`s
//! would have to invent a zero for each gap, and a fabricated `0 rows` is worse
//! than an empty cell. So the UI asks *is this figure present*, never *which
//! database is this* — the capability rule, applied to reading rather than
//! writing.
//!
//! **Nothing in here is exact unless it says so.** InnoDB's `TABLE_ROWS` is
//! sampled from a handful of index pages and is routinely off by tens of
//! percent; PostgreSQL's `reltuples` is only as good as the last `ANALYZE` and
//! is `-1` on a table that has never had one. [`RowCount`] carries which kind a
//! figure is so a caller cannot print an estimate as a fact, and [`Freshness`]
//! carries *why* it might be wrong so the modal can say so in words. The exact
//! answer costs a `SELECT COUNT(*)` and is a thing the user asks for.
//!
//! The app fetches these for a whole database at once and lazily — see
//! `schemaic_db::Db::fetch_table_stats`. Pure and unit-tested here; the SQL that
//! fills it lives in the db crate.

use std::collections::HashMap;
use std::fmt;

use crate::intel::SqlDialect;
use crate::schema::TableShape;
use crate::text::human_count;

/// A row figure and whether the engine actually counted.
///
/// Two variants rather than a `u64` plus a `bool` because the label differs in
/// kind, not just in wording: an exact count is worth printing in full
/// (`4,213,551` — the user may be comparing it to something), while an estimate
/// that precise would be a lie told to three more digits than it has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowCount {
    /// A real `SELECT COUNT(*)`, as of when it ran.
    Exact(u64),
    /// The server's own estimate, from whatever it samples.
    Estimate(u64),
}

impl RowCount {
    /// The figure itself, whichever kind it is.
    pub fn value(self) -> u64 {
        match self {
            RowCount::Exact(n) | RowCount::Estimate(n) => n,
        }
    }

    pub fn is_estimate(self) -> bool {
        matches!(self, RowCount::Estimate(_))
    }

    /// The word this figure is qualified with, wherever it is printed — the
    /// panel's caption under it and the Markdown's suffix after it.
    ///
    /// One word, because the two surfaces are the same claim about the same
    /// number and they had drifted into two vocabularies ("(estimated)" against
    /// "(estimate)") with only the second of them tested.
    pub fn qualifier(self) -> &'static str {
        if self.is_estimate() {
            "estimated"
        } else {
            "counted"
        }
    }

    /// How the figure is printed: `4,213,551` exact, `~4.2m` estimated.
    ///
    /// The estimate goes through [`human_count`], the same printer the grid's
    /// stats line uses, so `200k` means one thing in this app.
    pub fn label(self) -> String {
        match self {
            RowCount::Exact(n) => group_digits(n),
            RowCount::Estimate(n) => format!("~{}", human_count(n as usize)),
        }
    }
}

/// `4213551` → `4,213,551`. Thousands separators, for a figure precise enough to
/// deserve them.
///
/// English's comma, for the CLI, the clipboard's Markdown and core's English;
/// the interface marks what it shows through [`crate::text::remark`].
pub fn group_digits(n: u64) -> String {
    crate::text::group_digits(&n.to_string(), crate::text::NumberMarks::ENGLISH.group)
}

/// Why a statistic might be out of date — the sentence the modal owes the user
/// next to a number it can't stand behind.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Freshness {
    /// The engine didn't say, or wasn't asked.
    #[default]
    Unknown,
    /// Refreshed by `ANALYZE` / autovacuum, and no fresher. `Some(when)` is the
    /// server's own timestamp text for the last one; `None` means it has never
    /// been analyzed — which is usually also why the row estimate is missing.
    Analyzed(Option<String>),
    /// Served from a server-side cache with a configured maximum age, in seconds
    /// (MySQL's `information_schema_stats_expiry`, which **defaults to 86400** —
    /// a day). `0` disables the cache, so the figures are read live.
    CachedUpTo(u64),
}

impl Freshness {
    /// The caveat to print under the numbers, or `None` when there is nothing
    /// honest to add.
    pub fn note(&self) -> Option<String> {
        match self {
            Freshness::Unknown => None,
            Freshness::Analyzed(None) => Some(
                "This table has never been analysed, so the server has no row estimate for it. \
                 Run ANALYZE, or count the rows."
                    .to_string(),
            ),
            Freshness::Analyzed(Some(when)) => {
                Some(format!("Estimated as of the last ANALYZE, {when}."))
            }
            Freshness::CachedUpTo(0) => {
                Some("Read live — this server has information_schema_stats_expiry = 0.".to_string())
            }
            Freshness::CachedUpTo(secs) => Some(format!(
                "Server-cached: these figures may be up to {} old \
                 (information_schema_stats_expiry = {secs}).",
                format_age(*secs)
            )),
        }
    }
}

/// One index's share of the table — what it costs, and whether anything uses it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IndexStats {
    pub name: String,
    /// On-disk size, where the engine breaks it out per index (PostgreSQL does;
    /// MySQL reports one `INDEX_LENGTH` for the table).
    pub bytes: Option<u64>,
    /// Estimated distinct values in the index's leading columns — MySQL's
    /// `STATISTICS.CARDINALITY`. Low cardinality on a large table is the shape of
    /// an index that can't narrow much.
    ///
    /// **Read it through [`IndexStats::cardinality_label`], never with
    /// `group_digits`**: it is a sample, and the figure printed to seven digits
    /// with thousands separators was the one place in this module where an
    /// estimate was not marked as one.
    pub cardinality: Option<u64>,
    /// How many times the server has used this index **since its counters were
    /// last reset**.
    ///
    /// `None` is *"the engine wouldn't say"* — Performance Schema off or not
    /// granted on MySQL, stats collector off on PostgreSQL — and is emphatically
    /// not zero. [`IndexStats::is_unused`] depends on the distinction.
    pub scans: Option<u64>,
    pub is_primary: bool,
    pub is_unique: bool,
}

/// What an index says about itself after its name, in order — the one decision
/// about which of its figures are worth printing and in what words.
///
/// Both surfaces call it: the properties panel joins them with `·`, the copied
/// Markdown with `, `. The rules are small and each has a wrong answer that reads
/// as a *different fact*, which is why they are here rather than in a view:
///
/// - a **counted zero** prints no scan fact at all, because
///   [`unused_note`] beside it already says so in words and "0 scans" would only
///   repeat it;
/// - an **absent** count prints "usage not counted" out loud, because a blank
///   there reads as "no scans" — and the difference between the two is the
///   difference between "drop this index" and "nobody was counting";
/// - any other count prints, because the *size* of the number is the point.
pub fn index_facts(ix: &IndexStats) -> Vec<String> {
    index_fact_list(ix)
        .into_iter()
        .map(IndexFact::message)
        .collect()
}

/// [`index_facts`]' decision as values, for the interface to word.
pub fn index_fact_list(ix: &IndexStats) -> Vec<IndexFact> {
    let mut facts = Vec::new();
    if let Some(b) = ix.bytes {
        facts.push(IndexFact::Size(b));
    }
    if let Some(c) = ix.cardinality_label() {
        facts.push(IndexFact::Cardinality(c));
    }
    match ix.scans {
        Some(0) => {}
        Some(n) => facts.push(IndexFact::Scans(n)),
        None => facts.push(IndexFact::NotCounted),
    }
    facts
}

/// One of [`index_fact_list`]'s facts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexFact {
    /// The index's size on disk, in bytes.
    Size(u64),
    /// Its sampled cardinality, as [`IndexStats::cardinality_label`] prints it.
    Cardinality(String),
    /// How many times it was used — never zero, which [`unused_note`] says.
    Scans(u64),
    /// The engine did not count its use.
    NotCounted,
}

impl IndexFact {
    /// The fact in English.
    pub fn message(self) -> String {
        match self {
            IndexFact::Size(b) => format_bytes(b),
            IndexFact::Cardinality(c) => format!("cardinality {c}"),
            IndexFact::Scans(n) => format!(
                "{} {}",
                RowCount::Exact(n).label(),
                crate::text::plural(n as usize, "scan", "scans")
            ),
            IndexFact::NotCounted => "usage not counted".to_string(),
        }
    }
}

/// What [`IndexStats::is_unused`] is worth saying out loud.
///
/// Worded as an observation with its window attached, because that is all the
/// counter can support: it resets when the server does, and a nightly job's index
/// looks identical to a dead one. Shared with the exported Markdown, where the
/// window matters more still — the sentence may be read in a ticket weeks later.
pub fn unused_note() -> &'static str {
    "never used since the server's counters were reset"
}

/// What the **Count rows** control is, given what the last count did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountOffer {
    /// Offer the button: no exact count is in hand.
    Ask,
    /// A count is running.
    Running,
    /// An exact count is in hand, so there is nothing left to press — pressing
    /// again would re-scan the table to print the number already in the headline.
    Done,
}

/// What goes beside the control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountHint {
    /// The last count failed; its message is the hint.
    Error,
    /// The warning that belongs *before* the press: this is a full scan.
    Slow,
}

/// The **Count rows** row of the properties panel: the control, and whatever goes
/// beside it — or `None` when the whole row is to disappear.
///
/// `None` is the state worth having a function for: with an exact count in hand
/// and no error, both halves are empty, and a row rendered anyway leaves a blank
/// band where the control used to be.
pub fn count_row_state(
    counted: bool,
    counting: bool,
    has_error: bool,
) -> Option<(CountOffer, Option<CountHint>)> {
    let offer = match (counted, counting) {
        (true, _) => CountOffer::Done,
        (false, true) => CountOffer::Running,
        (false, false) => CountOffer::Ask,
    };
    let hint = match (has_error, counted) {
        (true, _) => Some(CountHint::Error),
        // Counted: the caption under the headline already reads "rows (counted)",
        // so a second line asserting it is just a line.
        (false, true) => None,
        (false, false) => Some(CountHint::Slow),
    };
    (offer != CountOffer::Done || hint.is_some()).then_some((offer, hint))
}

impl IndexStats {
    /// How this index's cardinality is printed, or `None` when the engine didn't
    /// report one — the one reader of [`IndexStats::cardinality`], so the panel
    /// and the copied Markdown cannot disagree about what the figure is worth.
    ///
    /// **It is an estimate**, and marked as one: InnoDB derives it by sampling
    /// `innodb_stats_persistent_sample_pages` (20 by default) index pages, so a
    /// real `COUNT(DISTINCT …)` can differ by tens of percent. Printed as
    /// `3,996,120` it read as a measurement — beside a row count in the same panel
    /// scrupulously printed `~4.21m (estimate)` — and **Copy** put those seven
    /// digits into a ticket with the qualifier stripped.
    pub fn cardinality_label(&self) -> Option<String> {
        self.cardinality.map(|c| RowCount::Estimate(c).label())
    }

    /// Should this index be flagged as unused?
    ///
    /// Only when the server actually counted and the count is zero. `scans:
    /// None` means nobody was counting, and a flag raised on missing data is a
    /// flag that tells a user to drop an index their application depends on.
    ///
    /// A primary key is never flagged — it is the row identity, and its scan
    /// count says nothing about whether the table can live without it. Neither
    /// is a unique index: it is a *constraint* that happens to be implemented as
    /// an index, so "nothing reads it" is not an argument for dropping it.
    ///
    /// Note what this still can't see: an index used only by a nightly job, or
    /// one whose counters reset with the last server restart. The flag is a
    /// prompt to investigate, and the UI must word it that way.
    pub fn is_unused(&self) -> bool {
        self.scans == Some(0) && !self.is_primary && !self.is_unique
    }
}

/// Everything the engine can say about one table's size.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableStats {
    pub table: String,
    /// The namespace, matching [`crate::schema::TableInfo::schema`] exactly —
    /// `None` on MySQL, `Some` on PostgreSQL. Part of the identity, so lookups
    /// compare it (see [`SchemaStats::get`]).
    pub schema: Option<String>,
    /// The server's row estimate. See the module note on how much to believe it.
    pub rows: Option<u64>,
    /// A real count, once someone has asked for one. Set by the properties
    /// surface's **Count rows**, never by the bulk fetch.
    pub exact_rows: Option<u64>,
    /// Bytes of row data (PostgreSQL: heap + TOAST + the visibility map, i.e.
    /// `pg_table_size`).
    pub data_bytes: Option<u64>,
    /// Bytes of indexes, all of them together.
    pub index_bytes: Option<u64>,
    /// Allocated but unused — MySQL's `DATA_FREE`. PostgreSQL expresses the same
    /// idea as [`TableStats::dead_rows`] instead.
    pub free_bytes: Option<u64>,
    /// Row versions that are dead but not yet reclaimed (PostgreSQL
    /// `n_dead_tup`).
    pub dead_rows: Option<u64>,
    /// Next value of the table's auto-increment / identity counter.
    pub auto_increment: Option<u64>,
    /// Storage format, verbatim from the engine (MySQL `ROW_FORMAT`: `Dynamic`,
    /// `Compressed`, …).
    pub row_format: Option<String>,
    /// Storage engine (MySQL `ENGINE`: `InnoDB`, `MyISAM`, …).
    pub engine: Option<String>,
    /// Server-reported creation / last-update times, as text. Kept as the
    /// server's own rendering rather than parsed — these are shown, not
    /// computed with, and every engine formats them differently.
    pub created: Option<String>,
    pub updated: Option<String>,
    /// How much to trust the figures above.
    pub freshness: Freshness,
    pub indexes: Vec<IndexStats>,
    /// **Each partition's share**, where a partition is storage inside the
    /// table (MySQL) rather than a table with figures of its own
    /// ([`crate::schema::partitions_are_tables`]). In the partitions' order;
    /// empty for a table that is not partitioned.
    pub partitions: Vec<PartitionStats>,
}

/// One partition's figures ([`TableStats::partitions`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PartitionStats {
    pub name: String,
    pub rows: Option<u64>,
    pub data_bytes: Option<u64>,
    pub index_bytes: Option<u64>,
}

impl PartitionStats {
    /// Data plus indexes, by [`TableStats::total_bytes`]' rule.
    pub fn total_bytes(&self) -> Option<u64> {
        match (self.data_bytes, self.index_bytes) {
            (None, None) => None,
            (d, i) => Some(d.unwrap_or(0).saturating_add(i.unwrap_or(0))),
        }
    }
}

impl TableStats {
    /// The figures of the partition `name`, where a partition is storage
    /// inside this table.
    pub fn partition(&self, name: &str) -> Option<&PartitionStats> {
        self.partitions.iter().find(|p| p.name == name)
    }

    /// Did the engine publish a **figure** at all? `false` drives the
    /// properties surface's "this engine doesn't publish these" state, which
    /// must not look like a table of zeros.
    ///
    /// **`created` and `updated` are not figures, and counting them made a
    /// MySQL view look like a table with statistics.** Measured on MySQL 8.4.11
    /// against MariaDB 10.11: `information_schema.TABLES` returns every column
    /// NULL for a view on both, *except* `CREATE_TIME`, which MySQL fills in. So
    /// `has_any` answered `true` there, the panel took its full `Loaded` arm
    /// instead of the one written for this exact case, and printed two
    /// em-dashes under "these figures may be up to 24h old" — a staleness claim
    /// about numbers the server never reports and never will. One code path,
    /// two engines, two different answers.
    ///
    /// The timestamps are still shown, by `options_section` and by
    /// [`TableStats::to_markdown`]'s own tail, both of which are reached on the
    /// "no statistics" path too; this predicate is only about whether the
    /// engine said anything worth a statistics panel. **That sentence used to
    /// be false of exactly the object this predicate is about**: the panel's
    /// `!has_any()` arm never called `options_section` and `to_markdown`
    /// early-returned, so the MySQL view whose `CREATE_TIME` motivated the
    /// change lost the one thing the server *had* published about it.
    pub fn has_any(&self) -> bool {
        self.rows.is_some()
            || self.exact_rows.is_some()
            || self.data_bytes.is_some()
            || self.index_bytes.is_some()
            || self.free_bytes.is_some()
            || self.dead_rows.is_some()
            || self.auto_increment.is_some()
            || self.row_format.is_some()
            || self.engine.is_some()
            || !self.indexes.is_empty()
    }

    /// The best row figure available: a real count if one has been taken,
    /// otherwise the server's estimate, otherwise nothing.
    pub fn row_count(&self) -> Option<RowCount> {
        self.exact_rows
            .map(RowCount::Exact)
            .or(self.rows.map(RowCount::Estimate))
    }

    /// The caption a row figure is printed under — including the case the
    /// engine reported nothing at all, where the figure itself is a dash and the
    /// caption is what says why.
    pub fn row_caption(&self) -> String {
        match self.row_count() {
            Some(rc) => format!("rows ({})", rc.qualifier()),
            None => "rows — not reported".to_string(),
        }
    }

    /// Is free space worth showing? MySQL's `DATA_FREE`, and only when there is
    /// some: a permanent "Free 0 B" is noise on every other engine.
    ///
    /// One threshold, asked by the panel's legend and by the Markdown alike —
    /// written twice, only one of them would have failed if it changed.
    pub fn shows_free(&self) -> bool {
        self.free_bytes.is_some_and(|b| b > 0)
    }

    /// Data plus indexes. `None` only when the engine reported neither; one
    /// present and one missing still yields a total, because a partial total is
    /// the honest sum of what is known.
    pub fn total_bytes(&self) -> Option<u64> {
        match (self.data_bytes, self.index_bytes) {
            (None, None) => None,
            (d, i) => Some(d.unwrap_or(0).saturating_add(i.unwrap_or(0))),
        }
    }

    /// The three storage shares as fractions of their own sum, for the
    /// breakdown bar: `(data, index, free)`. `None` when there is nothing to
    /// divide — an empty table has no proportions, and a zero denominator has no
    /// answer.
    pub fn storage_split(&self) -> Option<(f64, f64, f64)> {
        let (d, i, f) = (
            self.data_bytes.unwrap_or(0) as f64,
            self.index_bytes.unwrap_or(0) as f64,
            self.free_bytes.unwrap_or(0) as f64,
        );
        let sum = d + i + f;
        (sum > 0.0).then_some((d / sum, i / sum, f / sum))
    }

    /// Dead row versions as a share of all row versions (live + dead).
    ///
    /// `None` unless both figures are known and there is at least one row
    /// version — PostgreSQL only, and never a guess.
    pub fn dead_ratio(&self) -> Option<f64> {
        let (live, dead) = (self.rows?, self.dead_rows?);
        let total = live.checked_add(dead)?;
        (total > 0).then_some(dead as f64 / total as f64)
    }

    /// Is the dead-row share worth mentioning? See [`DEAD_ROW_WARN`].
    pub fn needs_vacuum(&self) -> bool {
        self.dead_ratio().is_some_and(|r| r >= DEAD_ROW_WARN)
    }

    /// The whole thing as Markdown, for the modal's **Copy** — the same summary
    /// the user can paste into a ticket or an AI chat.
    ///
    /// `display_name` is how the caller names the table (qualified or not); the
    /// struct holds the parts but not the app's display rule.
    pub fn to_markdown(&self, display_name: &str) -> String {
        let mut out = format!("**{display_name}**\n");
        if !self.has_any() {
            out.push_str("\nThe server reported no statistics for this table.\n");
            // **But a timestamp is not a statistic, and it is still a fact.**
            // This used to return here, so the MySQL view whose `CREATE_TIME`
            // is the reason `has_any` stopped counting the timestamps lost the
            // one thing the server does publish about it — from Copy, and from
            // the panel, which has the same shape.
            if self.created.is_some() || self.updated.is_some() {
                out.push('\n');
                if let Some(c) = &self.created {
                    out.push_str(&format!("- Created: {c}\n"));
                }
                if let Some(u) = &self.updated {
                    out.push_str(&format!("- Updated: {u}\n"));
                }
            }
            return out;
        }
        out.push('\n');

        let mut row = |label: &str, value: String| {
            out.push_str(&format!("- {label}: {value}\n"));
        };
        if let Some(rc) = self.row_count() {
            row("Rows", format!("{} ({})", rc.label(), rc.qualifier()));
        }
        if let Some(b) = self.data_bytes {
            row("Data", format_bytes(b));
        }
        if let Some(b) = self.index_bytes {
            row("Indexes", format_bytes(b));
        }
        if let (Some(t), true) = (self.total_bytes(), self.data_bytes.is_some()) {
            row("Total", format_bytes(t));
        }
        if let (true, Some(b)) = (self.shows_free(), self.free_bytes) {
            row("Free", format_bytes(b));
        }
        if let Some(d) = self.dead_rows {
            let pct = self
                .dead_ratio()
                .map(|r| format!(" ({:.0}%)", r * 100.0))
                .unwrap_or_default();
            row("Dead rows", format!("{}{pct}", group_digits(d)));
        }
        if let Some(e) = &self.engine {
            row("Engine", e.clone());
        }
        if let Some(f) = &self.row_format {
            row("Row format", f.clone());
        }
        if let Some(a) = self.auto_increment {
            row("Auto-increment", group_digits(a));
        }
        if let Some(c) = &self.created {
            row("Created", c.clone());
        }
        if let Some(u) = &self.updated {
            row("Updated", u.clone());
        }

        if !self.indexes.is_empty() {
            out.push_str("\nIndexes:\n\n");
            for i in &self.indexes {
                // The same facts the panel prints, in the same words — this used
                // to be a second copy of the rules, and the two had already
                // drifted ("scan count unavailable" against "usage not counted",
                // and a counted zero printed as `0 scans` beside a line saying it
                // was never used).
                let mut parts = index_facts(i);
                if i.is_unused() {
                    parts.push(unused_note().to_string());
                }
                // A primary key the server counted zero scans for has nothing to
                // print — it is not flagged unused, and a counted zero is not a
                // fact. The name alone, rather than a line ending in a dash.
                match parts.is_empty() {
                    true => out.push_str(&format!("- `{}`\n", i.name)),
                    false => out.push_str(&format!("- `{}` — {}\n", i.name, parts.join(", "))),
                }
            }
        }

        if let Some(note) = self.freshness.note() {
            out.push_str(&format!("\n{note}\n"));
        }
        out
    }
}

/// Past this share of dead row versions the properties surface says so. Chosen
/// to match PostgreSQL's own default autovacuum threshold
/// (`autovacuum_vacuum_scale_factor = 0.2`): below it, the server does not think
/// the table needs vacuuming either, and a warning the engine disagrees with is
/// noise.
pub const DEAD_ROW_WARN: f64 = 0.2;

/// Stats for every table in one database — what a single lazy fetch returns.
///
/// Fetched whole rather than per table because it costs the same query either
/// way, and having the set is what lets the schema tree show a size beside every
/// table at once. That is also why it is *lazy*: on a server with thousands of
/// tables the underlying catalogue query is not free, and it must never ride
/// along with the schema fetch that runs on every connect.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SchemaStats {
    tables: Vec<TableStats>,
    /// Table name → its rows in `tables`, built once at construction.
    ///
    /// **The lookup is per *row* of the schema tree, so a scan here is O(n²) for
    /// one fetch.** Every expanded table owns a badge that asks once when the
    /// database's figures land, and a `stats` write invalidates every badge in the
    /// database at once — so `iter().find` cost, measured on the shipped core,
    /// 4.2 ms at 2,000 tables, 24.8 ms at 5,000 and 95.9 ms at 10,000, all in one
    /// frame on the UI thread, and roughly double that with a PostgreSQL namespace
    /// to compare first. Keyed on the name alone (not the pair) so a lookup
    /// borrows its `&str` instead of allocating two `String`s to build a key;
    /// same-named tables in different namespaces are a handful at most and are
    /// separated by the linear step inside the bucket.
    ///
    /// Private, with `tables` private beside it, because the two must not be able
    /// to disagree: a literal that filled the `Vec` and left the map empty would
    /// answer *"no statistics for this table"* for every row, silently. Build one
    /// through [`SchemaStats::new`].
    by_name: HashMap<String, Vec<usize>>,
    /// When and where the indexes' usage counts were counted.
    usage: UsageScope,
}

/// **When and where an index's usage count was counted** — what an "unused"
/// finding is unused *since*, and on which server.
///
/// A count of zero ten minutes after SQL Server restarted, or on a primary
/// whose reports run on a standby, came back as "drop it" with nothing to
/// say how little it had seen.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsageScope {
    /// When the counters began, as the server renders it: PostgreSQL's
    /// `pg_stat_database.stats_reset`, MySQL's start (from `Uptime`), SQL
    /// Server's `sqlserver_start_time` — each with its offset from UTC (the
    /// latter two through [`with_utc_offset`]'s spelling). `None` where the
    /// server does not say.
    pub since: Option<String>,
    /// Standbys streaming from this server (PostgreSQL's
    /// `pg_stat_replication`), whose reads it does not count. `None` where
    /// not asked.
    pub standbys: Option<u32>,
}

/// A server-local time with its offset from UTC, as `2026-11-10 20:40:33
/// +01:00` — SQL Server's own rendering of a `datetimeoffset`, so every engine's
/// usage date reads alike. `offset_secs` is local minus UTC, rounded to the
/// minute.
///
/// **A date with no zone is an hour off for a reader in another one.** MySQL's
/// start (`NOW()` less `Uptime`) and SQL Server's `sqlserver_start_time` are
/// the server's local time, and the usage line printed them bare: against a
/// container on UTC, a restart at 20:40 read as 20:40 on a clock showing 21:40.
pub fn with_utc_offset(local: &str, offset_secs: i64) -> String {
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let minutes = (offset_secs.abs() + 30) / 60;
    format!("{local} {sign}{:02}:{:02}", minutes / 60, minutes % 60)
}

impl SchemaStats {
    /// One database's statistics, with the lookup index built.
    pub fn new(tables: Vec<TableStats>) -> Self {
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::with_capacity(tables.len());
        for (i, t) in tables.iter().enumerate() {
            by_name.entry(t.table.clone()).or_default().push(i);
        }
        Self {
            tables,
            by_name,
            usage: UsageScope::default(),
        }
    }

    /// These statistics with their usage counts' [`UsageScope`].
    pub fn with_usage(mut self, usage: UsageScope) -> Self {
        self.usage = usage;
        self
    }

    /// When and where the usage counts were counted.
    pub fn usage(&self) -> &UsageScope {
        &self.usage
    }

    /// Find one table's stats. Matches on namespace **and** name, because
    /// `sales.orders` and `archive.orders` are different tables.
    pub fn get(&self, schema: Option<&str>, table: &str) -> Option<&TableStats> {
        self.rows_named(table)
            .find(|t| t.schema.as_deref() == schema)
    }

    /// The tables carrying `name`, whatever their namespace.
    fn rows_named(&self, name: &str) -> impl Iterator<Item = &TableStats> {
        self.by_name
            .get(name)
            .map(|ix| ix.as_slice())
            .unwrap_or(&[])
            .iter()
            .map(|i| &self.tables[*i])
    }

    /// One table's stats found by the name a **statement** wrote, with whatever
    /// namespace it wrote — or didn't.
    ///
    /// The difference from [`SchemaStats::get`] is the `None` namespace, which
    /// there means "this engine has no namespaces" and here means "the statement
    /// didn't say". So an unqualified name matches by name alone, and matches
    /// **only when exactly one table carries it**: an unqualified PostgreSQL name
    /// resolves through the server's `search_path`, which the client does not
    /// know, and picking either of two candidates would print one table's size
    /// beside another table's rows with nothing to show that it happened.
    pub fn find(&self, schema: Option<&str>, table: &str) -> Option<&TableStats> {
        if schema.is_some() {
            return self.get(schema, table);
        }
        let mut hits = self.rows_named(table);
        let first = hits.next()?;
        hits.next().is_none().then_some(first)
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// Every table's figures, in the order the engine listed them — for the
    /// database-wide readers ([`crate::workload`]) that rank or sweep them all
    /// rather than look one up.
    pub fn tables(&self) -> &[TableStats] {
        &self.tables
    }
}

/// Human byte size, 1024-based with IEC units: `0 B`, `912 B`, `1.5 KiB`,
/// `4 GiB`. One decimal, trailing zeros trimmed; bytes stay whole.
///
/// IEC (`KiB`) rather than `KB` because the division here really is by 1024 —
/// every engine reports these in bytes and the powers of two are what the
/// storage actually is. Calling 1024 bytes a kilobyte would be the small
/// dishonesty that makes the rest of the panel harder to trust.
pub fn format_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut val = n as f64;
    let mut unit = 0;
    while val >= 1024.0 && unit + 1 < UNITS.len() {
        val /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        return format!("{n} B");
    }
    let s = format!("{val:.1}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    format!("{s} {}", UNITS[unit])
}

/// The statement behind **Count rows** — the one figure every engine can answer
/// exactly, including the one that publishes no statistics at all.
///
/// Built here rather than three times in the db crate so the quoting has one
/// spelling: [`crate::export::ident_sql`], unconditional and quote-doubling,
/// because this is SQL that is executed rather than read.
///
/// It is a plain `COUNT(*)` with no cap and no `WHERE`, and on a large table it
/// is a full scan that can take a while — which is exactly why it is a button
/// the user presses rather than something the properties surface does on open.
pub fn count_rows_sql(schema: Option<&str>, table: &str, dialect: SqlDialect) -> String {
    let name = match schema {
        Some(ns) => format!(
            "{}.{}",
            crate::export::ident_sql(ns, dialect),
            crate::export::ident_sql(table, dialect)
        ),
        None => crate::export::ident_sql(table, dialect),
    };
    // `COUNT(*)` is an `int` on SQL Server and fails (Msg 8115) past
    // 2,147,483,647 rows — exactly the tables someone asks this about.
    let count = match dialect {
        // DuckDB's `COUNT(*)` is a `BIGINT`.
        SqlDialect::MySql | SqlDialect::Postgres | SqlDialect::Sqlite | SqlDialect::DuckDb => {
            "COUNT(*)"
        }
        SqlDialect::MsSql => "COUNT_BIG(*)",
    };
    format!("SELECT {count} FROM {name}")
}

/// Where the `qualifier.table` a statement wrote sits in the catalogue:
/// `(database, namespace)`.
///
/// **The engines that publish statistics disagree about what a qualifier
/// is.** A MySQL connection is server-level, so `shop.orders` names a *database*
/// and there is no level under it; a PostgreSQL or SQL Server connection is
/// already bound to its database, so `sales.orders` names a *namespace* inside
/// it. Asked here
/// rather than at each call site because getting it backwards looks up a
/// different table and reports its figures without anything showing that it
/// happened.
///
/// `result_db` is the database the statement ran in — the qualifier it left out.
/// `None` when that is unknown and the statement didn't say, and `None` for
/// SQLite, whose statistics are sizes only: it keeps no row estimate for the
/// capped notice to print, and keying one would send a capped result's ask
/// for a total into a `dbstat` walk of the whole file that cannot produce it.
pub fn catalogue_key(
    dialect: SqlDialect,
    qualifier: Option<&str>,
    result_db: Option<&str>,
) -> Option<(String, Option<String>)> {
    match dialect {
        SqlDialect::MySql => Some((qualifier.or(result_db)?.to_string(), None)),
        // In one database with schemas inside it, as on PostgreSQL. DuckDB's
        // catalog is the file, with schemas inside it.
        SqlDialect::Postgres | SqlDialect::MsSql | SqlDialect::DuckDb => {
            Some((result_db?.to_string(), qualifier.map(str::to_string)))
        }
        SqlDialect::Sqlite => None,
    }
}

/// The total, if naming it beside `loaded` **says something a reader can
/// see** — bigger, *and* rendered differently: `1,000 of ~4.2m` when the
/// loaded rows are a capped read of a whole table whose total is in hand.
///
/// **`total` is only ever the whole statement's total.** Whether it *is* one is
/// [`crate::intel::full_table_source`]'s question, asked before this is called;
/// all that is decided here is whether the figure adds anything. A total at or
/// below what was already read says nothing the line doesn't — and would print
/// `1,000 of ~400`, which reads as a bug rather than as the stale estimate it is.
///
/// The two conditions were one. `human_count` keeps two decimals of its unit,
/// so its resolution is 10 rows at `k` and 10,000 at `m`: a 200,004-row table
/// read at the 200,000 cap printed `200k of ~200k rows`, which reads as "every
/// row is here" — and, because a comparison *had* been made, without the
/// `(capped)` that is the only word on that line saying otherwise. Same at
/// every band: 5,004 at a 5,000 cap, 1,002,000 at a million.
///
/// [`rows_read_clause`]'s premise — "`200k of ~292.02k rows` cannot mean
/// anything but a read that stopped short, and `(capped)` after it spends nine
/// characters restating it" — holds only while the two figures render
/// distinctly, which is what this asks.
fn names_a_bigger_total(loaded: usize, total: Option<RowCount>) -> Option<RowCount> {
    total
        .filter(|t| t.value() > loaded as u64)
        .filter(|t| !t.label().ends_with(&human_count(loaded)))
}

/// The whole row segment of the results toolbar — the figure, its noun, and the
/// capped notice if one is still needed: `42 rows`, `200k rows (capped)`,
/// `200k of ~292.02k rows`.
///
/// **The notice and the comparison say the same thing, so only one of them
/// speaks.** A total is in hand *only* for a capped read — `grid_view`'s
/// `scanned` is gated on `truncated` before the catalogue is ever asked — so
/// `200k of ~292.02k rows` cannot mean anything but a read that stopped short,
/// and `(capped)` after it spends nine characters restating it. On a line that
/// already crowds the toolbar buttons off a narrow panel that is nine characters
/// too many. The word stays for the case with no comparison to make: no total,
/// or one too stale to print (`names_a_bigger_total`'s rule), where it is the only
/// thing that says the result is partial.
///
/// The noun follows the last figure named, which is the total when there is one:
/// `1 of ~4.2m row` is the wrong noun, and so is `0 of 1 rows`.
///
/// The English of [`rows_read`]: the interface words that value itself.
pub fn rows_read_clause(loaded: usize, total: Option<RowCount>, truncated: bool) -> String {
    rows_read(loaded, total, truncated).to_string()
}

/// [`rows_read_clause`]'s decision as a value — which figures the segment
/// names and whether `(capped)` is said — for the interface to word. The
/// figures are [`human_count`]'s and [`RowCount::label`]'s, as printed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowsRead {
    /// Every row the statement returned: `42 rows`.
    All { read: String, n: u64 },
    /// A capped read with no total worth naming: `200k rows (capped)`.
    Capped { read: String, n: u64 },
    /// A capped read beside the total it stopped short of:
    /// `200k of ~292.02k rows`. `n` is the total's, which the noun follows.
    OfTotal { read: String, total: String, n: u64 },
}

impl fmt::Display for RowsRead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let noun = |n: u64| crate::text::plural(n as usize, "row", "rows");
        match self {
            RowsRead::All { read, n } => write!(f, "{read} {}", noun(*n)),
            RowsRead::Capped { read, n } => write!(f, "{read} {} (capped)", noun(*n)),
            RowsRead::OfTotal { read, total, n } => write!(f, "{read} of {total} {}", noun(*n)),
        }
    }
}

/// See [`rows_read_clause`], whose rules this is.
pub fn rows_read(loaded: usize, total: Option<RowCount>, truncated: bool) -> RowsRead {
    // **The premise is enforced here rather than documented above it.** A total
    // is in hand only for a capped read — `grid_view`'s `scanned` is gated on
    // `truncated` before the catalogue is asked — and that gate lives in a view
    // closure no test can reach. Fetching the total unconditionally is the
    // obvious optimisation (the tree already holds it), and the moment anyone
    // takes it, `42 of 1,000 rows` would appear over a
    // `SELECT … WHERE` that legitimately matched 42 of 1,000: a claim that 958
    // rows were withheld, with no `(capped)` to hint a cap was ever involved.
    // An uncapped read has nothing to compare itself to, so it does not.
    let total = truncated.then_some(total).flatten();
    let read = human_count(loaded);
    // Whether the total was *named* is what decides the figure, the noun and
    // the notice at once — asking `total.is_some()` here would count a stale
    // figure `names_a_bigger_total` dropped, or one that renders as the figure
    // beside it. One predicate, one match, so the line cannot say `of ~200k`
    // and then decide the comparison did not happen (or the reverse, which is
    // how `(capped)` went missing).
    match names_a_bigger_total(loaded, total) {
        Some(t) => RowsRead::OfTotal {
            read,
            total: t.label(),
            n: t.value(),
        },
        None if truncated => RowsRead::Capped {
            read,
            n: loaded as u64,
        },
        None => RowsRead::All {
            read,
            n: loaded as u64,
        },
    }
}

/// How much bigger the next read of a capped result should be.
///
/// Five, because two barely moves and ten walks a 200k default straight into
/// two million rows in one click.
const CAP_STEP: usize = 5;

/// How much of a sampled total to treat as possibly missing, as a divisor — a
/// half.
///
/// This is the engine's own number, not a guess at one: MySQL and MariaDB both
/// document `information_schema.TABLES.TABLE_ROWS` for InnoDB as an estimate
/// that "can vary from the actual value by as much as 40 to 50%". Padding by
/// the error the sampler admits to is what makes "read all rows" a promise
/// rather than a hope, and 2.7% — the miss on `employees` — is nowhere near
/// needing the whole of it.
const ESTIMATE_SLACK: usize = 2;

/// The cap a "read more of this" re-run should ask for, given how many rows the
/// last one actually read.
///
/// **There is no cursor here, and the label must not imply one.** The row cap is
/// a client-side cutoff of the result stream (`db::collect_rows`), not a
/// `LIMIT`/`OFFSET` — so "load more" is a *re-run of the whole statement* with a
/// bigger ceiling, and on an unordered query the second read can legitimately
/// disagree with the first. Naming the concrete number is what keeps the offer
/// honest: the user is choosing to fetch N rows, not to page.
///
/// Stepping off the rows **read** rather than off the configured cap is the
/// reason this is a function at all. The two differ whenever a filter or a
/// smaller table means the read stopped short of the setting, and stepping off
/// the setting there would offer a number the result gives no reason to expect.
/// The result is rounded up to a whole power-of-ten multiple so the offer reads
/// as a round number (`1,000` → `5,000`, `1,024` → `5,200`) rather than as
/// arithmetic done in public.
pub fn next_row_cap(rows_read: usize) -> usize {
    // At least a thousand: five times a three-row result is fifteen, and
    // re-running a whole statement to read twelve more rows is not an offer.
    round_up_2sf(rows_read.saturating_mul(CAP_STEP).max(1_000))
}

/// Round **up** to two significant figures — enough to tidy a computed figure's
/// tail without collapsing it. One significant figure would turn 20,480 into
/// 30,000, handing the user half again as much as they asked for; none would
/// print 20,480.
fn round_up_2sf(n: usize) -> usize {
    let mut unit = 1usize;
    while n / unit >= 100 {
        let Some(next) = unit.checked_mul(10) else {
            break;
        };
        unit = next;
    }
    n.div_ceil(unit).saturating_mul(unit)
}

/// The offer a capped result's toolbar makes: the cap to re-run with, and the
/// words to make it in.
///
/// **The step alone is not an offer, because it can name rows that do not
/// exist.** A 200k read of a ~292k table stepped to a million and the toolbar
/// said "read 1m rows" — a number nothing would ever reach, on a table the same
/// line had just described as ~292.02k. Where the whole statement is within one
/// click, the offer says *that* instead — and says it in words, because the
/// figure it would name is [`rows_read_clause`]'s, three words to the left on
/// the same line. `read all ~292.02k rows` printed the total twice and helped
/// crowd the toolbar's buttons off a narrow panel; `read all rows` is the same
/// offer, and the only one it could be.
///
/// The total is only ever consulted, never trusted as a limit, and **an estimate
/// is given room to have been wrong.** Rounding the figure up to two significant
/// figures tidies its tail but is not slack: MariaDB's `employees` samples to
/// 292,025 and rounds to 300,000, which is 25 rows short of the table, so "read
/// all rows" came back capped and the offer behind it — with nothing left to
/// believe, 292,025 being stale against 300,000 read — asked for 1.5m rows to
/// fetch those 25. Re-capping was supposed to be the self-correcting answer to a
/// low estimate; it corrects into an offer that reads as a bug.
///
/// So an estimate is padded by [`ESTIMATE_SLACK`] before it is rounded, which is
/// free: the cap is a cutoff of a stream that ends when the table does, so one
/// set above the real count is never reached and costs nothing.
///
/// **An exact count is bounded by the step it replaced; an estimate is not.**
/// "Read all rows" over a counted table never asks for more than the numbered
/// offer it was chosen over, because it has no reason to. Over a *sampled* one it
/// may, and it has to: the step is what a large estimate approaches, so clamping
/// the padded figure back to it took the padding away again for the upper half of
/// the band — the same "read all rows, still capped, now offering 5× the step"
/// this was written to end.
///
/// A total at or below what was already read is stale and says nothing, exactly
/// as it does for [`rows_read_clause`].
pub fn read_more_offer(rows_read: usize, total: Option<RowCount>) -> (usize, String) {
    let (cap, offer) = read_more(rows_read, total);
    (cap, offer.to_string())
}

/// What the read-more link offers, as a value the interface words:
/// [`read_more_offer`]'s English is its `Display`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadMore {
    /// `read all rows` — the total is within one click.
    All,
    /// `read 1m rows` — the next step, its figure `text::human_count`'s.
    Rows(usize),
}

impl fmt::Display for ReadMore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            ReadMore::All => f.write_str("read all rows"),
            ReadMore::Rows(n) => write!(f, "read {} rows", crate::text::human_count(n)),
        }
    }
}

/// [`read_more_offer`] with the offer as a [`ReadMore`], for the interface.
pub fn read_more(rows_read: usize, total: Option<RowCount>) -> (usize, ReadMore) {
    let step = next_row_cap(rows_read);
    match total {
        // Within one click, and worth more rows than are already on screen.
        Some(t) if t.value() > rows_read as u64 && t.value() <= step as u64 => {
            // Guarded above: at most `step`, which is a `usize`.
            let figure = t.value() as usize;
            // A count is a count; only a sample needs room to have been low.
            let want = if t.is_estimate() {
                figure.saturating_add(figure / ESTIMATE_SLACK)
            } else {
                figure
            };
            // Rounded up, and never below what the step would have to clear to
            // be an improvement at all.
            //
            // **The step bounds a count, not an estimate.** Clamping the padded
            // figure back to `step` discarded the padding exactly where the
            // estimate is large: at `estimate = 0.7 × step` the slack survived
            // only to 1.43×, and at `estimate == step` to 1.00× — so the upper
            // half of the very band this padding was added for still came back
            // capped, with "read all rows" on the button and the 5×-step offer
            // behind it. The padding is free by the same argument that added it
            // (the cap is a cutoff of a stream that ends when the table does), so
            // there is nothing for the bound to save; and an estimate is not a
            // number to be held to, which is the whole reason it is padded.
            //
            // An exact count keeps the bound: it needs no room, and "never more
            // than the numbered offer it was chosen over" is true of it.
            let rounded = round_up_2sf(want);
            let cap = if t.is_estimate() {
                rounded
            } else {
                rounded.min(step)
            }
            .max(rows_read + 1);
            (cap, ReadMore::All)
        }
        _ => (step, ReadMore::Rows(step)),
    }
}

/// Below this many rows an **estimate** is not named in a destructive
/// confirmation.
///
/// The point of naming a figure there is scale: "this will delete ~4.2m rows" is
/// worth stopping for. Below a thousand rows there is no scale to warn about, and
/// InnoDB's sampled `TABLE_ROWS` is at its least reliable exactly there — it
/// reports 0 for tables that hold a handful of rows. A prompt reading *"Delete
/// all ~0 rows in orders?"* would be worse than one that says nothing, because it
/// answers a question the user didn't ask and answers it wrongly.
pub const CONFIRM_ROW_FLOOR: u64 = 1_000;

/// Is this figure worth naming in a destructive confirmation? See
/// [`CONFIRM_ROW_FLOOR`] for the estimate's floor; a figure the engine actually
/// counted is named at any size above empty.
fn worth_naming(rows: RowCount) -> bool {
    match rows {
        RowCount::Exact(n) => n > 0,
        RowCount::Estimate(n) => n >= CONFIRM_ROW_FLOOR,
    }
}

/// The row figure a destructive confirmation names, or `None` when `rows`
/// is none worth naming ([`CONFIRM_ROW_FLOOR`]) — [`truncate_prompt`]'s
/// choice, for the interface to word.
pub fn confirm_figure(rows: Option<RowCount>) -> Option<RowCount> {
    rows.filter(|&r| worth_naming(r))
}

/// What the `TRUNCATE` confirmation asks about `label`, naming the scale of what
/// goes when a row figure worth naming is already in hand.
pub fn truncate_prompt(label: &str, rows: Option<RowCount>) -> String {
    match confirm_figure(rows) {
        Some(r) if r.value() == 1 => format!(
            "Delete the {} row in {label}? This can't be undone.",
            r.label()
        ),
        Some(r) => format!(
            "Delete all {} rows in {label}? This can't be undone.",
            r.label()
        ),
        None => format!("Delete every row in {label}? This can't be undone."),
    }
}

/// The change the schema tree's **Drop** makes of a `shape`.
///
/// **`DropTable` for a sequence, deliberately.** There is no
/// `Change::DropSequence`, and MariaDB's own `DROP TABLE sq1` drops a
/// sequence — measured on 10.11.14: the object is gone and the catalogue is
/// empty afterwards. Spelled out per shape rather than left on a boolean, so
/// a `DROP SEQUENCE` arm has a place to land; the entry's gate and its action
/// both ask this one.
pub fn drop_change(shape: TableShape, materialized: bool) -> crate::ddl::Change {
    use crate::ddl::Change;
    match shape {
        TableShape::View => Change::DropView { materialized },
        TableShape::Sequence | TableShape::Table => Change::DropTable,
        // PostgreSQL refuses `DROP TABLE` on one — "is not a table".
        TableShape::ForeignTable => Change::DropForeignTable,
    }
}

/// The preview's line for the schema tree's Drop of a `shape`, from the
/// change's own `summary`: a sequence dropped by `DROP TABLE` read *"Drop the
/// table"* over [`drop_warning`]'s *"Drops the sequence"* — the two halves of
/// one modal disagreeing about what the object is (R2-L6-02). A table's and
/// a view's are already their own.
pub fn drop_summary(summary: crate::ddl::ChangeLine, shape: TableShape) -> crate::ddl::ChangeLine {
    match shape {
        TableShape::Sequence => crate::ddl::ChangeLine::DropObject {
            kind: crate::ddl::ObjectKind::Sequence,
        },
        TableShape::Table | TableShape::View | TableShape::ForeignTable => summary,
    }
}

/// The DDL preview's change lines and warning for the schema tree's Drop of
/// a `shape`, from the change set's own — [`drop_summary`] over each line,
/// [`drop_warning`] over the risks. One call, so the two halves of the modal
/// are worded together.
pub fn drop_preview(
    lines: Vec<crate::ddl::ChangeLine>,
    risks: Vec<crate::ddl::Risk>,
    rows: Option<RowCount>,
    shape: TableShape,
) -> (Vec<crate::ddl::ChangeLine>, Vec<crate::ddl::Risk>) {
    (
        lines.into_iter().map(|l| drop_summary(l, shape)).collect(),
        drop_warning(risks, rows, shape),
    )
}

/// The DDL preview's warning for the schema tree's Drop of a `shape`, from
/// the dropped change's own `risks` — what a confirm asked before the
/// preview, until it went for asking twice.
///
/// A table's keeps its sentence and gains its row figure ([`drop_scale`]). A
/// MariaDB **sequence** is dropped by `DROP TABLE` (no `Change` of its own),
/// so its risks are the table's — *"every row in it"*, about a counter — and
/// are replaced with its own; the confirm had been the one place that drop
/// was worded as a sequence's. A view's are already its own.
pub fn drop_warning(
    risks: Vec<crate::ddl::Risk>,
    rows: Option<RowCount>,
    shape: TableShape,
) -> Vec<crate::ddl::Risk> {
    match shape {
        TableShape::Table => risks.into_iter().chain(drop_scale(rows, shape)).collect(),
        TableShape::Sequence => vec![crate::ddl::Risk::DropSequenceTable],
        // Its own change's risk, and no row figure: the rows are not here.
        TableShape::View | TableShape::ForeignTable => risks,
    }
}

/// How many rows a table's drop takes with it, as the sentence the DDL
/// preview's warning adds under the drop's own (*"Drops the table and every
/// row in it."*) — `None` where there is no figure worth naming.
///
/// It replaced a confirm asked *before* the preview, which said the same
/// thing with the figure in it, so a drop asked twice; this is the one part
/// of that question the preview did not already say.
///
/// **A [`TableShape`], not an `is_view` bool.** A view is dropped by `DROP
/// VIEW` and owns no rows — its rows belong to the tables under it — and a
/// MariaDB sequence is a counter: neither is ever given a figure. The boolean
/// had two answers for the three, and a sequence took the table's sentence,
/// the user being told about "all N rows in it" about a counter.
fn drop_scale(rows: Option<RowCount>, shape: TableShape) -> Option<crate::ddl::Risk> {
    match shape {
        TableShape::View | TableShape::Sequence | TableShape::ForeignTable => None,
        TableShape::Table => rows
            .filter(|&r| worth_naming(r))
            .map(|r| crate::ddl::Risk::DropScale { rows: r.label() }),
    }
}

/// A duration in seconds as the shortest sensible unit: `30s`, `5m`, `1h`,
/// `24h`, `2d`. For naming a staleness window, not for precision.
///
/// The English of [`span`]: the interface words that value itself.
pub fn format_age(secs: u64) -> String {
    span(secs).to_string()
}

/// [`format_age`]'s rules as a value — the one unit chosen and its count —
/// so the interface can word it in its own units.
pub fn span(secs: u64) -> Span {
    match secs {
        s if s < 60 => Span::Seconds(s),
        s if s < 3_600 => Span::Minutes(s / 60),
        // A day is still spoken of in hours (MySQL's default expiry *is* 24h and
        // reads wrong as "1d"); past two, days.
        s if s < 172_800 => Span::Hours(s / 3_600),
        s => Span::Days(s / 86_400),
    }
}

/// A staleness window in one whole unit. See [`span`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Span {
    Seconds(u64),
    Minutes(u64),
    Hours(u64),
    Days(u64),
}

impl std::fmt::Display for Span {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Span::Seconds(n) => write!(f, "{n}s"),
            Span::Minutes(n) => write!(f, "{n}m"),
            Span::Hours(n) => write!(f, "{n}h"),
            Span::Days(n) => write!(f, "{n}d"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_time_carries_its_offset_from_utc() {
        let t = "2026-11-10 20:40:33";
        assert_eq!(with_utc_offset(t, 0), "2026-11-10 20:40:33 +00:00");
        assert_eq!(with_utc_offset(t, 3600), "2026-11-10 20:40:33 +01:00");
        assert_eq!(with_utc_offset(t, 19_800), "2026-11-10 20:40:33 +05:30");
        assert_eq!(with_utc_offset(t, -16_200), "2026-11-10 20:40:33 -04:30");
        // Local minus UTC read a second apart rounds to the minute.
        assert_eq!(with_utc_offset(t, 3599), "2026-11-10 20:40:33 +01:00");
        assert_eq!(with_utc_offset(t, -3601), "2026-11-10 20:40:33 -01:00");
    }

    fn idx(name: &str, scans: Option<u64>) -> IndexStats {
        IndexStats {
            name: name.to_string(),
            scans,
            ..Default::default()
        }
    }

    // ── Byte formatting ──────────────────────────────────────────────────────

    #[test]
    fn bytes_under_a_kibibyte_stay_whole() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1), "1 B");
        assert_eq!(format_bytes(912), "912 B");
        assert_eq!(format_bytes(1023), "1023 B");
    }

    #[test]
    fn bytes_scale_by_1024_and_trim_trailing_zeros() {
        assert_eq!(format_bytes(1024), "1 KiB", "not 1.0 KiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(1024 * 1024), "1 MiB");
        assert_eq!(format_bytes(4 * 1024 * 1024 * 1024), "4 GiB");
        assert_eq!(
            format_bytes(1024 * 1024 * 1024 + 512 * 1024 * 1024),
            "1.5 GiB"
        );
    }

    #[test]
    fn the_largest_unit_absorbs_everything_above_it() {
        // A petabyte table is not a real case, but a `u64` overflowing the unit
        // table into a panic or an empty string would be.
        let huge = format_bytes(u64::MAX);
        assert!(huge.ends_with(" TiB"), "{huge}");
    }

    // ── Row counts ───────────────────────────────────────────────────────────

    #[test]
    fn an_exact_count_prints_in_full_with_separators() {
        assert_eq!(RowCount::Exact(4_213_551).label(), "4,213,551");
        assert_eq!(RowCount::Exact(0).label(), "0");
        assert_eq!(RowCount::Exact(999).label(), "999");
        assert_eq!(RowCount::Exact(1_000).label(), "1,000");
    }

    #[test]
    fn an_estimate_prints_rounded_and_marked_as_one() {
        assert_eq!(RowCount::Estimate(4_213_551).label(), "~4.21m");
        assert_eq!(RowCount::Estimate(200_000).label(), "~200k");
        // InnoDB really does report 0 for a small table it hasn't sampled. The
        // tilde is what keeps that from reading as "this table is empty".
        assert_eq!(RowCount::Estimate(0).label(), "~0");
    }

    #[test]
    fn a_real_count_wins_over_the_estimate() {
        let s = TableStats {
            rows: Some(4_000_000),
            exact_rows: Some(4_213_551),
            ..Default::default()
        };
        assert_eq!(s.row_count(), Some(RowCount::Exact(4_213_551)));

        let s = TableStats {
            rows: Some(4_000_000),
            ..Default::default()
        };
        assert_eq!(s.row_count(), Some(RowCount::Estimate(4_000_000)));

        assert_eq!(TableStats::default().row_count(), None);
    }

    // ── Freshness ────────────────────────────────────────────────────────────

    #[test]
    fn an_unknown_freshness_says_nothing() {
        assert_eq!(Freshness::Unknown.note(), None);
    }

    #[test]
    fn a_never_analyzed_table_says_so_rather_than_showing_a_stale_number() {
        let note = Freshness::Analyzed(None).note().expect("a note");
        assert!(note.contains("never"), "{note}");
    }

    #[test]
    fn an_analyzed_table_names_when() {
        let note = Freshness::Analyzed(Some("2026-08-16 03:11:02+02".into()))
            .note()
            .expect("a note");
        assert!(note.contains("2026-08-16 03:11:02+02"), "{note}");
    }

    #[test]
    fn a_cached_statistic_names_how_stale_it_may_be() {
        // MySQL's default: a day. The number is the point of the sentence.
        let note = Freshness::CachedUpTo(86_400).note().expect("a note");
        assert!(note.contains("24h"), "{note}");
        assert!(note.contains("information_schema_stats_expiry"), "{note}");
    }

    #[test]
    fn a_disabled_cache_says_the_figures_are_live() {
        let note = Freshness::CachedUpTo(0).note().expect("a note");
        assert!(!note.contains("24h"), "{note}");
        assert!(note.contains("live"), "{note}");
    }

    #[test]
    fn ages_pick_the_shortest_sensible_unit() {
        assert_eq!(format_age(0), "0s");
        assert_eq!(format_age(30), "30s");
        assert_eq!(format_age(60), "1m");
        assert_eq!(format_age(90), "1m");
        assert_eq!(format_age(3_600), "1h");
        assert_eq!(format_age(86_400), "24h");
        assert_eq!(format_age(172_800), "2d");
    }

    // ── Unused indexes ───────────────────────────────────────────────────────

    #[test]
    fn an_index_the_server_never_used_is_flagged() {
        assert!(idx("idx_orders_note", Some(0)).is_unused());
    }

    #[test]
    fn an_uncounted_index_is_not_flagged() {
        // Performance Schema off. "We don't know" must never render as "drop
        // this" — that is the failure mode this whole predicate exists for.
        assert!(!idx("idx_orders_note", None).is_unused());
    }

    #[test]
    fn a_used_index_is_not_flagged() {
        assert!(!idx("idx_orders_note", Some(1)).is_unused());
        assert!(!idx("idx_orders_note", Some(9_000_000)).is_unused());
    }

    #[test]
    fn keys_and_unique_constraints_are_never_flagged() {
        let pk = IndexStats {
            is_primary: true,
            ..idx("PRIMARY", Some(0))
        };
        assert!(!pk.is_unused(), "a primary key is the row identity");
        let uq = IndexStats {
            is_unique: true,
            ..idx("uq_users_email", Some(0))
        };
        assert!(!uq.is_unused(), "a unique index is a constraint");
    }

    // ── Sizes ────────────────────────────────────────────────────────────────

    #[test]
    fn a_total_is_data_plus_indexes() {
        let s = TableStats {
            data_bytes: Some(1_000),
            index_bytes: Some(240),
            ..Default::default()
        };
        assert_eq!(s.total_bytes(), Some(1_240));
    }

    #[test]
    fn a_half_known_total_is_still_a_total() {
        let s = TableStats {
            data_bytes: Some(1_000),
            ..Default::default()
        };
        assert_eq!(s.total_bytes(), Some(1_000));
        let s = TableStats {
            index_bytes: Some(240),
            ..Default::default()
        };
        assert_eq!(s.total_bytes(), Some(240));
        assert_eq!(TableStats::default().total_bytes(), None);
    }

    #[test]
    fn the_storage_split_is_shares_of_what_is_known() {
        let s = TableStats {
            data_bytes: Some(750),
            index_bytes: Some(250),
            ..Default::default()
        };
        let (d, i, f) = s.storage_split().expect("a split");
        assert!((d - 0.75).abs() < 1e-9, "{d}");
        assert!((i - 0.25).abs() < 1e-9, "{i}");
        assert_eq!(f, 0.0);
    }

    #[test]
    fn an_empty_table_has_no_proportions() {
        // Zero denominator. A bar drawn from NaN is a bar drawn wrong.
        let s = TableStats {
            data_bytes: Some(0),
            index_bytes: Some(0),
            free_bytes: Some(0),
            ..Default::default()
        };
        assert_eq!(s.storage_split(), None);
        assert_eq!(TableStats::default().storage_split(), None);
    }

    // ── Bloat ────────────────────────────────────────────────────────────────

    #[test]
    fn dead_rows_are_a_share_of_all_row_versions() {
        let s = TableStats {
            rows: Some(800),
            dead_rows: Some(200),
            ..Default::default()
        };
        let r = s.dead_ratio().expect("a ratio");
        assert!((r - 0.2).abs() < 1e-9, "{r}");
        assert!(s.needs_vacuum());
    }

    #[test]
    fn a_healthy_table_needs_no_vacuum() {
        let s = TableStats {
            rows: Some(1_000),
            dead_rows: Some(10),
            ..Default::default()
        };
        assert!(!s.needs_vacuum());
    }

    #[test]
    fn a_table_with_no_dead_row_figure_is_not_bloated_by_default() {
        // MySQL never reports one. Absence must not read as a clean bill of
        // health *or* as a warning — `dead_ratio` simply has no answer.
        let s = TableStats {
            rows: Some(1_000),
            ..Default::default()
        };
        assert_eq!(s.dead_ratio(), None);
        assert!(!s.needs_vacuum());
    }

    #[test]
    fn an_empty_table_has_no_dead_ratio() {
        let s = TableStats {
            rows: Some(0),
            dead_rows: Some(0),
            ..Default::default()
        };
        assert_eq!(s.dead_ratio(), None);
        assert!(!s.needs_vacuum());
    }

    // ── Presence ─────────────────────────────────────────────────────────────

    #[test]
    fn a_table_the_engine_said_nothing_about_has_nothing() {
        let s = TableStats {
            table: "orders".into(),
            ..Default::default()
        };
        assert!(!s.has_any(), "a name is not a statistic");
    }

    #[test]
    fn any_single_figure_counts_as_something() {
        for s in [
            TableStats {
                rows: Some(0),
                ..Default::default()
            },
            TableStats {
                data_bytes: Some(0),
                ..Default::default()
            },
            TableStats {
                engine: Some("InnoDB".into()),
                ..Default::default()
            },
            TableStats {
                indexes: vec![idx("idx_a", None)],
                ..Default::default()
            },
        ] {
            assert!(s.has_any(), "{s:?}");
        }
    }

    /// **A creation timestamp is not a statistic**, and MySQL 8 gives one to a
    /// *view*.
    ///
    /// Measured on MySQL 8.4.11 and MariaDB 10.11: `information_schema.TABLES`
    /// returns every figure NULL for a view on both, except `CREATE_TIME`,
    /// which MySQL fills in. `has_any` counted `created`, so the properties
    /// panel took its full `Loaded` arm on MySQL instead of the arm written for
    /// exactly this case — "A view has no storage of its own, so the server
    /// reports no statistics for it" — and printed two em-dashes under a
    /// caveat that the figures "may be up to 24h old". A staleness claim about
    /// numbers the server never reports and never will, and `to_markdown`
    /// diverged identically, so **Copy** put it in a ticket. One code path, two
    /// engines, two different answers, with nothing in either to say which
    /// happened.
    ///
    /// `created`/`updated` are still *shown* — by `options_section`, which has
    /// its own emptiness guard — and this is only about whether they make the
    /// panel claim the engine published statistics.
    #[test]
    fn a_view_whose_only_figure_is_a_creation_timestamp_reports_nothing() {
        let view = TableStats {
            table: "v_orders".into(),
            created: Some("2026-08-12 19:40:24".into()),
            freshness: Freshness::CachedUpTo(86_400),
            ..Default::default()
        };
        assert!(
            !view.has_any(),
            "MySQL 8's CREATE_TIME on a view reads as a published statistic"
        );
        assert!(
            view.to_markdown("app.v_orders")
                .contains("no statistics for this table"),
            "Copy carries the staleness caveat into a ticket: {}",
            view.to_markdown("app.v_orders")
        );
        // **And the timestamp itself survives**, which is the composition the
        // predicate test above cannot see on its own. `has_any` deciding the
        // view has no *figures* must not take away the one fact the server did
        // publish: the early return here dropped `Created` from Copy, and the
        // panel's matching arm dropped it from the screen, while `has_any`'s
        // own doc said both still showed it.
        assert!(
            view.to_markdown("app.v_orders")
                .contains("Created: 2026-08-12 19:40:24"),
            "the view's one published fact is gone from Copy: {}",
            view.to_markdown("app.v_orders")
        );

        // …and an `updated` alone is the same answer, so the two move together.
        let touched = TableStats {
            updated: Some("2026-08-12 19:41:00".into()),
            ..Default::default()
        };
        assert!(!touched.has_any());

        // A real table is untouched: MySQL reports its engine and its bytes
        // beside the timestamp, and any one of those is a figure.
        let table = TableStats {
            created: Some("2026-08-12 19:40:24".into()),
            engine: Some("InnoDB".into()),
            ..Default::default()
        };
        assert!(table.has_any());
    }

    // ── Lookup ───────────────────────────────────────────────────────────────

    fn named(schema: Option<&str>, table: &str, rows: u64) -> TableStats {
        TableStats {
            table: table.to_string(),
            schema: schema.map(str::to_string),
            rows: Some(rows),
            ..Default::default()
        }
    }

    /// **The index and a scan must answer identically for every row**, in both
    /// namespace shapes and for names that aren't there. The lookup is per *row* of
    /// the schema tree and a `stats` write invalidates every badge at once, so
    /// `iter().find` here was 24.8 ms at 5,000 tables in a single frame — but an
    /// index that disagrees with the scan is worse than a slow one, because what it
    /// answers is "this table has no statistics".
    #[test]
    fn the_lookup_index_agrees_with_a_scan_for_every_row() {
        let mut tables: Vec<TableStats> = Vec::new();
        for i in 0..50 {
            tables.push(named(None, &format!("t{i}"), i));
            tables.push(named(Some("sales"), &format!("t{i}"), 100 + i));
            // Same name in a second namespace, which is what makes the bucket's
            // linear step necessary and `find`'s unqualified case ambiguous.
            tables.push(named(Some("archive"), &format!("t{i}"), 200 + i));
        }
        let set = SchemaStats::new(tables.clone());
        let scan = |schema: Option<&str>, table: &str| {
            tables
                .iter()
                .find(|t| t.schema.as_deref() == schema && t.table == table)
        };
        for t in &tables {
            let want = scan(t.schema.as_deref(), &t.table);
            assert_eq!(set.get(t.schema.as_deref(), &t.table), want, "{t:?}");
        }
        // Absent names and absent namespaces answer `None`, not the first row that
        // happens to share one half of the key.
        assert_eq!(set.get(None, "nope"), None);
        assert_eq!(set.get(Some("nope"), "t0"), None);
        // And `find`'s unqualified case still refuses an ambiguous name while
        // answering a unique one.
        assert_eq!(set.find(None, "t0"), None, "three namespaces carry it");
        let one = SchemaStats::new(vec![named(Some("public"), "solo", 1)]);
        assert_eq!(one.find(None, "solo"), one.get(Some("public"), "solo"));
    }

    #[test]
    fn a_lookup_matches_name_and_namespace_together() {
        let set = SchemaStats::new(vec![
            named(Some("sales"), "orders", 10),
            named(Some("archive"), "orders", 20),
        ]);
        assert_eq!(set.get(Some("sales"), "orders").unwrap().rows, Some(10));
        assert_eq!(set.get(Some("archive"), "orders").unwrap().rows, Some(20));
        assert!(set.get(Some("public"), "orders").is_none());
    }

    #[test]
    fn a_namespaceless_engine_looks_up_by_name_alone() {
        // MySQL: `schema` is `None` on both sides and must match as such — not
        // fall through to "any namespace will do".
        let set = SchemaStats::new(vec![named(None, "orders", 10)]);
        assert_eq!(set.get(None, "orders").unwrap().rows, Some(10));
        assert!(set.get(Some("public"), "orders").is_none());
        assert!(set.get(None, "customers").is_none());
    }

    #[test]
    fn an_unqualified_statement_name_matches_only_when_it_is_unambiguous() {
        let two = SchemaStats::new(vec![
            named(Some("sales"), "orders", 10),
            named(Some("archive"), "orders", 20),
        ]);
        // Two namespaces hold the name and only `search_path` decides which the
        // statement meant, so neither figure is reported.
        assert!(two.find(None, "orders").is_none());
        // A namespace the statement *did* write is matched exactly, ambiguity or
        // not.
        assert_eq!(two.find(Some("sales"), "orders").unwrap().rows, Some(10));

        let one = SchemaStats::new(vec![named(Some("public"), "orders", 30)]);
        assert_eq!(one.find(None, "orders").unwrap().rows, Some(30));
        assert!(one.find(None, "customers").is_none());
        // MySQL, where nothing carries a namespace at all.
        let my = SchemaStats::new(vec![named(None, "orders", 40)]);
        assert_eq!(my.find(None, "orders").unwrap().rows, Some(40));
    }

    // ── Markdown ─────────────────────────────────────────────────────────────

    #[test]
    fn the_markdown_carries_the_figures_and_marks_the_estimate() {
        let s = TableStats {
            table: "orders".into(),
            schema: Some("sales".into()),
            rows: Some(4_213_551),
            data_bytes: Some(1_024 * 1_024),
            index_bytes: Some(512 * 1_024),
            engine: Some("InnoDB".into()),
            freshness: Freshness::CachedUpTo(86_400),
            indexes: vec![IndexStats {
                cardinality: Some(3_996_120),
                ..idx("idx_orders_note", Some(0))
            }],
            ..Default::default()
        };
        let md = s.to_markdown("sales.orders");
        assert!(md.contains("sales.orders"), "{md}");
        assert!(md.contains("~4.21m"), "estimate stays marked: {md}");
        // **And the index's cardinality is an estimate too** — InnoDB samples 20
        // index pages for it by default. Printed with thousands separators it
        // claimed six more digits of precision than it has, on the clipboard as
        // well as in the panel, four lines under a row count carefully marked
        // `~4.21m (estimate)`.
        assert!(md.contains("cardinality ~4m"), "{md}");
        assert!(!md.contains("3,996,120"), "not to seven digits: {md}");
        assert!(md.contains("1 MiB"), "{md}");
        assert!(md.contains("1.5 MiB"), "total: {md}");
        assert!(md.contains("InnoDB"), "{md}");
        assert!(md.contains("idx_orders_note"), "{md}");
        assert!(md.contains("information_schema_stats_expiry"), "{md}");
    }

    // ── What a figure is printed as, and where that is decided ────────────
    //
    // The panel and the copied Markdown are two renderings of one claim. Each of
    // these rules was written twice, in two vocabularies, with only the Markdown
    // half tested — and the failure mode is not a wrong number but a number that
    // reads as a *different fact*.

    /// The caption and the Markdown suffix say the same word about the same
    /// figure, and the no-figure case says why rather than showing a bare dash.
    #[test]
    fn a_row_figure_is_qualified_in_one_vocabulary() {
        let est = TableStats {
            rows: Some(4_213_551),
            ..Default::default()
        };
        assert_eq!(est.row_caption(), "rows (estimated)");
        assert!(
            est.to_markdown("t").contains("(estimated)"),
            "{}",
            est.to_markdown("t")
        );
        let counted = TableStats {
            rows: Some(4_213_551),
            exact_rows: Some(4_213_100),
            ..Default::default()
        };
        assert_eq!(counted.row_caption(), "rows (counted)");
        assert!(counted.to_markdown("t").contains("(counted)"));
        // Nothing reported: the caption is what carries the news.
        assert_eq!(TableStats::default().row_caption(), "rows — not reported");
    }

    /// One threshold for free space, asked by both printers.
    #[test]
    fn free_space_is_shown_only_when_there_is_some() {
        let none = TableStats::default();
        assert!(!none.shows_free());
        let zero = TableStats {
            free_bytes: Some(0),
            ..Default::default()
        };
        assert!(!zero.shows_free(), "a permanent Free 0 B is noise");
        let some = TableStats {
            free_bytes: Some(4096),
            data_bytes: Some(1024),
            ..Default::default()
        };
        assert!(some.shows_free());
        assert!(some.to_markdown("t").contains("Free"));
    }

    /// **The rule that decides whether an index looks droppable.** A counted zero
    /// says nothing (the note beside it already does), an absent count says so out
    /// loud, and any other count prints.
    #[test]
    fn an_index_says_whether_nobody_used_it_or_nobody_counted() {
        let counted_zero = idx("ix", Some(0));
        assert!(
            !index_facts(&counted_zero)
                .iter()
                .any(|f| f.contains("scan")),
            "{:?}",
            index_facts(&counted_zero)
        );
        assert!(counted_zero.is_unused(), "the note is what says it");

        let uncounted = idx("ix", None);
        assert_eq!(index_facts(&uncounted), vec!["usage not counted"]);
        assert!(!uncounted.is_unused(), "not counted is not unused");

        assert_eq!(index_facts(&idx("ix", Some(1))), vec!["1 scan"]);
        assert_eq!(index_facts(&idx("ix", Some(9))), vec!["9 scans"]);
    }

    /// Sizes and cardinality lead, each absent when the engine didn't report it —
    /// and the cardinality goes through its estimate label.
    #[test]
    fn an_index_prints_only_the_figures_it_has() {
        assert_eq!(index_facts(&idx("ix", Some(0))), Vec::<String>::new());
        let full = IndexStats {
            bytes: Some(2048),
            cardinality: Some(3_996_120),
            ..idx("ix", Some(4))
        };
        assert_eq!(
            index_facts(&full),
            vec!["2 KiB", "cardinality ~4m", "4 scans"]
        );
    }

    /// The note carries its own window, because that is all the counter supports.
    #[test]
    fn the_unused_note_says_since_when() {
        assert!(unused_note().contains("counters were reset"));
    }

    /// An index with nothing to say — a primary key the server counted zero scans
    /// for, which is not "unused" — is a name, not a line ending in a dash.
    #[test]
    fn an_index_line_with_no_facts_is_just_its_name() {
        let s = TableStats {
            rows: Some(1),
            indexes: vec![IndexStats {
                is_primary: true,
                ..idx("PRIMARY", Some(0))
            }],
            ..Default::default()
        };
        let md = s.to_markdown("t");
        assert!(md.contains("- `PRIMARY`\n"), "{md}");
        assert!(!md.contains("PRIMARY` —"), "{md}");
    }

    /// The four states of the Count rows row, including the one where the row is
    /// removed rather than left as a blank band.
    #[test]
    fn the_count_row_disappears_only_when_it_has_nothing_to_say() {
        assert_eq!(
            count_row_state(false, false, false),
            Some((CountOffer::Ask, Some(CountHint::Slow)))
        );
        assert_eq!(
            count_row_state(false, true, false),
            Some((CountOffer::Running, Some(CountHint::Slow)))
        );
        // Counted and quiet: nothing to press and nothing to say.
        assert_eq!(count_row_state(true, false, false), None);
        // Counted but the last attempt failed: the error still has to be shown.
        assert_eq!(
            count_row_state(true, false, true),
            Some((CountOffer::Done, Some(CountHint::Error)))
        );
        // An error before any count keeps the button offered.
        assert_eq!(
            count_row_state(false, false, true),
            Some((CountOffer::Ask, Some(CountHint::Error)))
        );
    }

    #[test]
    fn the_markdown_of_an_empty_stat_invents_nothing() {
        let md = TableStats::default().to_markdown("orders");
        assert!(md.contains("orders"), "{md}");
        assert!(!md.contains(" 0 "), "no fabricated zeroes: {md}");
        assert!(!md.contains("B\n"), "no fabricated sizes: {md}");
    }

    // ── The exact count ──────────────────────────────────────────────────────

    #[test]
    fn a_count_is_quoted_in_the_engines_own_dialect() {
        assert_eq!(
            count_rows_sql(None, "orders", SqlDialect::MySql),
            "SELECT COUNT(*) FROM `orders`"
        );
        assert_eq!(
            count_rows_sql(None, "orders", SqlDialect::Sqlite),
            "SELECT COUNT(*) FROM \"orders\""
        );
    }

    #[test]
    fn a_sql_server_count_is_a_bigint() {
        assert_eq!(
            count_rows_sql(Some("dbo"), "orders", SqlDialect::MsSql),
            "SELECT COUNT_BIG(*) FROM [dbo].[orders]"
        );
    }

    #[test]
    fn a_namespace_qualifies_the_count() {
        assert_eq!(
            count_rows_sql(Some("sales"), "orders", SqlDialect::Postgres),
            "SELECT COUNT(*) FROM \"sales\".\"orders\""
        );
    }

    #[test]
    fn a_name_that_could_break_out_is_quoted_shut() {
        // Unconditional quoting, doubling the quote character — the executed-SQL
        // rule, not the readable-SQL one.
        assert_eq!(
            count_rows_sql(None, "we`ird", SqlDialect::MySql),
            "SELECT COUNT(*) FROM `we``ird`"
        );
        assert_eq!(
            count_rows_sql(Some("s\"ales"), "or\"ders", SqlDialect::Postgres),
            "SELECT COUNT(*) FROM \"s\"\"ales\".\"or\"\"ders\""
        );
    }

    // ── Catalogue key ────────────────────────────────────────────────────────

    #[test]
    fn a_qualifier_is_a_database_on_mysql_and_a_namespace_on_postgres() {
        let k = catalogue_key;
        assert_eq!(
            k(SqlDialect::MySql, Some("shop"), Some("other")),
            Some(("shop".into(), None)),
            "the statement's own qualifier wins over the connection's database"
        );
        assert_eq!(
            k(SqlDialect::MySql, None, Some("shop")),
            Some(("shop".into(), None))
        );
        assert_eq!(
            k(SqlDialect::Postgres, Some("sales"), Some("shop")),
            Some(("shop".into(), Some("sales".into()))),
            "a Postgres qualifier never changes which database this is"
        );
        // Unqualified on Postgres: the namespace stays unknown, and
        // `SchemaStats::find` is what decides whether that is answerable.
        assert_eq!(
            k(SqlDialect::Postgres, None, Some("shop")),
            Some(("shop".into(), None))
        );
    }

    #[test]
    fn a_key_needs_a_database_and_sqlite_never_has_one_to_key() {
        assert_eq!(catalogue_key(SqlDialect::MySql, None, None), None);
        assert_eq!(catalogue_key(SqlDialect::Postgres, None, None), None);
        assert_eq!(
            catalogue_key(SqlDialect::Sqlite, Some("main"), Some("main")),
            None,
            "SQLite keeps no row estimate to look up"
        );
    }

    // ── What the toolbar prints ──────────────────────────────────────────────

    #[test]
    fn the_total_is_added_to_the_rows_read_when_it_says_something() {
        assert_eq!(
            rows_read(1_000, Some(RowCount::Estimate(4_200_000)), true),
            RowsRead::OfTotal {
                read: "1k".into(),
                total: "~4.2m".into(),
                n: 4_200_000
            }
        );
        assert_eq!(
            rows_read(1_000, Some(RowCount::Exact(4_213_551)), true),
            RowsRead::OfTotal {
                read: "1k".into(),
                total: "4,213,551".into(),
                n: 4_213_551
            }
        );
    }

    #[test]
    fn a_total_that_says_nothing_is_left_out() {
        let capped = RowsRead::Capped {
            read: "1k".into(),
            n: 1_000,
        };
        // Nothing in hand.
        assert_eq!(rows_read(1_000, None, true), capped);
        // A stale estimate below what was already read would print
        // `1k of ~400`, which reads as a bug rather than as a stale figure.
        assert_eq!(
            rows_read(1_000, Some(RowCount::Estimate(400)), true),
            capped
        );
        // Equal is not more: the read already accounts for every row.
        assert_eq!(rows_read(1_000, Some(RowCount::Exact(1_000)), true), capped);
    }

    /// **`(capped)` cannot go missing because the two figures happen to
    /// round the same.**
    ///
    /// `human_count` keeps two decimals of its unit — a resolution of 10 rows
    /// at `k`, 10,000 at `m` — so a 200,004-row table read at the 200,000 cap
    /// printed `200k of ~200k rows`, and *without* the `(capped)`, because a
    /// comparison had been made. That line reads as "every row is here", and
    /// `(capped)` is the only thing on it that says otherwise.
    #[test]
    fn a_total_that_renders_as_the_figure_beside_it_says_capped_instead() {
        // The three bands, at the shipped caps.
        for (loaded, total) in [(5_000, 5_004), (200_000, 200_004), (1_000_000, 1_002_000)] {
            let out = rows_read_clause(loaded, Some(RowCount::Estimate(total)), true);
            assert!(
                out.ends_with(" (capped)"),
                "{loaded} of {total} printed {out:?}"
            );
            assert!(
                !out.contains(" of "),
                "and it does not make a comparison it cannot show: {out:?}"
            );
        }
    }

    /// …and a total that *is* legible still speaks, without the word — the
    /// behaviour the shortening was for.
    #[test]
    fn a_total_that_reads_differently_still_replaces_the_word() {
        let out = rows_read_clause(200_000, Some(RowCount::Estimate(292_020)), true);
        assert_eq!(out, "200k of ~292.02k rows");
        assert!(!out.contains("(capped)"));
    }

    /// **The line said "capped" twice.** `200k of ~292.02k rows (capped)` spends
    /// nine characters restating what the `of` clause has already said — a total
    /// is only ever in hand for a capped read — and the strip it sits in pushes
    /// the toolbar buttons off the right edge of a narrow panel.
    #[test]
    fn the_capped_word_is_left_out_when_the_comparison_already_says_it() {
        assert_eq!(
            rows_read_clause(200_000, Some(RowCount::Estimate(292_020)), true),
            "200k of ~292.02k rows"
        );
        assert_eq!(
            rows_read_clause(1_000, Some(RowCount::Exact(4_213_551)), true),
            "1k of 4,213,551 rows"
        );
    }

    /// With no comparison to make, the word is the only thing on the line that
    /// says the result is partial — a figure that says nothing (none in hand, or
    /// one too stale to print) leaves the notice carrying it alone.
    #[test]
    fn the_capped_word_stays_when_no_total_is_named() {
        assert_eq!(rows_read_clause(200_000, None, true), "200k rows (capped)");
        assert_eq!(
            rows_read_clause(1_000, Some(RowCount::Estimate(400)), true),
            "1k rows (capped)"
        );
        assert_eq!(
            rows_read_clause(1_000, Some(RowCount::Exact(1_000)), true),
            "1k rows (capped)"
        );
    }

    #[test]
    fn an_uncapped_result_just_counts_what_it_holds() {
        assert_eq!(rows_read_clause(42, None, false), "42 rows");
        assert_eq!(rows_read_clause(0, None, false), "0 rows");
    }

    /// **An uncapped read has nothing to compare itself to, even when a total is
    /// handed to it.** The premise this line rests on — "a total is in hand only
    /// for a capped read" — is enforced by a gate in a view closure that no test
    /// can reach, and fetching the total unconditionally is the obvious
    /// optimisation. Taken, it would print `42 of 1,000 rows` over a
    /// `SELECT … WHERE` that legitimately matched 42 of 1,000: 958 rows claimed
    /// withheld, and no `(capped)` to say a cap was involved.
    #[test]
    fn a_total_says_nothing_about_a_read_that_was_not_capped() {
        assert_eq!(
            rows_read_clause(42, Some(RowCount::Exact(1_000)), false),
            "42 rows"
        );
        assert_eq!(
            rows_read_clause(42, Some(RowCount::Estimate(1_000)), false),
            "42 rows"
        );
        // The capped read with the same figures still makes the comparison —
        // this narrows the input, not the feature.
        assert_eq!(
            rows_read_clause(42, Some(RowCount::Exact(1_000)), true),
            "42 of 1,000 rows"
        );
    }

    /// The noun belongs to the figure it follows, and the total is the last one
    /// named: `1 of ~4.2m row` and `0 of 1 rows` are both the wrong word.
    #[test]
    fn the_noun_follows_the_last_figure_named() {
        assert_eq!(rows_read_clause(1, None, false), "1 row");
        assert_eq!(
            rows_read_clause(1, Some(RowCount::Estimate(4_200_000)), true),
            "1 of ~4.2m rows"
        );
        assert_eq!(
            rows_read_clause(0, Some(RowCount::Exact(1)), true),
            "0 of 1 row"
        );
    }

    // ── Reading more of a capped result ──────────────────────────────────────

    /// The offer is a concrete number, so it has to be a *round* one — an
    /// action reading "Read 5,120 rows" looks like arithmetic leaking, and an
    /// action reading "Read more" would imply a cursor this has none of.
    #[test]
    fn the_next_cap_is_a_round_multiple_of_what_was_read() {
        assert_eq!(next_row_cap(1_000), 5_000);
        assert_eq!(next_row_cap(10_000), 50_000);
        assert_eq!(next_row_cap(100_000), 500_000);
        assert_eq!(next_row_cap(200_000), 1_000_000);
        assert_eq!(next_row_cap(1_000_000), 5_000_000);
    }

    /// Rounding tidies the tail; it must not swallow the figure. Two
    /// significant figures: 20,480 belongs at 21,000, not at 30,000 — a user
    /// who asked for five times more should not silently get seven and a half.
    #[test]
    fn rounding_the_next_cap_keeps_its_magnitude() {
        assert_eq!(next_row_cap(1_024), 5_200);
        assert_eq!(next_row_cap(1_500), 7_500);
        assert_eq!(next_row_cap(4_096), 21_000);
        assert_eq!(next_row_cap(1_234_567), 6_200_000);
    }

    /// A result capped at a handful of rows still has to offer something worth
    /// pressing: five times three is fifteen, and re-running a whole statement
    /// to read twelve more rows is not an offer.
    #[test]
    fn a_tiny_read_still_steps_up_to_something_useful() {
        assert_eq!(next_row_cap(0), 1_000);
        assert_eq!(next_row_cap(3), 1_000);
        assert_eq!(next_row_cap(199), 1_000);
    }

    /// It must always ask for *more* than was read, or the action does nothing
    /// and the notice stays exactly as it was.
    #[test]
    fn the_next_cap_always_exceeds_what_was_read() {
        for read in [0usize, 1, 999, 1_000, 1_001, 12_345, 200_000, 999_999] {
            assert!(next_row_cap(read) > read, "{read} → {}", next_row_cap(read));
        }
    }

    /// A cap near `usize::MAX` must not wrap into a smaller number — which
    /// would turn "read more" into "read less" and is the one arithmetic bug
    /// this function can have.
    #[test]
    fn an_absurd_read_saturates_rather_than_wrapping() {
        assert!(next_row_cap(usize::MAX) >= usize::MAX / 2);
        assert!(next_row_cap(usize::MAX / 2) > usize::MAX / 2);
    }

    /// **The bug this pair was built wrong for.** A 200k read of MariaDB's
    /// `employees` (~292.02k rows) stepped to a million and offered "read 1m
    /// rows" — a number nothing would ever reach, on a table the same toolbar
    /// line had already described as ~292.02k. When the whole statement is one
    /// click away the offer has to say so, in the figure the line already shows.
    #[test]
    fn a_total_within_reach_is_offered_as_all_of_it() {
        let (cap, label) = read_more_offer(200_000, Some(RowCount::Estimate(292_020)));
        assert_eq!(label, "read all rows");
        // No figure at all, so certainly not the wrong one: the total is three
        // words to the left on the same line, and naming it twice is what made
        // the strip too wide to hold its buttons.
        assert!(!label.contains(char::is_numeric), "{label}");
        // Past the estimate *with room*, because the estimate is a sample and
        // clearing it exactly is what left `employees` 25 rows short — see
        // `read_all_clears_the_table_the_estimate_only_sampled`.
        assert!(cap > 292_020, "{cap}");
        assert_eq!(cap, 440_000);
        // Still well under the numbered offer it was chosen over — the padding
        // is bounded by the estimate, not by the step (see
        // `read_all_clears_a_table_whose_estimate_is_near_the_step`, which is
        // what happens when the two are close).
        assert!(cap <= next_row_cap(200_000), "{cap}");
    }

    /// **"Read all rows" read 300k of 300,025 and then offered 1.5m.**
    /// MariaDB's `employees` holds 300,025 rows and its sampled `TABLE_ROWS`
    /// says 292,025 — 2.7% low, comfortably inside InnoDB's own documented
    /// sampling error. Rounding *the estimate* up to two significant figures
    /// asked for 300,000, so the click that promised every row came back capped
    /// 25 rows short; and the offer after it had no total left to believe
    /// (292,025 is stale against 300,000 read) so it fell to the step and asked
    /// for 1.5m rows to fetch those 25.
    ///
    /// The estimate is not the table. What the cap has to clear is the row count
    /// the estimate was sampling, which is why this asserts against the real
    /// `COUNT(*)` and not against the figure the offer was computed from.
    #[test]
    fn read_all_clears_the_table_the_estimate_only_sampled() {
        const TOTAL: RowCount = RowCount::Estimate(292_025);
        const ACTUAL: usize = 300_025;

        // The default cap reads 200k of it and stops short.
        let (cap, label) = read_more_offer(200_000, Some(TOTAL));
        assert_eq!(label, "read all rows");

        // The click. `db::collect_rows` cuts the stream off at `cap`, so this
        // subtraction *is* the second read — and "all rows" has to survive it.
        let read = ACTUAL.min(cap);
        assert_eq!(
            read,
            ACTUAL,
            "read all rows asked for {cap}, leaving {} rows behind",
            ACTUAL - read
        );
        assert!(
            read < cap,
            "the read that promised all of them came back capped"
        );
    }

    /// The same promise, at the **other end of the band it applies to.** The
    /// padding was clamped back to the step, and the step is what the estimate
    /// approaches: at `estimate = 0.7 × step` the slack survived only to 1.43×,
    /// at `estimate == step` to 1.00× — no slack at all for the largest
    /// qualifying estimates, while the label still said "read all rows" and the
    /// follow-up offer was the 5×-step figure this feature exists to avoid.
    #[test]
    fn read_all_clears_a_table_whose_estimate_is_near_the_step() {
        // 33% low — inside the 40-50% `ESTIMATE_SLACK` cites.
        const TOTAL: RowCount = RowCount::Estimate(700_000);
        const ACTUAL: usize = 1_050_000;

        let (cap, label) = read_more_offer(200_000, Some(TOTAL));
        assert_eq!(label, "read all rows");
        let read = ACTUAL.min(cap);
        assert_eq!(
            read,
            ACTUAL,
            "read all rows asked for {cap}, leaving {} rows behind",
            ACTUAL - read
        );

        // And at the very top of the band, where the estimate *is* the step.
        let step = next_row_cap(1_000);
        let (cap, label) = read_more_offer(1_000, Some(RowCount::Estimate(step as u64)));
        assert_eq!(label, "read all rows");
        assert!(
            cap > step,
            "an estimate at the step got no slack at all: {cap} vs {step}"
        );
    }

    /// The counterweight: an **exact** count needs no room, and the bound the
    /// clamp expresses still holds for it.
    #[test]
    fn an_exact_total_is_never_padded_past_the_step() {
        let step = next_row_cap(1_000);
        let (cap, label) = read_more_offer(1_000, Some(RowCount::Exact(step as u64)));
        assert_eq!(label, "read all rows");
        assert!(cap <= step, "{cap} vs {step}");
    }

    #[test]
    fn an_exact_total_within_reach_is_still_just_all_of_it() {
        let (cap, label) = read_more_offer(1_000, Some(RowCount::Exact(4_213)));
        assert_eq!(label, "read all rows");
        assert!(cap >= 4_213, "{cap}");
    }

    /// **The seam the two halves meet at.** Each was honest on its own and the
    /// pair printed `~292.02k` twice and *capped* twice, because nothing tested
    /// the sentence the toolbar actually assembles (`grid::results_strip`). The
    /// line is the unit that has to read well, so the line is what is asserted.
    #[test]
    fn the_toolbar_line_names_the_total_once() {
        let total = Some(RowCount::Estimate(292_020));
        let line = format!(
            "employees · {} · 6 cols · 588 ms · {}",
            rows_read_clause(200_000, total, true),
            read_more_offer(200_000, total).1
        );
        assert_eq!(
            line,
            "employees · 200k of ~292.02k rows · 6 cols · 588 ms · read all rows"
        );
        assert_eq!(line.matches("~292.02k").count(), 1);
        assert_eq!(line.matches("capped").count(), 0);
    }

    /// The other branch keeps its figure: the step is a number that appears
    /// nowhere else on the line, and dropping it would leave the offer implying
    /// a cursor ("read more") that the row cap has none of.
    #[test]
    fn the_step_offer_still_names_the_number_it_asks_for() {
        let total = Some(RowCount::Estimate(4_200_000));
        let line = format!(
            "{} · {}",
            rows_read_clause(200_000, total, true),
            read_more_offer(200_000, total).1
        );
        assert_eq!(line, "200k of ~4.2m rows · read 1m rows");
    }

    /// Out of reach, or unknown, and the offer is the step — the case the
    /// feature started as, and still the only honest answer when nothing knows
    /// how many rows there are.
    #[test]
    fn a_total_out_of_reach_or_unknown_offers_the_step() {
        assert_eq!(read_more_offer(1_000, None), (5_000, "read 5k rows".into()));
        // 4.2m is far past 5× of 200k, so the step stands.
        let (cap, label) = read_more_offer(200_000, Some(RowCount::Estimate(4_200_000)));
        assert_eq!(cap, 1_000_000);
        assert_eq!(label, "read 1m rows");
    }

    /// A stale estimate below what was already read says nothing — the same
    /// rule `rows_read` follows, and for the same reason: offering to "read
    /// all ~400 rows" of a result already showing 1,000 reads as a bug.
    #[test]
    fn a_stale_total_is_ignored_rather_than_offered() {
        let (cap, label) = read_more_offer(1_000, Some(RowCount::Estimate(400)));
        assert_eq!(cap, 5_000);
        assert_eq!(label, "read 5k rows");
        // Equal is not more either: nothing left to read.
        assert_eq!(
            read_more_offer(1_000, Some(RowCount::Exact(1_000))).1,
            "read 5k rows"
        );
    }

    /// Whatever it says, the cap must exceed what was read — otherwise clicking
    /// it re-runs the statement to land on exactly the same rows.
    #[test]
    fn every_offer_asks_for_more_than_is_already_on_screen() {
        let totals = [
            None,
            Some(RowCount::Exact(0)),
            Some(RowCount::Exact(1)),
            Some(RowCount::Estimate(1_001)),
            Some(RowCount::Exact(1_050)),
            Some(RowCount::Estimate(4_999)),
            Some(RowCount::Exact(5_000)),
            Some(RowCount::Estimate(9_999_999)),
        ];
        for read in [0usize, 1, 999, 1_000, 1_001, 200_000] {
            for total in totals {
                let (cap, label) = read_more_offer(read, total);
                assert!(cap > read, "read {read}, total {total:?} → {cap} ({label})");
            }
        }
    }

    // ── What a destructive confirmation asks ─────────────────────────────────

    #[test]
    fn a_confirmation_names_a_figure_big_enough_to_be_the_point() {
        assert_eq!(
            truncate_prompt("orders", Some(RowCount::Estimate(4_200_000))),
            "Delete all ~4.2m rows in orders? This can't be undone."
        );
        // An engine that counted is believed at any size above empty.
        assert_eq!(
            truncate_prompt("orders", Some(RowCount::Exact(12))),
            "Delete all 12 rows in orders? This can't be undone."
        );
        // One row is one row, not "all 1 rows".
        assert_eq!(
            truncate_prompt("orders", Some(RowCount::Exact(1))),
            "Delete the 1 row in orders? This can't be undone."
        );
    }

    #[test]
    fn a_confirmation_says_nothing_it_cannot_stand_behind() {
        let vague = "Delete every row in orders? This can't be undone.";
        assert_eq!(truncate_prompt("orders", None), vague);
        // The case the floor exists for: InnoDB reports 0 for a small table it
        // hasn't sampled, and "Delete all ~0 rows" reads as "this is empty".
        assert_eq!(
            truncate_prompt("orders", Some(RowCount::Estimate(0))),
            vague
        );
        assert_eq!(
            truncate_prompt("orders", Some(RowCount::Estimate(CONFIRM_ROW_FLOOR - 1))),
            vague
        );
        assert_ne!(
            truncate_prompt("orders", Some(RowCount::Estimate(CONFIRM_ROW_FLOOR))),
            vague
        );
        assert_eq!(truncate_prompt("orders", Some(RowCount::Exact(0))), vague);
    }

    /// **A drop's warning is about the object's own shape.** A MariaDB
    /// sequence is dropped by `DROP TABLE`, so the preview's warning was the
    /// table's — *"Drops the table and every row in it."* — over a counter;
    /// the confirm it replaced had been the one place worded for a sequence.
    /// A table's keeps its sentence and gains the figure; a view's is its own.
    #[test]
    fn a_drop_warning_speaks_of_the_shape_it_drops() {
        use crate::ddl::Risk;
        let said = |risks: Vec<Risk>| -> Vec<String> { risks.iter().map(Risk::message).collect() };
        let table = vec![Risk::DropTable];
        let big = Some(RowCount::Estimate(4_200_000));
        assert_eq!(
            said(drop_warning(table.clone(), big, TableShape::Table)),
            vec![
                "Drops the table and every row in it.".to_string(),
                "By the schema tree's statistics, that is ~4.2m rows.".to_string(),
            ]
        );
        assert_eq!(drop_warning(table.clone(), None, TableShape::Table), table);
        let seq = said(drop_warning(table.clone(), big, TableShape::Sequence));
        assert_eq!(seq.len(), 1, "{seq:?}");
        assert!(seq[0].contains("sequence"), "{seq:?}");
        assert!(
            !seq[0].contains("table") && !seq[0].contains("row"),
            "{seq:?}"
        );
        let view = crate::ddl::Change::DropView {
            materialized: false,
        }
        .risk_lines(SqlDialect::Postgres);
        assert_eq!(drop_warning(view.clone(), big, TableShape::View), view);
    }

    /// **The preview's change line and its warning name the same object**
    /// (R2-L6-02): a MariaDB sequence's Drop read "Drop the table" over
    /// "Drops the sequence" — the deleted confirm's title test had guarded
    /// exactly this. For every shape, on every engine that takes its drop,
    /// the line's noun is the warning's.
    #[test]
    fn a_drops_line_and_warning_name_the_same_object() {
        use crate::ddl::supports_change;
        let noun = |s: &str, verb: &str| -> String {
            s.strip_prefix(verb)
                .unwrap_or_else(|| panic!("{s:?} starts with {verb:?}"))
                .split(['.', ':', ','])
                .next()
                .unwrap()
                .split(" and ")
                .next()
                .unwrap()
                .trim()
                .to_string()
        };
        for shape in [
            TableShape::Table,
            TableShape::View,
            TableShape::Sequence,
            TableShape::ForeignTable,
        ] {
            for materialized in [false, true] {
                let change = drop_change(shape, materialized);
                for d in [
                    SqlDialect::MySql,
                    SqlDialect::Postgres,
                    SqlDialect::Sqlite,
                    SqlDialect::MsSql,
                ] {
                    if !supports_change(d, &change) {
                        continue;
                    }
                    let (lines, warning) =
                        drop_preview(vec![change.line()], change.risk_lines(d), None, shape);
                    let line = &lines[0].message();
                    assert_eq!(
                        noun(line, "Drop the "),
                        noun(&warning[0].message(), "Drops the "),
                        "{shape:?} on {d:?}: {line:?} over {warning:?}"
                    );
                }
            }
        }
    }

    /// **The drop's scale, now said in the preview's warning** — the one thing
    /// the confirm it replaces asked that the preview did not: under *"Drops
    /// the table and every row in it."*, how many rows that is, on the same
    /// rules `drop_prompt` kept — a figure worth naming, and never one for a
    /// view or a sequence, which own no rows.
    #[test]
    fn a_drop_names_its_scale_only_for_a_table_with_a_figure_worth_naming() {
        let big = Some(RowCount::Estimate(4_200_000));
        assert_eq!(
            drop_scale(big, TableShape::Table)
                .map(|r| r.message())
                .as_deref(),
            Some("By the schema tree's statistics, that is ~4.2m rows.")
        );
        assert_eq!(
            drop_scale(Some(RowCount::Exact(12)), TableShape::Table)
                .map(|r| r.message())
                .as_deref(),
            Some("By the schema tree's statistics, that is 12 rows.")
        );
        for quiet in [
            None,
            Some(RowCount::Exact(0)),
            Some(RowCount::Estimate(0)),
            Some(RowCount::Estimate(CONFIRM_ROW_FLOOR - 1)),
        ] {
            assert_eq!(drop_scale(quiet, TableShape::Table), None, "{quiet:?}");
        }
        assert_eq!(drop_scale(big, TableShape::View), None);
        assert_eq!(drop_scale(big, TableShape::Sequence), None);
    }
}
