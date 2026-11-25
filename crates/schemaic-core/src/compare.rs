//! Compare two databases object by object, and turn the comparison into one
//! migration plan.
//!
//! **The differ is the comparator.** An object is *differing* precisely when
//! [`ddl::diff`] (or its per-kind sibling) yields a non-empty [`ChangeSet`] for
//! it — there is no second field-by-field comparison anywhere here. That is
//! what keeps the tree's verdict and the plan's contents the same fact: a
//! release that teaches `diff` about a column attribute teaches this module
//! about it in the same commit, and an object the tree calls *differing* can
//! never produce an empty plan — nor the reverse, which is the worse half, a
//! compare that says "identical" over a real difference and silently leaves a
//! migration out.
//!
//! **Right is the source of truth.** Every change set here is the work that
//! makes the *left* database look like the right one, so the left is where the
//! DDL runs: the plan takes the left side's [`ServerFlavour`], an object only
//! the left side has is a `DROP`, and one only the right side has is a
//! `CREATE`. Swapping the pair is the caller's job and reverses all of it.
//!
//! **One dialect, so one engine.** [`SchemaComparison::of`] takes a single
//! [`SqlDialect`] because a [`ChangeSet`] carries one, and that is the honest
//! encoding of a real limit rather than a missing feature: type names, defaults
//! and index shapes do not map between engines, so a MySQL-to-PostgreSQL plan
//! would be confidently wrong exactly where it mattered. A caller pairing two
//! connections refuses the mismatch before it reaches here.
//!
//! ## What a comparison does not know
//!
//! Three limits are inherited from the models being compared. All three are
//! *emitting* problems rather than comparing ones — the comparison lands on the
//! right verdict and it is the generated SQL that suffers, which is why each
//! one is something an entry says about itself instead of a silent caveat:
//!
//! - **MySQL bodies arrive escape-mangled.** `TriggerInfo::action`,
//!   `RoutineInfo::body` and `EventInfo::body` from an eager `Db::fetch_schema`
//!   come from `information_schema`, whose escapes are already resolved. Two
//!   mangled bodies still compare equal to each other, so the *status* is
//!   right; the `CREATE` emitted for a differing routine is not, until the
//!   caller has replaced the body with the lazy
//!   `Db::{trigger,routine,event}_source` text. [`CompareEntry::needs_source`]
//!   is which entries that applies to.
//! - **A lossy index cannot be compared faithfully.** [`IndexInfo::lossy`]
//!   marks a PostgreSQL index whose expression keys or opclasses the model
//!   never read, so two of them compare equal whatever the server holds.
//!   [`CompareEntry::uncertain`] is how an entry says so, rather than the tree
//!   quietly claiming a match it cannot support.
//! - **A foreign-key cycle has no create order.** [`SchemaComparison::cycles`]
//!   reports one the same way [`crate::dump::DumpPlan::cycles`] does: the plan
//!   still holds every object, and the flag is what tells the reader the order
//!   alone can't be trusted.
//!
//! [`ddl::diff`]: crate::ddl::diff
//! [`ChangeSet`]: crate::ddl::ChangeSet
//! [`ServerFlavour`]: crate::schema::ServerFlavour
//! [`IndexInfo::lossy`]: crate::schema::IndexInfo::lossy

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::ddl::{
    self, Change, ChangeSet, DomainDraft, EnumDraft, EventDraft, ObjectKind, RoutineDraft,
    SequenceDraft, TableDraft, Target, TriggerDraft, TsqlObjectDraft, ViewDraft,
};
use crate::intel::SqlDialect;
use crate::schema::{
    DbSchema, DomainInfo, EnumInfo, EventInfo, RoutineInfo, RoutineKind, SequenceInfo, TableInfo,
    TableShape, TriggerInfo, TsqlObject, TsqlObjectKind, display_name,
};

/// What kind of object a [`CompareEntry`] is about.
///
/// **The declaration order is the creation order**, and it is what
/// [`SchemaComparison::of`] sorts on: a standalone type before the table whose
/// column names it, a table before the view selecting from it, and a routine or
/// trigger after both because its body names everything above it.
/// `DbSchema::create_ddl_script` states the same order for the same reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CompareKind {
    Enum,
    Domain,
    /// SQL Server's. Before an alias type, whose `xml` base may be typed with
    /// one, and before any table whose column is.
    XmlSchemaCollection,
    /// SQL Server's. Before a sequence typed with one, and any table.
    AliasType,
    Sequence,
    /// SQL Server's. **With the types, before any table or view** — measured
    /// on 2022: `CREATE SYNONYM` takes a target that does not exist yet,
    /// while a view selecting through a synonym not yet created is Msg 208,
    /// so one created last broke a plan that also made a view over it. Its
    /// drop is refused by nothing, wherever it falls.
    Synonym,
    Table,
    View,
    Function,
    Procedure,
    Trigger,
    Event,
}

impl CompareKind {
    /// The singular noun the UI puts in a heading or a preview subject, and the
    /// prefix of [`CompareEntry::key`].
    pub fn label(self) -> &'static str {
        match self {
            CompareKind::Enum => "enum",
            CompareKind::Domain => "domain",
            CompareKind::XmlSchemaCollection => "XML schema collection",
            CompareKind::AliasType => "alias type",
            CompareKind::Sequence => "sequence",
            CompareKind::Table => "table",
            CompareKind::View => "view",
            CompareKind::Function => "function",
            CompareKind::Procedure => "procedure",
            CompareKind::Trigger => "trigger",
            CompareKind::Event => "event",
            CompareKind::Synonym => "synonym",
        }
    }

    /// The standalone-object kind this is, when it is one — the schema tree
    /// files these in folders; a table, a view and a trigger it does not.
    pub fn object_kind(self) -> Option<ObjectKind> {
        match self {
            CompareKind::Enum => Some(ObjectKind::Enum),
            CompareKind::Domain => Some(ObjectKind::Domain),
            CompareKind::XmlSchemaCollection => Some(ObjectKind::XmlSchemaCollection),
            CompareKind::AliasType => Some(ObjectKind::AliasType),
            CompareKind::Sequence => Some(ObjectKind::Sequence),
            CompareKind::Synonym => Some(ObjectKind::Synonym),
            CompareKind::Function => Some(ObjectKind::Function),
            CompareKind::Procedure => Some(ObjectKind::Procedure),
            CompareKind::Event => Some(ObjectKind::Event),
            CompareKind::Table | CompareKind::View | CompareKind::Trigger => None,
        }
    }

    /// The heading the comparison lists this kind under — the schema tree's
    /// folder name where the tree has one ([`ObjectKind::group_label`]), so a
    /// synonym is under *Synonyms* in both, and the plural noun otherwise.
    /// Not [`CompareKind::label`], which is also the prefix of
    /// [`CompareEntry::key`] and the expand state's key.
    pub fn group_label(self) -> &'static str {
        match (self, self.object_kind()) {
            (_, Some(ok)) => ok.group_label(),
            (CompareKind::Table, None) => "Tables",
            (CompareKind::View, None) => "Views",
            (CompareKind::Trigger, None) => "Triggers",
            // Every other kind is an object kind, answered above.
            (_, None) => self.label(),
        }
    }

    /// The routine kind this is, when it is one.
    pub fn routine_kind(self) -> Option<RoutineKind> {
        match self {
            CompareKind::Function => Some(RoutineKind::Function),
            CompareKind::Procedure => Some(RoutineKind::Procedure),
            _ => None,
        }
    }

    /// Does this kind need tables to exist? Those are dropped *before* the
    /// tables they hang off, and created *after* them.
    fn depends_on_tables(self) -> bool {
        matches!(
            self,
            CompareKind::View
                | CompareKind::Function
                | CompareKind::Procedure
                | CompareKind::Trigger
                | CompareKind::Event
        )
    }

    /// Is this a standalone type — created before any table that names it, and
    /// dropped only after every table that did?
    fn is_type(self) -> bool {
        matches!(
            self,
            CompareKind::Enum
                | CompareKind::Domain
                | CompareKind::XmlSchemaCollection
                | CompareKind::AliasType
                | CompareKind::Sequence
                | CompareKind::Synonym
        )
    }

    /// Does an object of this kind carry a body that MySQL's eager
    /// `information_schema` read mangles? See the module doc.
    fn carries_body(self) -> bool {
        matches!(
            self,
            CompareKind::Function
                | CompareKind::Procedure
                | CompareKind::Trigger
                | CompareKind::Event
        )
    }
}

/// Where an object exists, and whether the two sides agree about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectStatus {
    /// On the left only. The plan drops it.
    OnlyLeft,
    /// On the right only. The plan creates it.
    OnlyRight,
    /// On both, and the differ found work to do. The plan alters it.
    Differing,
    /// On both, and the differ found nothing. Contributes no statements.
    Same,
}

impl ObjectStatus {
    /// Would this status put anything in a plan?
    pub fn is_difference(self) -> bool {
        self != ObjectStatus::Same
    }
}

/// One object, as the two sides see it.
#[derive(Clone, Debug)]
pub struct CompareEntry {
    pub kind: CompareKind,
    /// The namespace, when the engine has them. `None` on MySQL and SQLite.
    pub schema: Option<String>,
    /// The object's own name.
    pub name: String,
    /// The table a trigger hangs off — part of a trigger's identity, and `None`
    /// for every other kind.
    pub table: Option<String>,
    /// A routine's identity arguments, which is the rest of its identity where
    /// the engine overloads on them. `None` for every other kind.
    pub signature: Option<String>,
    /// Derived from `changes` and which sides hold the object; never set
    /// independently of them.
    pub status: ObjectStatus,
    /// The work that makes the left side match the right. Empty exactly when
    /// `status` is [`ObjectStatus::Same`].
    pub changes: ChangeSet,
    /// The comparison could not be trusted to see a real difference — a
    /// PostgreSQL index whose expression the model never read. The verdict
    /// stands, being the best the model can do; a tree that drew it the same as
    /// a fully-read match would be overclaiming.
    pub uncertain: bool,
    /// Why no plan may carry `changes` although they emit — the one sentence
    /// the omitted list and the row's hint show. Set where the server would
    /// refuse the statements and the only change it would take does damage
    /// the comparison may not choose for the user: a sequence range its
    /// target's counter has already left ([`held_back_sequence`]) — or where
    /// the comparison writes no statement for the difference at all: a table
    /// partitioned differently on the two sides, or a partitioned one no
    /// `CREATE TABLE` here restates.
    pub held_back: Option<HeldBack>,
    /// The object's `CREATE` as the **left** side has it, and empty when only
    /// the right side does.
    ///
    /// Captured here rather than derived on demand so a view showing the two
    /// sides side by side is [`crate::diff::line_diff`] over two strings and
    /// nothing else. The alternative — handing the view the two `TableInfo`s
    /// and letting it ask — is how a second opinion about what an object *is*
    /// ends up in a renderer, and this text is only ever read, never emitted:
    /// the statements come from `changes`.
    pub left_ddl: String,
    /// The same, as the **right** side has it. Empty when only the left does.
    pub right_ddl: String,
}

impl CompareEntry {
    /// Identity, stable across a refetch — what a selection set stores and what
    /// an expansion set keys on.
    pub fn key(&self) -> String {
        let mut k = String::from(self.kind.label());
        k.push(':');
        match &self.table {
            // A trigger's namespace is its *table's*, so the table carries the
            // qualifier and the trigger name stays bare — `trigger:app.city.t`,
            // which is the order a caller composing a key by hand would write.
            // Qualifying the name instead read `trigger:city.app.t`.
            Some(t) => {
                k.push_str(&display_name(self.schema.as_deref(), t));
                k.push('.');
                k.push_str(&self.name);
            }
            None => k.push_str(&display_name(self.schema.as_deref(), &self.name)),
        }
        if let Some(sig) = &self.signature {
            k.push('(');
            k.push_str(sig);
            k.push(')');
        }
        k
    }

    /// What the tree shows: the qualified name, with a trigger's table in front
    /// of it because a bare trigger name says nothing about where it lives, and
    /// a routine's argument types after it because they are the rest of its
    /// name where the engine overloads on them.
    ///
    /// **The signature is not optional decoration.** A comparison is the first
    /// surface in this app to list two overloads of one PostgreSQL function
    /// side by side, and without it they draw as two identical rows: same text
    /// in the tree, same heading over the diff pane, and a filter that cannot
    /// tell them apart. Their keys differ, so ticking one and reading the other
    /// is a plan the user cannot see is not the one they meant.
    /// **The namespace is in it, on both arms.** A trigger's arm read
    /// `format!("{table}.{name}")` and dropped the schema its own [`key`] keeps,
    /// so two triggers named `t` on `city` in two PostgreSQL namespaces drew as
    /// two identical rows — same text in the tree, same heading over the diff
    /// pane. Worse than looking alike: [`SchemaComparison::selectable_keys`]
    /// filters on this text, so typing `archive` matched neither of them and
    /// returned an empty set. The one object that differed was invisible *and*
    /// unselectable, and *Select all* was a silent no-op over it.
    ///
    /// [`key`]: CompareEntry::key
    pub fn label(&self) -> String {
        let mut out = match &self.table {
            // The qualifier goes on the *table*, not on the trigger — a
            // trigger's namespace is its table's, and `city.app.t` is not a name
            // anyone would write. The same order `key` composes.
            Some(t) => format!("{}.{}", display_name(self.schema.as_deref(), t), self.name),
            None => display_name(self.schema.as_deref(), &self.name),
        };
        if let Some(sig) = &self.signature {
            out.push('(');
            out.push_str(sig);
            out.push(')');
        }
        out
    }

    /// Must the caller refresh this object's body from the lazy
    /// `Db::{trigger,routine,event}_source` before the emitted SQL can be
    /// trusted? See the module doc — MySQL's eager read resolves the escapes.
    ///
    /// False for a drop, which needs no body, and for every engine but MySQL.
    pub fn needs_source(&self) -> bool {
        self.kind.carries_body()
            && !ddl::schema_body_is_emittable(self.changes.dialect)
            && matches!(
                self.status,
                ObjectStatus::OnlyRight | ObjectStatus::Differing
            )
    }

    /// Do the two sides' **texts** differ while the structured comparison says
    /// they agree?
    ///
    /// A row marked `Same` with a full red-and-green pane under it is a
    /// contradiction the reader cannot resolve, and it is reachable on SQLite:
    /// `status` comes from [`crate::ddl::diff`] over the model, while
    /// `left_ddl`/`right_ddl` come from [`crate::schema::TableInfo::create_ddl`],
    /// which on that engine returns `sqlite_master.sql` **verbatim** — a
    /// deliberate fidelity decision. Two tables the differ calls identical can
    /// therefore carry different whitespace, quoting or clause order, and the
    /// pane draws every one of those as a change.
    ///
    /// Nothing is hidden on the strength of this: the pane still shows both
    /// texts, because they really do differ and the user may want to see how.
    /// What it adds is the sentence saying the difference is not a migration.
    pub fn text_differs_though_same(&self) -> bool {
        self.status == ObjectStatus::Same && self.left_ddl != self.right_ddl
    }

    /// A difference this comparison **has no statement for**, or one it has
    /// statements for and must not run ([`CompareEntry::held_back`]).
    ///
    /// The first shape includes a view whose model says it is not one, which
    /// is what a view definition the connecting role cannot read looks like
    /// (`empty_set` builds the set for it). `status_of` reads the change set
    /// only on a *two*-sided pair, so a one-sided one keeps `OnlyLeft` /
    /// `OnlyRight` however empty its set is — the row was a difference, the plan
    /// counted it, and `emit()` wrote nothing for it: "Applied 0 statements to 1
    /// object".
    ///
    /// Kept out of a plan and disclosed by it, exactly as
    /// [`CompareEntry::needs_source`] is — the two are the same shape of
    /// problem, an object the tree can show and the migration cannot carry.
    ///
    /// **It asks what the set `emit()`s, not whether the set is empty.** Those
    /// are different questions, and the second one admitted the first input that
    /// defeats it: `columns_equal` raises a change for a PostgreSQL identity
    /// kind (`GENERATED ALWAYS` vs `BY DEFAULT`) that `pg_column_clauses` has no
    /// arm for, so the set is non-empty and emits nothing. The entry was counted
    /// as a planned object, the preview listed one change over an empty SQL box,
    /// Apply was enabled, and the success line read *"Applied 0 statements to 1
    /// object"* — the exact sentence above. Nothing else could catch it:
    /// `ChangeSet::unsupported` filters on `supports_change`, which is `true`
    /// for a PostgreSQL `AlterColumn` whatever the clause builder can express.
    ///
    /// An empty set emits nothing, so the case this was written for is still
    /// covered.
    ///
    /// **It costs an `emit()`, and one caller pays it per keystroke.** The
    /// compare footer's `planned` memo runs [`is_planned`] — which ends in this
    /// — once per difference, on every tick-box toggle. Measured in `--release`
    /// over 200 differing SQLite tables selected whole: 0.6–0.7 ms per tick for
    /// plain tables, 2.3–2.5 ms when every entry is a twelve-step
    /// `sqlite_rebuild_sql` (8 columns, 8 indexes each). Linear in objects.
    /// That is under a frame at this size and is left alone on purpose — the
    /// reasoning, and the point at which it stops being true, are written out at
    /// the memo in `ui/compare_view.rs`. Anything moved here to make it cheaper
    /// must give the same answer: a *non-empty* set that emits nothing is the
    /// whole case, and `self.changes.is_empty()` was the spelling that got it
    /// wrong.
    pub fn unplannable(&self) -> bool {
        self.status.is_difference() && (self.held_back.is_some() || self.changes.emit().is_empty())
    }

    /// The one-line disclosure for an entry a plan cannot carry — see
    /// [`SchemaPlan::omitted`]. Public for `schemaic compare --table`, which
    /// discloses only the named objects' and so cannot take the plan's whole
    /// list.
    pub fn omission_note(&self) -> String {
        self.omission().message()
    }

    /// [`CompareEntry::omission_note`] as a value the interface words.
    pub fn omission(&self) -> Omission {
        let why = if let Some(why) = &self.held_back {
            OmissionWhy::HeldBack(why.clone())
        } else if self.needs_source() {
            OmissionWhy::NeedsSource
        } else if self.changes.is_empty() {
            OmissionWhy::Unread
        } else {
            // The third case, and it is not about reading: the difference was
            // seen and this engine's emitter has no clause for it. Saying "its
            // definition could not be read" there sends the reader to check a
            // privilege that is fine.
            OmissionWhy::NoStatement
        };
        Omission {
            what: Described {
                kind: self.kind,
                label: self.label(),
            },
            why,
        }
    }
}

/// An object as a note names it: its kind and its name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Described {
    pub kind: CompareKind,
    pub label: String,
}

impl Described {
    /// The English: *table dbo.orders*.
    pub fn message(&self) -> String {
        format!("{} {}", self.kind.label(), self.label)
    }
}

/// Why a difference is held out of every plan ([`CompareEntry::held_back`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeldBack {
    /// A partition (`sub` for a deeper one) of `parent`, which is held back.
    PartitionOfHeld { parent: String, sub: bool },
    /// Partitioned differently on the two sides.
    PartitioningDiffers,
    /// A MariaDB sequence, for which the comparison writes no statement.
    SequenceUnwritten,
    /// Missing on the target, and partitioned where no `CREATE TABLE` here
    /// restates the scheme.
    PartitionedUnrestated,
    /// The target's counter (`at`) has left the new range.
    SequenceRangeLeft {
        at: String,
        min: String,
        max: String,
    },
    /// A DuckDB macro whose parameter defaults could not be read
    /// ([`RoutineInfo::defaults_unread`]): written from its reading, it would
    /// lose them.
    DefaultsUnread,
    /// A view or routine whose text names the user type `name` (qualified),
    /// which the source has and the target does not: the comparison carries
    /// no user types, so its `CREATE` would fail on the missing type.
    NamesMissingType { name: String },
}

impl HeldBack {
    /// The English.
    pub fn message(&self) -> String {
        match self {
            HeldBack::PartitionOfHeld { parent, sub } => format!(
                "it is a {} of {parent}, which is held back — recreate them together, by hand",
                if *sub { "sub-partition" } else { "partition" },
            ),
            HeldBack::PartitioningDiffers => {
                "its partitioning differs, and this comparison writes no \
                 statement that repartitions a table — recreate it by hand"
                    .to_string()
            }
            HeldBack::SequenceUnwritten => "this comparison writes no statement for a sequence — \
                 copy it from `SHOW CREATE SEQUENCE`, which its pane shows"
                .to_string(),
            HeldBack::PartitionedUnrestated => {
                "it is partitioned, and no CREATE TABLE here restates \
                 its partition scheme — create the partition function and scheme, then the \
                 table, by hand"
                    .to_string()
            }
            HeldBack::SequenceRangeLeft { at, min, max } => format!(
                "the target's counter has reached {at}, outside the new range {min} to {max}, and the \
                 server refuses to narrow a sequence past a value it has handed out. Restart it \
                 on the target (ALTER SEQUENCE … RESTART WITH) at a value no table holds, then \
                 compare again"
            ),
            HeldBack::DefaultsUnread => "DuckDB does not report its parameter defaults, so a \
                 statement written from it would drop them — copy it from the source by hand"
                .to_string(),
            HeldBack::NamesMissingType { name } => format!(
                "it names the type {name}, which the target does not have and this comparison \
                 does not create — create the type on the target by hand, then compare again"
            ),
        }
    }
}

/// Why an entry is in no plan ([`CompareEntry::omission`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OmissionWhy {
    HeldBack(HeldBack),
    /// Its body must be re-read before it can be applied.
    NeedsSource,
    /// No statement, its definition unread.
    Unread,
    /// No statement for the difference found.
    NoStatement,
}

/// An entry no plan can carry, as its note says it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Omission {
    pub what: Described,
    pub why: OmissionWhy,
}

impl Omission {
    /// The English.
    pub fn message(&self) -> String {
        let why = match &self.why {
            OmissionWhy::HeldBack(h) => h.message(),
            OmissionWhy::NeedsSource => {
                "its body must be re-read from the server before it can be applied".to_string()
            }
            OmissionWhy::Unread => {
                "this comparison has no statement for it — its definition could not be read"
                    .to_string()
            }
            OmissionWhy::NoStatement => {
                "this comparison has no statement for the difference it found".to_string()
            }
        };
        format!("{} — {why}", self.what.message())
    }
}

/// Which side of a comparison holds the object a note sets aside.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoteSide {
    Target,
    Source,
}

/// A note about the comparison as a whole ([`SchemaComparison::remarks`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompareNote {
    /// Two objects on `side` fold to one name on a case-insensitive target:
    /// `aside` is not compared, `kept` is.
    SetAside {
        aside: Described,
        side: NoteSide,
        kept: Described,
    },
    /// An alias type's bound rule or default, which the comparison does not
    /// carry.
    BindingNotCarried {
        alias: String,
        rule: Option<String>,
        default: Option<String>,
    },
}

impl CompareNote {
    /// The English.
    pub fn message(&self) -> String {
        match self {
            CompareNote::SetAside { aside, side, kept } => {
                let kept = kept.message();
                format!(
                    "{} — the {} also holds {kept}, and the target's names ignore case, so \
                     it can hold only one of the two; {kept} is the one compared",
                    aside.message(),
                    match side {
                        NoteSide::Target => "target",
                        NoteSide::Source => "source",
                    },
                )
            }
            CompareNote::BindingNotCarried {
                alias,
                rule,
                default,
            } => {
                let what: Vec<String> = [
                    rule.as_ref().map(|r| format!("the rule {r}")),
                    default.as_ref().map(|d| format!("the default {d}")),
                ]
                .into_iter()
                .flatten()
                .collect();
                format!(
                    "Alias type {alias}: {} bound to it on the source is not compared or carried — \
                     bind it by hand (sp_bindrule / sp_bindefault).",
                    what.join(" and ")
                )
            }
        }
    }
}

/// One line of a plan's *Not included* list ([`SchemaPlan::omissions`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanOmission {
    Entry(Omission),
    Note(CompareNote),
}

impl PlanOmission {
    /// The English.
    pub fn message(&self) -> String {
        match self {
            PlanOmission::Entry(o) => o.message(),
            PlanOmission::Note(n) => n.message(),
        }
    }
}

/// How many objects fell into each status — the compare header's summary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompareCounts {
    pub same: usize,
    pub differing: usize,
    pub only_left: usize,
    pub only_right: usize,
    /// Objects whose match this comparison **cannot vouch for** — see
    /// [`CompareEntry::uncertain`]. Counted across every status, and overlapping
    /// them: an uncertain object is also one of the four above.
    ///
    /// **It is here because it was nowhere else.** The flag was drawn only as a
    /// per-row hint, and an uncertain match is overwhelmingly an object that
    /// came out `Same` — which `show_same: false`, the default, hides. So the
    /// one case the flag exists to disclose was the one case nothing disclosed:
    /// a lossy PostgreSQL index compares equal whatever the server holds, and
    /// the tree said the two agreed.
    pub uncertain: usize,
}

impl<'a> FromIterator<&'a CompareEntry> for CompareCounts {
    /// The tally of any run of entries.
    ///
    /// **One tally, because there were two.** `SchemaComparison::counts` and
    /// `SchemaComparison::rows` each carried a byte-identical four-arm `match`
    /// filling this struct, a hundred lines apart, differing only in what they
    /// iterated. A fifth `ObjectStatus` is a compile error in neither — both
    /// matches are exhaustive over today's four — so both would keep compiling
    /// and one would silently stop counting the new one, and the header
    /// summary and the per-group headings would then disagree. That is the
    /// thing `uncertain`'s own doc was added to prevent in the other
    /// direction.
    ///
    /// The `uncertain` bump is here too, and it is deliberately not an arm of
    /// the match: an uncertain object is also one of the four, and the summary
    /// line says both things about it.
    fn from_iter<I: IntoIterator<Item = &'a CompareEntry>>(entries: I) -> Self {
        let mut c = CompareCounts::default();
        for e in entries {
            match e.status {
                ObjectStatus::Same => c.same += 1,
                ObjectStatus::Differing => c.differing += 1,
                ObjectStatus::OnlyLeft => c.only_left += 1,
                ObjectStatus::OnlyRight => c.only_right += 1,
            }
            if e.uncertain {
                c.uncertain += 1;
            }
        }
        c
    }
}

impl CompareCounts {
    /// Everything that is not [`ObjectStatus::Same`].
    pub fn differences(&self) -> usize {
        self.differing + self.only_left + self.only_right
    }

    /// Every object counted, agreed or not.
    pub fn total(&self) -> usize {
        self.same + self.differences()
    }
}

/// Can two sources be compared at all, and what to say when they can't.
///
/// **The dialect is the test, not the engine.** MySQL and MariaDB speak one
/// dialect and compare perfectly well — the difference between them rides on
/// the schema's [`ServerFlavour`] and reaches the emitter from there — while the
/// three dialects do not map onto one another at all: a type name, a default and
/// an index shape each mean something different across them, so the plan would
/// be wrong precisely where someone trusted it. A [`ChangeSet`] carries one
/// dialect for the same reason, which is why [`SchemaComparison::of`] takes one
/// and this refusal happens before it is called.
///
/// [`ServerFlavour`]: crate::schema::ServerFlavour
pub fn comparable(left: SqlDialect, right: SqlDialect) -> Result<(), String> {
    if left == right {
        return Ok(());
    }
    Err(format!(
        "{} and {} can't be compared. Type names, defaults and index shapes \
         don't carry across engines, so any migration generated from the \
         difference would be wrong.",
        left.engine_label(),
        right.engine_label()
    ))
}

/// One row of the compare tree, in display order.
#[derive(Clone, Debug)]
pub enum CompareRow<'a> {
    /// A kind's heading, with the tally of what is visible beneath it. A kind
    /// showing nothing has no heading at all.
    Group {
        kind: CompareKind,
        counts: CompareCounts,
        expanded: bool,
    },
    /// One object, belonging to the heading above it. Present only while that
    /// heading is expanded.
    Object(&'a CompareEntry),
}

/// What the tree is currently showing.
#[derive(Clone, Copy, Debug, Default)]
pub struct RowFilter<'a> {
    /// A name fragment. Matched through [`schema::object_name_matches`] — the
    /// one predicate every schema-search surface in this app matches on — over
    /// [`CompareEntry::label`], so typing a table's name finds the triggers
    /// hanging off it and not just the table. Empty shows everything.
    ///
    /// [`schema::object_name_matches`]: crate::schema::object_name_matches
    pub query: &'a str,
    /// Show the objects the two sides agree about.
    ///
    /// Off by default, and that is a reading decision rather than a performance
    /// one: a comparison is opened to find what differs, and two hundred
    /// identical tables put the four that matter below the fold.
    pub show_same: bool,
}

/// Two databases, paired object by object.
#[derive(Clone, Debug)]
pub struct SchemaComparison {
    /// Every object either side holds, **in plan order** — types before the
    /// tables naming them, dependents dropped before their tables and created
    /// after, drops of a kind after the creates of it. Group by
    /// [`CompareEntry::kind`] for display rather than re-sorting in place.
    pub entries: Vec<CompareEntry>,
    /// Both sides' engine.
    pub dialect: SqlDialect,
    /// The **left** schema's [`DbSchema::names_ignore_case`] — how every name
    /// in this comparison was matched, kept so a plan matches its namespaces
    /// the same way.
    pub names_ignore_case: bool,
    /// A foreign-key cycle among the **right** schema's tables: no creation
    /// order satisfies every reference, so one edge was broken.
    ///
    /// Separate from [`SchemaComparison::cycles_drop`] because the two are
    /// different facts about different schemas, and folding them together with
    /// an `||` let a tangle on one side raise the other side's warning — a plan
    /// that only created one unreferenced table read "This can't be undone"
    /// because two untouched tables elsewhere referenced each other.
    pub cycles_create: bool,
    /// The same, among the **left** schema's tables, for the drop order — a
    /// referencing table has to be dropped before the table it references, and
    /// a cycle means no order does that either.
    pub cycles_drop: bool,
    /// PostgreSQL namespaces the **right** side's objects live in that the left
    /// side has none of — the prerequisite a migration into them needs and had
    /// no way to state.
    ///
    /// A namespace is not an object this comparison pairs (there is nothing in
    /// it to diff), so `CREATE TABLE
    /// reporting.sales` was emitted against a database with no `reporting` in
    /// it: PostgreSQL refuses that statement, and with it the transaction the
    /// whole migration runs in. [`SchemaComparison::plan`] turns the ones a plan
    /// actually needs into `CREATE SCHEMA` statements ahead of everything else.
    ///
    /// Empty on MySQL and SQLite by construction rather than by a dialect test:
    /// neither has a level between the database and the table, so every
    /// object's namespace there is `None`. Never one every database comes with
    /// ([`ddl::namespace_comes_with_every_database`]) — SQL Server's `dbo` and
    /// role schemas, PostgreSQL's `public` — which a hand-built target may
    /// show no sign of, and which is there all the same; nor one the target's
    /// reader listed though it holds nothing ([`DbSchema::namespaces`]).
    ///
    /// Matched as the target's names compare ([`Names`]): a source's `sales`
    /// is the target's `Sales` on a case-insensitive database, where its
    /// `CREATE SCHEMA` was refused (Msg 2714, CMP-04), and two source
    /// spellings of one new namespace are one entry here.
    pub new_namespaces: Vec<String>,
    /// Constraint and index names a table this comparison drops still holds and
    /// a table it creates needs — see [`occupied_names`], which is what a table
    /// **rename** produces on every engine.
    ///
    /// The resolvable ones are already settled: their drop was pulled ahead of
    /// the creates, and they are kept only so a reader can see the plan is
    /// deliberately not in phase order. The rest are disclosed through
    /// [`SchemaPlan::destructive`], for [`SchemaPlan::cycles`]' reason — the
    /// statements are all there and one of them will be refused.
    pub name_clashes: Vec<NameClash>,
    /// What this comparison saw and **cannot compare or carry, whatever is
    /// ticked** — one line each, about the two schemas rather than about a
    /// plan. Two kinds today:
    ///
    /// - A source object a case-insensitive target cannot hold beside
    ///   another the source also has, its name differing only in case
    ///   (`pair`, CMP-05): one of the two is compared, and this line names
    ///   the other.
    /// - A SQL Server alias type whose **bound rule or default**
    ///   (`DbSchema::tsql_type_bindings`) the source has and the target
    ///   lacks: the comparison neither compares nor carries a binding — the
    ///   rule or default is an object of its own it does not create — so it
    ///   made the type without it and then called the two the same, a loss
    ///   the dump names in its header (S4.2-L1-07).
    ///
    /// Every plan's [`SchemaPlan::omissions`] carries these. [`notes`] is
    /// their English.
    ///
    /// [`notes`]: SchemaComparison::notes
    pub remarks: Vec<CompareNote>,
}

/// Why a comparison's tree is empty — see [`SchemaComparison::empty_reason`].
///
/// Four arms and not three: "nothing matched" and "what matched, you asked not
/// to see" are different answers, and giving the second the first's sentence
/// tells the user their filter is wrong when it is the toggle beside it. And a
/// fifth, because "every object agrees" is not "the schemas match" while a
/// [`SchemaComparison::notes`] line stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmptyRows {
    /// Neither side holds a single object.
    NothingToCompare,
    /// There is no filter, and every object either side holds agrees.
    EverythingAgrees,
    /// There is no filter and every object agrees, but the comparison noted
    /// something it could not compare or carry ([`SchemaComparison::notes`])
    /// — an alias type's bound rule the target lacks, a source object the
    /// target cannot hold. Claiming a match over it was CMP-03: the note
    /// reached only a plan's omitted list, and with nothing to plan, no plan
    /// was built.
    AgreesExceptNoted,
    /// The filter matched no object's name at all.
    NoMatch,
    /// The filter matched, but only objects the two schemas agree on — and
    /// *Include identical* is off.
    OnlyIdenticalMatched,
}

impl EmptyRows {
    /// What the empty state says.
    pub fn message(self) -> &'static str {
        match self {
            EmptyRows::NothingToCompare => "Neither database holds anything to compare.",
            EmptyRows::EverythingAgrees => "These two schemas match, object for object.",
            EmptyRows::AgreesExceptNoted => {
                "Every object agrees, but not everything could be compared — see the notes above."
            }
            EmptyRows::NoMatch => "Nothing matches that filter.",
            EmptyRows::OnlyIdenticalMatched => {
                "Everything matching that filter is identical — turn on Include identical to see it."
            }
        }
    }
}

impl SchemaComparison {
    /// Pair every object in `left` with its namesake in `right`, and ask the
    /// differ what it would take to make `left` match.
    ///
    /// `dialect` is both sides' engine; see the module doc for why there is only
    /// one of it.
    pub fn of(left: &DbSchema, right: &DbSchema, dialect: SqlDialect) -> SchemaComparison {
        // The flavour of the side the DDL runs on. MariaDB's `ALTER TABLE`
        // diverges from MySQL's in ways that lose a column's own CHECK, and it
        // is the *left* server that will read the statements.
        let target = Target::new(dialect, left.flavour);
        // The target's names decide whether two that differ in case are one,
        // and every name lookup below asks them (`Names`): it is where the
        // plan runs.
        let names = Names {
            ignore_case: left.names_ignore_case,
        };
        // What this comparison saw and cannot compare or carry, whatever is
        // ticked — see `SchemaComparison::notes`.
        let mut notes: Vec<CompareNote> = Vec::new();
        let described = |kind: CompareKind, label: String| Described { kind, label };
        // The right side read as if it had come from the left side's database.
        // Two identical databases are identical here and not one object earlier;
        // see [`as_read_from`] for what rides on the difference. Every read below
        // — the entries, the drafts they diff, and the two `CREATE` texts a
        // reader sees side by side — is of these, so the verdict and the text
        // under it stay the same fact.
        let left = &*without_definer(left);
        let right = &*without_definer(right);
        let right = &*as_read_from(right, left, dialect);
        let mut entries: Vec<CompareEntry> = Vec::new();

        // ── tables and views ────────────────────────────────────────────────
        //
        // `is_view` is part of the **key**, not something to diff: no `ALTER`
        // turns one into the other, so a name that swapped kinds is a drop and
        // a create rather than a migration nobody can express.
        //
        // **Three answers, not two.** `is_view` was the question, and it has
        // only the two — so a MariaDB sequence, which the catalogue lists as a
        // base table, fell on the "not a view, therefore an ordinary table"
        // side. It was keyed `t:`, diffed as a table, and the plan offered
        // `CREATE TABLE sq1 (next_not_cached_value bigint, …)` under a pane
        // saying the object could not be restated. `TableShape` is the question
        // with the third answer, and `TableInfo::create_ddl` — which builds
        // those panes — was already asking it.
        let table_key = |t: &TableInfo| {
            format!(
                "{}{}",
                match t.shape() {
                    TableShape::View => "v:",
                    TableShape::Sequence => "q:",
                    TableShape::Table => "t:",
                    // Its own key, so a foreign table never pairs with a
                    // same-named table and is planned as one's alter.
                    TableShape::ForeignTable => "f:",
                },
                display_name(t.schema.as_deref(), &t.name)
            )
        };
        let table_kind = |t: &TableInfo| match t.shape() {
            TableShape::View => CompareKind::View,
            TableShape::Sequence => CompareKind::Sequence,
            TableShape::Table | TableShape::ForeignTable => CompareKind::Table,
        };
        for (l, r) in pair(
            names,
            left.tables.iter().map(|t| (table_key(t), t)),
            right.tables.iter().map(|t| (table_key(t), t)),
            |t| described(table_kind(t), display_name(t.schema.as_deref(), &t.name)),
            &mut notes,
        ) {
            entries.push(table_entry(l, r, target, dialect));
        }
        hold_partitions_of_held_tables(&mut entries, left, right);

        // ── triggers ────────────────────────────────────────────────────────
        //
        // Flattened out of their tables, because a trigger is an object a user
        // reads and migrates on its own. Keyed by table *and* name: MySQL scopes
        // a trigger name to the schema and PostgreSQL to the table, and the
        // wider key is correct under both.
        let trigger_key =
            |t: &TriggerInfo| format!("{}.{}", display_name(t.schema.as_deref(), &t.table), t.name);
        for (l, r) in pair(
            names,
            left.tables
                .iter()
                .flat_map(|t| t.triggers.iter())
                .map(|tr| (trigger_key(tr), tr)),
            right
                .tables
                .iter()
                .flat_map(|t| t.triggers.iter())
                .map(|tr| (trigger_key(tr), tr)),
            |t| described(CompareKind::Trigger, trigger_key(t)),
            &mut notes,
        ) {
            entries.push(trigger_entry(l, r, dialect));
        }

        // ── routines ────────────────────────────────────────────────────────
        //
        // The identity arguments are in the key: PostgreSQL overloads on them,
        // so two functions of one name are two objects, and a key without them
        // would silently pair the wrong pair.
        let routine_key = |r: &RoutineInfo| {
            format!(
                "{:?}:{}({})",
                r.kind,
                display_name(r.schema.as_deref(), &r.name),
                r.identity_arguments
            )
        };
        let routine_kind = |r: &RoutineInfo| match r.kind {
            RoutineKind::Function => CompareKind::Function,
            RoutineKind::Procedure => CompareKind::Procedure,
        };
        for (l, r) in pair(
            names,
            left.routines.iter().map(|r| (routine_key(r), r.as_ref())),
            right.routines.iter().map(|r| (routine_key(r), r.as_ref())),
            |r| {
                described(
                    routine_kind(r),
                    format!(
                        "{}({})",
                        display_name(r.schema.as_deref(), &r.name),
                        r.identity_arguments
                    ),
                )
            },
            &mut notes,
        ) {
            entries.push(routine_entry(l, r, dialect));
        }

        // ── events ──────────────────────────────────────────────────────────
        let event_key = |e: &EventInfo| display_name(e.schema.as_deref(), &e.name);
        for (l, r) in pair(
            names,
            left.events.iter().map(|e| (event_key(e), e.as_ref())),
            right.events.iter().map(|e| (event_key(e), e.as_ref())),
            |e| described(CompareKind::Event, event_key(e)),
            &mut notes,
        ) {
            entries.push(event_entry(l, r, dialect));
        }

        // ── standalone types ────────────────────────────────────────────────
        let enum_key = |e: &EnumInfo| display_name(e.schema.as_deref(), &e.name);
        for (l, r) in pair(
            names,
            left.enums.iter().map(|e| (enum_key(e), e)),
            right.enums.iter().map(|e| (enum_key(e), e)),
            |e| described(CompareKind::Enum, enum_key(e)),
            &mut notes,
        ) {
            entries.push(enum_entry(l, r, left, dialect));
        }

        let domain_key = |d: &DomainInfo| display_name(d.schema.as_deref(), &d.name);
        for (l, r) in pair(
            names,
            left.domains.iter().map(|d| (domain_key(d), d)),
            right.domains.iter().map(|d| (domain_key(d), d)),
            |d| described(CompareKind::Domain, domain_key(d)),
            &mut notes,
        ) {
            entries.push(domain_entry(l, r, left, dialect));
        }

        // A sequence a column owns is created by that column's `serial` or
        // identity declaration. Comparing it as an object of its own proposes a
        // `CREATE SEQUENCE` the `CREATE TABLE` already makes, and a drop the
        // table's own drop already performs.
        let seq_key = |s: &SequenceInfo| display_name(s.schema.as_deref(), &s.name);
        let standalone = |s: &&SequenceInfo| s.owned_by.is_none();
        for (l, r) in pair(
            names,
            left.sequences
                .iter()
                .filter(standalone)
                .map(|s| (seq_key(s), s)),
            right
                .sequences
                .iter()
                .filter(standalone)
                .map(|s| (seq_key(s), s)),
            |s| described(CompareKind::Sequence, seq_key(s)),
            &mut notes,
        ) {
            entries.push(sequence_entry(l, r, dialect));
        }

        // SQL Server's sequences, alias types, XML schema collections and
        // synonyms, paired by kind and qualified name, and diffed by the object
        // editor's own differ — one answer to what a change to one is. `own`
        // is the target's database, which a synonym's target may name on
        // either side ([`same_synonym_target`]).
        let own = left.database.as_deref().filter(|d| !d.is_empty());
        for (ck, ok) in [
            (
                CompareKind::XmlSchemaCollection,
                ObjectKind::XmlSchemaCollection,
            ),
            (CompareKind::AliasType, ObjectKind::AliasType),
            (CompareKind::Sequence, ObjectKind::Sequence),
            (CompareKind::Synonym, ObjectKind::Synonym),
        ] {
            fn of_kind(s: &DbSchema, ok: ObjectKind) -> Vec<(String, &TsqlObject)> {
                s.tsql_objects
                    .iter()
                    .filter(|t| t.object_kind() == ok)
                    .map(|t| (display_name(t.schema.as_deref(), &t.name), t))
                    .collect()
            }
            for (l, r) in pair(
                names,
                of_kind(left, ok).into_iter(),
                of_kind(right, ok).into_iter(),
                |t| described(ck, display_name(t.schema.as_deref(), &t.name)),
                &mut notes,
            ) {
                entries.push(tsql_entry(ck, ok, l, r, names, own));
            }
        }

        // ── what names a user type the target lacks ─────────────────────────
        //
        // The comparison carries no user types (DuckDB's are read for the
        // dump alone), so a view or routine whose text names one the target
        // lacks was planned alone and failed at Apply on the missing type,
        // with nothing to say why (release review S5-L1-04). Held back, the
        // plan names the type instead. A table needs no such hold: DuckDB
        // restates a column typed by one with the type spelled out.
        let missing: Vec<&crate::schema::UserType> = right
            .user_types
            .iter()
            .filter(|u| {
                !left.user_types.iter().any(|l| {
                    names.key(&display_name(l.schema.as_deref(), &l.name))
                        == names.key(&display_name(u.schema.as_deref(), &u.name))
                })
            })
            .collect();
        if !missing.is_empty() {
            for e in entries.iter_mut().filter(|e| {
                e.held_back.is_none()
                    && matches!(e.status, ObjectStatus::OnlyRight | ObjectStatus::Differing)
            }) {
                let texts: Vec<&str> = match e.kind {
                    CompareKind::View => right
                        .tables
                        .iter()
                        .filter(|t| t.is_view && t.name == e.name && t.schema == e.schema)
                        .filter_map(|t| t.view_definition.as_deref())
                        .collect(),
                    CompareKind::Function | CompareKind::Procedure => right
                        .routines
                        .iter()
                        .filter(|r| r.name == e.name && r.schema == e.schema)
                        .flat_map(|r| [r.body.as_str(), r.arguments.as_str(), r.returns.as_str()])
                        .collect(),
                    _ => continue,
                };
                if let Some(u) = missing
                    .iter()
                    .find(|u| texts.iter().any(|t| mentions(t, &u.name)))
                {
                    e.held_back = Some(HeldBack::NamesMissingType {
                        name: display_name(u.schema.as_deref(), &u.name),
                    });
                }
            }
        }

        // ── order ───────────────────────────────────────────────────────────
        //
        // Ranks are keyed, and looked up, as the target's names compare: an
        // entry paired across a case-only rename is named as the target
        // spells it, and the ranks come off the source (CMP-02).
        let (creates, c1) = fk_rank(&right.tables, dialect, false, names);
        let (drops, c2) = fk_rank(&left.tables, dialect, true, names);
        // **A replaced type waits for the table drops that release it**
        // (S4.2-L1-03): an alias type, XML schema collection or sequence that
        // has to be dropped and created again ran in the type phase, ahead of
        // the table drops in the same plan, and its `DROP` was refused while
        // a table the plan was about to drop still used it (Msg 3732). Where no
        // table on the right uses it, nothing needs it earlier, so it sits
        // after the table drops (and the alters that move a column off it);
        // where one does, that table's create needs it first, and it stays.
        let late_replace = |e: &CompareEntry| {
            e.kind.is_type()
                && e.status == ObjectStatus::Differing
                && e.changes
                    .changes
                    .iter()
                    .any(|c| matches!(c, Change::ReplaceTsqlObject { .. }))
                && !right.tables.iter().any(|t| {
                    t.columns.iter().any(|c| {
                        mentions(&c.type_name, &e.name)
                            || c.default.as_deref().is_some_and(|d| mentions(d, &e.name))
                    })
                })
        };
        // **A created routine a created view calls goes ahead of the views**
        // (release review S5-L1-03): a view's body is bound at `CREATE` on
        // DuckDB, PostgreSQL and MySQL alike, and the kinds' own order put
        // every view before every function, so a new view over a new macro
        // failed at Apply (*Scalar Function with name zz does not exist*) and
        // the next compare offered the same plan. Decided by mention, as the
        // dump's `routine_slots` does, never by flipping the kinds: a
        // PostgreSQL `LANGUAGE sql` body may name a view, the reverse edge, so
        // a routine whose own body names a view the plan creates stays where
        // it was.
        let right_views: Vec<&TableInfo> = right.tables.iter().filter(|t| t.is_view).collect();
        let called_by_a_view = |e: &CompareEntry| {
            matches!(e.kind, CompareKind::Function | CompareKind::Procedure)
                && matches!(e.status, ObjectStatus::OnlyRight | ObjectStatus::Differing)
                && right_views.iter().any(|v| {
                    v.view_definition
                        .as_deref()
                        .is_some_and(|d| mentions(d, &e.name))
                })
                && !right
                    .routines
                    .iter()
                    .filter(|r| r.name == e.name && r.schema == e.schema)
                    .any(|r| right_views.iter().any(|v| mentions(&r.body, &v.name)))
        };
        entries.sort_by_cached_key(|e| {
            let ph = if late_replace(e) {
                3
            } else {
                phase(e.kind, e.status)
            };
            // Within the views' rank, the routines they call come first.
            let (kr, after_its_routines) = if called_by_a_view(e) {
                (kind_rank(CompareKind::View, e.status), 0u8)
            } else {
                (
                    kind_rank(e.kind, e.status),
                    u8::from(e.kind == CompareKind::View),
                )
            };
            let name = names.key(&display_name(e.schema.as_deref(), &e.name));
            // Tables and views carry a dependency rank; every other kind ties
            // at zero and falls through to the name.
            //
            // `Differing` takes the **create** ranks, alongside `OnlyRight` and
            // in the same phase: an `ALTER` and a `CREATE` are both moving
            // toward the right schema, so the right schema's order is what puts
            // each one after whatever it names. Nothing here derives a rank of
            // its own — it is a lookup into `order_tables`' one answer.
            let ranked = matches!(e.kind, CompareKind::Table | CompareKind::View);
            let rank = match e.status {
                ObjectStatus::OnlyRight | ObjectStatus::Differing if ranked => {
                    creates.get(&name).copied().unwrap_or(0)
                }
                ObjectStatus::OnlyLeft if ranked => drops.get(&name).copied().unwrap_or(0),
                _ => 0,
            };
            (ph, kr, after_its_routines, rank, e.key())
        });

        // ── name clashes between a table being dropped and one being created ─
        //
        // See [`occupied_names`]. A renamed table is a drop plus a create that
        // both still carry the same constraint and index names, and the phases
        // put every create ahead of every drop — so the create is refused for a
        // name the table two statements below still holds.
        //
        // `target.flavour()` — the *left* server's, the one that will read the
        // statements — because MySQL and MariaDB do not scope a `CHECK`
        // constraint name the same way, and this is the question that turns on
        // it.
        let clashes = clashes_between(&entries, left, right, dialect, left.flavour, names);
        // Pull each resolvable drop to the front of the table phase. `retain` +
        // `splice` rather than a re-sort: the order everything else is in was
        // just computed and is not up for revision.
        let pulled: BTreeSet<String> = clashes
            .iter()
            .filter(|c| c.resolved)
            .map(|c| c.freed_by.clone())
            .collect();
        if !pulled.is_empty() {
            let moved: Vec<CompareEntry> = entries
                .iter()
                .filter(|e| pulled.contains(&e.key()))
                .cloned()
                .collect();
            entries.retain(|e| !pulled.contains(&e.key()));
            // Ahead of the whole table phase, not merely of the create it
            // collides with: an earlier create in the same phase may hold the
            // other half of a two-way rename, and a drop with nothing pointing
            // at it is safe anywhere after the dependents come off.
            let at = entries
                .iter()
                .position(|e| phase(e.kind, e.status) >= 2)
                .unwrap_or(entries.len());
            entries.splice(at..at, moved);
        }
        let mut clashes = clashes;
        clashes.extend(free_names_across_kinds(&mut entries, left, names));

        // ── namespaces ──────────────────────────────────────────────────────
        //
        // Read off the entries — an entry's status says which sides it is on,
        // and a namespace is to be created exactly when an object lives in it —
        // and, for the target, off the namespaces its reader listed too
        // (`DbSchema::namespaces`): one it has but holds nothing in read as
        // missing, and its `CREATE SCHEMA` rolled the migration back (Msg 2714).
        let namespaces = |on: fn(ObjectStatus) -> bool| -> BTreeSet<String> {
            entries
                .iter()
                .filter(|e| on(e.status))
                .filter_map(|e| e.schema.clone())
                .collect()
        };
        let on_left = |st| {
            matches!(
                st,
                ObjectStatus::OnlyLeft | ObjectStatus::Differing | ObjectStatus::Same
            )
        };
        let on_right = |st| {
            matches!(
                st,
                ObjectStatus::OnlyRight | ObjectStatus::Differing | ObjectStatus::Same
            )
        };
        // As the target's names compare, both sets (CMP-04): a source's
        // `sales` is the target's `Sales` on a case-insensitive database, and
        // two source spellings of one new namespace are one `CREATE SCHEMA`.
        let mut left_ns: BTreeSet<String> =
            namespaces(on_left).iter().map(|n| names.key(n)).collect();
        left_ns.extend(left.namespaces.iter().map(|n| names.key(n)));
        // A namespace every database comes with is there whether or not an
        // object in it was read — an empty target reads none at all.
        let mut new_namespaces: Vec<String> = Vec::new();
        for ns in namespaces(on_right) {
            if left_ns.insert(names.key(&ns))
                && !ddl::namespace_comes_with_every_database(&ns, dialect, names.ignore_case)
            {
                new_namespaces.push(ns);
            }
        }

        notes.extend(binding_notes(left, right, names));
        SchemaComparison {
            entries,
            dialect,
            names_ignore_case: names.ignore_case,
            cycles_create: c1,
            cycles_drop: c2,
            new_namespaces,
            name_clashes: clashes,
            remarks: notes,
        }
    }

    /// [`SchemaComparison::remarks`] in English.
    pub fn notes(&self) -> Vec<String> {
        self.remarks.iter().map(CompareNote::message).collect()
    }

    /// Just the entries that would contribute statements, in plan order.
    pub fn differences(&self) -> impl Iterator<Item = &CompareEntry> {
        self.entries.iter().filter(|e| e.status.is_difference())
    }

    /// The per-status tally.
    pub fn counts(&self) -> CompareCounts {
        self.entries.iter().collect()
    }

    /// Do **either** schema's foreign keys form a cycle — the comparison-level
    /// fact, for a header that is about the two schemas rather than about a
    /// plan.
    ///
    /// A plan asks the narrower question and gets a narrower answer: see
    /// [`SchemaComparison::plan`], which pairs each half with the kind of
    /// statement it can actually break.
    pub fn cycles(&self) -> bool {
        self.cycles_create || self.cycles_drop
    }

    /// Does any difference carry a body the caller must refresh from the lazy
    /// source before the SQL is trustworthy? See [`CompareEntry::needs_source`].
    pub fn needs_source(&self) -> bool {
        self.differences().any(CompareEntry::needs_source)
    }

    /// Why the tree has no rows to show — the sentence the empty state owes the
    /// reader, as a decision rather than as a string.
    ///
    /// **Only meaningful when [`SchemaComparison::rows`] came back empty**, and
    /// it takes the same [`RowFilter`] so the two cannot disagree about which
    /// emptiness this is. The view had these three arms inside a
    /// `dyn_container`'s child closure, where nothing could reach them, and one
    /// of the three was wrong: a filter that *matched* — but matched only
    /// objects the two schemas agree on, with *Include identical* off — was
    /// reported as "Nothing matches that filter", which is a claim about the
    /// filter over a result the `show_same` toggle produced.
    pub fn empty_reason(&self, filter: RowFilter<'_>) -> EmptyRows {
        if self.entries.is_empty() {
            return EmptyRows::NothingToCompare;
        }
        let needle = filter.query.trim().to_lowercase();
        if needle.is_empty() {
            // No filter, and no rows: everything either side holds agrees, and
            // agreement is hidden by default — unless a note says what was not
            // compared, which "the schemas match" would contradict.
            return if self.remarks.is_empty() {
                EmptyRows::EverythingAgrees
            } else {
                EmptyRows::AgreesExceptNoted
            };
        }
        // The name filter alone, exactly as `rows` applies it — the `show_same`
        // half is what this arm is about, so it is deliberately not asked here.
        let matched = self
            .entries
            .iter()
            .any(|e| crate::schema::object_name_matches(&e.label(), &needle));
        if matched {
            EmptyRows::OnlyIdenticalMatched
        } else {
            EmptyRows::NoMatch
        }
    }

    /// What the comparison view says above its tree, whatever is ticked: each
    /// held-back entry's reason ([`CompareEntry::held_back`]), then [`notes`].
    ///
    /// Both reach a plan's omitted list too, but that list is only read in the
    /// preview, and a comparison whose one difference is held back plans
    /// nothing, so Preview is never enabled. The reason, which is also the
    /// instruction ("restart it on the target"), would have had nowhere to be
    /// read.
    ///
    /// [`notes`]: SchemaComparison::notes
    pub fn standing_notes(&self) -> Vec<String> {
        self.standing().iter().map(PlanOmission::message).collect()
    }

    /// [`SchemaComparison::standing_notes`] as values the interface words.
    pub fn standing(&self) -> Vec<PlanOmission> {
        self.differences()
            .filter(|e| e.held_back.is_some())
            .map(|e| PlanOmission::Entry(e.omission()))
            .chain(self.remarks.iter().cloned().map(PlanOmission::Note))
            .collect()
    }

    /// The tree's rows, grouped by kind and filtered.
    ///
    /// **Display order, which is deliberately not plan order.** Groups run in
    /// [`CompareKind`]'s own order and objects within one run **alphabetically
    /// by label**, because a tree is read by looking a name up. The order the
    /// statements must run in lives in [`SchemaComparison::entries`] and reaches
    /// SQL through [`SchemaComparison::plan`]; nothing should derive one from the
    /// other. A group whose entries are all filtered out is omitted rather than
    /// shown empty.
    ///
    /// `expanded` holds the [`CompareKind::label`] of each open group — see
    /// [`SchemaComparison::default_expanded`] for what to seed it with.
    pub fn rows<'a>(
        &'a self,
        filter: RowFilter<'_>,
        expanded: &HashSet<String>,
    ) -> Vec<CompareRow<'a>> {
        let needle = filter.query.trim().to_lowercase();
        let mut visible: Vec<&CompareEntry> = self
            .entries
            .iter()
            .filter(|e| filter.show_same || e.status.is_difference())
            .filter(|e| {
                needle.is_empty() || crate::schema::object_name_matches(&e.label(), &needle)
            })
            .collect();
        // Kind first so the groups come out in order, then the label a reader is
        // scanning for.
        visible.sort_by_cached_key(|e| (e.kind, e.label()));

        let mut out: Vec<CompareRow<'a>> = Vec::new();
        let mut i = 0;
        while i < visible.len() {
            let kind = visible[i].kind;
            let end = visible[i..]
                .iter()
                .position(|e| e.kind != kind)
                .map_or(visible.len(), |n| i + n);
            let counts: CompareCounts = visible[i..end].iter().copied().collect();
            let open = expanded.contains(kind.label());
            out.push(CompareRow::Group {
                kind,
                counts,
                expanded: open,
            });
            if open {
                out.extend(visible[i..end].iter().copied().map(CompareRow::Object));
            }
            i = end;
        }
        out
    }

    /// The keys of every object the filter is **showing** that a plan could
    /// also include — what "Select all" means while a filter is narrowing the
    /// list.
    ///
    /// **Filtered, deliberately.** A "Select all" that reached past the filter
    /// ticks objects the user has not seen, and it sits in the same bar as the
    /// filter box: narrow four hundred objects to three, press it, and the
    /// footer jumps to three hundred. The two controls have to agree about what
    /// "all" is.
    ///
    /// A body [`CompareEntry::needs_source`] flags is left out for the reason it
    /// has no tick-box at all.
    pub fn selectable_keys(&self, filter: RowFilter<'_>) -> Vec<String> {
        let needle = filter.query.trim().to_lowercase();
        self.differences()
            .filter(|e| !e.needs_source() && !e.unplannable())
            .filter(|e| {
                needle.is_empty() || crate::schema::object_name_matches(&e.label(), &needle)
            })
            .map(|e| e.key())
            .collect()
    }

    /// The keys a comparison opened from **one table or view** starts with
    /// ticked: that object and the triggers hanging off it, matched by
    /// identity — namespace and exact name — never by the name fragment the
    /// filter shows them with, which would tick `orders_archive` for `orders`.
    ///
    /// The same two exclusions as [`SchemaComparison::selectable_keys`], for
    /// the same reasons.
    pub fn selectable_keys_of(&self, schema: Option<&str>, name: &str) -> Vec<String> {
        self.differences()
            .filter(|e| !e.needs_source() && !e.unplannable())
            .filter(|e| e.schema.as_deref() == schema)
            .filter(|e| match &e.table {
                Some(t) => t == name,
                None => matches!(e.kind, CompareKind::Table | CompareKind::View) && e.name == name,
            })
            .map(|e| e.key())
            .collect()
    }

    /// The groups to open when a comparison is first shown: every kind that has
    /// a difference in it.
    ///
    /// A kind holding nothing but agreement stays shut — it is the answer
    /// "nothing to see here", and opening it buries the kinds that do differ.
    pub fn default_expanded(&self) -> HashSet<String> {
        self.differences()
            .map(|e| e.kind.label().to_string())
            .collect()
    }

    /// One plan over the entries `include` accepts, in the order they must run.
    ///
    /// [`ObjectStatus::Same`] entries are never included whatever `include`
    /// says — they hold an empty change set, and a plan listing them would
    /// claim work that isn't there. Neither is an entry
    /// [`CompareEntry::needs_source`] flags, whatever `include` says: that is
    /// [`is_planned`]'s rule, restated here so a caller that writes its own
    /// predicate cannot route an untrustworthy body into `emit`. What it *does*
    /// do is record them — see [`SchemaPlan::omitted`].
    pub fn plan(&self, include: impl Fn(&CompareEntry) -> bool) -> SchemaPlan {
        let chosen: Vec<ChangeSet> = self
            .differences()
            .filter(|e| include(e) && !e.needs_source() && !e.unplannable())
            .map(|e| e.changes.clone())
            .collect();
        // **The namespaces this plan needs, ahead of everything that names
        // them.** A namespace is not an object the comparison pairs, so a table
        // ticked into a namespace the left side does not have emitted
        // `CREATE TABLE reporting.sales` against a database with no `reporting`
        // — which PostgreSQL refuses, and with it the transaction the whole
        // migration runs in. `unsupported()` was empty and Apply was live.
        //
        // Only the ones a *set in this plan* actually names: the comparison's
        // list is about the two schemas, and a plan over one ticked table has no
        // business creating a namespace for an object the user left out.
        let names = Names {
            ignore_case: self.names_ignore_case,
        };
        let mut sets: Vec<ChangeSet> = self
            .new_namespaces
            .iter()
            .filter(|ns| {
                chosen
                    .iter()
                    .any(|s| s.schema.as_deref().is_some_and(|s| names.same(s, ns)))
            })
            .map(|ns| {
                ddl::single(
                    ns,
                    None,
                    self.dialect,
                    Change::CreateSchema {
                        name: ns.clone(),
                        owner: None,
                    },
                )
            })
            .collect();
        sets.extend(chosen);
        // **What this plan cannot carry, in the plan itself.** These entries
        // have no tick-box, so nothing the user does adds them — and until this
        // field existed nothing said so past the tree either: the footer counted
        // the objects that *were* included, the preview's subject repeated that
        // count, `unsupported()` was empty so the withheld block stayed hidden,
        // and Apply reported "Applied N statements to 1 object" over a
        // three-difference comparison. `SchemaComparison::needs_source`, written
        // to disclose exactly this, had no production caller at all.
        let omissions: Vec<PlanOmission> = self
            .differences()
            .filter(|e| e.needs_source() || e.unplannable())
            .map(|e| PlanOmission::Entry(e.omission()))
            .chain(self.remarks.iter().cloned().map(PlanOmission::Note))
            .collect();
        // **A cycle breaks a plan that creates a table and one that drops
        // one, and they are not the same cycle.** A `CREATE` carries an inline
        // foreign key with nothing to point at yet; a `DROP` is refused while
        // anything still references the table. So the create-order tangle is
        // asked of a plan that creates, the drop-order tangle of one that
        // drops — and a plan doing neither is unaffected however tangled either
        // schema is.
        //
        // The old spelling got both halves wrong at once: `self.cycles` was
        // `c1 || c2`, so a tangle among the *left* schema's tables raised the
        // *create*-order warning; and the whole thing was gated on
        // `creates_a_table`, under a comment asserting "a plan of pure alters
        // **or drops** is unaffected" — which is false of drops, and left
        // `DROP TABLE b; DROP TABLE a;` to be refused at statement 1 with no
        // warning at all.
        //
        // Each half still errs toward warning: `dump::order_tables` reports
        // *that* there is a cycle, not which edge, so whether the selected
        // tables are the ones in it can't be answered from a set. Over-reporting
        // costs a sentence in the risk block, which is the cheap side.
        let has = |f: fn(&Change) -> bool| sets.iter().flat_map(|s| s.changes.iter()).any(f);
        let creates_a_table = has(|c| matches!(c, Change::CreateTable(_)));
        let drops_a_table = has(|c| matches!(c, Change::DropTable));
        // **Only the clashes this plan's own ticks produce.** A comparison-level
        // clash between two objects the user left out is not this plan's
        // problem, and saying so above Apply would be a warning about
        // statements that are not in the script.
        let chosen_keys: BTreeSet<String> = self
            .differences()
            .filter(|e| include(e) && !e.needs_source() && !e.unplannable())
            .map(CompareEntry::key)
            .collect();
        // **`resolved` is resolved only if the drop is in this plan.** It is
        // computed once, in `SchemaComparison::of`, from the whole schema —
        // `include` is not known until here — so a clash the reordering settled
        // stayed settled however the ticks fell. Untick the drop, which is an
        // ordinary thing to do ("create the new table, I'll drop the old one
        // later"), and the refused `CREATE` comes back with nothing above Apply:
        // the constraint name is still held by a table this plan no longer
        // touches.
        let clashes: Vec<ClashNote> = self
            .name_clashes
            .iter()
            .filter(|c| !(c.resolved && chosen_keys.contains(&c.freed_by)))
            .filter(|c| chosen_keys.contains(&c.claimed_by))
            .map(|c| c.clash_note(self.dialect))
            .collect();
        SchemaPlan {
            sets,
            dialect: self.dialect,
            cycles: (self.cycles_create && creates_a_table) || (self.cycles_drop && drops_a_table),
            omissions,
            clashes,
        }
    }
}

/// Is this object in the plan a selection describes? **The one predicate**, so
/// the footer's count, the button's enabled state and the statements that
/// actually get built cannot answer differently.
///
/// It is a function and not a closure written at each site because the two have
/// already disagreed once: the footer counted `selected.contains(key)` while the
/// builder also excluded a blocked body, which put a confident "1 object" over a
/// button that built an empty plan and returned. Counting and building have to
/// ask the same question, and the cheapest way to guarantee that is for there to
/// be only one.
///
/// A blocked body is excluded here rather than only where the tick is drawn: it
/// is the tick-box's absence that stops one being selected, and a key that
/// arrived in the set by any other route (a comparison replaced under a stale
/// selection, a future "invert") must still not reach [`SchemaPlan::emit`].
/// [`SchemaComparison::plan`] enforces the same exclusion on its own account, so
/// the two cannot drift apart either.
///
/// **In this crate rather than in the view that calls it.** It was the single
/// predicate deciding which objects reach an irreversible `Db::run_ddl`, written
/// inside a 1,135-line Floem module with no test module at all, while
/// `SchemaComparison::plan` already took it as a parameter — so the decision was
/// untestable for no reason but where it sat.
pub fn is_planned(e: &CompareEntry, selected: &HashSet<String>) -> bool {
    selected.contains(&e.key()) && !e.needs_source() && !e.unplannable()
}

/// What the compare footer says about the tick set — the sentence that stands
/// next to the button the plan is built from.
///
/// Pure and here rather than inside the footer's `label` closure, for
/// [`SchemaPlan::subject`]'s reason: the two are the same sentence about the
/// same number, one before the preview and one inside it, and they were two
/// hand-rolled plurals a hundred lines apart, beside `preview_title` — which
/// was extracted precisely so a modal's words could be tested.
pub fn selection_note(planned: usize) -> String {
    match planned {
        0 => "Nothing selected.".to_string(),
        n => format!(
            "{n} {} selected",
            crate::text::plural(n, "object", "objects")
        ),
    }
}

/// A migration as several objects' change sets, ordered.
///
/// The aggregate is a list rather than one wide [`ChangeSet`] because a set
/// carries a single `table`/`schema`/`dialect` and most [`Change`] variants are
/// addressed at that one name instead of carrying their own — so a single set
/// *cannot* hold edits to two objects. Widening `Change` would put a second
/// notion of "which object" beside the one every emitter already reads, so a
/// multi-object plan stays a list of single-object sets, and everything the
/// preview modal asks for is the concatenation of what each set answers.
#[derive(Clone, Debug, Default)]
pub struct SchemaPlan {
    /// One set per object, in the order they must run.
    pub sets: Vec<ChangeSet>,
    /// The engine every set in it shares — carried here rather than read off
    /// the first set, so an empty plan still answers
    /// [`SchemaPlan::editor_script`] as the engine it was built for.
    pub dialect: SqlDialect,
    /// A foreign-key cycle in the comparison this plan came from, meaning no
    /// creation order satisfies every reference. Reported through
    /// [`SchemaPlan::destructive`] rather than [`SchemaPlan::unsupported`],
    /// which is the same call [`crate::dump::DumpPlan`] makes: the statements
    /// are all there and one of them will be refused, so the honest thing is to
    /// say so above the Apply button rather than to withhold a plan the user
    /// may still want to copy and reorder.
    pub cycles: bool,
    /// Differences the comparison holds that **no** plan built from it can
    /// carry — one line each, naming the object and why.
    ///
    /// Distinct from [`SchemaPlan::unsupported`] in what it asks of the reader,
    /// which is why it is a second list rather than more lines in that one.
    /// `unsupported` means *this* plan writes less than its own change list
    /// promises, so applying it would apply half an edit and Apply is refused
    /// until the offending tick is cleared. This means a difference is not in
    /// the plan at all: what is here is complete, and there is no tick to clear
    /// — the objects have no tick-box. So it discloses and does not refuse.
    /// [`SchemaPlan::omitted`] is its English.
    pub omissions: Vec<PlanOmission>,
    /// One line per name a table this plan drops still holds and a table it
    /// creates needs, where no order resolves it — see [`NameClash`]. Reported
    /// through [`SchemaPlan::destructive`] for [`SchemaPlan::cycles`]' reason.
    pub clashes: Vec<ClashNote>,
}

/// One line of a plan's risk block ([`SchemaPlan::risk_lines`]): a set's
/// risk named for its object, the foreign-key cycle, or a name clash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanRisk {
    Of { subject: String, risk: ddl::Risk },
    Cycle,
    Clash(ClashNote),
}

impl PlanRisk {
    /// The English.
    pub fn message(&self) -> String {
        match self {
            PlanRisk::Of { subject, risk } => format!("{subject} — {}", risk.message()),
            PlanRisk::Cycle => {
                "The foreign keys between these tables form a cycle, so no creation \
                 order satisfies all of them. One statement will be refused for \
                 referencing a table that does not exist yet, and neither MySQL nor \
                 MariaDB rolls DDL back."
                    .to_string()
            }
            PlanRisk::Clash(c) => c.message(),
        }
    }
}

/// Why a name clash's drop cannot come first ([`NameClash::note`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClashWhy {
    /// The plan does not include the drop.
    NotDropped,
    /// A column default draws from the sequence holding the name.
    DefaultDrawsFromIt,
    /// Another table references the table holding the name.
    Referenced,
}

/// What a name clash costs on the engine ([`NameClash::note`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClashCost {
    /// MySQL: one statement refused, and nothing rolls DDL back.
    NoRollback,
    /// One statement refused, which rolls the whole migration back.
    RollsBack,
    /// SQLite: one statement refused.
    Refused,
}

/// A name clash as the risk block says it — [`NameClash::note`]'s sentence as
/// a value. `holder` still holds `names`, which creating `claimer` needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClashNote {
    pub holder: String,
    pub names: Vec<String>,
    pub claimer: String,
    pub why: ClashWhy,
    pub cost: ClashCost,
}

impl ClashNote {
    /// The English.
    pub fn message(&self) -> String {
        let why = match self.why {
            ClashWhy::NotDropped => "and this plan does not drop it",
            ClashWhy::DefaultDrawsFromIt => {
                "and it cannot be dropped first because a column default draws from it"
            }
            ClashWhy::Referenced => {
                "and it cannot be dropped first because another table references it"
            }
        };
        let cost = match self.cost {
            ClashCost::NoRollback => {
                "One statement will be refused, and neither MySQL nor MariaDB rolls DDL back."
            }
            ClashCost::RollsBack => {
                "One statement will be refused, which rolls the whole migration back."
            }
            ClashCost::Refused => "One statement will be refused.",
        };
        format!(
            "{} still holds {}, which creating {} needs — {why}. {cost}",
            self.holder,
            self.names.join(", "),
            self.claimer
        )
    }
}

impl SchemaPlan {
    pub fn is_empty(&self) -> bool {
        self.sets.iter().all(ChangeSet::is_empty)
    }

    /// [`SchemaPlan::omissions`] in English, one line each.
    pub fn omitted(&self) -> Vec<String> {
        self.omissions.iter().map(PlanOmission::message).collect()
    }

    /// `schema.object` for one of this plan's sets — what puts the object's
    /// name on a line that would otherwise be about no object in particular.
    fn subject_of(set: &ChangeSet) -> String {
        display_name(set.schema.as_deref(), &set.table)
    }

    /// How many objects this plan touches.
    ///
    /// **The `CREATE SCHEMA` sets do not count.** `plan()` prepends one per
    /// namespace a chosen set names and the left side lacks, so that
    /// `CREATE TABLE reporting.sales` has a `reporting` to land in — but a
    /// namespace is not an object the comparison pairs, has no tick-box, and
    /// was never in the number the user pressed. Counting it made the footer
    /// say *"1 object selected"* and the preview behind it *"2 objects in
    /// shop"*, with the success line reading "Applied 2 statements to 2
    /// objects", and the gap grew with the number of new namespaces.
    ///
    /// `is_planned`'s doc states the rule this belongs to: the footer's count,
    /// the button's enabled state and the statements that actually get built
    /// cannot answer differently.
    pub fn len(&self) -> usize {
        self.sets
            .iter()
            .filter(|s| !s.changes.iter().all(ddl::is_namespace_change))
            .count()
    }

    /// What the preview modal is **about** — its title's second half, and the
    /// noun its success line reads "Applied N statements to …".
    ///
    /// A count rather than a name, because a plan has no single object to name.
    /// Here rather than at the call site beside `preview_title`, which was
    /// extracted precisely so a modal's words could be tested: this string was
    /// hand-rolled inside a click closure with its own `if n == 1` beside it.
    pub fn subject(&self) -> String {
        let n = self.len();
        format!("{n} {}", crate::text::plural(n, "object", "objects"))
    }

    /// [`SchemaPlan::subject`] with the database it lands in named beside it —
    /// `2 objects in shop`.
    ///
    /// **The one surface authorising this has to say which database it changes.**
    /// The preview modal's title qualifies its subject with the database only
    /// when the subject is an *object name* (`DdlPreview::qualified`), and a
    /// plan's subject is a count, so `shop.2 objects` is nonsense and the title
    /// fell back to naming the connection alone: *"Apply changes to My MariaDB ·
    /// 2 objects"*, on a feature whose whole subject is **two databases on one
    /// connection**, with the comparison deliberately closed behind it. Beside
    /// rather than in front, because it is not a qualifier — it is the other
    /// half of the address.
    ///
    /// It travels into the success line too (`Applied N statements to …`), which
    /// is the other place that had no way to say where the statements went.
    pub fn subject_in(&self, database: &str) -> String {
        format!("{} in {database}", self.subject())
    }

    /// Every statement, in the order they must run.
    pub fn emit(&self) -> Vec<String> {
        self.sets.iter().flat_map(ChangeSet::emit).collect()
    }

    /// The batches to run **after the plan commits** — each set's
    /// [`ChangeSet::refresh_elsewhere`], in set order, beside the table it is
    /// for (what [`ddl::elsewhere_report`] names). Empty where no set moves a
    /// table's columns.
    pub fn refresh_elsewhere(&self) -> Vec<(String, String)> {
        self.sets
            .iter()
            .filter_map(|s| s.refresh_elsewhere().map(|sql| (s.table.clone(), sql)))
            .collect()
    }

    /// The script as it may **leave** a preview — for the clipboard and for the
    /// editor tab, split on `;` by the app's own splitter.
    ///
    /// **The only script this type produces.** There used to be a third,
    /// `script()`, which no production caller ever reached: `preview_of_plan`
    /// takes `emit()` and `export_script()`, and a workspace grep found only
    /// this module's own tests. It was nonetheless the surface six of them read
    /// a plan through, so the ordering the suite pinned was the ordering of a
    /// string nobody was ever shown — and it was the one builder of the three
    /// that joined statements without going through [`ddl::client_script`],
    /// which exists precisely because a MySQL routine's `CREATE` is
    /// deliberately unterminated and two of those run together when joined for
    /// a reader. A third builder skipping that fix, kept alive by tests, is the
    /// next caller's trap. Those six tests now assert what Copy and Open in
    /// editor produce.
    ///
    /// **A compare plan carries no MySQL body at all**, and this doc used to
    /// say the opposite — that it was "the most likely thing to carry several
    /// of them". Since [`CompareEntry::needs_source`], `plan` excludes every
    /// MySQL routine, trigger and event that is being created or redefined and
    /// discloses them through [`SchemaPlan::omitted`] instead, because the body
    /// `information_schema` hands back has had its escapes resolved. Only a
    /// `DROP` gets through, and a `DROP` has no body. So
    /// [`ddl::client_script`]'s `DELIMITER` branch is **unreachable from here**:
    /// it is gated on `MySql`, and no MySQL statement reaching this function
    /// carries an internal `;`.
    ///
    /// Its other rule — terminate every statement — is reachable in principle
    /// and a no-op in practice: on the two engines whose bodies *do* reach a
    /// plan, the emitters already end each statement in `;`. The call stays
    /// because this is not the place that gets to know that. `client_script` is
    /// the one function that owns "what a client splitting on `;` needs", and
    /// the day a re-read MySQL body reaches a plan — the fix `needs_source`
    /// defers rather than forecloses — the wrapping has to be here already.
    pub fn editor_script(&self) -> String {
        // After the whole plan, as Apply runs them ([`Self::refresh_elsewhere`]).
        let stmts: Vec<String> = self
            .emit()
            .into_iter()
            .chain(self.refresh_elsewhere().into_iter().map(|(_, sql)| sql))
            .collect();
        format!(
            "{}{}",
            ddl::withheld_header(&self.unsupported()),
            ddl::client_script(&stmts, self.dialect)
        )
    }

    /// The script as it leaves the preview through **Copy** or **Open in
    /// editor** — [`ChangeSet::export_script`]'s counterpart, and what
    /// `DdlPreview::script` must be given.
    ///
    /// Both of those exits put the text somewhere durable: the clipboard, and a
    /// query tab whose text `tabs.json` writes in the clear. A comparison
    /// produces no account change today, so this is byte-for-byte
    /// [`SchemaPlan::editor_script`] — which is exactly why it exists as a
    /// function rather than as a sentence in a comment saying so. The property
    /// that must hold is "no plaintext password leaves this modal", and a
    /// builder that one day puts an account change in a plan should inherit it
    /// instead of having to notice the prose.
    pub fn export_script(&self) -> String {
        if !self
            .sets
            .iter()
            .flat_map(|s| s.changes.iter())
            .any(ddl::is_account_change)
        {
            return self.editor_script();
        }
        // Per set, so each one's own redaction notice travels with its
        // statements — the aggregate has no scrubber of its own to add.
        format!(
            "{}{}",
            ddl::withheld_header(&self.unsupported()),
            self.sets
                .iter()
                .map(ChangeSet::export_script)
                .collect::<Vec<_>>()
                .join("\n\n")
        )
    }

    /// What a preview's risk block calls itself — the stronger of its sets'
    /// answers, since one irreversible statement makes the whole plan one.
    pub fn risk_heading(&self) -> &'static str {
        ddl::risk_heading_for(self.risk_reversible())
    }

    /// Is every consequence in this plan reversible — every set's, and no
    /// foreign-key cycle? What [`SchemaPlan::risk_heading`] reads.
    pub fn risk_reversible(&self) -> bool {
        self.sets.iter().all(ChangeSet::risk_reversible) && !self.cycles
    }

    /// Does the plan run **whole or not at all**? Every set's answer
    /// ([`ChangeSet::runs_whole`]), since the plan is one run: one natively
    /// compiled module in it takes the whole plan out of the transaction.
    pub fn runs_whole(&self) -> bool {
        ddl::ddl_is_transactional(self.dialect)
            && ddl::ddl_rolls_back_as_a_whole(self.dialect)
            && self.sets.iter().all(ChangeSet::runs_whole)
    }

    /// Which runner the plan takes — [`ddl::DdlRunner`], read off every set's
    /// changes, since the plan is one run.
    pub fn runner(&self) -> ddl::DdlRunner {
        ddl::DdlRunner::of(
            self.sets.iter().flat_map(|s| s.changes.iter()),
            self.runs_whole(),
        )
    }

    /// Every destructive consequence, in plan order, **each named for the
    /// object it happens to**.
    ///
    /// A single set's risks are read under a title naming that one table, so
    /// they say "Drops the table and every row in it" and leave the *which* to
    /// the heading. A plan has no such heading: eight dropped tables produced
    /// that same sentence eight times over a title reading "12 objects", on the
    /// one surface standing between someone and an irreversible `DROP`.
    ///
    /// A foreign-key cycle is reported here too — see [`SchemaPlan::cycles`].
    pub fn destructive(&self) -> Vec<String> {
        self.risk_lines().iter().map(PlanRisk::message).collect()
    }

    /// [`SchemaPlan::destructive`] as values the interface words.
    pub fn risk_lines(&self) -> Vec<PlanRisk> {
        let mut out: Vec<PlanRisk> = self
            .sets
            .iter()
            .flat_map(|s| {
                let subject = Self::subject_of(s);
                s.risk_lines().into_iter().map(move |risk| PlanRisk::Of {
                    subject: subject.clone(),
                    risk,
                })
            })
            .collect();
        if self.cycles {
            out.push(PlanRisk::Cycle);
        }
        out.extend(self.clashes.iter().cloned().map(PlanRisk::Clash));
        out
    }

    /// Everything the engine can't express, in plan order, each named for its
    /// object. Non-empty means [`SchemaPlan::emit`] is writing less than the
    /// plan asks for — and Apply is refused while it does, which for a plan
    /// over many objects is why the line has to say *which* tick to clear.
    pub fn unsupported(&self) -> Vec<String> {
        self.withheld_lines()
            .into_iter()
            .map(|(subject, w)| format!("{subject} — {}", w.message()))
            .collect()
    }

    /// [`SchemaPlan::unsupported`] as values: each refusal with the object
    /// it is about, for the interface to word.
    pub fn withheld_lines(&self) -> Vec<(String, ddl::Withheld)> {
        self.sets
            .iter()
            .flat_map(|s| {
                let subject = Self::subject_of(s);
                s.withheld_lines()
                    .into_iter()
                    .map(move |w| (subject.clone(), w))
            })
            .collect()
    }

    /// One line per change, for the preview modal's summary list, each named
    /// for its object — see [`SchemaPlan::destructive`] for why.
    pub fn summaries(&self) -> Vec<String> {
        self.lines()
            .into_iter()
            .map(|(subject, line)| format!("{subject} — {}", line.message()))
            .collect()
    }

    /// [`SchemaPlan::summaries`] as values: each change's line with the
    /// object it is about, for the interface to word.
    pub fn lines(&self) -> Vec<(String, ddl::ChangeLine)> {
        self.sets
            .iter()
            .flat_map(|s| {
                let subject = Self::subject_of(s);
                s.changes.iter().map(move |c| (subject.clone(), c.line()))
            })
            .collect()
    }
}

// ── pairing ─────────────────────────────────────────────────────────────────

/// Pair two sides by key: every key either side holds, once, in key order so
/// two runs of one comparison read the same.
///
/// **Keys fold case where the target's names do** ([`Names`],
/// [`DbSchema::names_ignore_case`]): on a case-insensitive SQL Server
/// database `dbo.Orders` and `dbo.orders` are one object, and paired as a
/// drop and a create of the same name the create came first and was refused
/// (Msg 2714, S4.2-L1-02). Folded, they are one entry, and a renamed one.
///
/// **Two objects one side holds that fold to one key are said, not
/// collapsed** (CMP-05): a case-sensitive source holding `dbo.Orders` and
/// `dbo.orders` is two tables a case-insensitive target cannot hold side by
/// side, and the second used to overwrite the first, so one was never
/// planned or named. The one compared is the one the other side spells
/// exactly, or else the first read; the other gets a line in `notes`, named
/// by `what` ([`SchemaComparison::notes`]). Two that share a key *exactly*
/// — no fold in it — are one object read twice, and the later reading
/// stands, as it always did.
fn pair<'a, T>(
    names: Names,
    left: impl Iterator<Item = (String, &'a T)>,
    right: impl Iterator<Item = (String, &'a T)>,
    what: impl Fn(&T) -> Described,
    notes: &mut Vec<CompareNote>,
) -> Vec<(Option<&'a T>, Option<&'a T>)> {
    type Slot<'a, T> = Option<(String, &'a T)>;
    let mut by_key: BTreeMap<String, (Slot<'a, T>, Slot<'a, T>)> = BTreeMap::new();
    let mut set_aside = |side: NoteSide, kept: &T, aside: &T| {
        notes.push(CompareNote::SetAside {
            aside: what(aside),
            side,
            kept: what(kept),
        });
    };
    for (k, v) in left {
        let slot = &mut by_key.entry(names.key(&k)).or_default().0;
        match slot {
            Some((had, kept)) if *had != k => set_aside(NoteSide::Target, kept, v),
            _ => *slot = Some((k, v)),
        }
    }
    for (k, v) in right {
        let (l, slot) = by_key.entry(names.key(&k)).or_default();
        match slot {
            Some((had, kept)) if *had != k => {
                let spelt_as_target = l.as_ref().is_some_and(|(lk, _)| *lk == k);
                if spelt_as_target {
                    set_aside(NoteSide::Source, v, kept);
                    *slot = Some((k, v));
                } else {
                    set_aside(NoteSide::Source, kept, v);
                }
            }
            _ => *slot = Some((k, v)),
        }
    }
    by_key
        .into_values()
        .map(|(l, r)| (l.map(|(_, v)| v), r.map(|(_, v)| v)))
        .collect()
}

/// **How the target compares names — the one fold every name lookup in a
/// comparison goes through** ([`DbSchema::names_ignore_case`]). The target's
/// collation decides, that being where the plan runs.
///
/// One type rather than a `bool` each site lowercases by, because the sites
/// did not all: `pair` folded while the dependency ranks, the clash census
/// and the namespace check compared exactly, so an entry paired across a
/// case-only rename — named as the target spells it — missed its rank and
/// ran its new foreign key before the table it references (CMP-02), and a
/// namespace the target held in another case was created again (CMP-04).
#[derive(Clone, Copy, Debug)]
struct Names {
    ignore_case: bool,
}

impl Names {
    /// The name as this target tells names apart.
    fn key(self, name: &str) -> String {
        if self.ignore_case {
            name.to_lowercase()
        } else {
            name.to_string()
        }
    }

    /// Are these one name here?
    fn same(self, a: &str, b: &str) -> bool {
        a == b || (self.ignore_case && a.to_lowercase() == b.to_lowercase())
    }

    /// The same, of two namespaces either of which may be absent.
    fn same_ns(self, a: Option<&str>, b: Option<&str>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => self.same(a, b),
            (a, b) => a == b,
        }
    }
}

/// The status a pair implies. **Read off the change set**, never beside it —
/// see the module doc.
fn status_of(on_left: bool, on_right: bool, changes: &ChangeSet) -> ObjectStatus {
    match (on_left, on_right) {
        (true, false) => ObjectStatus::OnlyLeft,
        (false, true) => ObjectStatus::OnlyRight,
        _ if changes.is_empty() => ObjectStatus::Same,
        _ => ObjectStatus::Differing,
    }
}

/// Where an entry sits in the plan. Dependents come off before their tables and
/// go on after them; a type is created before any table naming it and dropped
/// only once every table that did is gone.
///
/// **Created and altered tables share one phase**, and that is the whole of the
/// dependency ordering between them. Splitting them put every `CREATE TABLE`
/// ahead of every `ALTER`, so `CREATE TABLE child (… REFERENCES parent(code))`
/// was emitted before the `ALTER TABLE parent ADD code` it names — refused by
/// the server, with the statements before it already applied and no DDL
/// rollback on MySQL. Swapping the two phases only moves the failure to the
/// other shape (an `ALTER` adding a foreign key onto a table the plan is about
/// to create). Neither order is right in general, and there is no need to pick
/// one: [`fk_rank`] over the **right** schema already answers both, because
/// that is the schema both the create and the alter are moving toward.
fn phase(kind: CompareKind, status: ObjectStatus) -> u8 {
    match status {
        // Never planned. Sorted past everything so the difference entries keep
        // their order regardless of how many untouched objects sit between them.
        ObjectStatus::Same => 9,
        ObjectStatus::OnlyLeft if kind.depends_on_tables() => 0,
        ObjectStatus::OnlyRight | ObjectStatus::Differing if kind.is_type() => 1,
        ObjectStatus::OnlyRight | ObjectStatus::Differing if kind == CompareKind::Table => 2,
        ObjectStatus::OnlyLeft if kind == CompareKind::Table => 3,
        ObjectStatus::OnlyRight | ObjectStatus::Differing => 4,
        ObjectStatus::OnlyLeft => 5,
    }
}

/// The identifiers a table **occupies beyond itself** — the ones another table
/// in the same scope cannot also use while this one exists.
///
/// A rename is the single most ordinary difference a schema-compare tool is
/// opened for, and the pair it produces is always a drop plus a create: rename
/// `orders` to `orders_old` on the left and the comparison yields `OnlyLeft
/// table:orders_old` and `OnlyRight table:orders`. Neither `RENAME TABLE` nor
/// `ALTER TABLE … RENAME TO` rewrites the names *inside* a table, so both sides
/// still carry `fk_orders_customer` (or `orders_ibfk_1`, or `orders_pkey`) — and
/// the plan emitted the `CREATE` before the `DROP`. MySQL and MariaDB scope a
/// foreign-key constraint name to the **database**, so the create is refused
/// with `ERROR 1826`; PostgreSQL scopes an index name to the **namespace**, so
/// `orders_pkey` already exists and takes the transaction with it. Neither
/// MySQL nor MariaDB rolls DDL back, so the user is left half-migrated under a
/// message naming a constraint they never asked about.
///
/// **Per engine, because the scope is per engine** — a capability, not a
/// dialect test dressed up as one. Every line below was measured on the live
/// tier (MySQL 8.4.11, MariaDB 10.11.14, PostgreSQL 16.15) by creating two
/// tables in one database that share the name:
/// - **MySQL and MariaDB** key foreign-key constraint names to the database
///   (ERROR 1826 on MySQL, ERROR 1005 / errno 121 on MariaDB) and index names to
///   the table.
/// - **`CHECK` names split the family**, which is why this takes a flavour and
///   not only a dialect: MySQL 8.0.16+ scopes them to the database (measured:
///   *ERROR 3822 Duplicate check constraint name*) and MariaDB scopes them to
///   the table (measured: accepted). `Unknown` — a hand-built schema, or a
///   server not yet asked — takes the *narrow* answer, so an uncertain read
///   raises no warning about a statement that may be fine.
/// - **PostgreSQL scopes only what creates a relation.** `pg_constraint`'s
///   unique index is on `(conrelid, contypid, conname)`, so a constraint name is
///   per *table*; it is the index a `UNIQUE`/`PRIMARY KEY`/`EXCLUDE` builds that
///   shares the namespace with tables. Measured: two tables with the same
///   `CHECK` name and two with the same foreign-key name are both accepted, and
///   two with the same `UNIQUE` name give *relation "uq_x" already exists*. So
///   the arm is `t.indexes` alone — the index a unique or primary-key constraint
///   creates is already an `IndexInfo`, so the real clash is still caught.
/// - **SQLite** keys index names to the database and names no foreign key at
///   all.
fn occupied_names(
    t: &TableInfo,
    dialect: SqlDialect,
    flavour: crate::schema::ServerFlavour,
) -> BTreeSet<String> {
    use crate::schema::ServerFlavour;
    let mut out = BTreeSet::new();
    let qualify = |n: &str| display_name(t.schema.as_deref(), n);
    let table_checks = |out: &mut BTreeSet<String>| {
        out.extend(
            t.check_constraints
                .iter()
                .filter(|c| !c.column_level)
                .map(|c| qualify(&c.name)),
        );
    };
    match dialect {
        SqlDialect::MySql => {
            out.extend(t.foreign_keys.iter().map(|fk| qualify(&fk.name)));
            if flavour == ServerFlavour::MySql {
                table_checks(&mut out);
            }
        }
        SqlDialect::Postgres => {
            out.extend(t.indexes.iter().map(|ix| qualify(&ix.name)));
        }
        SqlDialect::Sqlite => {
            out.extend(t.indexes.iter().map(|ix| qualify(&ix.name)));
        }
        // DuckDB keys an index name to its schema, beside the tables; its
        // constraints carry no names of their own.
        SqlDialect::DuckDb => {
            out.extend(t.indexes.iter().map(|ix| qualify(&ix.name)));
        }
        // A T-SQL constraint is an object of its schema (`sys.objects`),
        // whichever clause declared it — so a foreign key, a check (on its
        // column or on the table), a primary key and a unique constraint each
        // hold their name against every table there. An index that is no
        // constraint is named per table.
        SqlDialect::MsSql => {
            out.extend(t.foreign_keys.iter().map(|fk| qualify(&fk.name)));
            out.extend(t.check_constraints.iter().map(|c| qualify(&c.name)));
            out.extend(
                t.indexes
                    .iter()
                    .filter_map(|ix| ix.constraint.as_deref())
                    .map(qualify),
            );
        }
    }
    out.remove(&String::new());
    out
}

/// A name a table being dropped still holds and a table being created needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NameClash {
    /// [`CompareEntry::key`] of the `OnlyLeft` table that still holds the name
    /// — or, for a name shared across kinds ([`free_names_across_kinds`]), the
    /// view, sequence or synonym.
    pub freed_by: String,
    /// [`CompareEntry::key`] of the `OnlyRight` object that needs it.
    pub claimed_by: String,
    /// The identifiers themselves, qualified the way the engine scopes them.
    ///
    /// **Every shared name, not the first.** Two tables sharing three
    /// constraint names produced one sentence naming one of them, so the user
    /// renamed that one and met the next — and which one was named came out of a
    /// `BTreeSet` intersection, i.e. alphabetically, while the server refuses on
    /// whichever it meets first.
    pub names: Vec<String>,
    /// True when the drop was pulled ahead of the create, which settles it.
    /// False when something on the left still references the dropped table, so
    /// no order works and the clash is disclosed instead.
    pub resolved: bool,
}

impl NameClash {
    /// The sentence above Apply: which name, which two objects, and why no
    /// order fixes it. Named for the objects rather than for the statement,
    /// like every other line in [`SchemaPlan::destructive`].
    /// **The closing clause is per engine.** It was the MySQL sentence for
    /// every dialect, so a PostgreSQL comparison was told that "neither MySQL
    /// nor MariaDB rolls DDL back" about a server whose DDL *is* transactional
    /// — which is not a detail: on PostgreSQL the refused statement takes the
    /// whole migration with it and nothing is half-applied, and that changes
    /// what the reader should do about it.
    ///
    /// The reason the drop cannot be pulled ahead is also per clash: it is a
    /// reference on the left when `resolved` is false, and "this plan does not
    /// include the drop" when the user unticked it.
    pub fn note(&self, dialect: SqlDialect) -> String {
        self.clash_note(dialect).message()
    }

    /// [`NameClash::note`] as a value the interface words ([`ClashNote`]).
    pub fn clash_note(&self, dialect: SqlDialect) -> ClashNote {
        let strip = |k: &str| k.split_once(':').map_or(k, |(_, n)| n).to_string();
        let why = if self.resolved {
            ClashWhy::NotDropped
        } else if self.freed_by.starts_with("sequence:") {
            // `free_names_across_kinds`' one other reason.
            ClashWhy::DefaultDrawsFromIt
        } else {
            ClashWhy::Referenced
        };
        let cost = match dialect {
            SqlDialect::MySql => ClashCost::NoRollback,
            // The whole migration is one transaction here, so nothing is left
            // half-applied — but the migration does not happen.
            SqlDialect::Postgres => ClashCost::RollsBack,
            SqlDialect::Sqlite => ClashCost::Refused,
            // T-SQL DDL is transactional too, and `mssql::run_ddl` keeps the
            // promise: one `BEGIN TRANSACTION` around the plan, rolled back
            // whole on a refusal.
            SqlDialect::MsSql => ClashCost::RollsBack,
            // DuckDB's DDL is transactional, and its `run_ddl` holds the plan
            // in one transaction.
            SqlDialect::DuckDb => ClashCost::RollsBack,
        };
        ClashNote {
            holder: strip(&self.freed_by),
            names: self.names.clone(),
            claimer: strip(&self.claimed_by),
            why,
            cost,
        }
    }
}

/// Every clash between a table this comparison would drop and one it would
/// create, in create order.
///
/// The drop side is `OnlyLeft`. The claim side is `OnlyRight` **or
/// `Differing`**, and the second half was missing under a rationale that does
/// not cover it: *"a `Differing` table keeps its identity, so its constraint
/// names are the same table's and the `ALTER` path already drops and re-adds
/// each one in the right order"* — true of a name the table already had, and
/// false of one it is **acquiring from somewhere else**. `ALTER TABLE orders ADD
/// CONSTRAINT fk_cust` while `archive` still holds `fk_cust` is ERROR 1826, and
/// the `ALTER` sits in the phase that runs *before* every drop. So a `Differing`
/// table contributes only the names it does **not** already hold on the left.
fn clashes_between(
    entries: &[CompareEntry],
    left: &DbSchema,
    right: &DbSchema,
    dialect: SqlDialect,
    flavour: crate::schema::ServerFlavour,
    names: Names,
) -> Vec<NameClash> {
    // The shape, not `!is_view` — a MariaDB sequence is not a view and is not a
    // table either, and pulling one into the clash census would make it a
    // drop/create candidate for a name it has no `CREATE TABLE` for.
    //
    // **As the target's names compare** (CMP-02): an entry paired across a
    // case-only rename is named as the target spells it, so the source's
    // table was not found, and what it acquired went unchecked. The exact
    // spelling first, for a source holding two that fold together (`pair`).
    let table_of = |src: &[TableInfo], e: &CompareEntry| -> Option<TableInfo> {
        let tables = || src.iter().filter(|t| t.shape() == TableShape::Table);
        tables()
            .find(|t| t.name == e.name && t.schema.as_deref() == e.schema.as_deref())
            .or_else(|| {
                tables().find(|t| {
                    names.same(&t.name, &e.name)
                        && names.same_ns(t.schema.as_deref(), e.schema.as_deref())
                })
            })
            .cloned()
    };
    // A constraint name is an object name too, and folds the same way.
    let occupied = |t: &TableInfo| -> BTreeMap<String, String> {
        occupied_names(t, dialect, flavour)
            .into_iter()
            .map(|n| (names.key(&n), n))
            .collect()
    };
    let is_table = |e: &&CompareEntry| e.kind == CompareKind::Table;
    let drops: Vec<(&CompareEntry, TableInfo)> = entries
        .iter()
        .filter(is_table)
        .filter(|e| e.status == ObjectStatus::OnlyLeft)
        .filter_map(|e| table_of(&left.tables, e).map(|t| (e, t)))
        .collect();
    if drops.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for create in entries
        .iter()
        .filter(is_table)
        .filter(|e| matches!(e.status, ObjectStatus::OnlyRight | ObjectStatus::Differing))
    {
        let Some(made) = table_of(&right.tables, create) else {
            continue;
        };
        let mut claimed = occupied(&made);
        // A `Differing` table keeps the names it already had; only what it is
        // *acquiring* can clash with something else's.
        if create.status == ObjectStatus::Differing
            && let Some(was) = table_of(&left.tables, create)
        {
            for had in occupied(&was).keys() {
                claimed.remove(had);
            }
        }
        if claimed.is_empty() {
            continue;
        }
        for (drop, held) in &drops {
            let shared: Vec<String> = occupied(held)
                .keys()
                .filter_map(|k| claimed.get(k).cloned())
                .collect();
            if shared.is_empty() {
                continue;
            }
            out.push(NameClash {
                freed_by: drop.key(),
                claimed_by: create.key(),
                names: shared,
                resolved: nothing_else_references(
                    &held.name,
                    held.schema.as_deref(),
                    &left.tables,
                    names,
                ),
            });
        }
    }
    out
}

/// Is a table safe to drop **early** — before the creates that need its names?
///
/// Only when nothing else on the left side points at it. A referencing table
/// has to be dropped (or have its foreign key altered away) first, and both of
/// those sit at or after the phase the pull would move this in front of; moving
/// the drop past them trades one refused statement for another. Where the
/// answer is no, the clash is disclosed rather than reordered — the posture
/// [`SchemaPlan::cycles`] already takes for a statement the server will refuse.
///
/// Names compare as the target's do (`names`): a key spelling the table in
/// another case still references it there.
fn nothing_else_references(
    table: &str,
    schema: Option<&str>,
    left: &[TableInfo],
    names: Names,
) -> bool {
    let me = names.key(&display_name(schema, table));
    !left.iter().any(|t| {
        names.key(&display_name(t.schema.as_deref(), &t.name)) != me
            && t.foreign_keys
                .iter()
                .any(|fk| names.key(&display_name(fk.ref_schema.as_deref(), &fk.ref_table)) == me)
    })
}

/// **One name per schema across kinds**: a table, a view, a sequence and a
/// synonym share it — SQL Server's `sys.objects`, PostgreSQL's `pg_class` —
/// so a drop of one kind that frees a name a create of another kind takes
/// has to run first. The phases put a synonym's or a sequence's create ahead
/// of every table drop, and a table's create ahead of a synonym's drop: "move
/// a table, leave a compatibility synonym" was Msg 2714 and the migration
/// rolled back (S4.2-L1-02, every shape measured on 2022). Names compare as
/// the target's do ([`Names`]).
///
/// Each such drop moves to just ahead of the create — never ahead of phase
/// 0, the dependents that come off first, since a create sits past it —
/// where nothing else on the left needs it gone later: a table nothing
/// references ([`nothing_else_references`]), a sequence no column default
/// draws from. Otherwise no order works and the clash is disclosed, as a
/// table rename's is. `entries` is otherwise left in the order just computed.
fn free_names_across_kinds(
    entries: &mut Vec<CompareEntry>,
    left: &DbSchema,
    names: Names,
) -> Vec<NameClash> {
    let shares = |k: CompareKind| {
        matches!(
            k,
            CompareKind::Table | CompareKind::View | CompareKind::Sequence | CompareKind::Synonym
        )
    };
    let name_of = |e: &CompareEntry| names.key(&display_name(e.schema.as_deref(), &e.name));
    let drops: Vec<String> = entries
        .iter()
        .filter(|e| e.status == ObjectStatus::OnlyLeft && shares(e.kind))
        .map(CompareEntry::key)
        .collect();
    let mut out = Vec::new();
    for drop_key in drops {
        let Some(d) = entries.iter().position(|e| e.key() == drop_key) else {
            continue;
        };
        let (kind, name) = (entries[d].kind, name_of(&entries[d]));
        let Some(c) = entries[..d].iter().position(|e| {
            e.status == ObjectStatus::OnlyRight
                && shares(e.kind)
                && e.kind != kind
                && name_of(e) == name
        }) else {
            continue;
        };
        let dropped = &entries[d];
        let free = match kind {
            CompareKind::Table => nothing_else_references(
                &dropped.name,
                dropped.schema.as_deref(),
                &left.tables,
                names,
            ),
            CompareKind::Sequence => !left.tables.iter().any(|t| {
                t.columns.iter().any(|col| {
                    col.default
                        .as_deref()
                        .is_some_and(|x| mentions(x, &dropped.name))
                })
            }),
            _ => true,
        };
        // Recorded either way, as the table pull records its own: a moved drop
        // settles the clash only while it is in the plan, and a plan that
        // leaves it out has the create refused — said above Apply then.
        out.push(NameClash {
            freed_by: drop_key,
            claimed_by: entries[c].key(),
            names: vec![display_name(dropped.schema.as_deref(), &dropped.name)],
            resolved: free,
        });
        if free {
            let moved = entries.remove(d);
            entries.insert(c, moved);
        }
    }
    out
}

/// The alias types whose bound rule or default the source has and the target
/// lacks, one line each — see [`SchemaComparison::notes`]. Matched by
/// schema and type name as the target compares names ([`Names`]), and a
/// binding by the rule's or default's name as the catalogue printed it.
fn binding_notes(left: &DbSchema, right: &DbSchema, names: Names) -> Vec<CompareNote> {
    let same = |a: &str, b: &str| names.same(a, b);
    let key = |b: &crate::schema::TsqlTypeBinding| {
        (
            b.schema
                .clone()
                .unwrap_or_else(|| crate::schema::MSSQL_DEFAULT_SCHEMA.to_string()),
            b.type_name.clone(),
        )
    };
    let mut out = Vec::new();
    for b in &right.tsql_type_bindings {
        let (schema, name) = key(b);
        let had = left.tsql_type_bindings.iter().find(|l| {
            let (s, n) = key(l);
            same(&s, &schema) && same(&n, &name)
        });
        let missing = |theirs: &Option<String>, ours: Option<&Option<String>>| -> Option<String> {
            theirs
                .as_deref()
                .filter(|t| !ours.and_then(|o| o.as_deref()).is_some_and(|o| same(o, t)))
                .map(str::to_string)
        };
        let rule = missing(&b.rule, had.map(|h| &h.rule));
        let default = missing(&b.default, had.map(|h| &h.default));
        if rule.is_some() || default.is_some() {
            out.push(CompareNote::BindingNotCarried {
                alias: display_name(Some(&schema), &name),
                rule,
                default,
            });
        }
    }
    out
}

/// Does `text` name `name` as a whole word, case aside — a column default
/// drawing from a sequence, a column typed by an alias type?
fn mentions(text: &str, name: &str) -> bool {
    let (text, name) = (text.to_lowercase(), name.to_lowercase());
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    text.match_indices(&name).any(|(at, _)| {
        !word(text[..at].chars().next_back()) && !word(text[at + name.len()..].chars().next())
    })
}

/// Where a kind sits **within** its phase, which is what settles the order
/// between two kinds a single phase holds — the created types, and the created
/// or altered table dependents.
///
/// [`CompareKind`]'s declaration order is the creation order, so this is just
/// that ordinal, **negated for a drop** because dropping runs it backwards: a
/// domain built on an enum is created after it and dropped before it. Sorting
/// those on [`CompareEntry::key`] instead put `domain:` ahead of `enum:` and
/// `trigger:` ahead of `view:` — alphabetical, which is not a dependency order
/// and emitted a `CREATE DOMAIN` naming a type the next statement created.
fn kind_rank(kind: CompareKind, status: ObjectStatus) -> i16 {
    let ordinal = kind as i16;
    match status {
        ObjectStatus::OnlyLeft => -ordinal,
        _ => ordinal,
    }
}

/// Each table's **and view's** position in dependency order, by qualified name
/// as the target's names compare ([`Names`]), plus whether a cycle had to be
/// broken. `reverse` is for the drop phase: a referencing table has to go
/// before the table it references.
///
/// [`crate::dump::order_tables`] is the sort — a second topological order over
/// the same edges is a second answer to one question.
///
/// **Views are in it**, which they were not: `chosen` filtered them out, so the
/// half of `order_tables` written for them never ran and two created views fell
/// through to their names. `CREATE VIEW a_totals AS … FROM z_detail` on a
/// target where `z_detail` does not exist yet is the ERROR 1146 that half
/// exists to prevent, and `dump.rs` says so at the code that prevents it.
fn fk_rank(
    tables: &[TableInfo],
    dialect: SqlDialect,
    reverse: bool,
    names: Names,
) -> (BTreeMap<String, usize>, bool) {
    let chosen: Vec<String> = tables
        .iter()
        .map(|t| display_name(t.schema.as_deref(), &t.name))
        .collect();
    // No `home`: a comparison's two sides are two different databases, so there
    // is no single one for `dump::fk_targets` to resolve a bare key against.
    // The conservative answer — an extra edge — only ever orders one more table
    // ahead of another.
    let (order, cycles) = crate::dump::order_tables(tables, &chosen, dialect, None);
    let n = order.len();
    let rank = order
        .into_iter()
        .enumerate()
        .map(|(pos, i)| {
            let name = names.key(&display_name(tables[i].schema.as_deref(), &tables[i].name));
            (name, if reverse { n - pos } else { pos })
        })
        .collect();
    (rank, cycles)
}

/// Read the **right** side as if it had been read from the left side's
/// database, so that comparing two databases compares the schema in them.
///
/// A comparison is between two *databases*, and on MySQL two of the fields the
/// differ reads carry the name of the database they were read from rather than
/// anything about the object:
///
/// - a foreign key's [`ForeignKeyInfo::ref_schema`](crate::schema::ForeignKeyInfo::ref_schema)
///   is `REFERENCED_TABLE_SCHEMA`,
///   which on that engine *is* the database ([`ddl::ref_schema_is_database`]);
/// - a view's [`TableInfo::view_definition`] is the server's rewritten body,
///   qualified throughout ([`ddl::view_definition_is_qualified`]).
///
/// And on SQL Server a synonym's [`TsqlObjectKind::Synonym::target`] may carry
/// one: SSMS's *New Synonym* dialog fills the database part in, so
/// `[shop_dev].[dbo].[orders]` read from `shop_dev` is that database's own
/// table — the reading [`DbSchema::synonyms`] takes of it. No predicate asks
/// this one: the field is T-SQL's alone, and a target naming the database it
/// was read from means the same thing on every engine that could fill it. A
/// linked server's database of the same name is another server's, and is left
/// as read ([`synonym_database`]).
///
/// Left alone, every table holding a key and every view came out `Differing`
/// between two identical databases, and — the half that costs data — the plan
/// runs against the **left** database while naming the **right** one:
/// `ADD CONSTRAINT … REFERENCES <right>.parent` puts the left database's
/// referential integrity in another database, and `CREATE OR REPLACE VIEW`
/// re-points the left view at the right database's rows; a synonym's
/// `DROP` + `CREATE` sends every read and write through the left one to the
/// right database's table. None is named anywhere in the preview.
///
/// **Re-addressed rather than stripped**, and the difference matters twice.
/// Stripping loses the distinction the fix has to keep — MySQL allows a key into
/// another database, one of those *is* a difference, and
/// `ddl::fks_equal`'s rule that an absent namespace matches an explicit one
/// would have made a cross-database key compare equal to a local one. And a
/// re-addressed right side is the side the plan is *built from*, so the
/// statement that comes out already names the database it will run against
/// instead of leaving the server to guess.
///
/// The left side is never touched: it is the target, and it is already in its
/// own terms. Its own terms can still spell one synonym target two ways —
/// `[shop_dev].[dbo].[orders]` read from `shop_dev` and `[dbo].[orders]` are
/// one table — and [`same_synonym_target`] reads both sides' that way for
/// the comparison alone, rather than rewriting either side's text.
///
/// [`ViewOptions::definer`](crate::schema::ViewOptions::definer) is cleared on
/// both sides, and that is a different
/// judgement — see [`without_definer`].
///
/// Borrows when there is nothing to re-address, which is every PostgreSQL and
/// SQLite comparison, a SQL Server one with no synonym naming its own database,
/// a pair whose two databases are named the same, and any side that did not
/// record where it came from.
fn as_read_from<'a>(
    right: &'a DbSchema,
    left: &DbSchema,
    dialect: SqlDialect,
) -> Cow<'a, DbSchema> {
    let from = right.database.as_deref().filter(|d| !d.is_empty());
    let to = left.database.as_deref().filter(|d| !d.is_empty());
    let (fk, body) = (
        ddl::ref_schema_is_database(dialect),
        ddl::view_definition_is_qualified(dialect),
    );
    let names_from = |target: &[String]| {
        synonym_database(target).is_some_and(|d| from.is_some_and(|f| d.eq_ignore_ascii_case(f)))
    };
    let synonyms = right.tsql_objects.iter().any(|o| match &o.kind {
        TsqlObjectKind::Synonym { target } => names_from(target),
        _ => false,
    });
    let Some(from) = from.filter(|f| Some(*f) != to && (fk || body || synonyms)) else {
        return Cow::Borrowed(right);
    };
    let mut out = right.clone();
    for o in &mut out.tsql_objects {
        if let TsqlObjectKind::Synonym { target } = &mut o.kind
            && names_from(target)
        {
            let at = target.len() - 3;
            match to {
                Some(to) => target[at] = to.to_string(),
                // The left side has no address to give it: the bare
                // two-part name is the one that means "this database".
                None => {
                    target.drain(..=at);
                }
            }
        }
    }
    for t in &mut out.tables {
        if fk {
            for k in &mut t.foreign_keys {
                if k.ref_schema.as_deref() == Some(from) {
                    k.ref_schema = to.map(str::to_string);
                }
            }
        }
        if body
            && t.is_view
            && let Some(def) = t.view_definition.as_mut()
        {
            *def = requalify(def, from, to, dialect);
        }
    }
    Cow::Owned(out)
}

/// The database a synonym's target names on this server: `db` of
/// `[db].[schema].[object]`, or of a four-part target whose server part is
/// empty. `None` for a two-part target, and for a linked server's.
fn synonym_database(target: &[String]) -> Option<&str> {
    match target {
        [db, _, _] => Some(db),
        [server, db, _, _] if server.is_empty() => Some(db),
        _ => None,
    }
}

/// Do two synonym targets name one object, **as the target database reads
/// them**? Part for part as its names compare ([`Names`]), once each side's
/// target naming `own` — the target's database, the one the plan runs in —
/// is read as the bare two-part name that means "this database".
///
/// **Both sides, and for the comparison only** (CMP-07). [`as_read_from`]
/// re-addresses the source's own-database target, and the target's was
/// never touched: a target synonym SSMS wrote as `[shop_dev].[dbo].[orders]`
/// against a source's `[dbo].[orders]` — the same table — compared
/// Differing, and the plan dropped and re-created it, or the replace guard
/// refused it over its grants. The answer only decides whether the two are
/// the same; a real difference is still created with the source's target as
/// written, so no `CREATE` text is rewritten here.
fn same_synonym_target(a: &[String], b: &[String], own: Option<&str>, names: Names) -> bool {
    let local = |t: &[String]| -> usize {
        let names_own =
            synonym_database(t).is_some_and(|d| own.is_some_and(|o| d.eq_ignore_ascii_case(o)));
        if names_own { t.len() - 2 } else { 0 }
    };
    let (a, b) = (&a[local(a)..], &b[local(b)..]);
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| names.same(x, y))
}

/// Clear every `DEFINER`, on both sides, before the two are compared.
///
/// It is a **server** account, so it does not compare across two servers at all
/// — the same reading [`CompareEntry::uncertain`] takes of an index the model
/// only partly read. And the consequence of comparing it is not a spurious row:
/// the `CREATE OR REPLACE DEFINER = <the other server's account> VIEW …` that
/// follows is *accepted* by the left server, after which every `SELECT` on the
/// view is `ERROR 1449 … does not exist` and the view is permanently unusable
/// (measured on MariaDB 10.11.14).
///
/// The cost of the other side of the trade — a deliberate definer change is not
/// migrated, and a view replaced for some other reason takes the running account
/// — is a feature not offered rather than an object destroyed.
///
/// **All four of them**, not the view's alone. A trigger, a stored routine and
/// an event each carry a definer, each restated by its emitter, and each
/// compared by a whole-struct equality — so a two-server comparison reported
/// every one of them Differing although the bodies were byte-identical, and the
/// plan (ticked by default, built for the **left** database) carried the right
/// server's account into it. Both outcomes are bad and one destroys: without
/// `SUPER`/`SET_USER_ID` the `CREATE` is refused `ERROR 1227` and, MySQL DDL not
/// being transactional, the `DROP TRIGGER` above it has already run; with it,
/// every `INSERT` into the table then fails `ERROR 1449 … does not exist`.
/// `ReplaceTrigger`'s own risk line states the first half and nothing asked.
///
/// `definer` is `None` on every engine but MySQL's, so this is a no-op elsewhere
/// and needs no predicate of its own; it borrows when nothing carries one.
fn without_definer(side: &DbSchema) -> Cow<'_, DbSchema> {
    let any_view = side
        .tables
        .iter()
        .any(|t| t.view_options.as_ref().is_some_and(|o| o.definer.is_some()));
    let any_trigger = side
        .tables
        .iter()
        .any(|t| t.triggers.iter().any(|g| g.definer.is_some()));
    let any_routine = side.routines.iter().any(|r| r.definer.is_some());
    let any_event = side.events.iter().any(|e| e.definer.is_some());
    if !(any_view || any_trigger || any_routine || any_event) {
        return Cow::Borrowed(side);
    }
    let mut out = side.clone();
    for t in &mut out.tables {
        if let Some(o) = t.view_options.as_mut() {
            o.definer = None;
        }
        for g in &mut t.triggers {
            g.definer = None;
        }
    }
    for r in &mut out.routines {
        if r.definer.is_some() {
            std::sync::Arc::make_mut(r).definer = None;
        }
    }
    for e in &mut out.events {
        if e.definer.is_some() {
            std::sync::Arc::make_mut(e).definer = None;
        }
    }
    Cow::Owned(out)
}

/// Rewrite every `<from>.` qualifier in `sql` to `<to>.`, dropping it entirely
/// when there is no `to`.
///
/// Three things it must not do, each of which is a way to corrupt a body while
/// making it *look* normalised:
///
/// - **Not inside a string literal or a comment.** The one boundary lexer
///   answers that, through [`crate::intel::code_word_hits`] — the same call
///   [`crate::dump::order_tables`] makes for the same reason.
/// - **Not a column of the same name.** `` `t`.`shop` `` is a column; a
///   qualifier is the hit with no `.` in front of it and a `.` behind it.
/// - **Not a bare word that happens to match.** A hit must be the whole
///   identifier, quoted or not, which is what `code_word_hits`' boundary rule
///   gives — and for the quoted form the quote bytes are checked here, since the
///   needle is the name without them.
///
/// Leaves `` `db`.`t`.`col` `` addressed at `t`.`col`: only the leading
/// qualifier is the address, and the two behind it are the object.
fn requalify(sql: &str, from: &str, to: Option<&str>, dialect: SqlDialect) -> String {
    let b = sql.as_bytes();
    let mut cuts: Vec<(usize, usize)> = Vec::new();
    for (lo, hi) in crate::intel::code_word_hits(sql, from, dialect) {
        // The quoted spelling takes its quote bytes with it; the bare one is the
        // hit as found. Asked of the one per-byte quote table, so SQLite's three
        // spellings — including `[x]`, which does not close with the byte it
        // opened with — all answer.
        let quoted = lo
            .checked_sub(1)
            .and_then(|i| crate::intel::ident_quote(dialect, b[i]).map(|(close, _)| (i, close)))
            .filter(|(_, close)| b.get(hi) == Some(close));
        let (lo, hi) = match quoted {
            Some((open, _)) => (open, hi + 1),
            None => (lo, hi),
        };
        // A `.` in front means this is the qualified half, not the qualifier.
        if lo > 0 && b[lo - 1] == b'.' {
            continue;
        }
        // A `.` behind is what makes it a qualifier at all.
        if b.get(hi) != Some(&b'.') {
            continue;
        }
        cuts.push((lo, hi + 1));
    }
    if cuts.is_empty() {
        return sql.to_string();
    }
    // Through the one identifier quoter, which on MySQL is the backtick form the
    // server wrote the rest of the body in.
    let replacement = to.map(|t| format!("{}.", crate::export::ident_sql(t, dialect)));
    let mut out = String::with_capacity(sql.len());
    let mut at = 0usize;
    for (lo, hi) in cuts {
        out.push_str(&sql[at..lo]);
        if let Some(r) = replacement.as_deref() {
            out.push_str(r);
        }
        at = hi;
    }
    out.push_str(&sql[at..]);
    out
}

// ── per-kind entries ────────────────────────────────────────────────────────

/// An empty set addressed at an object, for the one case a builder can't answer
/// (a view whose model says it isn't one — which is what a definition the
/// connecting role cannot read looks like).
///
/// **On a two-sided pair it reads as [`ObjectStatus::Same`]** — `status_of`
/// asks the change set there, and "nothing here can state a change" is the
/// truthful answer. On a *one*-sided pair it does not: `status_of` reads only
/// which sides are present, so the entry would keep `OnlyLeft` / `OnlyRight`
/// and be a difference with no statement behind it. That is what
/// [`CompareEntry::unplannable`] is for; this function's doc used to claim the
/// `Same` reading for both.
///
/// **What reaches it** is a sequence (`table_entry`'s first arm), and a
/// SQL Server source view or routine whose definition was not read —
/// encrypted, or a header the walk could not hold — which a draft would turn
/// into a statement that is wrong rather than empty. A two-sided pair of
/// those does not read as `Same` either: [`unread_status`] compares the two
/// texts instead. [`ViewDraft::from_table`]'s own `None`, for a table that
/// is not a view, `table_entry`'s `is_view` guards keep from arising. Hence
/// `unplannable` on the reading side rather than an `unreachable!()` here: a
/// set that says nothing is a safe value, and an entry that is a difference
/// with nothing behind it is not something a plan should count either way.
fn empty_set(name: &str, schema: Option<&str>, dialect: SqlDialect) -> ChangeSet {
    ChangeSet {
        table: name.to_string(),
        schema: schema.map(str::to_string),
        dialect,
        flavour: crate::schema::ServerFlavour::Unknown,
        changes: Vec::new(),
    }
}

/// **`t` as the comparison diffs it: only what is its own.** The server
/// clones onto each partition the columns, indexes and keys of its parent,
/// and onto a table referencing a partitioned one a clone of its key per
/// partition; the reader marks each clone `inherited`, and a partition's
/// columns are all its parent's. Diffed as the table's own, a column or index
/// added to the parent was restated on every partition, and a new
/// partition's key clone added beside the one the server makes — PostgreSQL
/// refused each, and with it the whole plan. They follow the parent's own
/// change, which is planned once, on it.
///
/// Here rather than in `ddl::diff`, which the designer shares: an editor
/// never drafts a clone, so it has none to strip.
///
/// **A partition's columns are its parent's, but not all of each one**:
/// PostgreSQL lets a partition keep a default and a `NOT NULL` of its own
/// (measured on 16), which clearing its columns wholesale compared `Same` and
/// never planned. So a partition keeps only the columns both sides of the
/// pair have — the set being the parent's to change — and each takes
/// everything but its own default and nullability from **one** side's
/// (`shape`, the target's for both): the type, identity and generation are
/// the parent's, and taken from each other's they would trade places and
/// restate a parent's retype on the partition.
fn own_parts(t: &TableInfo, other: &TableInfo, shape: &TableInfo) -> TableInfo {
    let mut own = t.clone();
    if own.partition_of.is_some() {
        own.columns = own
            .columns
            .iter()
            .filter(|c| other.columns.iter().any(|o| o.name == c.name))
            .filter_map(|c| {
                let base = shape.columns.iter().find(|s| s.name == c.name)?;
                Some(crate::schema::ColumnInfo {
                    default: c.default.clone(),
                    nullable: c.nullable,
                    ..base.clone()
                })
            })
            .collect();
    }
    own.indexes.retain(|ix| !ix.inherited);
    own.foreign_keys.retain(|fk| !fk.inherited);
    own
}

/// **A table held back holds back its partitions**, on either side and at
/// any depth. Each partition is an entry of its own, so the parent's hold
/// never reached them: a source partition was created `PARTITION OF` a
/// table the target holds plain, which the server refuses, and a target's
/// partitions were dropped — every row of the table the note said was left
/// for the user to recreate.
///
/// **Through a partition that compares `Same`** too: the walk goes up each
/// table's `partition_of` to a held ancestor whatever the tables between
/// are, so a sub-partition under an unchanged `a_2024` of a held `events` is
/// held — it was dropped with its rows. Only a difference is marked; a `Same`
/// entry plans nothing to hold.
fn hold_partitions_of_held_tables(entries: &mut [CompareEntry], left: &DbSchema, right: &DbSchema) {
    let is_table = |e: &CompareEntry| e.kind == CompareKind::Table;
    let held: Vec<(Option<String>, String)> = entries
        .iter()
        .filter(|e| is_table(e) && e.held_back.is_some())
        .map(|e| (e.schema.clone(), e.name.clone()))
        .collect();
    // The parent each side's partitions name, by the partition.
    let parent_of = |schema: &Option<String>, name: &str| {
        left.tables
            .iter()
            .chain(&right.tables)
            .filter(|t| &t.schema == schema && t.name == name)
            .find_map(|t| t.partition_of.as_ref())
            .map(|of| (of.schema.clone(), of.parent.clone()))
    };
    // The nearest held ancestor of `key`, bounded by the tables there are.
    let held_above = |key: &(Option<String>, String)| {
        let mut at = key.clone();
        for _ in 0..=left.tables.len() + right.tables.len() {
            let up = parent_of(&at.0, &at.1)?;
            if held.contains(&up) {
                return Some(up);
            }
            at = up;
        }
        None
    };
    for e in entries.iter_mut() {
        if !is_table(e) || e.held_back.is_some() || !e.status.is_difference() {
            continue;
        }
        let key = (e.schema.clone(), e.name.clone());
        if let Some((schema, parent)) = held_above(&key) {
            let direct = parent_of(&key.0, &key.1) == Some((schema.clone(), parent.clone()));
            e.held_back = Some(HeldBack::PartitionOfHeld {
                parent: display_name(schema.as_deref(), &parent),
                sub: !direct,
            });
        }
    }
}

fn table_entry(
    l: Option<&TableInfo>,
    r: Option<&TableInfo>,
    target: Target,
    dialect: SqlDialect,
) -> CompareEntry {
    let any = l.or(r).expect("a pair holds at least one side");
    let shape = any.shape();
    let is_view = shape == TableShape::View;
    let kind = match shape {
        TableShape::View => CompareKind::View,
        TableShape::Sequence => CompareKind::Sequence,
        // Filed with the tables, which is where the tree shows it too.
        TableShape::Table | TableShape::ForeignTable => CompareKind::Table,
    };
    // **A sequence's columns are its counter, not its definition.** MariaDB
    // reports `CREATE SEQUENCE sq1` as a base table whose columns are
    // `next_not_cached_value`, `minimum_value` and the rest of the state row, so
    // every arm below would have emitted a statement about a different object:
    // `CREATE TABLE sq1 (…)` creates an ordinary table on the target, where
    // `NEXTVAL(sq1)` then fails with *'db.sq1' is not a SEQUENCE* and a later
    // real `CREATE SEQUENCE sq1` is refused for the name. An empty set is what
    // `CompareEntry::unplannable` reads, so the object is disclosed through
    // `omission_note` exactly as an unreadable view is — which is also what the
    // right-hand DDL pane has been saying all along.
    // **A source view whose definition was not read has nothing to plan it
    // with** — SQL Server's encrypted one (`TsqlView::hidden`) or one whose
    // header the walk could not hold (`verbatim`), which the editor refuses
    // for the same reason (`ddl::view_not_editable_reason`). Drafted anyway,
    // the first became `CREATE VIEW v AS ;` and the second nested its stored
    // `CREATE` inside another; an empty set is what `unplannable` reads, and
    // the entry is disclosed through `omission_note`. Asked of the source
    // only: a target that hides its text is still replaced by a readable one.
    let unread_source = is_view
        && r.and_then(|r| r.view_options.as_ref())
            .and_then(ddl::view_not_editable_reason)
            .is_some();
    // **A foreign table is unplannable for the sequence's reason, one step
    // removed**: the model holds its columns and not its server or options, so
    // the only statements these arms could write are a `CREATE TABLE` that
    // makes an empty local table where the wrapper's rows were, and an `ALTER`
    // or `DROP TABLE` the server refuses on one. Disclosed the same way.
    let changes =
        if matches!(shape, TableShape::Sequence | TableShape::ForeignTable) || unread_source {
            empty_set(&any.name, any.schema.as_deref(), dialect)
        } else {
            match (l, r) {
                (Some(l), Some(r)) if is_view => match ViewDraft::from_table(r) {
                    Some(d) => ddl::diff_view(l, &d, dialect),
                    None => empty_set(&any.name, any.schema.as_deref(), dialect),
                },
                (Some(l), Some(r)) => {
                    let (l, r) = (own_parts(l, r, l), own_parts(r, l, l));
                    ddl::diff(&l, &TableDraft::from_table(&r), target)
                }
                (None, Some(r)) if is_view => match ViewDraft::from_table(r) {
                    Some(d) => ddl::create_view(&d, dialect),
                    None => empty_set(&any.name, any.schema.as_deref(), dialect),
                },
                (None, Some(r)) => ddl::create(&TableDraft::from_table(r), dialect),
                (Some(l), None) if is_view => ddl::single(
                    &l.name,
                    l.schema.as_deref(),
                    dialect,
                    Change::DropView {
                        materialized: l.view_options.as_ref().is_some_and(|o| o.materialized),
                    },
                ),
                (Some(l), None) => {
                    ddl::single(&l.name, l.schema.as_deref(), dialect, Change::DropTable)
                }
                (None, None) => unreachable!("a pair holds at least one side"),
            }
        };
    // An index the model only partly read compares equal whatever the server
    // holds, so a match over one is a match this cannot vouch for.
    // **Two sequences are compared by their definitions**, which the empty set
    // above cannot say: read as `Same` whatever their options, a pair
    // incrementing by 1 and by 5 matched. Their `options` only — `next` is the
    // counter's state, which two copies of one sequence need not share. A side
    // whose definition was not read leaves the pair unnamed either way, so
    // `None`, and the match uncertain.
    let sequences_differ = match (l, r) {
        (Some(l), Some(r)) if shape == TableShape::Sequence => l
            .sequence
            .as_ref()
            .zip(r.sequence.as_ref())
            .map(|(l, r)| l.options != r.options),
        _ => Some(false),
    };
    let uncertain = match (l, r) {
        (Some(l), Some(r)) => {
            unread_source
                || sequences_differ.is_none()
                || l.indexes.iter().chain(&r.indexes).any(|ix| ix.lossy)
        }
        _ => false,
    };
    let left_ddl = side_ddl(l, |t| t.create_ddl(dialect));
    let right_ddl = side_ddl(r, |t| t.create_ddl(dialect));
    // **A table partitioned differently is a difference no plan can carry**:
    // no `ALTER` changes a table's key, or which table it is a partition of
    // and for which values, and the differ reads neither — so it is held back
    // and said, rather than reading as the same table.
    // Where a partition is storage rather than a table of its own, the
    // partitions are the table's too, and a changed list is as unplannable.
    let repartitioned = match (l, r) {
        (Some(l), Some(r)) => {
            if crate::schema::partitions_are_tables(dialect) {
                l.partitioning.as_ref().map(|p| &p.key) != r.partitioning.as_ref().map(|p| &p.key)
                    || match (&l.partition_of, &r.partition_of) {
                        (Some(a), Some(b)) => !a.same_place(b),
                        (a, b) => a.is_some() != b.is_some(),
                    }
            } else {
                l.partitioning != r.partitioning
            }
        }
        _ => false,
    };
    CompareEntry {
        kind,
        schema: any.schema.clone(),
        name: any.name.clone(),
        table: None,
        signature: None,
        status: if repartitioned || sequences_differ == Some(true) {
            ObjectStatus::Differing
        } else {
            unread_status(l.is_some(), unread_source, &left_ddl, &right_ddl)
                .unwrap_or_else(|| status_of(l.is_some(), r.is_some(), &changes))
        },
        changes,
        uncertain,
        held_back: if repartitioned {
            Some(HeldBack::PartitioningDiffers)
        } else if shape == TableShape::Sequence && any.sequence.is_some() {
            // Its definition *was* read — the pane shows it — so the default
            // note's "could not be read" would contradict the screen.
            Some(HeldBack::SequenceUnwritten)
        } else if l.is_none()
            && r.is_some_and(|r| r.partitioning.is_some())
            && !crate::schema::restates_partitioning(dialect)
        {
            // Created plain, it would read as done.
            Some(HeldBack::PartitionedUnrestated)
        } else {
            None
        },
        left_ddl,
        right_ddl,
    }
}

/// The status of a pair whose **source** could not be read, which has no
/// change set to ask: `None` where the source was read, or the target is
/// absent (`status_of` already answers `OnlyRight`). Two sides are the same
/// only when their texts are — two encrypted modules both say so — and
/// otherwise a difference this comparison cannot plan, so that
/// `unplannable` and `omission_note` disclose it instead of the empty set
/// reading as `Same`.
fn unread_status(
    on_left: bool,
    unread_source: bool,
    left_ddl: &str,
    right_ddl: &str,
) -> Option<ObjectStatus> {
    (unread_source && on_left).then(|| {
        if left_ddl == right_ddl {
            ObjectStatus::Same
        } else {
            ObjectStatus::Differing
        }
    })
}

/// One side's `CREATE` text, or empty when that side doesn't hold the object.
fn side_ddl<T>(side: Option<&T>, ddl: impl Fn(&T) -> String) -> String {
    side.map(ddl).unwrap_or_default()
}

fn trigger_entry(
    l: Option<&TriggerInfo>,
    r: Option<&TriggerInfo>,
    dialect: SqlDialect,
) -> CompareEntry {
    let any = l.or(r).expect("a pair holds at least one side");
    let changes = match (l, r) {
        (Some(l), Some(r)) => ddl::diff_trigger(l, &TriggerDraft::from_info(r), dialect),
        (None, Some(r)) => ddl::create_trigger(&TriggerDraft::from_info(r), dialect),
        (Some(l), None) => ddl::drop_trigger(l, dialect),
        (None, None) => unreachable!("a pair holds at least one side"),
    };
    CompareEntry {
        kind: CompareKind::Trigger,
        schema: any.schema.clone(),
        name: any.name.clone(),
        table: Some(any.table.clone()),
        signature: None,
        status: status_of(l.is_some(), r.is_some(), &changes),
        changes,
        uncertain: false,
        held_back: None,
        left_ddl: side_ddl(l, |t| t.create_sql(dialect)),
        right_ddl: side_ddl(r, |t| t.create_sql(dialect)),
    }
}

fn routine_entry(
    l: Option<&RoutineInfo>,
    r: Option<&RoutineInfo>,
    dialect: SqlDialect,
) -> CompareEntry {
    let any = l.or(r).expect("a pair holds at least one side");
    // A SQL Server source routine with no text (encrypted) or a header the
    // walk could not hold has nothing to plan it with — `table_entry`'s
    // unread view, for the same reason: drafted, it was a comment-only plan
    // that "succeeded" creating nothing. `RoutineInfo::is_editable` asks the
    // same of these two, beside a C function that is plannable.
    let unread_source = r.is_some_and(|r| r.tsql.hidden || r.tsql.verbatim.is_some());
    // **A SQL Server numbered group's other members are not compared**: a
    // member can be neither altered nor dropped apart from its group, so no
    // plan here resolves a difference in them, and comparing them reported a
    // difference over a no-op `CREATE OR ALTER` of the head, again after
    // every Apply. The source's draft takes the target's members; the panes
    // show both sides' (`side_text`), and the entry is one this comparison
    // cannot vouch for. A group only the source holds is created with them
    // (`ddl::routine_create_statements`). Empty everywhere else.
    let members_differ = matches!((l, r), (Some(l), Some(r)) if l.tsql.numbered != r.tsql.numbered);
    // **And a group that is created with a member the source shows no text
    // for** — an encrypted `grp;2` — has nothing to create that member with:
    // `routine_create_statements` writes a comment in its place, so the group
    // arrived head-only and the Apply reported a success. Only where it is
    // created: a pair's draft takes the target's members, so the source's
    // are never planned there.
    let unread_member =
        l.is_none() && r.is_some_and(|r| r.tsql.numbered.iter().any(|(_, t)| t.trim().is_empty()));
    // **A DuckDB source macro whose parameter defaults are unread** is held
    // back for the same reason: its `CREATE` would be the macro without them
    // — created "successfully", then differing again after every Apply. A
    // target macro like that is replaced or dropped as any other, the
    // source's reading being whole, but a match with it is never vouched for.
    let defaults_unread = r.is_some_and(|r| r.defaults_unread);
    let unread_source = unread_source || defaults_unread;
    let changes = match (l, r) {
        _ if unread_source || unread_member => empty_set(&any.name, any.schema.as_deref(), dialect),
        (Some(l), Some(r)) => {
            let mut draft = RoutineDraft::from_info(r);
            draft.info.tsql.numbered = l.tsql.numbered.clone();
            ddl::diff_routine(l, &draft, dialect)
        }
        (None, Some(r)) => ddl::create_routine(&RoutineDraft::from_info(r), dialect),
        (Some(l), None) => ddl::drop_routine(l, dialect),
        (None, None) => unreachable!("a pair holds at least one side"),
    };
    // `replace: false` — this text is read, never run, and a reader wants to
    // see the object as it stands rather than as a statement that would
    // overwrite it. A numbered group's members after the head, as stored.
    let side_text = |f: &RoutineInfo| {
        std::iter::once(f.create_sql(dialect, false))
            .chain(f.tsql.numbered.iter().map(|(_, t)| t.trim().to_string()))
            .collect::<Vec<_>>()
            .join("\nGO\n")
    };
    let left_ddl = side_ddl(l, side_text);
    let right_ddl = side_ddl(r, side_text);
    CompareEntry {
        kind: match any.kind {
            RoutineKind::Function => CompareKind::Function,
            RoutineKind::Procedure => CompareKind::Procedure,
        },
        schema: any.schema.clone(),
        name: any.name.clone(),
        table: None,
        signature: Some(any.identity_arguments.clone()),
        status: unread_status(l.is_some(), unread_source, &left_ddl, &right_ddl)
            .unwrap_or_else(|| status_of(l.is_some(), r.is_some(), &changes)),
        changes,
        uncertain: (unread_source && l.is_some())
            || members_differ
            || (r.is_some() && l.is_some_and(|l| l.defaults_unread)),
        held_back: defaults_unread.then_some(HeldBack::DefaultsUnread),
        left_ddl,
        right_ddl,
    }
}

fn event_entry(l: Option<&EventInfo>, r: Option<&EventInfo>, dialect: SqlDialect) -> CompareEntry {
    let any = l.or(r).expect("a pair holds at least one side");
    let changes = match (l, r) {
        (Some(l), Some(r)) => ddl::diff_event(l, &EventDraft::from_info(r), dialect),
        (None, Some(r)) => ddl::create_event(&EventDraft::from_info(r), dialect),
        (Some(l), None) => ddl::drop_event(l, dialect),
        (None, None) => unreachable!("a pair holds at least one side"),
    };
    CompareEntry {
        kind: CompareKind::Event,
        schema: any.schema.clone(),
        name: any.name.clone(),
        table: None,
        signature: None,
        status: status_of(l.is_some(), r.is_some(), &changes),
        changes,
        uncertain: false,
        held_back: None,
        left_ddl: side_ddl(l, |e| e.create_sql(dialect)),
        right_ddl: side_ddl(r, |e| e.create_sql(dialect)),
    }
}

fn enum_entry(
    l: Option<&EnumInfo>,
    r: Option<&EnumInfo>,
    left: &DbSchema,
    dialect: SqlDialect,
) -> CompareEntry {
    let any = l.or(r).expect("a pair holds at least one side");
    let changes = match (l, r) {
        (Some(l), Some(r)) => {
            // The dependents are read off the **left** schema: they are the
            // columns this change has to re-cast, and they live where the DDL
            // runs. Asking the right side would list columns that aren't there.
            let deps = ddl::type_dependents(left, l.schema.as_deref(), &l.name);
            ddl::diff_enum(l, &EnumDraft::from_info(r), &deps, dialect)
        }
        (None, Some(r)) => ddl::create_enum(&EnumDraft::from_info(r), dialect),
        (Some(l), None) => {
            ddl::drop_object(ObjectKind::Enum, &l.name, l.schema.as_deref(), dialect)
        }
        (None, None) => unreachable!("a pair holds at least one side"),
    };
    CompareEntry {
        kind: CompareKind::Enum,
        schema: any.schema.clone(),
        name: any.name.clone(),
        table: None,
        signature: None,
        status: status_of(l.is_some(), r.is_some(), &changes),
        changes,
        uncertain: false,
        held_back: None,
        left_ddl: side_ddl(l, |e| e.create_sql(dialect)),
        right_ddl: side_ddl(r, |e| e.create_sql(dialect)),
    }
}

fn domain_entry(
    l: Option<&DomainInfo>,
    r: Option<&DomainInfo>,
    left: &DbSchema,
    dialect: SqlDialect,
) -> CompareEntry {
    let any = l.or(r).expect("a pair holds at least one side");
    let changes = match (l, r) {
        (Some(l), Some(r)) => {
            let deps = ddl::type_dependents(left, l.schema.as_deref(), &l.name);
            ddl::diff_domain(l, &DomainDraft::from_info(r), &deps, dialect)
        }
        (None, Some(r)) => ddl::create_domain(&DomainDraft::from_info(r), dialect),
        (Some(l), None) => {
            ddl::drop_object(ObjectKind::Domain, &l.name, l.schema.as_deref(), dialect)
        }
        (None, None) => unreachable!("a pair holds at least one side"),
    };
    CompareEntry {
        kind: CompareKind::Domain,
        schema: any.schema.clone(),
        name: any.name.clone(),
        table: None,
        signature: None,
        status: status_of(l.is_some(), r.is_some(), &changes),
        changes,
        uncertain: false,
        held_back: None,
        left_ddl: side_ddl(l, |d| d.create_sql(dialect)),
        right_ddl: side_ddl(r, |d| d.create_sql(dialect)),
    }
}

fn sequence_entry(
    l: Option<&SequenceInfo>,
    r: Option<&SequenceInfo>,
    dialect: SqlDialect,
) -> CompareEntry {
    let any = l.or(r).expect("a pair holds at least one side");
    let changes = match (l, r) {
        (Some(l), Some(r)) => ddl::diff_sequence(l, &SequenceDraft::from_info(r), dialect),
        (None, Some(r)) => ddl::create_sequence(&SequenceDraft::from_info(r), dialect),
        (Some(l), None) => {
            ddl::drop_object(ObjectKind::Sequence, &l.name, l.schema.as_deref(), dialect)
        }
        (None, None) => unreachable!("a pair holds at least one side"),
    };
    CompareEntry {
        kind: CompareKind::Sequence,
        schema: any.schema.clone(),
        name: any.name.clone(),
        table: None,
        signature: None,
        status: status_of(l.is_some(), r.is_some(), &changes),
        changes,
        uncertain: false,
        held_back: None,
        left_ddl: side_ddl(l, |s| s.create_sql(dialect)),
        right_ddl: side_ddl(r, |s| s.create_sql(dialect)),
    }
}

/// One of SQL Server's standalone objects, compared: the object editor's
/// differ between the two readings, its `CREATE` for one only the right has,
/// its row's `DROP` for one only the left has. A sequence's position is not
/// compared — two databases' counters differ by use, not by definition — and
/// neither is its start: `ALTER SEQUENCE … RESTART WITH` rewrites
/// `start_value` (measured on 2022), so a sequence merely restarted read as
/// another definition, and the default-ticked plan re-created it at the
/// source's start under keys already handed out (S4.2-L1-01). The right
/// side takes the left's start before the editor's differ sees it, so one
/// re-created for a real difference starts where the target's did.
///
/// **Only where the source's range holds it** ([`within`]). A target at
/// `START 1 MINVALUE 1` against a source at `START 1000 MINVALUE 1000` gave
/// the source the 1, so a type change created `START WITH 1 … MINVALUE
/// 1000` (Msg 11703) and an unchanged type altered `MINVALUE 1000` under a
/// counter still at 1 (Msg 11704), and the migration rolled back (both
/// measured on 2022). A start the source's definition cannot hold is not a
/// restart to honour; the source's own stands, and the sequence is
/// re-created there.
///
/// **A synonym's target compares as the target database's names do**
/// ([`Names`]): two synonyms naming `[dbo].[Orders]` and `[dbo].[orders]` on
/// a case-insensitive database are the same synonym, and were replaced —
/// losing its grants — for the spelling alone (S4.2-L1-06).
fn tsql_entry(
    kind: CompareKind,
    object: ObjectKind,
    l: Option<&TsqlObject>,
    r: Option<&TsqlObject>,
    names: Names,
    own: Option<&str>,
) -> CompareEntry {
    let any = l.or(r).expect("a pair holds at least one side");
    let changes = match (l, r) {
        (Some(l), Some(r)) => {
            let mut r = r.clone();
            match (&l.kind, &mut r.kind) {
                (
                    TsqlObjectKind::Sequence { start: kept, .. },
                    TsqlObjectKind::Sequence {
                        start, min, max, ..
                    },
                ) if within(kept, min, max) => start.clone_from(kept),
                (TsqlObjectKind::Synonym { target: kept }, TsqlObjectKind::Synonym { target })
                    if same_synonym_target(kept, target, own, names) =>
                {
                    target.clone_from(kept)
                }
                _ => {}
            }
            ddl::diff_tsql_object(l, &TsqlObjectDraft::from_info(&r))
        }
        (None, Some(r)) => ddl::create_tsql_object(&TsqlObjectDraft::from_info(r)),
        (Some(l), None) => {
            ddl::drop_object(object, &l.name, l.schema.as_deref(), SqlDialect::MsSql)
        }
        (None, None) => unreachable!("a pair holds at least one side"),
    };
    CompareEntry {
        kind,
        schema: any.schema.clone(),
        name: any.name.clone(),
        table: None,
        signature: None,
        status: status_of(l.is_some(), r.is_some(), &changes),
        held_back: held_back_sequence(&changes),
        changes,
        uncertain: false,
        left_ddl: side_ddl(l, |t| t.create_sql()),
        right_ddl: side_ddl(r, |t| t.create_sql()),
    }
}

/// Why a sequence's change must stay out of every plan: it alters the range in
/// place, and the target's counter has already left the new one.
///
/// `ALTER SEQUENCE … MINVALUE`/`MAXVALUE` is refused while the counter lies
/// outside the bounds it names (Msg 11704, measured on 2022), and the
/// migration rolls back at that statement. The server would take it with a
/// `RESTART WITH` a value inside them, or as a re-create, and either hands
/// out again numbers the tables may already hold — a choice about the user's
/// data this comparison has no business making for them. So the entry is held
/// back with the sentence that says what to do. A re-create (a new type or
/// start) starts a fresh counter and is not asked about here; a counter never
/// used is the start, which `tsql_entry` keeps only inside the range.
fn held_back_sequence(changes: &ChangeSet) -> Option<HeldBack> {
    changes.changes.iter().find_map(|c| match c {
        Change::AlterTsqlSequence {
            from,
            to,
            restart: None,
        } => match (&from.kind, &to.kind) {
            (
                TsqlObjectKind::Sequence {
                    last_used: Some(at),
                    ..
                },
                TsqlObjectKind::Sequence { min, max, .. },
            ) if !within(at, min, max) => Some(HeldBack::SequenceRangeLeft {
                at: at.trim().to_string(),
                min: min.trim().to_string(),
                max: max.trim().to_string(),
            }),
            _ => None,
        },
        _ => None,
    })
}

/// Does a sequence value lie in `[min, max]`? The catalogue's text, read as
/// `i128` — a `decimal(38,0)` bound fits, being under 10^38. A value that
/// does not parse answers no, so the source's own start stands: a
/// re-created sequence is a plan the server takes, and one built around a
/// start it cannot place is not.
fn within(value: &str, min: &str, max: &str) -> bool {
    let n = |s: &str| s.trim().parse::<i128>().ok();
    match (n(value), n(min), n(max)) {
        (Some(v), Some(lo), Some(hi)) => lo <= v && v <= hi,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{ColumnInfo, ForeignKeyInfo, SequenceOwner, TriggerAction, ViewOptions};

    /// **A comparison's groups are named as the schema tree names them.**
    /// The heading was the singular noun with a count — *"synonym (1)"*,
    /// *"enums (2)"* — over objects the tree beside it files under
    /// *Synonyms* and *Types*. Asked of `ObjectKind::group_label` wherever
    /// the two kinds meet, so the names cannot drift apart.
    #[test]
    fn a_compare_group_is_named_as_the_tree_names_it() {
        use CompareKind::*;
        let all = [
            Enum,
            Domain,
            XmlSchemaCollection,
            AliasType,
            Sequence,
            Synonym,
            Table,
            View,
            Function,
            Procedure,
            Trigger,
            Event,
        ];
        for k in all {
            if let Some(ok) = k.object_kind() {
                assert_eq!(k.group_label(), ok.group_label(), "{k:?}");
            }
        }
        assert_eq!(Synonym.group_label(), "Synonyms");
        assert_eq!(Enum.group_label(), "Types");
        assert_eq!(Table.group_label(), "Tables");
        assert_eq!(View.group_label(), "Views");
        assert_eq!(Trigger.group_label(), "Triggers");
        // Every object kind the tree files is one the comparison can meet —
        // but an extension, which is not compared: installing one is a
        // server-side act (its control files must be on the target's disk),
        // not a definition a plan can restate, and the comparison does not
        // yet read the two sides' lists. Named, so the next kind cannot slip
        // through the same door.
        for ok in ObjectKind::ALL {
            if ok == ObjectKind::Extension {
                assert!(!all.iter().any(|k| k.object_kind() == Some(ok)));
                continue;
            }
            assert!(all.iter().any(|k| k.object_kind() == Some(ok)), "{ok:?}");
        }
    }

    fn col(name: &str, ty: &str) -> ColumnInfo {
        ColumnInfo {
            name: name.to_string(),
            type_name: ty.to_string(),
            ..Default::default()
        }
    }

    fn table(name: &str, cols: &[(&str, &str)]) -> TableInfo {
        TableInfo {
            name: name.to_string(),
            columns: cols.iter().map(|(n, t)| col(n, t)).collect(),
            ..Default::default()
        }
    }

    fn view(name: &str, body: &str) -> TableInfo {
        TableInfo {
            name: name.to_string(),
            is_view: true,
            view_definition: Some(body.to_string()),
            view_options: Some(ViewOptions::default()),
            ..Default::default()
        }
    }

    fn trigger(name: &str, on: &str, body: &str) -> TriggerInfo {
        TriggerInfo {
            name: name.to_string(),
            table: on.to_string(),
            action: TriggerAction::Body(body.to_string()),
            ..Default::default()
        }
    }

    fn schema_of(tables: Vec<TableInfo>) -> DbSchema {
        DbSchema {
            tables,
            ..Default::default()
        }
    }

    fn find<'a>(c: &'a SchemaComparison, key: &str) -> &'a CompareEntry {
        c.entries
            .iter()
            .find(|e| e.key() == key)
            .unwrap_or_else(|| panic!("no entry {key}; have {:?}", keys(c)))
    }

    fn keys(c: &SchemaComparison) -> Vec<String> {
        c.entries.iter().map(|e| e.key()).collect()
    }

    fn mysql(left: DbSchema, right: DbSchema) -> SchemaComparison {
        SchemaComparison::of(&left, &right, SqlDialect::MySql)
    }

    /// **A view or routine that names a user type the target lacks is held
    /// back, and says so.** The comparison does not carry DuckDB's user
    /// types, so the plan created the view alone, Apply failed (*Type with
    /// name mood does not exist*), and nothing in the plan said why; a second
    /// compare offered the same plan.
    #[test]
    fn a_view_naming_a_type_the_target_lacks_is_held_back() {
        use crate::schema::UserType;
        let mood = UserType {
            name: "mood".into(),
            schema: Some("main".into()),
            definition: "ENUM('a', 'b')".into(),
            comment: None,
        };
        let main = |mut t: TableInfo| {
            t.schema = Some("main".into());
            t
        };
        let left = schema_of(vec![main(table("keep", &[("a", "INTEGER")]))]);
        let mut right = schema_of(vec![
            main(table("keep", &[("a", "INTEGER")])),
            main(view("tv", "SELECT CAST('a' AS mood) AS m")),
            main(view("plain", "SELECT 1 AS moody")),
        ]);
        right.user_types = vec![mood.clone()];
        let c = SchemaComparison::of(&left, &right, SqlDialect::DuckDb);
        let held = |name: &str| {
            c.entries
                .iter()
                .find(|e| e.kind == CompareKind::View && e.name == name)
                .unwrap()
                .held_back
                .clone()
        };
        assert_eq!(
            held("tv"),
            Some(HeldBack::NamesMissingType {
                name: "main.mood".into()
            })
        );
        assert_eq!(held("plain"), None, "a word that only starts with the name");
        let plan = c.plan(|_| true);
        assert!(
            !plan.emit().iter().any(|s| s.contains("\"tv\"")),
            "{:?}",
            plan.emit()
        );
        assert!(
            plan.omitted().iter().any(|o| o.contains("mood")),
            "{:?}",
            plan.omitted()
        );
        // Where the target has the type, nothing is held.
        let mut left = left;
        left.user_types = vec![mood];
        let c = SchemaComparison::of(&left, &right, SqlDialect::DuckDb);
        assert!(c.entries.iter().all(|e| e.held_back.is_none()));
    }

    /// **A created function a created view calls is planned before the
    /// views**, by mention; one whose own body names a view the plan creates
    /// keeps the kinds' order, the reverse edge a PostgreSQL `LANGUAGE sql`
    /// body can carry.
    #[test]
    fn a_created_routine_goes_ahead_of_the_views_that_call_it() {
        let func = |name: &str, body: &str| {
            std::sync::Arc::new(RoutineInfo {
                name: name.into(),
                kind: RoutineKind::Function,
                body: body.into(),
                ..Default::default()
            })
        };
        let left = schema_of(vec![table("keep", &[("a", "integer")])]);
        let mut right = schema_of(vec![
            table("keep", &[("a", "integer")]),
            view("aa", "SELECT zz(a) AS q FROM keep"),
            view("ab", "SELECT yy() AS n"),
        ]);
        right.routines = vec![func("zz", "x + 1"), func("yy", "SELECT count(*) FROM aa")];
        let c = SchemaComparison::of(&left, &right, SqlDialect::Postgres);
        let order: Vec<String> = keys(&c)
            .into_iter()
            .filter(|k| !k.contains("keep"))
            .collect();
        let at = |k: &str| {
            order
                .iter()
                .position(|o| o.contains(k))
                .unwrap_or_else(|| panic!("{k} in {order:?}"))
        };
        assert!(at(":zz") < at(":aa"), "{order:?}");
        assert!(at(":aa") < at(":yy"), "{order:?}");
    }

    /// **A MariaDB sequence is not a table, and the plan must not offer one.**
    ///
    /// MariaDB's catalogue reports `CREATE SEQUENCE sq1` as a base table whose
    /// columns are its counter state — `next_not_cached_value`, `minimum_value`
    /// and the rest. `table_key` asked `is_view`, which has only two answers, so
    /// the sequence fell on the "not a view, therefore an ordinary table" side:
    /// keyed `t:`, diffed as a table, and the plan emitted
    /// `CREATE TABLE sq1 (next_not_cached_value bigint, …)`. Applying that
    /// creates an ordinary table on the target, where `NEXTVAL(sq1)` fails with
    /// *'db.sq1' is not a SEQUENCE* and a later real `CREATE SEQUENCE sq1` is
    /// refused for the name — and nothing was in `omitted`, so the user was told
    /// the object had been migrated. The reverse direction emitted
    /// `DROP TABLE sq1`.
    ///
    /// The contradiction was on screen the whole time: the right-hand DDL pane
    /// is built from `TableInfo::create_ddl`, which *does* ask the shape, and
    /// says the object cannot be restated.
    /// **A sequence whose definition was read is not disclosed as unread.**
    /// The pane beside the note shows its `CREATE SEQUENCE` now, so the note
    /// says what is true: this comparison writes no statement for one.
    #[test]
    fn a_read_sequence_is_disclosed_as_unplanned_not_unread() {
        let seq = TableInfo {
            name: "sq1".to_string(),
            is_sequence: true,
            sequence: Some(crate::schema::SequenceDef {
                options: "start with 1 nocache nocycle ENGINE=InnoDB".to_string(),
                next: None,
            }),
            ..Default::default()
        };
        let c = mysql(schema_of(vec![]), schema_of(vec![seq]));
        let note = find(&c, "sequence:sq1").omission_note();
        assert!(!note.contains("could not be read"), "{note}");
        assert!(note.contains("SHOW CREATE SEQUENCE"), "{note}");
    }

    /// **Two sequences differing in their options are `Differing`, and
    /// disclosed** — not `Same` because the empty set the comparison plans for
    /// a sequence reads as nothing to do. The counter (`next`) is state, not
    /// the definition, and does not make a pair differ; a pair whose
    /// definition was not read on one side cannot be vouched for.
    #[test]
    fn two_sequences_are_compared_by_their_definitions() {
        let seq = |options: Option<&str>, next: &str| TableInfo {
            name: "sq1".to_string(),
            is_sequence: true,
            sequence: options.map(|o| crate::schema::SequenceDef {
                options: o.to_string(),
                next: Some(next.to_string()),
            }),
            ..Default::default()
        };
        let a = "start with 1 minvalue 1 maxvalue 9223372036854775806 increment by 1 \
                 cache 1000 nocycle ENGINE=InnoDB";
        let b = "start with 1 minvalue 1 maxvalue 9223372036854775806 increment by 5 \
                 cache 1000 nocycle ENGINE=InnoDB";

        let c = mysql(
            schema_of(vec![seq(Some(a), "1")]),
            schema_of(vec![seq(Some(b), "1")]),
        );
        let e = find(&c, "sequence:sq1");
        assert_eq!(e.status, ObjectStatus::Differing);
        assert!(!e.uncertain);
        let plan = c.plan(|_| true);
        assert!(plan.emit().is_empty(), "{:?}", plan.emit());
        assert!(
            plan.omitted()
                .iter()
                .any(|o| o.contains("sq1") && o.contains("SHOW CREATE SEQUENCE")),
            "{:?}",
            plan.omitted()
        );

        // Only the counter differs: the same sequence.
        let c = mysql(
            schema_of(vec![seq(Some(a), "1")]),
            schema_of(vec![seq(Some(a), "2001")]),
        );
        let e = find(&c, "sequence:sq1");
        assert_eq!(e.status, ObjectStatus::Same);
        assert!(!e.uncertain);

        // One side unread: no difference can be named, nor a match vouched for.
        let c = mysql(
            schema_of(vec![seq(None, "1")]),
            schema_of(vec![seq(Some(a), "1")]),
        );
        assert!(find(&c, "sequence:sq1").uncertain);
    }

    #[test]
    fn a_sequence_is_not_offered_as_a_table() {
        let seq = |name: &str| TableInfo {
            name: name.to_string(),
            is_sequence: true,
            columns: vec![
                col("next_not_cached_value", "bigint"),
                col("minimum_value", "bigint"),
            ],
            ..Default::default()
        };
        // Only on the right: a create.
        let c = mysql(schema_of(vec![]), schema_of(vec![seq("sq1")]));
        let plan = c.plan(|_| true);
        let sql = plan.emit().join("\n");
        assert!(
            !sql.contains("CREATE TABLE"),
            "a sequence was offered as a table:\n{sql}"
        );
        assert!(
            plan.omitted().iter().any(|o| o.contains("sq1")),
            "the object was dropped from the plan silently: {:?}",
            plan.omitted()
        );
        assert_eq!(find(&c, "sequence:sq1").kind, CompareKind::Sequence);

        // Only on the left: no `DROP TABLE` either.
        let c = mysql(schema_of(vec![seq("sq1")]), schema_of(vec![]));
        let plan = c.plan(|_| true);
        let sql = plan.emit().join("\n");
        assert!(!sql.contains("DROP TABLE"), "{sql}");
        assert!(plan.omitted().iter().any(|o| o.contains("sq1")));

        // A sequence and a table of the same name are two objects, not one
        // that changed kind — the reason the shape is part of the key.
        let c = mysql(
            schema_of(vec![seq("sq1")]),
            schema_of(vec![table("sq1", &[("id", "int")])]),
        );
        assert!(
            keys(&c).contains(&"sequence:sq1".to_string())
                && keys(&c).contains(&"table:sq1".to_string()),
            "{:?}",
            keys(&c)
        );
    }

    /// **A PostgreSQL foreign table is not planned as a table** — the model
    /// holds its columns and not its server or options, so a create would make
    /// an empty local table under its name and a drop is `DROP TABLE`, which
    /// the server refuses on one. Disclosed through `omitted`, as a sequence is.
    #[test]
    fn a_foreign_table_is_disclosed_not_planned() {
        let ft = TableInfo {
            name: "ft".to_string(),
            schema: Some("public".to_string()),
            is_foreign: true,
            columns: vec![col("a", "integer")],
            ..Default::default()
        };
        let pg = |l: DbSchema, r: DbSchema| SchemaComparison::of(&l, &r, SqlDialect::Postgres);
        for (left, right) in [
            (schema_of(vec![]), schema_of(vec![ft.clone()])),
            (schema_of(vec![ft.clone()]), schema_of(vec![])),
        ] {
            let plan = pg(left, right).plan(|_| true);
            let sql = plan.emit().join("\n");
            assert!(!sql.contains("TABLE"), "{sql}");
            assert!(
                plan.omitted().iter().any(|o| o.contains("ft")),
                "{:?}",
                plan.omitted()
            );
        }
    }

    /// `events`, partitioned by `at`, and its partition `a_2024`, named to sort before it.
    fn partitioned_events() -> (TableInfo, TableInfo) {
        use crate::schema::{Partition, PartitionOf, Partitioning};
        let bound = "FOR VALUES FROM ('2024-01-01') TO ('2025-01-01')";
        let parent = TableInfo {
            name: "events".to_string(),
            schema: Some("public".to_string()),
            columns: vec![col("id", "integer"), col("at", "date")],
            partitioning: Some(Partitioning {
                key: "RANGE (at)".into(),
                partitions: vec![Partition {
                    name: "a_2024".into(),
                    schema: Some("public".into()),
                    bound: bound.into(),
                }],
                subpartition: None,
            }),
            ..Default::default()
        };
        let child = TableInfo {
            name: "a_2024".to_string(),
            schema: Some("public".to_string()),
            columns: parent.columns.clone(),
            partition_of: Some(PartitionOf {
                schema: Some("public".into()),
                parent: "events".into(),
                bound: bound.into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        (parent, child)
    }

    /// **A partitioned table the target lacks is created partitioned**, and
    /// its partition `PARTITION OF` it after it — through the one table
    /// emitter, not a second spelling.
    #[test]
    fn a_missing_partitioned_table_is_created_with_its_partitions() {
        let (parent, child) = partitioned_events();
        let plan = SchemaComparison::of(
            &schema_of(vec![]),
            &schema_of(vec![child, parent]),
            SqlDialect::Postgres,
        )
        .plan(|_| true);
        let sql = plan.emit().join("\n");
        let by = sql.find(") PARTITION BY RANGE (at);").expect(&sql);
        let of = sql
            .find(
                "CREATE TABLE \"public\".\"a_2024\" PARTITION OF \"public\".\"events\" \
                 FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');",
            )
            .expect(&sql);
        assert!(by < of, "the parent first: {sql}");
    }

    /// **On MySQL the partitions are the table's**, so a missing one is
    /// created with every partition declared, and a changed list — a
    /// partition added, a bound moved — is a difference held back, the key
    /// alone being the same.
    #[test]
    fn a_mysql_tables_partitions_are_created_and_compared_with_it() {
        use crate::schema::{Partition, Partitioning};
        let part = |name: &str, bound: &str| Partition {
            name: name.into(),
            schema: None,
            bound: bound.into(),
        };
        let t = TableInfo {
            name: "r".to_string(),
            columns: vec![col("y", "int")],
            engine: Some("InnoDB".into()),
            partitioning: Some(Partitioning {
                key: "RANGE (`y`)".into(),
                partitions: vec![part("p0", "VALUES LESS THAN (10)")],
                subpartition: None,
            }),
            ..Default::default()
        };
        let my = |l: Vec<TableInfo>, r: Vec<TableInfo>| {
            SchemaComparison::of(&schema_of(l), &schema_of(r), SqlDialect::MySql)
        };
        let sql = my(vec![], vec![t.clone()]).plan(|_| true).emit().join("\n");
        assert!(
            sql.contains(
                ") ENGINE=InnoDB PARTITION BY RANGE (`y`)\n(PARTITION `p0` VALUES LESS THAN (10));"
            ),
            "{sql}"
        );
        let mut more = t.clone();
        more.partitioning
            .as_mut()
            .unwrap()
            .partitions
            .push(part("pmax", "VALUES LESS THAN MAXVALUE"));
        let plan = my(vec![t], vec![more]).plan(|_| true);
        assert!(
            plan.omitted()
                .iter()
                .any(|o| o.contains("partitioning differs")),
            "{:?}",
            plan.omitted()
        );
    }

    /// **A partitioned SQL Server table the target lacks is held back**: no
    /// `CREATE TABLE` here restates its partition scheme, and created plain
    /// it would read as done.
    #[test]
    fn a_missing_partitioned_sql_server_table_is_held_back_not_created_plain() {
        let t = TableInfo {
            name: "orders".to_string(),
            schema: Some("dbo".to_string()),
            columns: vec![col("at", "date")],
            partitioning: Some(crate::schema::Partitioning {
                key: "RANGE RIGHT ([at]) ON [ps_year]".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let plan = SchemaComparison::of(&schema_of(vec![]), &schema_of(vec![t]), SqlDialect::MsSql)
            .plan(|_| true);
        let sql = plan.emit().join("\n");
        assert!(!sql.contains("CREATE TABLE"), "{sql}");
        assert!(!sql.contains("PARTITION"), "{sql}");
        assert!(
            plan.omitted()
                .iter()
                .any(|o| o.contains("partition scheme")),
            "{:?}",
            plan.omitted()
        );
    }

    /// A table partitioned differently on the two sides is held back and
    /// said, not planned as the same table nor as an `ALTER` no server takes.
    #[test]
    fn a_change_of_partitioning_is_held_back() {
        let (parent, child) = partitioned_events();
        let mut other = parent.clone();
        other.partitioning.as_mut().unwrap().key = "LIST (id)".into();
        let mut moved = child.clone();
        moved.partition_of.as_mut().unwrap().bound = "DEFAULT".into();
        let cmp = SchemaComparison::of(
            &schema_of(vec![parent, child]),
            &schema_of(vec![other, moved]),
            SqlDialect::Postgres,
        );
        let plan = cmp.plan(|_| true);
        for name in ["events", "a_2024"] {
            assert!(
                plan.omitted()
                    .iter()
                    .any(|o| o.contains(name) && o.contains("partitioning differs")),
                "{name}: {:?}",
                plan.omitted()
            );
        }
        assert!(!plan.emit().join("\n").contains("ALTER"));
    }

    /// **A partition takes its columns from its parent**: a column added to
    /// the partitioned table is added once, to it — PostgreSQL refuses `ADD
    /// COLUMN` on a partition ("cannot add column to a partition"), which
    /// failed the whole plan.
    #[test]
    fn a_column_added_to_a_partitioned_table_is_not_restated_on_its_partitions() {
        let (parent, child) = partitioned_events();
        let (mut wider, mut wider_child) = (parent.clone(), child.clone());
        wider.columns.push(col("note", "text"));
        wider_child.columns.push(col("note", "text"));
        let sql = SchemaComparison::of(
            &schema_of(vec![parent, child]),
            &schema_of(vec![wider, wider_child]),
            SqlDialect::Postgres,
        )
        .plan(|_| true)
        .emit()
        .join("\n");
        assert_eq!(sql.matches("ADD COLUMN").count(), 1, "{sql}");
        assert!(!sql.contains("a_2024"), "{sql}");
    }

    /// **An index made on the parent is cloned onto each partition by the
    /// server**, so the clone is not created a second time
    /// ("relation … already exists").
    #[test]
    fn an_index_added_to_a_partitioned_table_is_not_restated_on_its_partitions() {
        let (parent, child) = partitioned_events();
        let index = |name: &str, inherited: bool| crate::schema::IndexInfo {
            name: name.to_string(),
            columns: vec![crate::schema::IndexColumn::plain("at")],
            inherited,
            ..Default::default()
        };
        let (mut indexed, mut indexed_child) = (parent.clone(), child.clone());
        indexed.indexes.push(index("events_at_idx", false));
        indexed_child.indexes.push(index("a_2024_at_idx", true));
        let sql = SchemaComparison::of(
            &schema_of(vec![parent, child]),
            &schema_of(vec![indexed, indexed_child]),
            SqlDialect::Postgres,
        )
        .plan(|_| true)
        .emit()
        .join("\n");
        assert_eq!(sql.matches("CREATE INDEX").count(), 1, "{sql}");
        assert!(!sql.contains("a_2024_at_idx"), "{sql}");
    }

    /// **A key onto a partitioned table is cloned onto each partition**, on the
    /// referencing table: a new partition brings its clone with it, so the
    /// plan does not add one beside it ("constraint … already exists").
    #[test]
    fn a_new_partitions_cloned_key_is_not_restated() {
        use crate::schema::PartitionOf;
        let (parent, child) = partitioned_events();
        let mut newer = child.clone();
        newer.name = "b_2025".into();
        newer.partition_of = Some(PartitionOf {
            schema: Some("public".into()),
            parent: "events".into(),
            bound: "FOR VALUES FROM ('2025-01-01') TO ('2026-01-01')".into(),
            ..Default::default()
        });
        let key = |name: &str, to: &str, inherited: bool| ForeignKeyInfo {
            name: name.to_string(),
            columns: vec!["event_id".to_string()],
            ref_schema: Some("public".to_string()),
            ref_table: to.to_string(),
            ref_columns: vec!["id".to_string()],
            inherited,
            ..Default::default()
        };
        let orders = |keys: Vec<ForeignKeyInfo>| TableInfo {
            name: "orders".to_string(),
            schema: Some("public".to_string()),
            columns: vec![col("id", "integer"), col("event_id", "integer")],
            foreign_keys: keys,
            ..Default::default()
        };
        let before = orders(vec![
            key("orders_event_id_fkey", "events", false),
            key("orders_event_id_fkey1", "a_2024", true),
        ]);
        let mut after = before.clone();
        after
            .foreign_keys
            .push(key("orders_event_id_fkey2", "b_2025", true));
        let sql = SchemaComparison::of(
            &schema_of(vec![parent.clone(), child.clone(), before]),
            &schema_of(vec![parent, child, newer, after]),
            SqlDialect::Postgres,
        )
        .plan(|_| true)
        .emit()
        .join("\n");
        assert!(sql.contains("PARTITION OF"), "{sql}");
        assert!(!sql.contains("ADD CONSTRAINT"), "{sql}");
        assert!(!sql.contains("orders"), "{sql}");
    }

    /// **A partitioned table held back holds its partitions back with it**,
    /// on either side. Planned on their own they were created `PARTITION OF` a
    /// table the target holds plain — which the server refuses — or, the other
    /// way round, dropped with every row of the table the note said was being
    /// left alone.
    #[test]
    fn a_held_back_partitioned_table_holds_back_its_partitions() {
        let (parent, child) = partitioned_events();
        let plain = TableInfo {
            partitioning: None,
            ..parent.clone()
        };
        // The source partitioned, the target plain: nothing created `OF` it.
        let plan = SchemaComparison::of(
            &schema_of(vec![plain.clone()]),
            &schema_of(vec![parent.clone(), child.clone()]),
            SqlDialect::Postgres,
        )
        .plan(|_| true);
        let sql = plan.emit().join("\n");
        assert!(!sql.contains("PARTITION OF"), "{sql}");
        assert!(!sql.contains("a_2024"), "{sql}");
        assert!(
            plan.omitted().iter().any(|o| o.contains("a_2024")),
            "{:?}",
            plan.omitted()
        );
        // The target partitioned, the source plain: nothing dropped.
        let plan = SchemaComparison::of(
            &schema_of(vec![parent, child]),
            &schema_of(vec![plain]),
            SqlDialect::Postgres,
        )
        .plan(|_| true);
        let sql = plan.emit().join("\n");
        assert!(!sql.contains("DROP"), "{sql}");
        assert!(
            plan.omitted().iter().any(|o| o.contains("a_2024")),
            "{:?}",
            plan.omitted()
        );
    }

    /// **A partition's own default and `NOT NULL` are compared** (S1.3-L1-01):
    /// PostgreSQL lets a partition keep either of its own (measured on 16), and
    /// clearing a partition's columns wholesale — so a column added to the
    /// parent was not restated on it — made such a difference `Same` and
    /// never planned. Only the column set and types are the parent's.
    #[test]
    fn a_partitions_own_default_is_compared_and_planned() {
        let (parent, child) = partitioned_events();
        let mut own = child.clone();
        own.columns[1].default = Some("'2024-01-01'".into());
        let cmp = SchemaComparison::of(
            &schema_of(vec![parent.clone(), child.clone()]),
            &schema_of(vec![parent.clone(), own]),
            SqlDialect::Postgres,
        );
        let e = cmp
            .entries
            .iter()
            .find(|e| e.name == "a_2024")
            .expect("the partition");
        assert_eq!(e.status, ObjectStatus::Differing, "{e:?}");
        let sql = cmp.plan(|_| true).emit().join("\n");
        assert!(
            sql.contains("a_2024") && sql.contains("SET DEFAULT"),
            "{sql}"
        );
        assert!(!sql.contains("ADD COLUMN"), "{sql}");

        // A column the parent gains is still the parent's alone.
        let mut wider = parent.clone();
        wider.columns.push(col("note", "text"));
        let mut wider_child = child.clone();
        wider_child.columns.push(col("note", "text"));
        let sql = SchemaComparison::of(
            &schema_of(vec![parent, child]),
            &schema_of(vec![wider, wider_child]),
            SqlDialect::Postgres,
        )
        .plan(|_| true)
        .emit()
        .join("\n");
        assert_eq!(sql.matches("ADD COLUMN").count(), 1, "{sql}");
        assert!(!sql.contains("\"a_2024\" ADD"), "{sql}");

        // Nor is a type the parent changes restated on the partition.
        let (parent, child) = partitioned_events();
        let mut retyped = parent.clone();
        retyped.columns[0].type_name = "bigint".into();
        let mut retyped_child = child.clone();
        retyped_child.columns[0].type_name = "bigint".into();
        let sql = SchemaComparison::of(
            &schema_of(vec![parent, child]),
            &schema_of(vec![retyped, retyped_child]),
            SqlDialect::Postgres,
        )
        .plan(|_| true)
        .emit()
        .join("\n");
        assert!(!sql.contains("\"a_2024\""), "{sql}");
    }

    /// **The hold reaches a sub-partition through a partition that compares
    /// `Same`** (S1.3-L1-02): `events` is held (its key differs), `a_2024`
    /// keeps its bound and key so it is `Same`, and the hold stopped there —
    /// so the target's `a_2024_h1` was dropped with its rows, under a note
    /// saying the table was left to recreate by hand.
    #[test]
    fn a_hold_reaches_a_sub_partition_below_a_same_partition() {
        use crate::schema::{Partition, PartitionOf, Partitioning};
        let (mut parent, mut child) = partitioned_events();
        child.partitioning = Some(Partitioning {
            key: "HASH (id)".into(),
            partitions: Vec::new(),
            subpartition: None,
        });
        let columns = child.columns.clone();
        let sub = |n: &str, r: u32| TableInfo {
            name: n.to_string(),
            schema: Some("public".to_string()),
            columns: columns.clone(),
            partition_of: Some(PartitionOf {
                schema: Some("public".into()),
                parent: "a_2024".into(),
                bound: format!("FOR VALUES WITH (MODULUS 2, REMAINDER {r})"),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut target_child = child.clone();
        if let Some(p) = target_child.partitioning.as_mut() {
            p.partitions = ["a_2024_h0", "a_2024_h1"]
                .iter()
                .map(|n| Partition {
                    name: (*n).into(),
                    schema: Some("public".into()),
                    bound: String::new(),
                })
                .collect();
        }
        let target = schema_of(vec![
            parent.clone(),
            target_child,
            sub("a_2024_h0", 0),
            sub("a_2024_h1", 1),
        ]);
        if let Some(p) = parent.partitioning.as_mut() {
            p.key = "RANGE (created)".into();
        }
        if let Some(p) = child.partitioning.as_mut() {
            p.partitions = vec![Partition {
                name: "a_2024_h0".into(),
                schema: Some("public".into()),
                bound: String::new(),
            }];
        }
        let source = schema_of(vec![parent, child, sub("a_2024_h0", 0)]);
        let plan = SchemaComparison::of(&target, &source, SqlDialect::Postgres).plan(|_| true);
        let sql = plan.emit().join("\n");
        assert!(!sql.contains("DROP TABLE"), "{sql}");
        assert!(
            plan.omitted().iter().any(|o| o.contains("a_2024_h1")),
            "{:?}",
            plan.omitted()
        );
        // And the other way round: nothing created under the held table.
        let plan = SchemaComparison::of(&source, &target, SqlDialect::Postgres).plan(|_| true);
        let sql = plan.emit().join("\n");
        assert!(!sql.contains("a_2024_h1"), "{sql}");
    }

    /// **A `Same` row can still have two different texts under it.** On SQLite
    /// `create_ddl` returns `sqlite_master.sql` verbatim — a deliberate fidelity
    /// decision — while `status` comes from the structured differ over the
    /// model, so two tables the differ calls identical can carry different
    /// whitespace, quoting or clause order. Every one of those draws as a
    /// red-and-green change under a row labelled identical, which is a
    /// contradiction the reader cannot resolve.
    #[test]
    fn a_same_entry_can_still_hold_two_different_texts_on_sqlite() {
        let side = |sql: &str| TableInfo {
            name: "city".to_string(),
            columns: vec![col("id", "int")],
            create_sql: Some(sql.to_string()),
            ..Default::default()
        };
        let c = SchemaComparison::of(
            &schema_of(vec![side("CREATE TABLE city (id int)")]),
            &schema_of(vec![side(
                "CREATE TABLE \"city\" (
  id int
)",
            )]),
            SqlDialect::Sqlite,
        );
        let e = find(&c, "table:city");
        assert_eq!(e.status, ObjectStatus::Same, "the model says they agree");
        assert_ne!(e.left_ddl, e.right_ddl, "and the stored text does not");
        assert!(e.text_differs_though_same());
    }

    /// A table with one named foreign key, for the rename cases below.
    fn child(name: &str, fk: &str, parent: &str) -> TableInfo {
        TableInfo {
            foreign_keys: vec![ForeignKeyInfo {
                name: fk.to_string(),
                columns: vec!["customer_id".to_string()],
                ref_table: parent.to_string(),
                ref_columns: vec!["id".to_string()],
                ..Default::default()
            }],
            ..table(name, &[("id", "int"), ("customer_id", "int")])
        }
    }

    fn at(sql: &str, needle: &str) -> usize {
        sql.find(needle)
            .unwrap_or_else(|| panic!("no {needle} in:\n{sql}"))
    }

    /// **A rename is a drop plus a create, and they share their inside names.**
    /// `RENAME TABLE orders TO orders_old` leaves `fk_orders_customer` on
    /// `orders_old`; the right side still has it on `orders`. The phases put
    /// every `CREATE TABLE` ahead of every `DROP TABLE`, so the create was
    /// emitted while the dropped table still held the name — `ERROR 1826` on
    /// MySQL, `relation … already exists` on PostgreSQL, and no DDL rollback to
    /// undo the statements before it.
    ///
    /// Asserted over the **emitted script**, which is the composition `phase` →
    /// `plan` → `emit`; the existing ordering tests all stop at `phase`, which
    /// is why the order they pin is the one that fails here.
    #[test]
    fn a_renamed_tables_drop_runs_before_the_create_that_needs_its_name() {
        let c = mysql(
            schema_of(vec![
                table("customers", &[("id", "int")]),
                child("orders_old", "fk_orders_customer", "customers"),
            ]),
            schema_of(vec![
                table("customers", &[("id", "int")]),
                child("orders", "fk_orders_customer", "customers"),
            ]),
        );
        let sql = c.plan(|_| true).emit().join("\n");
        assert!(
            at(&sql, "DROP TABLE") < at(&sql, "CREATE TABLE"),
            "the create is still first:\n{sql}"
        );
        // Settled by the order, so nothing is disclosed above Apply.
        assert!(c.plan(|_| true).clashes.is_empty());
    }

    /// The same shape on PostgreSQL, where it needs no foreign key at all: an
    /// index name is unique per namespace and a rename does not touch
    /// `orders_pkey`.
    #[test]
    fn a_postgres_rename_clashes_on_the_index_name_too() {
        let indexed = |name: &str| TableInfo {
            indexes: vec![crate::schema::IndexInfo {
                name: "orders_pkey".to_string(),
                unique: true,
                ..Default::default()
            }],
            ..table(name, &[("id", "int")])
        };
        let c = SchemaComparison::of(
            &schema_of(vec![indexed("orders_old")]),
            &schema_of(vec![indexed("orders")]),
            SqlDialect::Postgres,
        );
        let sql = c.plan(|_| true).emit().join("\n");
        assert!(
            at(&sql, "DROP TABLE") < at(&sql, "CREATE TABLE"),
            "the create is still first:\n{sql}"
        );
    }

    /// **And the pull is refused where it would trade one refusal for another.**
    /// If something on the left still references the table being dropped, that
    /// referencing table has to come off first — which is at or after the phase
    /// the pull moves in front of. So the order is left alone and the clash is
    /// said out loud, which is the call `cycles` already makes.
    #[test]
    fn a_referenced_table_is_not_pulled_ahead_but_is_disclosed() {
        let plan = referenced_rename().plan(|_| true);
        let sql = plan.emit().join("\n");
        assert!(
            at(&sql, "CREATE TABLE") < at(&sql, "DROP TABLE `orders_old`"),
            "the drop was pulled ahead of a table that still points at it:\n{sql}"
        );
        let said = plan.destructive().join(" ");
        assert!(said.contains("fk_orders_customer"), "{said}");
        assert!(said.contains("orders_old"), "{said}");
    }

    /// Left renames `orders` to `orders_old` and `shipments` still points at
    /// the renamed table, so the drop cannot be pulled ahead of the create that
    /// needs its constraint name.
    fn referenced_rename() -> SchemaComparison {
        mysql(
            schema_of(vec![
                table("customers", &[("id", "int")]),
                child("orders_old", "fk_orders_customer", "customers"),
                child("shipments", "fk_ship_orders", "orders_old"),
            ]),
            schema_of(vec![
                table("customers", &[("id", "int")]),
                child("orders", "fk_orders_customer", "customers"),
            ]),
        )
    }

    /// A clash between two objects the user did not tick is not this plan's
    /// problem, and a warning about statements that are not in the script is
    /// noise the reader cannot act on.
    ///
    /// **The *create* is what the clash is about.** Unticking it removes the
    /// statement that would be refused, so there is nothing left to say.
    /// Unticking the **drop** does not: the name is still held by a table this
    /// plan no longer touches, so the create is refused exactly as before — and
    /// that direction used to be silent, because the filter required both keys.
    #[test]
    fn a_clash_outside_the_ticked_set_is_not_reported() {
        let c = referenced_rename();
        assert!(!c.plan(|_| true).clashes.is_empty(), "the fixture clashes");
        assert!(c.plan(|e| e.key() != "table:orders").clashes.is_empty());
        assert!(
            !c.plan(|e| e.key() != "table:orders_old").clashes.is_empty(),
            "the create is still in the plan and is still refused"
        );
    }

    /// **A clash the reordering settled is settled only while the drop is in the
    /// plan.**
    ///
    /// `resolved` is computed once in `SchemaComparison::of`, from the whole
    /// schema — `include` is not known until `plan()` — so a clash the pull had
    /// fixed stayed fixed however the ticks fell. Untick the drop, which is an
    /// ordinary thing to do ("create the new table, I'll drop the old one
    /// later"), and the `CREATE TABLE orders … CONSTRAINT fk_orders_customer`
    /// goes out with `orders_old` still holding that name: ERROR 1826, one
    /// statement among many, on an engine with no DDL rollback — the exact
    /// failure the clash detector exists to end — with nothing above Apply.
    #[test]
    fn a_resolved_clash_is_disclosed_when_its_drop_is_not_ticked() {
        let c = mysql(
            schema_of(vec![
                table("customers", &[("id", "int")]),
                child("orders_old", "fk_orders_customer", "customers"),
            ]),
            schema_of(vec![
                table("customers", &[("id", "int")]),
                child("orders", "fk_orders_customer", "customers"),
            ]),
        );
        // With both ticked the pull settles it and nothing is said.
        assert!(c.plan(|_| true).clashes.is_empty());
        // With the drop unticked it is not settled, and the plan says so.
        let plan = c.plan(|e| e.key() != "table:orders_old");
        assert!(
            plan.clashes
                .iter()
                .any(|n| n.message().contains("fk_orders_customer")),
            "the refused CREATE is back with nothing said: {:?}",
            plan.clashes
        );
        assert!(
            plan.clashes
                .iter()
                .any(|n| n.message().contains("does not drop it")),
            "the sentence gives the wrong reason: {:?}",
            plan.clashes
        );
    }

    /// **Every shared name, not the first.** Two tables sharing three
    /// constraint names produced one sentence naming one of them — chosen
    /// alphabetically by a `BTreeSet` intersection, while the server refuses on
    /// whichever it meets first. The user renames that one and meets the next.
    #[test]
    fn a_clash_names_every_identifier_the_two_tables_share() {
        let three = |name: &str| {
            let mut t = child(name, "fk_a", "customers");
            t.foreign_keys.push(crate::schema::ForeignKeyInfo {
                name: "fk_b".to_string(),
                columns: vec!["customer_id".to_string()],
                ref_table: "customers".to_string(),
                ref_columns: vec!["id".to_string()],
                ..Default::default()
            });
            t.foreign_keys.push(crate::schema::ForeignKeyInfo {
                name: "fk_c".to_string(),
                columns: vec!["customer_id".to_string()],
                ref_table: "customers".to_string(),
                ref_columns: vec!["id".to_string()],
                ..Default::default()
            });
            t
        };
        let c = mysql(
            schema_of(vec![
                table("customers", &[("id", "int")]),
                three("orders_old"),
                child("shipments", "fk_ship_orders", "orders_old"),
            ]),
            schema_of(vec![table("customers", &[("id", "int")]), three("orders")]),
        );
        let plan = c.plan(|_| true);
        let note = plan.destructive().join(" ");
        for n in ["fk_a", "fk_b", "fk_c"] {
            assert!(note.contains(n), "{n} is not named: {note}");
        }
    }

    /// **A `Differing` table can acquire a name from somewhere else**, and the
    /// rationale for leaving it out did not cover that.
    ///
    /// *"A `Differing` table keeps its identity, so its constraint names are the
    /// same table's and the `ALTER` path already drops and re-adds each one in
    /// the right order"* — true of a name the table already had. Here `orders`
    /// gains `fk_cust` while `archive` still holds it, and the `ALTER` sits in
    /// the phase that runs **before** every drop: ERROR 1826, with whatever ran
    /// before it left in place.
    #[test]
    fn an_alter_that_claims_a_dropped_tables_constraint_name_is_ordered_or_disclosed() {
        let plain = |name: &str| table(name, &[("id", "int"), ("customer_id", "int")]);
        let left = || {
            schema_of(vec![
                table("customers", &[("id", "int")]),
                child("archive", "fk_cust", "customers"),
                plain("orders"),
            ])
        };
        let right = || {
            schema_of(vec![
                table("customers", &[("id", "int")]),
                child("orders", "fk_cust", "customers"),
            ])
        };
        // Nothing references `archive`, so the drop is pulled ahead of the
        // `ALTER` that needs the name.
        let c = mysql(left(), right());
        let sql = c.plan(|_| true).emit().join("\n");
        assert!(
            at(&sql, "DROP TABLE `archive`") < at(&sql, "ADD CONSTRAINT `fk_cust`"),
            "the ALTER still runs while `archive` holds the name:\n{sql}"
        );

        // …and when something does reference it, no order works and the plan
        // says so instead.
        let mut blocked = left();
        blocked
            .tables
            .push(child("shipments", "fk_ship", "archive"));
        let c = mysql(blocked, right());
        let plan = c.plan(|_| true);
        assert!(
            plan.clashes.iter().any(|n| n.message().contains("fk_cust")),
            "nothing disclosed: {:?}",
            plan.clashes
        );
    }

    /// **A `Differing` table keeping its *own* names raises nothing** — which is
    /// the half the original rationale had right, and the widening must not
    /// break it.
    #[test]
    fn a_differing_table_that_keeps_its_own_constraint_names_clashes_with_nothing() {
        let left = schema_of(vec![
            table("customers", &[("id", "int")]),
            child("orders", "fk_cust", "customers"),
            table("gone", &[("id", "int")]),
        ]);
        let mut right_orders = child("orders", "fk_cust", "customers");
        right_orders.columns.push(crate::schema::ColumnInfo {
            name: "added".to_string(),
            type_name: "int".to_string(),
            ..Default::default()
        });
        let right = schema_of(vec![table("customers", &[("id", "int")]), right_orders]);
        let c = mysql(left, right);
        assert_eq!(find(&c, "table:orders").status, ObjectStatus::Differing);
        assert!(
            c.plan(|_| true).clashes.is_empty(),
            "{:?}",
            c.plan(|_| true).clashes
        );
    }

    /// **PostgreSQL scopes only what creates a relation**, so a shared `CHECK`
    /// or foreign-key name is not a clash there — and the plan must not be
    /// reordered on the strength of one.
    ///
    /// Measured on PostgreSQL 16.15: two tables in one schema with the same
    /// `CHECK` name and two with the same foreign-key name are both accepted;
    /// two with the same `UNIQUE` name give *relation "uq_x" already exists*.
    #[test]
    fn a_postgres_check_name_shared_between_two_tables_is_not_a_clash() {
        let checked = |name: &str| TableInfo {
            check_constraints: vec![crate::schema::CheckInfo {
                name: "ck_total".to_string(),
                expression: "total >= 0".to_string(),
                ..Default::default()
            }],
            ..table(name, &[("id", "int"), ("total", "int")])
        };
        let c = SchemaComparison::of(
            &schema_of(vec![checked("orders_old")]),
            &schema_of(vec![checked("orders")]),
            SqlDialect::Postgres,
        );
        assert!(
            c.plan(|_| true).clashes.is_empty(),
            "{:?}",
            c.plan(|_| true).clashes
        );
        // And the plan is not reordered on the strength of it: a create that
        // fails for an unrelated reason must not have taken the old table with
        // it first.
        let sql = c.plan(|_| true).emit().join("\n");
        assert!(
            at(&sql, "CREATE TABLE") < at(&sql, "DROP TABLE"),
            "the drop was pulled ahead for a name PostgreSQL does not scope:\n{sql}"
        );
    }

    /// **MySQL 8 scopes a `CHECK` name to the database and MariaDB does not**,
    /// so the answer is the server's flavour rather than the dialect.
    ///
    /// Measured: MySQL 8.4.11 refuses the second table with *ERROR 3822
    /// Duplicate check constraint name*; MariaDB 10.11.14 accepts it.
    #[test]
    fn a_mysql_check_name_clashes_where_mariadb_lets_it_stand() {
        let checked = |name: &str| TableInfo {
            check_constraints: vec![crate::schema::CheckInfo {
                name: "ck_total".to_string(),
                expression: "total >= 0".to_string(),
                ..Default::default()
            }],
            ..table(name, &[("id", "int"), ("total", "int")])
        };
        let compare = |flavour| {
            let mut left = schema_of(vec![checked("orders_old")]);
            left.flavour = flavour;
            SchemaComparison::of(
                &left,
                &schema_of(vec![checked("orders")]),
                SqlDialect::MySql,
            )
        };
        // MySQL: the drop is pulled ahead, because the create would be refused.
        let my = compare(crate::schema::ServerFlavour::MySql);
        let sql = my.plan(|_| true).emit().join("\n");
        assert!(
            at(&sql, "DROP TABLE") < at(&sql, "CREATE TABLE"),
            "MySQL refuses a duplicate check name (3822) and the order ignores it:\n{sql}"
        );
        // MariaDB: nothing to reorder.
        let maria = compare(crate::schema::ServerFlavour::MariaDb);
        let sql = maria.plan(|_| true).emit().join("\n");
        assert!(
            at(&sql, "CREATE TABLE") < at(&sql, "DROP TABLE"),
            "MariaDB scopes a check name per table; the plan was reordered anyway:\n{sql}"
        );
    }

    /// The per-engine scope, which is what decides whether two tables can hold
    /// one name at all. **Every line measured on the live tier**, by creating
    /// two tables in one database that share the name:
    ///
    /// | | FK name | `CHECK` name | index name |
    /// | --- | --- | --- | --- |
    /// | MySQL 8.4.11 | refused (1826) | **refused (3822)** | per table |
    /// | MariaDB 10.11.14 | refused (1005/121) | **accepted** | per table |
    /// | PostgreSQL 16.15 | accepted | accepted | refused |
    ///
    /// Two corrections to the first spelling are in that table. PostgreSQL's
    /// arm claimed foreign keys and table-level checks as well as indexes; its
    /// `pg_constraint` unique index is on `(conrelid, contypid, conname)`, so a
    /// constraint name is per *table* and it is only the relation an index
    /// creates that shares the namespace. And the `CHECK` answer splits the
    /// MySQL family, which is why this takes a flavour.
    #[test]
    fn the_names_a_table_occupies_are_the_ones_its_engine_scopes_outside_it() {
        use crate::schema::{CheckInfo, ServerFlavour};
        let t = TableInfo {
            indexes: vec![crate::schema::IndexInfo {
                name: "ix_orders_customer".to_string(),
                ..Default::default()
            }],
            check_constraints: vec![CheckInfo {
                name: "ck_orders_total".to_string(),
                ..Default::default()
            }],
            ..child("orders", "fk_orders_customer", "customers")
        };
        let names = |d, f| occupied_names(&t, d, f).into_iter().collect::<Vec<_>>();
        // MySQL 8 scopes the check name too; MariaDB does not.
        assert_eq!(
            names(SqlDialect::MySql, ServerFlavour::MySql),
            vec!["ck_orders_total", "fk_orders_customer"]
        );
        assert_eq!(
            names(SqlDialect::MySql, ServerFlavour::MariaDb),
            vec!["fk_orders_customer"]
        );
        // A server not yet asked takes the narrow answer: an uncertain read must
        // not raise a warning about a statement that may be fine.
        assert_eq!(
            names(SqlDialect::MySql, ServerFlavour::Unknown),
            vec!["fk_orders_customer"]
        );
        // PostgreSQL: the index alone.
        assert_eq!(
            names(SqlDialect::Postgres, ServerFlavour::Unknown),
            vec!["ix_orders_customer"]
        );
        assert_eq!(
            names(SqlDialect::Sqlite, ServerFlavour::Unknown),
            vec!["ix_orders_customer"]
        );
    }

    /// **Every T-SQL constraint is an object of its schema** (`sys.objects`),
    /// whichever clause declared it: a primary key and a unique constraint as
    /// much as a foreign key, and a check written on its column as much as one
    /// on the table. An index that is no constraint is the table's own.
    #[test]
    fn a_sql_server_table_occupies_every_constraint_name_it_declares() {
        use crate::schema::{CheckInfo, IndexInfo, ServerFlavour};
        let index = |name: &str, constraint: Option<&str>| IndexInfo {
            name: name.to_string(),
            constraint: constraint.map(str::to_string),
            ..Default::default()
        };
        let t = TableInfo {
            schema: None,
            indexes: vec![
                index("PRIMARY", Some("pk_orders")),
                index("uq_orders_no", Some("uq_orders_no")),
                index("ix_orders_customer", None),
            ],
            check_constraints: vec![
                CheckInfo {
                    name: "ck_orders_total".to_string(),
                    ..Default::default()
                },
                CheckInfo {
                    name: "ck_orders_qty".to_string(),
                    column_level: true,
                    ..Default::default()
                },
            ],
            ..child("orders", "fk_orders_customer", "customers")
        };
        assert_eq!(
            occupied_names(&t, SqlDialect::MsSql, ServerFlavour::Unknown)
                .into_iter()
                .collect::<Vec<_>>(),
            vec![
                "ck_orders_qty",
                "ck_orders_total",
                "fk_orders_customer",
                "pk_orders",
                "uq_orders_no"
            ]
        );
    }

    /// It is only ever about a `Same` row — a differing one's pane is a diff and
    /// needs no excuse — and it stays quiet when the two texts really are equal.
    #[test]
    fn the_text_note_is_quiet_where_there_is_nothing_to_explain() {
        let same = || schema_of(vec![table("city", &[("id", "int")])]);
        let c = mysql(same(), same());
        assert!(!find(&c, "table:city").text_differs_though_same());

        let d = mysql(
            schema_of(vec![table("city", &[("id", "int")])]),
            schema_of(vec![table("city", &[("id", "int"), ("name", "text")])]),
        );
        let e = find(&d, "table:city");
        assert_eq!(e.status, ObjectStatus::Differing);
        assert!(
            !e.text_differs_though_same(),
            "a differing row's pane is a diff and needs no explanation"
        );
    }

    // ── a difference with no statement behind it ─────────────────────────────

    /// **A difference with no statement behind it must not be counted as one
    /// the plan carries.** `status_of` reads the change set only on a *two*-
    /// sided pair, so a one-sided entry keeps `OnlyLeft` / `OnlyRight` however
    /// empty its set is — the row is a difference, the plan counts it as an
    /// object, and `emit()` writes nothing for it: "Applied 0 statements to 1
    /// object". `empty_set`'s own doc claimed the `Same` reading for both arms,
    /// which is where the belief that this could not happen came from.
    ///
    /// **Built by hand, because no schema can currently produce it.**
    /// `table_entry` guards its arms on `is_view` and `ViewDraft::from_table`
    /// refuses only a non-view, so the two conditions `empty_set` sits behind
    /// cannot both hold — the review found it unreachable and it still is. The
    /// property is about the reading, not about that one builder, so it is
    /// stated over the value.
    #[test]
    fn a_difference_with_no_statement_is_disclosed_rather_than_counted() {
        let orphan = |status: ObjectStatus| CompareEntry {
            kind: CompareKind::View,
            schema: None,
            name: "secret_v".to_string(),
            table: None,
            signature: None,
            status,
            changes: empty_set("secret_v", None, SqlDialect::MySql),
            uncertain: false,
            held_back: None,
            left_ddl: String::new(),
            right_ddl: String::new(),
        };

        let only_right = orphan(ObjectStatus::OnlyRight);
        assert!(only_right.changes.is_empty());
        assert!(only_right.unplannable(), "a difference it cannot express");
        assert!(
            !is_planned(&only_right, &HashSet::from([only_right.key()])),
            "and no selection can put it in a plan"
        );

        // `Same` is not a difference, so there is nothing to carry and nothing
        // to disclose — the arm `empty_set`'s doc was actually describing.
        let agreed = orphan(ObjectStatus::Same);
        assert!(!agreed.unplannable());
    }

    /// And through a comparison: such an entry is not an object the preview
    /// counts, and the plan says what it left behind.
    #[test]
    fn an_unplannable_entry_reaches_the_plans_omitted_list() {
        let c = SchemaComparison {
            entries: vec![CompareEntry {
                kind: CompareKind::View,
                schema: None,
                name: "secret_v".to_string(),
                table: None,
                signature: None,
                status: ObjectStatus::OnlyRight,
                changes: empty_set("secret_v", None, SqlDialect::MySql),
                uncertain: false,
                held_back: None,
                left_ddl: String::new(),
                right_ddl: String::new(),
            }],
            dialect: SqlDialect::MySql,
            names_ignore_case: false,
            cycles_create: false,
            cycles_drop: false,
            new_namespaces: Vec::new(),
            name_clashes: Vec::new(),
            remarks: Vec::new(),
        };
        let plan = c.plan(|_| true);
        assert_eq!(plan.len(), 0, "nothing to apply");
        assert!(plan.emit().is_empty());
        assert_eq!(plan.omitted().len(), 1, "{:?}", plan.omitted());
        assert!(
            plan.omitted()[0].contains("secret_v"),
            "{:?}",
            plan.omitted()
        );
        // No tick-box either, for `needs_source`'s reason.
        assert!(
            c.selectable_keys(RowFilter {
                query: "",
                show_same: false
            })
            .is_empty()
        );
    }

    /// **A change set that is not empty and emits nothing is the same problem,
    /// and the predicate could not see it.**
    ///
    /// `unplannable` asked `changes.is_empty()` while its own doc states the
    /// rule as "a difference this comparison **has no statement for**" and names
    /// *"Applied 0 statements to 1 object"* as the outcome it prevents. Those
    /// are two different questions, and the second one admitted the first input
    /// that defeats it: `columns_equal` raises a change for a PostgreSQL
    /// identity kind that `pg_column_clauses` had no arm for — so the entry was
    /// `Differing`, the plan counted it, the preview listed one change over an
    /// empty SQL box, Apply was enabled, and the success line read that exact
    /// sentence. The next compare found the same difference: a sync that never
    /// converges.
    ///
    /// Nothing else could catch it. `ChangeSet::unsupported` filters on
    /// `supports_change`, which is `true` for a PostgreSQL `AlterColumn`
    /// whatever the clause builder can express.
    ///
    /// That particular input now emits (see
    /// `a_postgres_identity_kind_is_a_statement_rather_than_a_silence`), so the
    /// property is stated over a set that emits nothing for any reason — which
    /// is what the predicate is actually about, and what keeps the *next* such
    /// change from arriving silently.
    #[test]
    fn a_difference_the_emitter_cannot_express_is_disclosed_rather_than_counted() {
        // A change set that is not empty and has nothing to say: an
        // `AlterColumn` from a column to itself. `pg_column_clauses` finds no
        // difference to spell, so `emit()` is empty.
        let c = col("id", "integer");
        let set = ChangeSet {
            table: "city".to_string(),
            schema: None,
            dialect: SqlDialect::Postgres,
            flavour: crate::schema::ServerFlavour::Unknown,
            changes: vec![crate::ddl::Change::AlterColumn {
                from: Box::new(c.clone()),
                to: Box::new(c),
                position: None,
                inline_check: None,
            }],
        };
        assert!(!set.is_empty(), "the premise: the set is not empty");
        assert!(set.emit().is_empty(), "and it says nothing");

        let entry = CompareEntry {
            kind: CompareKind::Table,
            schema: None,
            name: "city".to_string(),
            table: None,
            signature: None,
            status: ObjectStatus::Differing,
            changes: set,
            uncertain: false,
            held_back: None,
            left_ddl: String::new(),
            right_ddl: String::new(),
        };
        assert!(
            entry.unplannable(),
            "a difference this comparison has no statement for"
        );
        let c = SchemaComparison {
            entries: vec![entry],
            dialect: SqlDialect::Postgres,
            names_ignore_case: false,
            cycles_create: false,
            cycles_drop: false,
            new_namespaces: Vec::new(),
            name_clashes: Vec::new(),
            remarks: Vec::new(),
        };
        let plan = c.plan(|_| true);
        assert_eq!(plan.len(), 0, "not an object the plan applies");
        assert_eq!(plan.omitted().len(), 1, "{:?}", plan.omitted());
        assert!(plan.omitted()[0].contains("city"), "{:?}", plan.omitted());
        assert!(
            plan.omitted()[0].contains("no statement for the difference"),
            "and it says which of the two reasons: {:?}",
            plan.omitted()
        );
    }

    /// **And the input that found it is a statement now**, rather than a
    /// disclosure: PostgreSQL spells the identity *kind* with
    /// `ALTER COLUMN … SET GENERATED`, and `pg_column_clauses` had arms for the
    /// expression, the type, the collation, nullability, the default and
    /// `auto_increment` — and none for this.
    #[test]
    fn a_postgres_identity_kind_is_a_statement_rather_than_a_silence() {
        let side = |always: bool| {
            let mut c = col("id", "integer");
            c.auto_increment = true;
            c.identity_always = always;
            from_db(
                "app",
                vec![TableInfo {
                    name: "city".to_string(),
                    columns: vec![c],
                    ..Default::default()
                }],
            )
        };
        let c = SchemaComparison::of(&side(true), &side(false), SqlDialect::Postgres);
        assert_eq!(find(&c, "table:city").status, ObjectStatus::Differing);
        let sql = c.plan(|_| true).emit().join(
            "
",
        );
        assert!(sql.contains("SET GENERATED BY DEFAULT"), "{sql}");
        // And the other direction.
        let c = SchemaComparison::of(&side(false), &side(true), SqlDialect::Postgres);
        let sql = c.plan(|_| true).emit().join(
            "
",
        );
        assert!(sql.contains("SET GENERATED ALWAYS"), "{sql}");
    }

    // ── an enum's dependents come off the side the DDL runs on ───────────────

    /// **Four lines of rationale, load-bearing through `RecreateEnum`, and
    /// nothing reached it.** `type_dependents` was never called with a schema
    /// that produced a non-empty result in this module's suite: every enum
    /// fixture stood on its own, so the argument was always `[]` and the
    /// sentence about *which side* it is read from could not have been wrong in
    /// a way a test would notice.
    ///
    /// PostgreSQL has no `ALTER TYPE … DROP VALUE`, so narrowing an enum is a
    /// recreate: every column declared with the type has to be re-cast around
    /// the swap. Those columns are the **left** side's — they are what the
    /// statements will run against — and reading the right side's would list
    /// columns that are not there to cast.
    #[test]
    fn an_enums_dependents_are_the_left_sides_columns() {
        let mood = |vals: &[&str]| EnumInfo {
            name: "mood".to_string(),
            schema: Some("public".to_string()),
            values: vals.iter().map(|v| v.to_string()).collect(),
            comment: None,
        };
        // A column of that type on each side, under *different* table names, so
        // "which side" is a question with two visible answers.
        let user_of = |table: &str| TableInfo {
            name: table.to_string(),
            schema: Some("public".to_string()),
            columns: vec![ColumnInfo {
                name: "m".to_string(),
                type_name: "mood".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let left = DbSchema {
            tables: vec![user_of("left_only")],
            enums: vec![mood(&["sad", "ok", "glad"])],
            ..Default::default()
        };
        let right = DbSchema {
            tables: vec![user_of("right_only")],
            // Narrowed: `glad` is gone, so this is a recreate rather than an
            // `ADD VALUE`.
            enums: vec![mood(&["sad", "ok"])],
            ..Default::default()
        };

        let c = SchemaComparison::of(&left, &right, SqlDialect::Postgres);
        let e = find(&c, "enum:mood");
        assert_eq!(e.status, ObjectStatus::Differing);
        let sql = e.changes.emit().join("\n");
        assert!(
            sql.contains("left_only"),
            "the columns to re-cast are the ones the statements will run against: {sql}"
        );
        assert!(
            !sql.contains("right_only"),
            "the right side's columns are not there to cast: {sql}"
        );
    }

    /// And a widened enum is not a recreate at all — `ADD VALUE` needs no
    /// dependents, which is the arm the test above must not be confused with.
    #[test]
    fn a_widened_enum_needs_no_dependents() {
        let mood = |vals: &[&str]| EnumInfo {
            name: "mood".to_string(),
            schema: Some("public".to_string()),
            values: vals.iter().map(|v| v.to_string()).collect(),
            comment: None,
        };
        let side = |vals: &[&str]| DbSchema {
            enums: vec![mood(vals)],
            ..Default::default()
        };
        let c = SchemaComparison::of(
            &side(&["sad"]),
            &side(&["sad", "glad"]),
            SqlDialect::Postgres,
        );
        let sql = find(&c, "enum:mood").changes.emit().join("\n");
        assert!(sql.contains("ADD VALUE"), "{sql}");
    }

    // ── a match the comparison cannot vouch for ──────────────────────────────

    /// **The flag's own case was the one nothing disclosed.** A lossy index —
    /// a PostgreSQL expression index whose keys the model never read — compares
    /// equal whatever the server holds, so the object it is on comes out
    /// `Same`. `uncertain` was drawn only as a per-row hint, and `show_same:
    /// false` (the default) hides that row: the tree said the two schemas
    /// agreed about something it had never fully read.
    ///
    /// The tally is over the whole comparison, which is the one surface that is
    /// about the whole comparison rather than about a row.
    #[test]
    fn an_uncertain_match_is_counted_even_though_its_row_is_hidden() {
        let lossy = || crate::schema::IndexInfo {
            name: "ix_expr".to_string(),
            lossy: true,
            ..Default::default()
        };
        let mut side = table("city", &[("id", "int")]);
        side.indexes = vec![lossy()];
        let c = mysql(schema_of(vec![side.clone()]), schema_of(vec![side]));

        assert_eq!(c.counts().same, 1, "the two agree, as far as it can tell");
        assert_eq!(c.counts().uncertain, 1, "and it cannot tell far enough");
        // The row itself is hidden by default, which is the whole point.
        assert!(
            c.rows(
                RowFilter {
                    query: "",
                    show_same: false
                },
                &c.default_expanded()
            )
            .is_empty()
        );
    }

    /// It overlaps the four statuses rather than being a fifth: an uncertain
    /// object is still `Same` or `Differing`, and the summary line says both
    /// things about it.
    #[test]
    fn the_uncertain_tally_does_not_come_out_of_the_status_tallies() {
        let lossy = || crate::schema::IndexInfo {
            name: "ix_expr".to_string(),
            lossy: true,
            ..Default::default()
        };
        let mut left = table("city", &[("id", "int")]);
        left.indexes = vec![lossy()];
        let mut right = table("city", &[("id", "int"), ("name", "text")]);
        right.indexes = vec![lossy()];
        let c = mysql(schema_of(vec![left]), schema_of(vec![right]));
        let n = c.counts();
        assert_eq!(n.differing, 1);
        assert_eq!(n.uncertain, 1);
        assert_eq!(
            n.total(),
            1,
            "one object, counted once — `uncertain` is a second fact about it"
        );
    }

    // ── namespaces the migration has to make first ───────────────────────────

    /// **A table cannot be created in a namespace that is not there.** A
    /// namespace is not an object this comparison pairs — nothing introspects an
    /// empty one and there is nothing in it to diff — so a right-only
    /// `reporting.sales` emitted `CREATE TABLE reporting.sales` against a
    /// database with no `reporting` in it. PostgreSQL refuses that statement and
    /// with it the transaction the whole migration runs in, while
    /// `unsupported()` was empty and Apply was live.
    #[test]
    fn a_table_in_a_new_namespace_gets_its_create_schema_first() {
        let in_ns = |ns: &str, name: &str| TableInfo {
            name: name.to_string(),
            schema: Some(ns.to_string()),
            columns: vec![col("id", "int")],
            ..Default::default()
        };
        let c = SchemaComparison::of(
            &schema_of(vec![in_ns("public", "city")]),
            &schema_of(vec![in_ns("public", "city"), in_ns("reporting", "sales")]),
            SqlDialect::Postgres,
        );
        assert_eq!(c.new_namespaces, vec!["reporting".to_string()]);

        let plan = c.plan(|_| true);
        let stmts = plan.emit();
        let schema = stmts.iter().position(|s| s.contains("CREATE SCHEMA"));
        let table = stmts.iter().position(|s| s.contains("sales"));
        assert!(
            schema.is_some() && schema < table,
            "the namespace has to exist before the table in it: {stmts:?}"
        );
        assert!(
            stmts
                .iter()
                .all(|s| !s.contains("CREATE SCHEMA \"public\"")),
            "a namespace both sides already have is not created: {stmts:?}"
        );
    }

    /// And only for a namespace the plan actually reaches into. The
    /// comparison's list is about the two schemas; a plan over one ticked table
    /// has no business creating a namespace for an object the user left out.
    #[test]
    fn an_unticked_objects_namespace_is_not_created() {
        let in_ns = |ns: &str, name: &str| TableInfo {
            name: name.to_string(),
            schema: Some(ns.to_string()),
            columns: vec![col("id", "int")],
            ..Default::default()
        };
        let c = SchemaComparison::of(
            &schema_of(vec![in_ns("public", "city")]),
            &schema_of(vec![
                in_ns("public", "city"),
                in_ns("reporting", "sales"),
                in_ns("audit", "log"),
            ]),
            SqlDialect::Postgres,
        );
        assert_eq!(c.new_namespaces.len(), 2, "{:?}", c.new_namespaces);
        let plan = c.plan(|e| e.name == "sales");
        let stmts = plan.emit();
        assert!(stmts.iter().any(|s| s.contains("reporting")), "{stmts:?}");
        assert!(
            stmts.iter().all(|s| !s.contains("audit")),
            "nothing here is going into `audit`: {stmts:?}"
        );
    }

    /// MySQL and SQLite have no level between the database and the table, so
    /// every object's namespace there is `None` and the list is empty by
    /// construction rather than by a dialect test.
    #[test]
    fn an_engine_with_no_namespaces_never_creates_one() {
        let c = mysql(
            schema_of(vec![]),
            schema_of(vec![table("fresh", &[("id", "int")])]),
        );
        assert!(c.new_namespaces.is_empty());
        assert!(
            c.plan(|_| true)
                .emit()
                .iter()
                .all(|s| !s.contains("CREATE SCHEMA"))
        );
    }

    /// **A namespace every database comes with is not created.** A target
    /// holding no objects reads no namespaces at all, so comparing into an
    /// empty SQL Server database planned "Create schema dbo" ahead of every
    /// table — a change SQL Server's plans refuse, so the whole plan was
    /// withheld — and into an empty PostgreSQL one `CREATE SCHEMA "public"`,
    /// which the server refuses as already there, and with it the transaction
    /// the migration runs in. A namespace of the user's own is still planned.
    #[test]
    fn a_namespace_every_database_comes_with_is_not_planned() {
        let in_ns = |ns: &str, name: &str| TableInfo {
            name: name.to_string(),
            schema: Some(ns.to_string()),
            columns: vec![col("id", "int")],
            ..Default::default()
        };
        for (dialect, ns) in [(SqlDialect::MsSql, "dbo"), (SqlDialect::Postgres, "public")] {
            let c = SchemaComparison::of(
                &schema_of(vec![]),
                &schema_of(vec![in_ns(ns, "t")]),
                dialect,
            );
            assert!(
                c.new_namespaces.is_empty(),
                "{dialect:?}: {:?}",
                c.new_namespaces
            );
            let plan = c.plan(|_| true);
            assert!(
                plan.unsupported().is_empty(),
                "{dialect:?}: {:?}",
                plan.unsupported()
            );
            let stmts = plan.emit();
            assert!(
                stmts.iter().all(|s| !s.contains("CREATE SCHEMA")),
                "{dialect:?}: {stmts:?}"
            );
            assert!(
                stmts.iter().any(|s| s.contains("CREATE TABLE")),
                "{dialect:?}: {stmts:?}"
            );
        }
        for dialect in [SqlDialect::MsSql, SqlDialect::Postgres] {
            let c = SchemaComparison::of(
                &schema_of(vec![]),
                &schema_of(vec![in_ns("sales", "t")]),
                dialect,
            );
            assert_eq!(c.new_namespaces, vec!["sales".to_string()], "{dialect:?}");
        }
    }

    /// **A namespace the target already has is not created, empty or not**
    /// (S2-L1-02): read off the objects, an empty `sales` on the target was
    /// missing, and `CREATE SCHEMA [sales]` met Msg 2714 and rolled the whole
    /// migration back. So were SQL Server's nine `db_*` role schemas, which
    /// every database has.
    #[test]
    fn a_namespace_the_target_already_has_is_not_planned() {
        let in_ns = |ns: &str| TableInfo {
            name: "t".to_string(),
            schema: Some(ns.to_string()),
            columns: vec![col("id", "int")],
            ..Default::default()
        };
        for dialect in [SqlDialect::MsSql, SqlDialect::Postgres] {
            let target = DbSchema {
                namespaces: vec!["sales".into()],
                ..schema_of(vec![])
            };
            let c = SchemaComparison::of(&target, &schema_of(vec![in_ns("sales")]), dialect);
            assert!(
                c.new_namespaces.is_empty(),
                "{dialect:?}: {:?}",
                c.new_namespaces
            );
        }
        let c = SchemaComparison::of(
            &schema_of(vec![]),
            &schema_of(vec![in_ns("db_datareader")]),
            SqlDialect::MsSql,
        );
        assert!(c.new_namespaces.is_empty(), "{:?}", c.new_namespaces);
    }

    // ── the two sentences about a count ──────────────────────────────────────

    /// **One number, two surfaces, and they were two hand-rolled plurals a
    /// hundred lines apart** — inside a footer's `label` closure and inside a
    /// click closure, both beside `preview_title`, which was extracted precisely
    /// so a modal's words could be tested.
    #[test]
    fn a_plans_subject_and_the_footers_count_agree_and_read_as_english() {
        let one = mysql(
            schema_of(vec![]),
            schema_of(vec![table("fresh", &[("id", "int")])]),
        )
        .plan(|_| true);
        assert_eq!(one.subject(), "1 object");
        assert_eq!(selection_note(1), "1 object selected");

        let two = mysql(
            schema_of(vec![table("gone", &[("id", "int")])]),
            schema_of(vec![table("fresh", &[("id", "int")])]),
        )
        .plan(|_| true);
        assert_eq!(two.subject(), "2 objects");
        assert_eq!(selection_note(2), "2 objects selected");

        // The empty plan is the one the footer says something else about: there
        // is no button to press, so the sentence is not a count at all.
        assert_eq!(SchemaPlan::default().subject(), "0 objects");
        assert_eq!(selection_note(0), "Nothing selected.");

        // **And a `CREATE SCHEMA` the plan prepended is not an object.** Every
        // case above is MySQL, where `new_namespaces` is empty by
        // construction, which is why they were green over this: on PostgreSQL,
        // ticking one table into a namespace the left side lacks made the
        // footer read "1 object selected" over a preview reading "2 objects",
        // and the success line "Applied 2 statements to 2 objects".
        let in_ns = |ns: &str, name: &str| TableInfo {
            name: name.to_string(),
            schema: Some(ns.to_string()),
            columns: vec![col("id", "int")],
            ..Default::default()
        };
        let plan = SchemaComparison::of(
            &schema_of(vec![in_ns("public", "city")]),
            &schema_of(vec![in_ns("public", "city"), in_ns("reporting", "sales")]),
            SqlDialect::Postgres,
        )
        .plan(|_| true);
        assert!(
            plan.emit().iter().any(|s| s.contains("CREATE SCHEMA")),
            "the fixture has to prepend one for this to mean anything: {:?}",
            plan.emit()
        );
        assert_eq!(plan.subject(), "1 object");
        assert_eq!(selection_note(1), "1 object selected");
    }

    /// **And the preview names the database, not just the connection.** The
    /// title qualifies its subject with the database only when the subject is an
    /// object *name*, and a plan's is a count — so it fell back to the
    /// connection alone, on a feature whose whole subject is two databases on
    /// one connection, with the comparison closed behind the modal.
    #[test]
    fn a_plans_subject_names_the_database_it_lands_in() {
        let plan = mysql(
            schema_of(vec![]),
            schema_of(vec![table("fresh", &[("id", "int")])]),
        )
        .plan(|_| true);
        assert_eq!(plan.subject_in("shop"), "1 object in shop");
        assert_eq!(
            SchemaPlan::default().subject_in("shop"),
            "0 objects in shop"
        );
    }

    // ── why the tree is empty ────────────────────────────────────────────────

    /// **The arm that was wrong.** A filter that matched — but matched only
    /// objects the two schemas agree on, with *Include identical* off — was
    /// reported as "Nothing matches that filter", which is a claim about the
    /// filter over a result the toggle beside it produced. The user retypes the
    /// filter instead of pressing the checkbox next to it.
    #[test]
    fn a_filter_that_matched_only_agreements_says_so_rather_than_blaming_itself() {
        let both = || {
            schema_of(vec![
                table("city", &[("id", "int")]),
                table("country", &[("id", "int")]),
            ])
        };
        let c = mysql(both(), both());
        let f = RowFilter {
            query: "city",
            show_same: false,
        };
        assert!(c.rows(f, &c.default_expanded()).is_empty());
        assert_eq!(c.empty_reason(f), EmptyRows::OnlyIdenticalMatched);
        assert!(
            c.empty_reason(f).message().contains("Include identical"),
            "the message points at the control that would show it: {}",
            c.empty_reason(f).message()
        );
    }

    /// The other three arms, which the old inline form got right and which have
    /// to keep being right now that they are one function.
    #[test]
    fn the_other_three_emptinesses_read_as_themselves() {
        // Nothing either side holds.
        let none = SchemaComparison::of(
            &DbSchema::default(),
            &DbSchema::default(),
            SqlDialect::MySql,
        );
        assert_eq!(
            none.empty_reason(RowFilter {
                query: "",
                show_same: false
            }),
            EmptyRows::NothingToCompare
        );

        // Two identical schemas, no filter.
        let both = || schema_of(vec![table("city", &[("id", "int")])]);
        let same = mysql(both(), both());
        assert_eq!(
            same.empty_reason(RowFilter {
                query: "",
                show_same: false
            }),
            EmptyRows::EverythingAgrees
        );

        // A filter that names nothing either side has.
        assert_eq!(
            same.empty_reason(RowFilter {
                query: "zzz",
                show_same: false
            }),
            EmptyRows::NoMatch
        );
    }

    /// Every arm has its own sentence — a message table where two arms shared
    /// one would be the bug this exists to fix, wearing a different hat.
    #[test]
    fn each_emptiness_says_something_different() {
        let all = [
            EmptyRows::NothingToCompare,
            EmptyRows::EverythingAgrees,
            EmptyRows::AgreesExceptNoted,
            EmptyRows::NoMatch,
            EmptyRows::OnlyIdenticalMatched,
        ];
        let msgs: HashSet<&str> = all.iter().map(|r| r.message()).collect();
        assert_eq!(msgs.len(), all.len(), "{msgs:?}");
    }

    /// **A trigger's label carries its namespace, because a filter reads it.**
    /// Two triggers named `t` on `city`, one in each of two PostgreSQL
    /// namespaces, drew as two identical rows — and `selectable_keys` filters on
    /// this very text, so typing `archive` matched neither and returned an empty
    /// set: the one object that differed was invisible *and* unselectable, and
    /// *Select all* was a silent no-op over it. Its `key` had the namespace all
    /// along, which is why nothing about the plan was wrong — only what the user
    /// could see and reach.
    #[test]
    fn a_trigger_label_says_which_namespace_its_table_is_in() {
        let with_trigger = |ns: &str, body: &str| {
            let mut t = TableInfo {
                name: "city".to_string(),
                schema: Some(ns.to_string()),
                columns: vec![col("id", "int")],
                ..Default::default()
            };
            t.triggers = vec![TriggerInfo {
                name: "t".to_string(),
                schema: Some(ns.to_string()),
                table: "city".to_string(),
                action: TriggerAction::Body(body.to_string()),
                ..Default::default()
            }];
            t
        };
        let c = SchemaComparison::of(
            &schema_of(vec![
                with_trigger("app", "BEGIN END"),
                with_trigger("archive", "BEGIN END"),
            ]),
            &schema_of(vec![
                with_trigger("app", "BEGIN END"),
                with_trigger("archive", "SELECT 2"),
            ]),
            SqlDialect::Postgres,
        );
        let labels: Vec<String> = c.entries.iter().map(CompareEntry::label).collect();
        assert!(
            labels.contains(&"archive.city.t".to_string()),
            "the namespace is on the table, not on the trigger: {labels:?}"
        );
        assert!(labels.contains(&"app.city.t".to_string()), "{labels:?}");

        // And the filter that reads those labels can now reach the one that
        // differs.
        let shown = c.selectable_keys(RowFilter {
            query: "archive",
            show_same: false,
        });
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert!(shown[0].contains("archive"), "{shown:?}");
    }

    /// **`phase` itself, which nothing reached.** Every ordering test in this
    /// module goes through `SchemaComparison::of` and varies the
    /// [`CompareKind`], so `kind_rank`'s axis was covered and this one — the
    /// one carrying dependency ordering between creates, alters and drops — was
    /// at zero: swapping two of its literals left the whole suite green.
    ///
    /// Stated as the relation rather than as the numbers, so renumbering the
    /// phases is free and reordering them is not.
    #[test]
    fn the_plan_phases_run_in_dependency_order() {
        use CompareKind::{Enum, Table, Trigger};
        use ObjectStatus::{Differing, OnlyLeft, OnlyRight, Same};
        let ph = phase;

        // Dependents come off first: a trigger on a table being dropped has to
        // go before the DROP TABLE, or the drop is refused.
        assert!(ph(Trigger, OnlyLeft) < ph(Table, OnlyLeft));
        // A type is created before any table that names it.
        assert!(ph(Enum, OnlyRight) < ph(Table, OnlyRight));
        assert!(ph(Enum, Differing) < ph(Table, Differing));
        // Created and altered tables share one phase — the order between them
        // is a dependency question `fk_rank` answers, not a phase question.
        assert_eq!(ph(Table, OnlyRight), ph(Table, Differing));
        // Tables are dropped after they are created or altered, and dependents
        // go back on after that.
        assert!(ph(Table, Differing) < ph(Table, OnlyLeft));
        assert!(ph(Table, OnlyLeft) < ph(Trigger, OnlyRight));
        // A dependent being *dropped* is the very first thing that happens —
        // ahead even of the types, since it may name one.
        assert!(ph(Trigger, OnlyLeft) < ph(Enum, OnlyRight));
        // `Same` is never planned, and sorts past everything so the differences
        // keep their order however many agreements sit between them.
        for kind in [Table, Trigger, Enum] {
            for st in [OnlyRight, Differing, OnlyLeft] {
                assert!(ph(kind, st) < ph(kind, Same), "{kind:?}/{st:?}");
            }
        }
    }

    fn tsql(name: &str, kind: crate::schema::TsqlObjectKind) -> TsqlObject {
        TsqlObject {
            schema: Some("dbo".into()),
            name: name.into(),
            kind,
        }
    }

    fn tsql_sequence(increment: &str, last_used: Option<&str>) -> TsqlObject {
        tsql(
            "order_no",
            crate::schema::TsqlObjectKind::Sequence {
                data_type: "bigint".into(),
                start: "1".into(),
                increment: increment.into(),
                min: "1".into(),
                max: "9223372036854775807".into(),
                cycle: false,
                cache: Some(None),
                last_used: last_used.map(str::to_string),
            },
        )
    }

    fn with_tsql(tables: Vec<TableInfo>, objects: Vec<TsqlObject>) -> DbSchema {
        DbSchema {
            tables,
            tsql_objects: objects,
            ..Default::default()
        }
    }

    /// **SQL Server's standalone objects are compared, by kind and name**:
    /// one only the right has is created, one only the left has dropped, one
    /// that differs changed the way its editor would change it — and a
    /// sequence whose counter alone differs is the same sequence, two
    /// databases' positions differing by use.
    #[test]
    fn sql_servers_standalone_objects_are_compared() {
        use crate::schema::TsqlObjectKind as T;
        let alias = tsql(
            "code",
            T::AliasType {
                base: "nvarchar(10)".into(),
                nullable: false,
            },
        );
        let syn = tsql(
            "customers",
            T::Synonym {
                target: vec!["dbo".into(), "customer".into()],
            },
        );
        let left = with_tsql(vec![], vec![tsql_sequence("1", Some("41")), alias]);
        let right = with_tsql(vec![], vec![tsql_sequence("5", Some("7")), syn]);
        let c = SchemaComparison::of(&left, &right, SqlDialect::MsSql);
        let seq = find(&c, "sequence:dbo.order_no");
        assert_eq!(seq.status, ObjectStatus::Differing);
        assert_eq!(
            seq.changes.emit(),
            vec!["ALTER SEQUENCE [dbo].[order_no] INCREMENT BY 5;".to_string()]
        );
        assert_eq!(
            find(&c, "alias type:dbo.code").status,
            ObjectStatus::OnlyLeft
        );
        assert_eq!(
            find(&c, "synonym:dbo.customers").status,
            ObjectStatus::OnlyRight
        );
        let plan = c.plan(|_| true);
        assert!(plan.unsupported().is_empty(), "{:?}", plan.unsupported());

        let same = SchemaComparison::of(
            &with_tsql(vec![], vec![tsql_sequence("1", Some("41"))]),
            &with_tsql(vec![], vec![tsql_sequence("1", None)]),
            SqlDialect::MsSql,
        );
        assert_eq!(
            find(&same, "sequence:dbo.order_no").status,
            ObjectStatus::Same
        );
    }

    fn tsql_table(name: &str, cols: &[(&str, &str)]) -> TableInfo {
        TableInfo {
            schema: Some("dbo".into()),
            ..table(name, cols)
        }
    }

    fn synonym(name: &str, target: &[&str]) -> TsqlObject {
        tsql(
            name,
            crate::schema::TsqlObjectKind::Synonym {
                target: target.iter().map(|p| p.to_string()).collect(),
            },
        )
    }

    /// **A name another kind gives up is freed before it is taken**
    /// (S4.2-L1-02): SQL Server's tables, views, synonyms and sequences share
    /// one name per schema, and the phases put a synonym's or a sequence's
    /// create ahead of every table drop — "move a table, leave a
    /// compatibility synonym" was Msg 2714 and the migration rolled back.
    /// Each shape measured live is ordered drop-first here.
    #[test]
    fn a_name_another_kind_gives_up_is_dropped_before_it_is_taken() {
        let at = |stmts: &[String], needle: &str| {
            stmts
                .iter()
                .position(|s| s.contains(needle))
                .unwrap_or_else(|| panic!("no {needle} in {stmts:#?}"))
        };
        let plan = |l: DbSchema, r: DbSchema| {
            SchemaComparison::of(&l, &r, SqlDialect::MsSql).plan(|_| true)
        };
        // Table → synonym.
        let p = plan(
            with_tsql(vec![tsql_table("orders", &[("id", "int")])], vec![]),
            with_tsql(vec![], vec![synonym("orders", &["sales", "orders"])]),
        );
        assert!(p.clashes.is_empty(), "{:?}", p.clashes);
        let s = p.emit();
        assert!(at(&s, "DROP TABLE [dbo].[orders]") < at(&s, "CREATE SYNONYM [dbo].[orders]"));
        // Left out of the plan, the drop no longer frees it — said above Apply.
        let unticked = SchemaComparison::of(
            &with_tsql(vec![tsql_table("orders", &[("id", "int")])], vec![]),
            &with_tsql(vec![], vec![synonym("orders", &["sales", "orders"])]),
            SqlDialect::MsSql,
        )
        .plan(|e| e.key() != "table:dbo.orders");
        assert_eq!(unticked.clashes.len(), 1, "{:?}", unticked.clashes);
        // Synonym → table.
        let s = plan(
            with_tsql(vec![], vec![synonym("orders", &["sales", "orders"])]),
            with_tsql(vec![tsql_table("orders", &[("id", "int")])], vec![]),
        )
        .emit();
        assert!(at(&s, "DROP SYNONYM [dbo].[orders]") < at(&s, "CREATE TABLE [dbo].[orders]"));
        // Sequence → synonym.
        let mut seq = tsql_sequence("1", None);
        seq.name = "x".into();
        let s = plan(
            with_tsql(vec![], vec![seq]),
            with_tsql(vec![], vec![synonym("x", &["dbo", "t"])]),
        )
        .emit();
        assert!(at(&s, "DROP SEQUENCE [dbo].[x]") < at(&s, "CREATE SYNONYM [dbo].[x]"));
        // Synonym (left) → view (right).
        let view = TableInfo {
            is_view: true,
            create_sql: Some("CREATE VIEW dbo.v AS SELECT 1 AS id".into()),
            ..tsql_table("v", &[("id", "int")])
        };
        let s = plan(
            with_tsql(vec![], vec![synonym("v", &["dbo", "t"])]),
            with_tsql(vec![view], vec![]),
        )
        .emit();
        assert!(
            at(&s, "DROP SYNONYM [dbo].[v]") < at(&s, "CREATE VIEW"),
            "{s:#?}"
        );
    }

    /// **A name that only changed case is one object where names ignore
    /// case** (S4.2-L1-02, S4.2-L1-06): on a case-insensitive SQL Server
    /// database `dbo.Orders` and `dbo.orders` are one name, so pairing them
    /// as a drop and a create planned the create first (Msg 2714), and two
    /// synonyms whose targets differed in case alone were replaced — losing
    /// the synonym's grants. On a case-sensitive one both stay differences.
    #[test]
    fn a_case_only_difference_is_one_object_where_names_ignore_case() {
        let ci = |objects: Vec<TsqlObject>| DbSchema {
            names_ignore_case: true,
            ..with_tsql(vec![], objects)
        };
        let c = SchemaComparison::of(
            &ci(vec![synonym("Orders", &["dbo", "t"])]),
            &ci(vec![synonym("orders", &["dbo", "t"])]),
            SqlDialect::MsSql,
        );
        assert_eq!(
            c.entries.len(),
            1,
            "{:?}",
            c.entries.iter().map(|e| e.key()).collect::<Vec<_>>()
        );
        let s = c.plan(|_| true).emit();
        assert_eq!(
            s,
            vec!["EXEC sp_rename N'[dbo].[Orders]', N'orders';".to_string()]
        );

        let c = SchemaComparison::of(
            &ci(vec![synonym("c", &["dbo", "Orders"])]),
            &ci(vec![synonym("c", &["DBO", "orders"])]),
            SqlDialect::MsSql,
        );
        assert_eq!(find(&c, "synonym:dbo.c").status, ObjectStatus::Same);
        let cs = |objects| with_tsql(vec![], objects);
        let c = SchemaComparison::of(
            &cs(vec![synonym("c", &["dbo", "Orders"])]),
            &cs(vec![synonym("c", &["dbo", "orders"])]),
            SqlDialect::MsSql,
        );
        assert_eq!(find(&c, "synonym:dbo.c").status, ObjectStatus::Differing);
    }

    fn ci(tables: Vec<TableInfo>) -> DbSchema {
        DbSchema {
            names_ignore_case: true,
            ..with_tsql(tables, vec![])
        }
    }

    fn position(stmts: &[String], needle: &str) -> usize {
        stmts
            .iter()
            .position(|s| s.contains(needle))
            .unwrap_or_else(|| panic!("no {needle} in {stmts:#?}"))
    }

    /// **A table paired across a case-only rename keeps its dependency
    /// rank** (CMP-02): the entry is named as the target spells it while the
    /// ranks were keyed as the source does, so `dbo.Orders` paired with the
    /// source's `dbo.orders` ranked 0 and its new foreign key ran before
    /// `CREATE TABLE [dbo].[customers]` — refused, and the migration rolled
    /// back. A view paired the same way lost its rank among the views.
    #[test]
    fn a_table_paired_across_a_case_rename_keeps_its_place_in_the_plan() {
        let orders = |name: &str, fk: bool| TableInfo {
            foreign_keys: if fk {
                vec![ForeignKeyInfo {
                    name: "fk_c".into(),
                    columns: vec!["customer_id".into()],
                    ref_schema: Some("dbo".into()),
                    ref_table: "customers".into(),
                    ref_columns: vec!["id".into()],
                    ..Default::default()
                }]
            } else {
                vec![]
            },
            ..tsql_table(name, &[("id", "int"), ("customer_id", "int")])
        };
        let s = SchemaComparison::of(
            &ci(vec![orders("Orders", false)]),
            &ci(vec![
                orders("orders", true),
                tsql_table("customers", &[("id", "int")]),
            ]),
            SqlDialect::MsSql,
        )
        .plan(|_| true)
        .emit();
        assert!(
            position(&s, "CREATE TABLE [dbo].[customers]") < position(&s, "[fk_c]"),
            "{s:#?}"
        );

        let view = |name: &str, body: &str| TableInfo {
            schema: Some("dbo".into()),
            ..view(name, body)
        };
        let s = SchemaComparison::of(
            &ci(vec![view("V", "SELECT 1 AS id")]),
            &ci(vec![
                view("v", "SELECT id FROM dbo.a_new"),
                view("a_new", "SELECT 1 AS id"),
            ]),
            SqlDialect::MsSql,
        )
        .plan(|_| true)
        .emit();
        assert!(
            position(&s, "SELECT 1 AS id") < position(&s, "FROM dbo.a_new"),
            "{s:#?}"
        );
    }

    /// **And the clash census finds it** (CMP-02): `clashes_between` looked
    /// the source's table up by the entry's — the target's — spelling, missed
    /// it, and never asked what names a case-renamed table acquires, so a
    /// constraint name a dropped table still held was refused at the `ALTER`.
    #[test]
    fn a_table_paired_across_a_case_rename_is_in_the_clash_census() {
        use crate::schema::CheckInfo;
        let checked = |name: &str, check: &str| TableInfo {
            check_constraints: vec![CheckInfo {
                name: check.into(),
                expression: "id > 0".into(),
                ..Default::default()
            }],
            ..tsql_table(name, &[("id", "int")])
        };
        let c = SchemaComparison::of(
            &ci(vec![
                tsql_table("Orders", &[("id", "int")]),
                checked("archive", "ck_x"),
            ]),
            &ci(vec![checked("orders", "CK_X")]),
            SqlDialect::MsSql,
        );
        let claims: Vec<(&str, &str)> = c
            .name_clashes
            .iter()
            .map(|n| (n.freed_by.as_str(), n.claimed_by.as_str()))
            .collect();
        assert_eq!(claims, vec![("table:dbo.archive", "table:dbo.Orders")]);
        let s = c.plan(|_| true).emit();
        assert!(
            position(&s, "DROP TABLE [dbo].[archive]") < position(&s, "[CK_X]"),
            "{s:#?}"
        );
    }

    /// **A namespace compares as the target's names do** (CMP-04): objects
    /// were folded and namespaces were not, so a source's `sales.t` against
    /// a target holding `Sales` planned `CREATE SCHEMA [sales]` (Msg 2714 on
    /// a `CI` database) — and two source spellings of one new namespace
    /// planned it twice.
    /// **So does a namespace every database comes with.** A case-sensitive
    /// source can hold `DBO.t`; on a case-insensitive target that is `dbo`,
    /// which the target has whatever it lists, so `CREATE SCHEMA [DBO]` is Msg
    /// 2714 and the whole migration rolls back. On a case-sensitive target
    /// `DBO` is a namespace of its own and is still created.
    #[test]
    fn a_built_in_namespace_in_another_case_is_not_planned_where_case_folds() {
        let in_ns = |ns: &str, name: &str| TableInfo {
            schema: Some(ns.into()),
            ..table(name, &[("id", "int")])
        };
        let source = DbSchema {
            names_ignore_case: false,
            ..ci(vec![in_ns("DBO", "t")])
        };
        let c = SchemaComparison::of(&ci(vec![]), &source, SqlDialect::MsSql);
        assert!(c.new_namespaces.is_empty(), "{:?}", c.new_namespaces);

        let cs_target = DbSchema {
            names_ignore_case: false,
            ..ci(vec![])
        };
        let c = SchemaComparison::of(&cs_target, &source, SqlDialect::MsSql);
        assert_eq!(c.new_namespaces, vec!["DBO".to_string()]);
    }

    #[test]
    fn a_namespace_the_target_holds_in_another_case_is_not_planned() {
        let in_ns = |ns: &str, name: &str| TableInfo {
            schema: Some(ns.into()),
            ..table(name, &[("id", "int")])
        };
        let target = DbSchema {
            namespaces: vec!["Sales".into()],
            ..ci(vec![])
        };
        let c = SchemaComparison::of(&target, &ci(vec![in_ns("sales", "t")]), SqlDialect::MsSql);
        assert!(c.new_namespaces.is_empty(), "{:?}", c.new_namespaces);
        let s = c.plan(|_| true).emit();
        assert!(!s.iter().any(|x| x.contains("CREATE SCHEMA")), "{s:#?}");

        let source = DbSchema {
            names_ignore_case: false,
            ..ci(vec![in_ns("Sales", "t"), in_ns("SALES", "u")])
        };
        let s = SchemaComparison::of(&ci(vec![]), &source, SqlDialect::MsSql)
            .plan(|_| true)
            .emit();
        let schemas: Vec<&String> = s.iter().filter(|x| x.contains("CREATE SCHEMA")).collect();
        assert_eq!(schemas.len(), 1, "{s:#?}");
        assert!(position(&s, "CREATE SCHEMA") < position(&s, "CREATE TABLE"));
    }

    /// **Two source objects one case-insensitive target cannot tell apart are
    /// said, not collapsed** (CMP-05): folded to one key, the second
    /// overwrote the first, and one table was never planned or named. The
    /// one the target already spells is the one compared.
    #[test]
    fn two_source_objects_differing_only_in_case_are_named_not_collapsed() {
        let source = DbSchema {
            names_ignore_case: false,
            ..ci(vec![
                tsql_table("Orders", &[("id", "int")]),
                tsql_table("orders", &[("id", "int")]),
            ])
        };
        let c = SchemaComparison::of(&ci(vec![]), &source, SqlDialect::MsSql);
        assert_eq!(c.entries.len(), 1, "{:?}", keys(&c));
        let omitted = c.plan(|_| true).omitted().join("\n");
        assert!(
            omitted.contains("dbo.Orders") && omitted.contains("dbo.orders"),
            "{omitted}"
        );
        // The target's own spelling is the one compared.
        let c = SchemaComparison::of(
            &ci(vec![tsql_table("orders", &[("id", "int")])]),
            &source,
            SqlDialect::MsSql,
        );
        assert_eq!(find(&c, "table:dbo.orders").status, ObjectStatus::Same);
        assert!(
            c.notes().iter().any(|n| n.starts_with("table dbo.Orders")),
            "{:?}",
            c.notes()
        );
    }

    /// **A replaced type is dropped once the tables that used it are gone**
    /// (S4.2-L1-03): a replaced alias type, XML schema collection or
    /// sequence ran in the type phase, ahead of the table drops in the same
    /// plan that release it, and its `DROP` was refused (Msg 3732) though the
    /// plan's next statements removed the only user. Where no table on the
    /// right uses it, it waits for them.
    #[test]
    fn a_replaced_type_waits_for_the_table_drops_that_release_it() {
        use crate::schema::TsqlObjectKind as T;
        let code = |base: &str| {
            tsql(
                "code",
                T::AliasType {
                    base: base.into(),
                    nullable: true,
                },
            )
        };
        let legacy = tsql_table("legacy", &[("c", "dbo.code")]);
        let s = SchemaComparison::of(
            &with_tsql(vec![legacy], vec![code("nvarchar(10)")]),
            &with_tsql(vec![], vec![code("nvarchar(20)")]),
            SqlDialect::MsSql,
        )
        .plan(|_| true)
        .emit();
        let at = |needle: &str| {
            s.iter()
                .position(|x| x.contains(needle))
                .unwrap_or_else(|| panic!("no {needle} in {s:#?}"))
        };
        assert!(
            at("DROP TABLE [dbo].[legacy]") < at("DROP TYPE [dbo].[code]"),
            "{s:#?}"
        );
        // A table on the right that uses it still needs it first.
        let user = tsql_table("users", &[("c", "dbo.code")]);
        let s = SchemaComparison::of(
            &with_tsql(vec![], vec![code("nvarchar(10)")]),
            &with_tsql(vec![user], vec![code("nvarchar(20)")]),
            SqlDialect::MsSql,
        )
        .plan(|_| true)
        .emit();
        let at = |needle: &str| {
            s.iter()
                .position(|x| x.contains(needle))
                .unwrap_or_else(|| panic!("no {needle} in {s:#?}"))
        };
        assert!(
            at("CREATE TYPE [dbo].[code]") < at("CREATE TABLE [dbo].[users]"),
            "{s:#?}"
        );
    }

    /// **A rule or default bound to an alias type is said, not silently
    /// dropped** (S4.2-L1-07): the comparison created the type without it
    /// and then called the two databases the same, while the dump names
    /// exactly this loss. A binding the source has and the target lacks is
    /// an omission line in every plan.
    #[test]
    fn an_alias_types_binding_the_target_lacks_is_disclosed() {
        use crate::schema::{TsqlObjectKind as T, TsqlTypeBinding};
        let qty = tsql(
            "qty",
            T::AliasType {
                base: "int".into(),
                nullable: true,
            },
        );
        let bound = |rule: Option<&str>| DbSchema {
            tsql_type_bindings: rule
                .map(|r| TsqlTypeBinding {
                    schema: Some("dbo".into()),
                    type_name: "qty".into(),
                    default: None,
                    rule: Some(r.into()),
                })
                .into_iter()
                .collect(),
            ..with_tsql(vec![], vec![qty.clone()])
        };
        let c = SchemaComparison::of(
            &DbSchema::default(),
            &bound(Some("[dbo].[rl_pos]")),
            SqlDialect::MsSql,
        );
        let omitted = c.plan(|_| true).omitted().join(" ");
        assert!(
            omitted.contains("qty") && omitted.contains("rl_pos"),
            "{omitted}"
        );
        // The same binding on both sides says nothing.
        let c = SchemaComparison::of(
            &bound(Some("[dbo].[rl_pos]")),
            &bound(Some("[dbo].[rl_pos]")),
            SqlDialect::MsSql,
        );
        assert!(
            c.plan(|_| true).omitted().is_empty(),
            "{:?}",
            c.plan(|_| true).omitted()
        );
    }

    /// **A standing note keeps an all-`Same` comparison from claiming a
    /// match** (CMP-03): once the type existed on both sides, every entry
    /// was `Same`, the view read "These two schemas match, object for
    /// object", Preview was disabled — and the binding note, carried only by
    /// a plan's omitted list, appeared nowhere.
    #[test]
    fn a_standing_note_keeps_an_all_same_comparison_from_claiming_a_match() {
        use crate::schema::{TsqlObjectKind as T, TsqlTypeBinding};
        let qty = tsql(
            "qty",
            T::AliasType {
                base: "int".into(),
                nullable: true,
            },
        );
        let target = with_tsql(vec![], vec![qty.clone()]);
        let source = DbSchema {
            tsql_type_bindings: vec![TsqlTypeBinding {
                schema: Some("dbo".into()),
                type_name: "qty".into(),
                default: None,
                rule: Some("[dbo].[rl_pos]".into()),
            }],
            ..with_tsql(vec![], vec![qty])
        };
        let c = SchemaComparison::of(&target, &source, SqlDialect::MsSql);
        assert_eq!(c.differences().count(), 0);
        assert_eq!(c.remarks.len(), 1, "{:?}", c.remarks);
        let unfiltered = RowFilter {
            query: "",
            show_same: false,
        };
        assert!(c.rows(unfiltered, &HashSet::new()).is_empty());
        assert_eq!(c.empty_reason(unfiltered), EmptyRows::AgreesExceptNoted);
        assert!(!c.empty_reason(unfiltered).message().contains("match"));
    }

    /// **A sequence's start is not compared either** (S4.2-L1-01): `ALTER
    /// SEQUENCE … RESTART WITH` rewrites `sys.sequences.start_value`
    /// (measured on 2022), so a sequence merely restarted on one side came
    /// out Differing, and the default-ticked plan dropped and re-created it
    /// at the other's start — under keys the counter had already handed out.
    #[test]
    fn a_restarted_sequence_is_the_same_sequence() {
        use crate::schema::TsqlObjectKind as T;
        let restarted = {
            let mut s = tsql_sequence("1", Some("5000"));
            if let T::Sequence { start, .. } = &mut s.kind {
                *start = "5000".into();
            }
            s
        };
        let c = SchemaComparison::of(
            &with_tsql(vec![], vec![restarted.clone()]),
            &with_tsql(vec![], vec![tsql_sequence("1", None)]),
            SqlDialect::MsSql,
        );
        assert_eq!(find(&c, "sequence:dbo.order_no").status, ObjectStatus::Same);
        // A new type is still a difference, re-created at the target's start
        // rather than reset to the source's.
        let mut retyped = tsql_sequence("1", None);
        if let T::Sequence { data_type, .. } = &mut retyped.kind {
            *data_type = "int".into();
        }
        let c = SchemaComparison::of(
            &with_tsql(vec![], vec![restarted]),
            &with_tsql(vec![], vec![retyped]),
            SqlDialect::MsSql,
        );
        let e = find(&c, "sequence:dbo.order_no");
        assert_eq!(e.status, ObjectStatus::Differing);
        let sql = e.changes.emit().join("\n");
        assert!(
            sql.contains("AS int") && sql.contains("START WITH 5000"),
            "{sql}"
        );
    }

    /// **The target's start is kept only where the source's range holds
    /// it**: a source at `START 1000 MINVALUE 1000` against a target at
    /// `START 1 MINVALUE 1` took the target's 1, so a type change created
    /// `START WITH 1 … MINVALUE 1000` (Msg 11703) and an unchanged type
    /// altered `MINVALUE 1000` under a counter at 1 (Msg 11704) — both
    /// measured on 2022, and the whole migration rolled back. Out of range,
    /// the source's own start stands, and the sequence is re-created there.
    #[test]
    fn a_target_start_outside_the_sources_range_is_not_kept() {
        use crate::schema::TsqlObjectKind as T;
        let seq = |ty: &str, start: &str, min: &str, max: &str| {
            let mut s = tsql_sequence("1", None);
            if let T::Sequence {
                data_type,
                start: st,
                min: lo,
                max: hi,
                ..
            } = &mut s.kind
            {
                *data_type = ty.into();
                *st = start.into();
                *lo = min.into();
                *hi = max.into();
            }
            s
        };
        let big = "9223372036854775807";
        let sql = |target: TsqlObject, source: TsqlObject| {
            let c = SchemaComparison::of(
                &with_tsql(vec![], vec![target]),
                &with_tsql(vec![], vec![source]),
                SqlDialect::MsSql,
            );
            let e = find(&c, "sequence:dbo.order_no");
            assert_eq!(e.status, ObjectStatus::Differing);
            e.changes.emit().join("\n")
        };
        // Below the source's minimum, with a type change and without one.
        let s = sql(
            seq("bigint", "1", "1", big),
            seq("int", "1000", "1000", "2147483647"),
        );
        assert!(s.contains("START WITH 1000"), "{s}");
        let s = sql(
            seq("bigint", "1", "1", big),
            seq("bigint", "1000", "1000", big),
        );
        assert!(
            s.contains("CREATE SEQUENCE") && s.contains("START WITH 1000"),
            "{s}"
        );
        // A target restarted past the source's maximum.
        let s = sql(
            seq("bigint", "5000", "1", big),
            seq("bigint", "1", "1", "2000"),
        );
        assert!(
            s.contains("CREATE SEQUENCE") && s.contains("START WITH 1\n"),
            "{s}"
        );
        // Within it, the target's start still stands (S4.2-L1-01).
        let s = sql(
            seq("bigint", "500", "1", big),
            seq("bigint", "1", "1", "2000"),
        );
        assert_eq!(s, "ALTER SEQUENCE [dbo].[order_no] MAXVALUE 2000;");
    }

    /// **A range the target's counter has already left is held back, not
    /// planned.** Starts that agree leave the sequence altered in place, and
    /// `ALTER SEQUENCE … MAXVALUE 2000` over a counter that has handed out
    /// 5000 is Msg 11704 — the migration rolled back at that statement. A
    /// `RESTART` or a re-create would make the server take it, and would hand
    /// out again values the tables already hold, so the comparison does
    /// neither: the entry is left out of every plan, and its omission says
    /// why and what to do. A counter inside the range, or one never used,
    /// alters as before; a re-create starts a fresh counter and is not held.
    #[test]
    fn a_range_the_targets_counter_has_left_is_held_back() {
        use crate::schema::TsqlObjectKind as T;
        let seq = |min: &str, max: &str, last: Option<&str>| {
            let mut s = tsql_sequence("1", last);
            if let T::Sequence {
                min: lo, max: hi, ..
            } = &mut s.kind
            {
                *lo = min.into();
                *hi = max.into();
            }
            s
        };
        let big = "9223372036854775807";
        let compare = |target: TsqlObject, source: TsqlObject| {
            SchemaComparison::of(
                &with_tsql(vec![], vec![target]),
                &with_tsql(vec![], vec![source]),
                SqlDialect::MsSql,
            )
        };
        let c = compare(seq("1", big, Some("5000")), seq("1", "2000", None));
        let e = find(&c, "sequence:dbo.order_no");
        assert_eq!(e.status, ObjectStatus::Differing);
        assert!(e.unplannable(), "{:?}", e.changes.emit());
        let plan = c.plan(|_| true);
        assert!(plan.emit().is_empty(), "{:?}", plan.emit());
        assert_eq!(plan.omitted().len(), 1, "{:?}", plan.omitted());
        assert!(
            plan.omitted()[0].contains("5000") && plan.omitted()[0].contains("RESTART"),
            "{:?}",
            plan.omitted()
        );
        // And said where it can be read with nothing to plan: the omitted
        // list belongs to a preview that a lone held-back entry never opens.
        assert_eq!(c.standing_notes(), plan.omitted());
        // Below a raised minimum, the same.
        let c = compare(seq("1", big, Some("5")), seq("100", big, None));
        assert!(find(&c, "sequence:dbo.order_no").unplannable());
        // Inside the new range, or never used: altered as before.
        let c = compare(seq("1", big, Some("1500")), seq("1", "2000", None));
        assert!(!find(&c, "sequence:dbo.order_no").unplannable());
        let c = compare(seq("1", big, None), seq("1", "2000", None));
        assert!(!find(&c, "sequence:dbo.order_no").unplannable());
        // A type change re-creates it, with a fresh counter: not held.
        let mut source = seq("1", "2000", None);
        if let T::Sequence { data_type, .. } = &mut source.kind {
            *data_type = "int".into();
        }
        let c = compare(seq("1", big, Some("5000")), source);
        assert!(!find(&c, "sequence:dbo.order_no").unplannable());
    }

    /// **A synonym naming its own database is re-addressed like a foreign
    /// key's `ref_schema`**: `[shop_dev].[dbo].[orders]` read from `shop_dev`
    /// and `[shop_prod].[dbo].[orders]` read from `shop_prod` each stand for
    /// their own database's table, and are the same synonym. Left as read,
    /// the plan repointed the left synonym at the right database, so every
    /// read and write through it landed there. A target in a third database
    /// is an address about the object and still compares as read.
    #[test]
    fn a_synonym_naming_its_own_database_is_compared_as_its_own() {
        use crate::schema::TsqlObjectKind as T;
        let syn = |target: &[&str]| {
            tsql(
                "o",
                T::Synonym {
                    target: target.iter().map(|p| p.to_string()).collect(),
                },
            )
        };
        let side = |db: &str, target: &[&str]| DbSchema {
            database: Some(db.into()),
            ..with_tsql(vec![], vec![syn(target)])
        };
        let status = |l: &DbSchema, r: &DbSchema| {
            find(
                &SchemaComparison::of(l, r, SqlDialect::MsSql),
                "synonym:dbo.o",
            )
            .status
        };
        let own = status(
            &side("shop_dev", &["shop_dev", "dbo", "orders"]),
            &side("shop_prod", &["SHOP_PROD", "dbo", "orders"]),
        );
        assert_eq!(own, ObjectStatus::Same);
        let third = status(
            &side("shop_dev", &["archive", "dbo", "orders"]),
            &side("shop_prod", &["archive", "dbo", "orders"]),
        );
        assert_eq!(third, ObjectStatus::Same);
        let elsewhere = status(
            &side("shop_dev", &["archive", "dbo", "orders"]),
            &side("shop_prod", &["shop_prod", "dbo", "orders"]),
        );
        assert_eq!(elsewhere, ObjectStatus::Differing);
        // A linked server's database of the same name is another server's.
        let linked = status(
            &side("shop_dev", &["srv", "shop_dev", "dbo", "orders"]),
            &side("shop_prod", &["srv", "shop_prod", "dbo", "orders"]),
        );
        assert_eq!(linked, ObjectStatus::Differing);
        // A four-part target with no server is this server's database.
        let no_server = status(
            &side("shop_dev", &["", "shop_dev", "dbo", "orders"]),
            &side("shop_prod", &["", "shop_prod", "dbo", "orders"]),
        );
        assert_eq!(no_server, ObjectStatus::Same);
        // A left side that recorded no address gets the bare two-part name,
        // the one that means "this database".
        let anonymous = DbSchema {
            database: None,
            ..side("x", &["dbo", "orders"])
        };
        let to_bare = status(
            &anonymous,
            &side("shop_prod", &["shop_prod", "dbo", "orders"]),
        );
        assert_eq!(to_bare, ObjectStatus::Same);
    }

    /// **Either side's own-database target compares as its two-part name**
    /// (CMP-07): only the source's was re-addressed, so a target synonym
    /// SSMS wrote as `[shop_dev].[dbo].[orders]` against a source's
    /// `[dbo].[orders]` — the same table — compared Differing, and the plan
    /// dropped and re-created it (or the replace guard refused it, over its
    /// grants). The normalising is the comparison's alone: a real difference
    /// is still created with the source's target as written.
    #[test]
    fn an_own_database_synonym_target_compares_the_same_on_either_side() {
        use crate::schema::TsqlObjectKind as T;
        let side = |db: &str, target: &[&str]| DbSchema {
            database: Some(db.into()),
            ..with_tsql(
                vec![],
                vec![tsql(
                    "o",
                    T::Synonym {
                        target: target.iter().map(|p| p.to_string()).collect(),
                    },
                )],
            )
        };
        let entry = |l: DbSchema, r: DbSchema| {
            find(
                &SchemaComparison::of(&l, &r, SqlDialect::MsSql),
                "synonym:dbo.o",
            )
            .clone()
        };
        let e = entry(
            side("shop_dev", &["shop_dev", "dbo", "orders"]),
            side("shop_prod", &["dbo", "orders"]),
        );
        assert_eq!(e.status, ObjectStatus::Same);
        let e = entry(
            side("shop_dev", &["dbo", "orders"]),
            side("shop_prod", &["shop_prod", "dbo", "orders"]),
        );
        assert_eq!(e.status, ObjectStatus::Same);
        let e = entry(
            side("shop_dev", &["", "SHOP_DEV", "dbo", "orders"]),
            side("shop_prod", &["dbo", "orders"]),
        );
        assert_eq!(e.status, ObjectStatus::Same);
        // A real difference is created as the source wrote it.
        let e = entry(
            side("shop_dev", &["shop_dev", "dbo", "orders"]),
            side("shop_prod", &["dbo", "items"]),
        );
        assert_eq!(e.status, ObjectStatus::Differing);
        let sql = e.changes.emit().join("\n");
        assert!(sql.contains("FOR [dbo].[items];"), "{sql}");
    }

    /// **The plan creates them in the order their uses need**: an XML schema
    /// collection, then an alias type, then a sequence and a synonym, all
    /// before the table whose columns may use them and the view that may read
    /// through the synonym — a view over a synonym not yet created is Msg 208,
    /// while a synonym takes a target that does not exist yet (both measured
    /// on 2022). Dropped, they go after the tables, the synonym first.
    #[test]
    fn sql_servers_objects_are_planned_around_the_tables_that_use_them() {
        use crate::schema::TsqlObjectKind as T;
        let objects = vec![
            tsql(
                "customers",
                T::Synonym {
                    target: vec!["dbo".into(), "t".into()],
                },
            ),
            tsql_sequence("1", None),
            tsql(
                "code",
                T::AliasType {
                    base: "nvarchar(10)".into(),
                    nullable: true,
                },
            ),
            tsql(
                "invoice",
                T::XmlSchemaCollection {
                    definition: "<xsd:schema xmlns:xsd=\"x\"/>".into(),
                },
            ),
        ];
        let t = TableInfo {
            schema: Some("dbo".into()),
            ..table("t", &[("id", "int")])
        };
        let v = TableInfo {
            schema: Some("dbo".into()),
            is_view: true,
            create_sql: Some("CREATE VIEW dbo.v AS SELECT id FROM dbo.customers".into()),
            ..table("v", &[("id", "int")])
        };
        let full = with_tsql(vec![t, v], objects);
        let empty = DbSchema::default();
        let at = |stmts: &[String], needle: &str| {
            stmts
                .iter()
                .position(|s| s.starts_with(needle))
                .unwrap_or_else(|| panic!("no {needle} in {stmts:#?}"))
        };
        let create = SchemaComparison::of(&empty, &full, SqlDialect::MsSql)
            .plan(|_| true)
            .emit();
        let order = [
            "CREATE XML SCHEMA COLLECTION",
            "CREATE TYPE",
            "CREATE SEQUENCE",
            "CREATE SYNONYM",
            "CREATE TABLE",
            "CREATE VIEW",
        ];
        for w in order.windows(2) {
            assert!(at(&create, w[0]) < at(&create, w[1]), "{w:?}: {create:#?}");
        }
        let drop = SchemaComparison::of(&full, &empty, SqlDialect::MsSql)
            .plan(|_| true)
            .emit();
        assert!(
            at(&drop, "DROP TABLE") < at(&drop, "DROP SYNONYM"),
            "{drop:#?}"
        );
        assert!(
            at(&drop, "DROP SYNONYM") < at(&drop, "DROP TYPE"),
            "{drop:#?}"
        );
        assert!(
            at(&drop, "DROP TYPE") < at(&drop, "DROP XML SCHEMA COLLECTION"),
            "{drop:#?}"
        );
    }

    /// A foreign key onto `to`, on a column named `other`.
    fn fk_to(to: &str) -> ForeignKeyInfo {
        ForeignKeyInfo {
            name: format!("fk_{to}"),
            columns: vec!["other".to_string()],
            ref_table: to.to_string(),
            ref_columns: vec!["id".to_string()],
            ..Default::default()
        }
    }

    /// The plan's statements' leading words, in order — enough to read a
    /// dependency order off without depending on whole statement text.
    fn heads(plan: &SchemaPlan) -> Vec<String> {
        plan.emit()
            .iter()
            .map(|s| s.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
            .collect()
    }

    // ── the ordering axis: status, not kind ──────────────────────────────────
    //
    // Every ordering test above this line varies the `CompareKind` and asserts a
    // `Vec<CompareKind>`, holding `ObjectStatus` fixed — which covers the axis
    // `kind_rank` owns and leaves the axis `phase` owns at zero. That is the
    // axis carrying dependency ordering *between* creates, alters and drops,
    // and every ordering bug this module has had lived on it. These pin it.

    /// **A new table referencing a column an `ALTER` has yet to add.** Right has
    /// `child(other) REFERENCES parent(code)` and `parent` gains `code` in the
    /// same comparison — one create, one alter. Creates ran as a whole phase
    /// before alters, so `CREATE TABLE child` went out first, MySQL refused it,
    /// and the rest of the plan was already half-applied.
    ///
    /// Creates and alters now share one phase ordered by the **right** schema's
    /// foreign-key order, which answers both directions of this at once.
    #[test]
    fn an_alter_that_a_create_depends_on_runs_before_it() {
        let parent_l = table("parent", &[("id", "int")]);
        let parent_r = table("parent", &[("id", "int"), ("code", "int")]);
        let mut child = table("child", &[("id", "int"), ("other", "int")]);
        child.foreign_keys = vec![fk_to("parent")];

        let c = mysql(schema_of(vec![parent_l]), schema_of(vec![parent_r, child]));
        let h = heads(&c.plan(|_| true));
        let alter = h.iter().position(|s| s.contains("`parent`"));
        let create = h.iter().position(|s| s.contains("`child`"));
        assert!(
            alter < create,
            "the ALTER adding parent.code must precede the CREATE naming it: {h:?}"
        );
    }

    /// **And the other direction, which a plain swap of the two phases would
    /// have broken.** An existing table gains a foreign key onto a table only
    /// the right side has: the `CREATE` must come first.
    #[test]
    fn a_create_that_an_alter_depends_on_runs_before_it() {
        let existing_l = table("orders", &[("id", "int"), ("other", "int")]);
        let mut existing_r = table("orders", &[("id", "int"), ("other", "int")]);
        existing_r.foreign_keys = vec![fk_to("customers")];
        let customers = table("customers", &[("id", "int")]);

        let c = mysql(
            schema_of(vec![existing_l]),
            schema_of(vec![existing_r, customers]),
        );
        let h = heads(&c.plan(|_| true));
        let create = h.iter().position(|s| s.contains("`customers`"));
        let alter = h.iter().position(|s| s.contains("`orders`"));
        assert!(
            create < alter,
            "the CREATE must precede the ALTER whose foreign key names it: {h:?}"
        );
    }

    /// **Two altered tables have a dependency order too.** `fk_rank` reached
    /// only the create and drop phases, so two `Differing` tables sorted
    /// alphabetically: `a_child` before `z_parent`, and the `ALTER` adding the
    /// referenced column ran second.
    #[test]
    fn two_altered_tables_are_ordered_by_their_foreign_keys_not_their_names() {
        let a_l = table("a_child", &[("id", "int"), ("other", "int")]);
        let mut a_r = table("a_child", &[("id", "int"), ("other", "int")]);
        a_r.foreign_keys = vec![fk_to("z_parent")];
        let z_l = table("z_parent", &[("id", "int")]);
        let z_r = table("z_parent", &[("id", "int"), ("code", "int")]);

        let c = mysql(schema_of(vec![a_l, z_l]), schema_of(vec![a_r, z_r]));
        let h = heads(&c.plan(|_| true));
        let child = h.iter().position(|s| s.contains("`a_child`"));
        let parent = h.iter().position(|s| s.contains("`z_parent`"));
        assert!(
            parent < child,
            "alphabetical is not a dependency order: {h:?}"
        );
    }

    /// **A view is created after the view it selects from.** `fk_rank` filtered
    /// views out of `order_tables`' `chosen`, so the view-dependency half of
    /// that sort — which exists because `CREATE VIEW ... FROM other_view` on a
    /// target lacking `other_view` is ERROR 1146 — never ran, and two created
    /// views sorted by name.
    #[test]
    fn a_view_is_created_after_the_view_its_body_selects_from() {
        let base = view("z_detail", "SELECT 1 AS n");
        let on_top = view("a_totals", "SELECT sum(n) FROM z_detail");
        let c = mysql(schema_of(vec![]), schema_of(vec![on_top, base]));
        let h = heads(&c.plan(|_| true));
        let detail = h.iter().position(|s| s.contains("z_detail"));
        let totals = h.iter().position(|s| s.contains("a_totals"));
        assert!(
            detail < totals,
            "a view's body names the view above it: {h:?}"
        );
    }

    /// **A drop-only cycle is a cycle.** `plan.cycles` was gated on the plan
    /// creating a table, and the comment defending that gate said "a plan of
    /// pure alters **or drops** is unaffected". It is not: `DROP TABLE b` before
    /// `DROP TABLE a` is refused at statement 1 when each references the other,
    /// and neither MySQL nor MariaDB rolls DDL back.
    #[test]
    fn a_drop_only_plan_reports_its_cycle() {
        let mut a = table("a", &[("id", "int"), ("other", "int")]);
        a.foreign_keys = vec![fk_to("b")];
        let mut b = table("b", &[("id", "int"), ("other", "int")]);
        b.foreign_keys = vec![fk_to("a")];
        let c = mysql(schema_of(vec![a, b]), schema_of(vec![]));
        let plan = c.plan(|_| true);
        assert!(
            plan.cycles,
            "two mutually referencing drops cannot be ordered"
        );
        assert!(plan.destructive().iter().any(|r| r.contains("cycle")));
    }

    /// **And the two cycles are different facts about different schemas.** The
    /// *left* side is tangled and the right side is not — the migration is
    /// exactly the untangling, plus one unreferenced new table. `cycles = c1 ||
    /// c2` folded the left side's drop-order tangle into the create-order
    /// warning, so this plan got the cycle sentence and "This can't be undone"
    /// over a `CREATE TABLE` that references nothing at all.
    #[test]
    fn a_left_side_cycle_does_not_warn_a_plan_that_only_creates() {
        let mut a = table("a", &[("id", "int"), ("other", "int")]);
        a.foreign_keys = vec![fk_to("b")];
        let mut b = table("b", &[("id", "int"), ("other", "int")]);
        b.foreign_keys = vec![fk_to("a")];
        let left = schema_of(vec![a.clone(), b.clone()]);
        // The right side keeps both tables and drops the foreign keys, so its
        // own create order is untangled.
        let (mut a_r, mut b_r) = (a, b);
        a_r.foreign_keys.clear();
        b_r.foreign_keys.clear();
        let right = schema_of(vec![a_r, b_r, table("fresh", &[("id", "int")])]);
        let c = mysql(left, right);
        assert!(c.cycles_drop, "the left side is the tangled one");
        assert!(!c.cycles_create, "the right side is not");
        let plan = c.plan(|_| true);
        assert!(
            !plan.cycles,
            "nothing here is dropped, and the creation order is satisfiable"
        );
        assert!(!plan.destructive().iter().any(|r| r.contains("cycle")));
    }

    // ── pairing and status ───────────────────────────────────────────────────

    #[test]
    fn two_identical_schemas_are_all_same() {
        let t = || schema_of(vec![table("city", &[("id", "int")])]);
        let c = mysql(t(), t());
        assert_eq!(c.counts().same, 1);
        assert_eq!(c.counts().differences(), 0);
        assert_eq!(find(&c, "table:city").status, ObjectStatus::Same);
    }

    #[test]
    fn a_table_only_the_left_side_has_is_only_left() {
        let c = mysql(
            schema_of(vec![table("gone", &[("id", "int")])]),
            schema_of(vec![]),
        );
        assert_eq!(find(&c, "table:gone").status, ObjectStatus::OnlyLeft);
        assert_eq!(c.counts().only_left, 1);
    }

    #[test]
    fn a_table_only_the_right_side_has_is_only_right() {
        let c = mysql(
            schema_of(vec![]),
            schema_of(vec![table("fresh", &[("id", "int")])]),
        );
        assert_eq!(find(&c, "table:fresh").status, ObjectStatus::OnlyRight);
        assert_eq!(c.counts().only_right, 1);
    }

    #[test]
    fn a_table_with_an_extra_column_on_the_right_is_differing() {
        let c = mysql(
            schema_of(vec![table("city", &[("id", "int")])]),
            schema_of(vec![table(
                "city",
                &[("id", "int"), ("name", "varchar(80)")],
            )]),
        );
        assert_eq!(find(&c, "table:city").status, ObjectStatus::Differing);
    }

    #[test]
    fn the_status_is_the_differs_verdict_and_nothing_else() {
        // The property the module doc claims: differing iff the change set is
        // non-empty, in both directions. Asserted over every entry rather than
        // one, because the failure this guards is a status computed beside the
        // differ instead of from it.
        let c = mysql(
            schema_of(vec![
                table("same", &[("id", "int")]),
                table("changed", &[("id", "int")]),
                table("gone", &[("id", "int")]),
            ]),
            schema_of(vec![
                table("same", &[("id", "int")]),
                table("changed", &[("id", "int"), ("extra", "int")]),
                table("fresh", &[("id", "int")]),
            ]),
        );
        assert_eq!(c.entries.len(), 4);
        for e in &c.entries {
            assert_eq!(
                e.changes.is_empty(),
                e.status == ObjectStatus::Same,
                "{} claims {:?} with {} changes",
                e.key(),
                e.status,
                e.changes.len()
            );
        }
    }

    #[test]
    fn the_left_sides_flavour_is_what_the_plan_targets() {
        // MariaDB's ALTER TABLE loses a column's own CHECK where MySQL's does
        // not, and it is the left server that reads the statements.
        let left = DbSchema {
            tables: vec![table("city", &[("id", "int")])],
            flavour: crate::schema::ServerFlavour::MariaDb,
            ..Default::default()
        };
        let right = DbSchema {
            tables: vec![table("city", &[("id", "int"), ("extra", "int")])],
            flavour: crate::schema::ServerFlavour::MySql,
            ..Default::default()
        };
        let c = SchemaComparison::of(&left, &right, SqlDialect::MySql);
        assert_eq!(
            find(&c, "table:city").changes.flavour,
            crate::schema::ServerFlavour::MariaDb
        );
    }

    // ── kinds ────────────────────────────────────────────────────────────────

    #[test]
    fn a_view_is_compared_as_a_view_not_a_table() {
        let c = mysql(
            schema_of(vec![view("v", "select 1")]),
            schema_of(vec![view("v", "select 2")]),
        );
        let e = find(&c, "view:v");
        assert_eq!(e.kind, CompareKind::View);
        assert_eq!(e.status, ObjectStatus::Differing);
    }

    #[test]
    fn a_name_that_is_a_table_here_and_a_view_there_is_a_drop_and_a_create() {
        // Not a "differing table": no ALTER turns one into the other, so the
        // honest reading is two objects that happen to share a name.
        let c = mysql(
            schema_of(vec![table("thing", &[("id", "int")])]),
            schema_of(vec![view("thing", "select 1")]),
        );
        assert_eq!(find(&c, "table:thing").status, ObjectStatus::OnlyLeft);
        assert_eq!(find(&c, "view:thing").status, ObjectStatus::OnlyRight);
    }

    #[test]
    fn a_trigger_is_its_own_entry_keyed_by_its_table() {
        let mut l = table("city", &[("id", "int")]);
        l.triggers = vec![trigger("t_ins", "city", "SET @a = 1")];
        let mut r = table("city", &[("id", "int")]);
        r.triggers = vec![trigger("t_ins", "city", "SET @a = 2")];
        let c = mysql(schema_of(vec![l]), schema_of(vec![r]));
        let e = find(&c, "trigger:city.t_ins");
        assert_eq!(e.kind, CompareKind::Trigger);
        assert_eq!(e.status, ObjectStatus::Differing);
        assert_eq!(e.label(), "city.t_ins");
    }

    #[test]
    fn a_trigger_the_right_side_added_is_only_right() {
        let l = table("city", &[("id", "int")]);
        let mut r = table("city", &[("id", "int")]);
        r.triggers = vec![trigger("t_ins", "city", "SET @a = 1")];
        let c = mysql(schema_of(vec![l]), schema_of(vec![r]));
        assert_eq!(
            find(&c, "trigger:city.t_ins").status,
            ObjectStatus::OnlyRight
        );
        // The table itself is untouched — a trigger is not a table difference.
        assert_eq!(find(&c, "table:city").status, ObjectStatus::Same);
    }

    #[test]
    fn two_routines_of_the_same_name_but_different_kinds_are_separate_objects() {
        let f = |kind: RoutineKind| RoutineInfo {
            name: "thing".to_string(),
            kind,
            body: "BEGIN END".to_string(),
            ..Default::default()
        };
        let left = DbSchema {
            routines: vec![std::sync::Arc::new(f(RoutineKind::Function))],
            ..Default::default()
        };
        let right = DbSchema {
            routines: vec![std::sync::Arc::new(f(RoutineKind::Procedure))],
            ..Default::default()
        };
        let c = SchemaComparison::of(&left, &right, SqlDialect::MySql);
        assert_eq!(c.counts().only_left, 1);
        assert_eq!(c.counts().only_right, 1);
        // And they are two keys, not one — a function and a procedure of one
        // name would otherwise collapse into a single tree row.
        assert_eq!(keys(&c).len(), 2);
    }

    #[test]
    fn a_sqlite_table_difference_plans_the_rebuild_not_an_alter() {
        // The three engines are asked the same question and answer it their own
        // way: SQLite cannot add a column with an `ALTER` the designer's other
        // changes need, so `diff` folds the whole table into a rebuild. Pinned
        // because the plan reaches `emit` through the dialect on each set, and a
        // compare that handed SQLite MySQL's shapes would emit statements the
        // engine refuses.
        let c = SchemaComparison::of(
            &schema_of(vec![table("city", &[("id", "int")])]),
            &schema_of(vec![table("city", &[("id", "int"), ("name", "text")])]),
            SqlDialect::Sqlite,
        );
        let e = find(&c, "table:city");
        assert_eq!(e.status, ObjectStatus::Differing);
        assert_eq!(e.changes.dialect, SqlDialect::Sqlite);
        let sql = c.plan(|_| true).editor_script();
        assert!(!sql.contains("MODIFY COLUMN"), "{sql}");
        assert!(sql.contains("\"city\""), "sqlite quotes with \": {sql}");
    }

    #[test]
    fn two_overloads_of_one_function_are_separate_objects() {
        // PostgreSQL overloads on the argument types, so the signature is part
        // of the identity. A key without it pairs the wrong two functions.
        let f = |args: &str| RoutineInfo {
            name: "area".to_string(),
            schema: Some("public".to_string()),
            kind: RoutineKind::Function,
            identity_arguments: args.to_string(),
            body: "SELECT 1".to_string(),
            ..Default::default()
        };
        let left = DbSchema {
            routines: vec![std::sync::Arc::new(f("integer"))],
            ..Default::default()
        };
        let right = DbSchema {
            routines: vec![std::sync::Arc::new(f("text"))],
            ..Default::default()
        };
        let c = SchemaComparison::of(&left, &right, SqlDialect::Postgres);
        assert_eq!(c.counts().only_left, 1);
        assert_eq!(c.counts().only_right, 1);
        assert_eq!(keys(&c).len(), 2);
    }

    #[test]
    fn an_event_only_the_right_side_has_is_only_right() {
        let right = DbSchema {
            events: vec![std::sync::Arc::new(EventInfo {
                name: "nightly".to_string(),
                body: "DO SET @a = 1".to_string(),
                ..Default::default()
            })],
            ..Default::default()
        };
        let c = SchemaComparison::of(&DbSchema::default(), &right, SqlDialect::MySql);
        assert_eq!(find(&c, "event:nightly").status, ObjectStatus::OnlyRight);
    }

    #[test]
    fn an_enum_with_an_added_value_is_differing() {
        let e = |vals: &[&str]| EnumInfo {
            name: "mood".to_string(),
            schema: Some("app".to_string()),
            values: vals.iter().map(|v| v.to_string()).collect(),
            ..Default::default()
        };
        let left = DbSchema {
            enums: vec![e(&["ok"])],
            ..Default::default()
        };
        let right = DbSchema {
            enums: vec![e(&["ok", "sad"])],
            ..Default::default()
        };
        let c = SchemaComparison::of(&left, &right, SqlDialect::Postgres);
        assert_eq!(find(&c, "enum:app.mood").status, ObjectStatus::Differing);
    }

    #[test]
    fn the_default_namespace_is_not_in_a_key() {
        // `display_name` leaves PostgreSQL's `public` off, the same way the
        // schema tree and every tab title do — so a key reads `enum:mood`, not
        // `enum:public.mood`, and a caller matching on one won't miss it.
        let e = EnumInfo {
            name: "mood".to_string(),
            schema: Some("public".to_string()),
            values: vec!["ok".to_string()],
            ..Default::default()
        };
        let right = DbSchema {
            enums: vec![e],
            ..Default::default()
        };
        let c = SchemaComparison::of(&DbSchema::default(), &right, SqlDialect::Postgres);
        assert_eq!(keys(&c), vec!["enum:mood".to_string()]);
    }

    #[test]
    fn a_sequence_a_column_owns_is_not_an_object_of_its_own() {
        // A `serial` column's sequence is created by the column. Comparing it
        // separately proposes a CREATE SEQUENCE the CREATE TABLE already makes.
        // The standalone one beside it is what keeps this from passing by
        // simply finding no sequences at all.
        let seq = |name: &str, owner: Option<SequenceOwner>| SequenceInfo {
            name: name.to_string(),
            schema: Some("app".to_string()),
            owned_by: owner,
            ..Default::default()
        };
        let right = DbSchema {
            sequences: vec![
                seq(
                    "city_id_seq",
                    Some(SequenceOwner {
                        table: "city".to_string(),
                        column: "id".to_string(),
                        internal: true,
                    }),
                ),
                seq("order_no", None),
            ],
            ..Default::default()
        };
        let c = SchemaComparison::of(&DbSchema::default(), &right, SqlDialect::Postgres);
        assert_eq!(
            keys(&c),
            vec!["sequence:app.order_no".to_string()],
            "only the standalone sequence is an object of its own"
        );
    }

    #[test]
    fn a_namespace_is_part_of_an_objects_identity() {
        let t = |ns: &str| TableInfo {
            name: "city".to_string(),
            schema: Some(ns.to_string()),
            columns: vec![col("id", "int")],
            ..Default::default()
        };
        let left = schema_of(vec![t("app")]);
        let right = schema_of(vec![t("other")]);
        let c = SchemaComparison::of(&left, &right, SqlDialect::Postgres);
        assert_eq!(find(&c, "table:app.city").status, ObjectStatus::OnlyLeft);
        assert_eq!(find(&c, "table:other.city").status, ObjectStatus::OnlyRight);
    }

    // ── the plan ─────────────────────────────────────────────────────────────

    #[test]
    fn an_all_same_comparison_plans_nothing() {
        let t = || schema_of(vec![table("city", &[("id", "int")])]);
        let plan = mysql(t(), t()).plan(|_| true);
        assert!(plan.is_empty());
        assert!(plan.emit().is_empty());
    }

    #[test]
    fn a_same_entry_is_never_planned_even_when_included() {
        // `include` says yes to everything; the plan still has to leave the
        // untouched table out, because its set holds no changes to run. The
        // changed table beside it is what proves the filter ran at all.
        let c = mysql(
            schema_of(vec![
                table("city", &[("id", "int")]),
                table("town", &[("id", "int")]),
            ]),
            schema_of(vec![
                table("city", &[("id", "int")]),
                table("town", &[("id", "int"), ("extra", "int")]),
            ]),
        );
        let plan = c.plan(|_| true);
        assert_eq!(plan.len(), 1);
        assert!(
            plan.editor_script().contains("`town`"),
            "{}",
            plan.editor_script()
        );
    }

    #[test]
    fn the_plan_only_holds_the_entries_include_accepted() {
        let c = mysql(
            schema_of(vec![]),
            schema_of(vec![
                table("a", &[("id", "int")]),
                table("b", &[("id", "int")]),
            ]),
        );
        let plan = c.plan(|e| e.name == "a");
        assert_eq!(plan.len(), 1);
        assert!(
            plan.editor_script().contains("`a`"),
            "{}",
            plan.editor_script()
        );
        assert!(
            !plan.editor_script().contains("`b`"),
            "{}",
            plan.editor_script()
        );
    }

    #[test]
    fn only_left_plans_a_drop_and_only_right_plans_a_create() {
        let c = mysql(
            schema_of(vec![table("gone", &[("id", "int")])]),
            schema_of(vec![table("fresh", &[("id", "int")])]),
        );
        let sql = c.plan(|_| true).editor_script().to_uppercase();
        assert!(sql.contains("DROP TABLE"), "{sql}");
        assert!(sql.contains("CREATE TABLE"), "{sql}");
    }

    #[test]
    fn a_drop_is_reported_as_destructive() {
        let c = mysql(
            schema_of(vec![table("gone", &[("id", "int")])]),
            schema_of(vec![]),
        );
        assert!(!c.plan(|_| true).destructive().is_empty());
    }

    #[test]
    fn a_pure_create_is_not_destructive() {
        let c = mysql(
            schema_of(vec![]),
            schema_of(vec![table("fresh", &[("id", "int")])]),
        );
        let plan = c.plan(|_| true);
        assert_eq!(plan.len(), 1, "the create has to be in the plan at all");
        assert!(plan.destructive().is_empty());
    }

    #[test]
    fn the_summaries_are_one_line_per_change() {
        let c = mysql(
            schema_of(vec![table("city", &[("id", "int")])]),
            schema_of(vec![table("city", &[("id", "int"), ("extra", "int")])]),
        );
        let plan = c.plan(|_| true);
        assert_eq!(plan.summaries().len(), plan.sets[0].len());
        assert!(!plan.summaries().is_empty());
    }

    #[test]
    fn every_line_a_plan_shows_names_the_object_it_is_about() {
        // A single set's lines are read under a title naming that one table. A
        // plan has no such title — its subject is a count — so eight dropped
        // tables produced one sentence eight times over "12 objects", on the
        // surface standing between someone and an irreversible DROP.
        let c = mysql(
            schema_of(vec![
                table("gone_a", &[("id", "int")]),
                table("gone_b", &[("id", "int")]),
            ]),
            schema_of(vec![]),
        );
        let plan = c.plan(|_| true);
        let summaries = plan.summaries();
        assert!(
            summaries.iter().any(|s| s.starts_with("gone_a — ")),
            "{summaries:?}"
        );
        assert!(
            summaries.iter().any(|s| s.starts_with("gone_b — ")),
            "{summaries:?}"
        );
        // And the risks, which are the half that matters most.
        let risks = plan.destructive();
        assert_eq!(risks.len(), 2, "{risks:?}");
        assert!(
            risks.iter().any(|r| r.starts_with("gone_a — ")),
            "{risks:?}"
        );
        assert!(
            risks.iter().any(|r| r.starts_with("gone_b — ")),
            "{risks:?}"
        );
        // Two objects, two *distinguishable* lines — the failure was that they
        // were byte-identical.
        assert_ne!(risks[0], risks[1]);
    }

    #[test]
    fn a_namespaced_object_is_named_with_its_namespace_in_a_plans_lines() {
        let t = |ns: &str| TableInfo {
            name: "city".to_string(),
            schema: Some(ns.to_string()),
            columns: vec![col("id", "int")],
            ..Default::default()
        };
        let c = SchemaComparison::of(
            &schema_of(vec![t("app")]),
            &DbSchema::default(),
            SqlDialect::Postgres,
        );
        let risks = c.plan(|_| true).destructive();
        assert!(
            risks.iter().all(|r| r.starts_with("app.city — ")),
            "{risks:?}"
        );
    }

    #[test]
    fn a_withheld_line_names_the_object_whose_tick_has_to_be_cleared() {
        // Apply is refused while anything is withheld. Over one object that is
        // "don't apply half an edit"; over two hundred it is "one of these is
        // blocking the rest", and a bare summary doesn't say which.
        let mut left = table("city", &[("id", "int")]);
        left.indexes = vec![crate::schema::IndexInfo {
            name: "ix_expr".to_string(),
            lossy: true,
            ..Default::default()
        }];
        let mut right = table("city", &[("id", "int"), ("name", "text")]);
        right.indexes = vec![crate::schema::IndexInfo {
            name: "ix_expr".to_string(),
            lossy: true,
            ..Default::default()
        }];
        let c = SchemaComparison::of(
            &schema_of(vec![left]),
            &schema_of(vec![right]),
            SqlDialect::Sqlite,
        );
        let withheld = c.plan(|_| true).unsupported();
        assert!(!withheld.is_empty());
        assert!(
            withheld.iter().all(|w| w.starts_with("city — ")),
            "{withheld:?}"
        );
    }

    #[test]
    fn a_cycle_is_reported_above_apply_when_the_plan_creates_a_table() {
        let fk = |to: &str| ForeignKeyInfo {
            name: format!("fk_{to}"),
            columns: vec!["other".to_string()],
            ref_table: to.to_string(),
            ref_columns: vec!["id".to_string()],
            ..Default::default()
        };
        let mut a = table("a", &[("id", "int"), ("other", "int")]);
        a.foreign_keys = vec![fk("b")];
        let mut b = table("b", &[("id", "int"), ("other", "int")]);
        b.foreign_keys = vec![fk("a")];
        let c = mysql(schema_of(vec![]), schema_of(vec![a, b]));
        assert!(c.cycles());
        let plan = c.plan(|_| true);
        assert!(plan.cycles);
        assert!(
            plan.destructive().iter().any(|r| r.contains("cycle")),
            "{:?}",
            plan.destructive()
        );
        // A cycle is a statement the server will refuse, so the plan cannot
        // call itself reversible.
        assert_eq!(plan.risk_heading(), "This can't be undone");
        // But it is a warning, not a refusal: the statements are all there.
        assert!(plan.unsupported().is_empty());
        assert!(!plan.emit().is_empty());
    }

    #[test]
    fn a_cycle_is_not_reported_for_a_plan_that_creates_no_table() {
        // The inline foreign key in a CREATE is what a cycle breaks. A plan of
        // pure alters is unaffected however tangled the schema is.
        let fk = |to: &str| ForeignKeyInfo {
            name: format!("fk_{to}"),
            columns: vec!["other".to_string()],
            ref_table: to.to_string(),
            ref_columns: vec!["id".to_string()],
            ..Default::default()
        };
        let mut a = table("a", &[("id", "int"), ("other", "int")]);
        a.foreign_keys = vec![fk("b")];
        let mut b = table("b", &[("id", "int"), ("other", "int")]);
        b.foreign_keys = vec![fk("a")];
        let mut a2 = a.clone();
        a2.columns.push(col("extra", "int"));
        let c = mysql(schema_of(vec![a, b.clone()]), schema_of(vec![a2, b]));
        assert!(c.cycles(), "the schema still has the cycle");
        let plan = c.plan(|_| true);
        assert!(!plan.cycles, "but this plan only alters");
        assert!(!plan.destructive().iter().any(|r| r.contains("cycle")));
    }

    #[test]
    fn a_plan_with_no_account_change_exports_exactly_what_the_editor_gets() {
        // The property is "no plaintext password leaves this modal". A
        // comparison produces no account change, so the two are byte-identical
        // — which is why `export_script` exists as a function rather than as a
        // comment claiming the two are interchangeable here.
        //
        // This is an identity by construction — `export_script` returns
        // `editor_script()` on this input — so it pins the *pass-through* and
        // nothing else. The branch that matters is pinned by
        // `a_plan_carrying_an_account_change_does_not_export_the_password`.
        let c = mysql(
            schema_of(vec![]),
            schema_of(vec![table("fresh", &[("id", "int")])]),
        );
        let plan = c.plan(|_| true);
        assert_eq!(plan.export_script(), plan.editor_script());
        assert!(!plan.export_script().is_empty());
    }

    // ── what "select all" means ──────────────────────────────────────────────

    #[test]
    fn select_all_covers_only_what_the_filter_is_showing() {
        let c = mysql(
            schema_of(vec![]),
            schema_of(vec![
                table("user_role", &[("id", "int")]),
                table("user_group", &[("id", "int")]),
                table("invoice", &[("id", "int")]),
            ]),
        );
        let all = c.selectable_keys(RowFilter::default());
        assert_eq!(all.len(), 3);
        let narrowed = c.selectable_keys(RowFilter {
            query: "user_",
            show_same: false,
        });
        assert_eq!(narrowed.len(), 2, "{narrowed:?}");
        assert!(narrowed.iter().all(|k| k.contains("user_")), "{narrowed:?}");
    }

    /// **A table's comparison ticks that table and what hangs off it, by
    /// identity.** The filter it opens with is a name fragment, so `orders`
    /// also shows `orders_archive`; the seed must not tick that one, since the
    /// user asked about `orders`.
    #[test]
    fn a_tables_comparison_ticks_only_that_table_and_its_triggers() {
        let mut orders = table("orders", &[("id", "int")]);
        orders.triggers = vec![trigger("orders_ins", "orders", "SELECT 1;")];
        let mut other = table("orders_archive", &[("id", "int")]);
        other.triggers = vec![trigger("archive_ins", "orders_archive", "SELECT 1;")];
        let c = SchemaComparison::of(
            &schema_of(vec![]),
            &schema_of(vec![orders, other, view("orders_v", "SELECT 1")]),
            SqlDialect::Sqlite,
        );
        let mut keys = c.selectable_keys_of(None, "orders");
        keys.sort();
        assert_eq!(keys, ["table:orders", "trigger:orders.orders_ins"]);
        assert_eq!(c.selectable_keys_of(None, "orders_v"), ["view:orders_v"]);
        assert!(c.selectable_keys_of(None, "nowhere").is_empty());
    }

    /// The namespace is part of the identity: `sales.orders` is not
    /// `archive.orders`.
    #[test]
    fn a_tables_comparison_keeps_to_its_own_namespace() {
        let t = |ns: &str| TableInfo {
            schema: Some(ns.to_string()),
            ..table("orders", &[("id", "int")])
        };
        let c = SchemaComparison::of(
            &DbSchema::default(),
            &schema_of(vec![t("sales"), t("archive")]),
            SqlDialect::Postgres,
        );
        assert_eq!(
            c.selectable_keys_of(Some("sales"), "orders"),
            ["table:sales.orders"]
        );
    }

    #[test]
    fn select_all_never_covers_a_body_that_has_to_be_re_read() {
        let mut t = table("city", &[("id", "int")]);
        t.triggers = vec![trigger("t_ins", "city", "SET @a = 1")];
        let c = mysql(schema_of(vec![]), schema_of(vec![t]));
        let keys = c.selectable_keys(RowFilter::default());
        assert!(keys.iter().any(|k| k.starts_with("table:")), "{keys:?}");
        assert!(
            !keys.iter().any(|k| k.starts_with("trigger:")),
            "a blocked body has no tick to select: {keys:?}"
        );
    }

    #[test]
    fn a_routines_label_carries_its_signature_so_two_overloads_read_apart() {
        // The tree draws `label()`, sorts on it and filters on it. Without the
        // signature two overloads are two identical rows, and ticking one while
        // reading the other is a plan the user cannot see is wrong.
        let f = |args: &str| RoutineInfo {
            name: "area".to_string(),
            schema: Some("app".to_string()),
            kind: RoutineKind::Function,
            identity_arguments: args.to_string(),
            body: "SELECT 1".to_string(),
            ..Default::default()
        };
        let right = DbSchema {
            routines: vec![
                std::sync::Arc::new(f("integer")),
                std::sync::Arc::new(f("text")),
            ],
            ..Default::default()
        };
        let c = SchemaComparison::of(&DbSchema::default(), &right, SqlDialect::Postgres);
        let labels: Vec<String> = c.differences().map(|e| e.label()).collect();
        assert_eq!(labels.len(), 2);
        assert_ne!(labels[0], labels[1], "{labels:?}");
        assert!(
            labels.contains(&"app.area(integer)".to_string()),
            "{labels:?}"
        );
        // And the filter can now separate them, since it matches on the label.
        let narrowed = c.selectable_keys(RowFilter {
            query: "(text)",
            show_same: false,
        });
        assert_eq!(narrowed.len(), 1, "{narrowed:?}");
    }

    // ── ordering ─────────────────────────────────────────────────────────────

    #[test]
    fn a_referenced_table_is_created_before_the_table_referencing_it() {
        // Foreign keys are emitted inline in CREATE TABLE, so the order between
        // two new tables is the difference between a plan that runs and one that
        // fails on an unknown reference.
        let parent = table("parent", &[("id", "int")]);
        let mut child = table("child", &[("id", "int"), ("parent_id", "int")]);
        child.foreign_keys = vec![ForeignKeyInfo {
            name: "fk_parent".to_string(),
            columns: vec!["parent_id".to_string()],
            ref_table: "parent".to_string(),
            ref_columns: vec!["id".to_string()],
            ..Default::default()
        }];
        // Child listed *first*, so insertion order can't accidentally be right,
        // and it sorts before "parent" by name too.
        let c = mysql(schema_of(vec![]), schema_of(vec![child, parent]));
        let sql = c.plan(|_| true).editor_script();
        let at = |n: &str| sql.find(n).unwrap_or_else(|| panic!("no {n} in {sql}"));
        assert!(at("`parent`") < at("`child`"), "{sql}");
        assert!(!c.cycles());
    }

    #[test]
    fn a_referencing_table_is_dropped_before_the_table_it_references() {
        let parent = table("parent", &[("id", "int")]);
        let mut child = table("child", &[("id", "int"), ("parent_id", "int")]);
        child.foreign_keys = vec![ForeignKeyInfo {
            name: "fk_parent".to_string(),
            columns: vec!["parent_id".to_string()],
            ref_table: "parent".to_string(),
            ref_columns: vec!["id".to_string()],
            ..Default::default()
        }];
        let c = mysql(schema_of(vec![parent, child]), schema_of(vec![]));
        let names: Vec<&str> = c.differences().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["child", "parent"]);
    }

    #[test]
    fn a_foreign_key_cycle_is_reported_rather_than_hidden() {
        // No creation order satisfies a cycle. The plan still holds both tables;
        // `cycles` is what says the order alone can't be trusted.
        let fk = |to: &str| ForeignKeyInfo {
            name: format!("fk_{to}"),
            columns: vec!["other".to_string()],
            ref_table: to.to_string(),
            ref_columns: vec!["id".to_string()],
            ..Default::default()
        };
        let mut a = table("a", &[("id", "int"), ("other", "int")]);
        a.foreign_keys = vec![fk("b")];
        let mut b = table("b", &[("id", "int"), ("other", "int")]);
        b.foreign_keys = vec![fk("a")];
        let c = mysql(schema_of(vec![]), schema_of(vec![a, b]));
        assert!(c.cycles());
        assert_eq!(c.counts().only_right, 2);
    }

    #[test]
    fn a_type_is_created_before_the_tables_and_dropped_after_them() {
        let e = EnumInfo {
            name: "mood".to_string(),
            schema: Some("public".to_string()),
            values: vec!["ok".to_string()],
            ..Default::default()
        };
        let t = TableInfo {
            name: "person".to_string(),
            schema: Some("public".to_string()),
            columns: vec![col("id", "int")],
            ..Default::default()
        };
        let right = DbSchema {
            tables: vec![t.clone()],
            enums: vec![e.clone()],
            ..Default::default()
        };
        let c = SchemaComparison::of(&DbSchema::default(), &right, SqlDialect::Postgres);
        let kinds: Vec<CompareKind> = c.differences().map(|e| e.kind).collect();
        assert_eq!(kinds, vec![CompareKind::Enum, CompareKind::Table]);

        // And the other way round: dropping runs the table first, type last.
        let left = DbSchema {
            tables: vec![t],
            enums: vec![e],
            ..Default::default()
        };
        let c = SchemaComparison::of(&left, &DbSchema::default(), SqlDialect::Postgres);
        let kinds: Vec<CompareKind> = c.differences().map(|e| e.kind).collect();
        assert_eq!(kinds, vec![CompareKind::Table, CompareKind::Enum]);
    }

    #[test]
    fn a_new_domain_is_created_after_the_enum_it_names() {
        // `CREATE DOMAIN d AS mood` needs the enum first, and both land in the
        // same phase — so the order between two *kinds* of type has to come from
        // the dependency order, not from whatever their labels sort as.
        let right = DbSchema {
            enums: vec![EnumInfo {
                name: "mood".to_string(),
                schema: Some("app".to_string()),
                values: vec!["ok".to_string()],
                ..Default::default()
            }],
            domains: vec![DomainInfo {
                name: "feeling".to_string(),
                schema: Some("app".to_string()),
                base_type: "app.mood".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let c = SchemaComparison::of(&DbSchema::default(), &right, SqlDialect::Postgres);
        let kinds: Vec<CompareKind> = c.differences().map(|e| e.kind).collect();
        assert_eq!(kinds, vec![CompareKind::Enum, CompareKind::Domain]);
    }

    #[test]
    fn a_dropped_enum_goes_after_the_domain_that_names_it() {
        // Dropping runs the creation order backwards: the enum cannot go while
        // a domain still names it.
        let left = DbSchema {
            enums: vec![EnumInfo {
                name: "mood".to_string(),
                schema: Some("app".to_string()),
                values: vec!["ok".to_string()],
                ..Default::default()
            }],
            domains: vec![DomainInfo {
                name: "feeling".to_string(),
                schema: Some("app".to_string()),
                base_type: "app.mood".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let c = SchemaComparison::of(&left, &DbSchema::default(), SqlDialect::Postgres);
        let kinds: Vec<CompareKind> = c.differences().map(|e| e.kind).collect();
        assert_eq!(kinds, vec![CompareKind::Domain, CompareKind::Enum]);
    }

    #[test]
    fn a_new_view_is_created_before_the_trigger_that_names_it() {
        // Both are table dependents in one phase. A trigger body may select from
        // the view, so the view goes first — "trigger" sorting before "view"
        // alphabetically is not a dependency order.
        let mut t = table("city", &[("id", "int")]);
        t.triggers = vec![trigger("t_ins", "city", "SET @a = 1")];
        let c = mysql(
            schema_of(vec![table("city", &[("id", "int")])]),
            schema_of(vec![t, view("v", "select 1")]),
        );
        let kinds: Vec<CompareKind> = c.differences().map(|e| e.kind).collect();
        assert_eq!(kinds, vec![CompareKind::View, CompareKind::Trigger]);
    }

    #[test]
    fn a_plan_that_withholds_a_statement_says_so_above_its_script() {
        // The rule `ChangeSet::script` follows: emit leaves out what the engine
        // can't express faithfully, and a copied script must not look complete.
        // An aggregate that concatenated only the statements would drop exactly
        // the sentence that says the text is partial.
        let mut left = table("city", &[("id", "int")]);
        left.indexes = vec![crate::schema::IndexInfo {
            name: "ix_expr".to_string(),
            lossy: true,
            ..Default::default()
        }];
        let mut right = table("city", &[("id", "int"), ("name", "text")]);
        right.indexes = vec![crate::schema::IndexInfo {
            name: "ix_expr".to_string(),
            lossy: true,
            ..Default::default()
        }];
        let c = SchemaComparison::of(
            &schema_of(vec![left]),
            &schema_of(vec![right]),
            SqlDialect::Sqlite,
        );
        let plan = c.plan(|_| true);
        assert!(
            !plan.unsupported().is_empty(),
            "the fixture has to withhold something for this to mean anything"
        );
        assert!(
            plan.editor_script().starts_with("-- INCOMPLETE"),
            "the script has to admit it is partial: {}",
            plan.editor_script()
        );
    }

    #[test]
    fn a_plan_that_withholds_nothing_has_no_header() {
        let c = mysql(
            schema_of(vec![]),
            schema_of(vec![table("fresh", &[("id", "int")])]),
        );
        let plan = c.plan(|_| true);
        assert!(plan.unsupported().is_empty());
        assert!(
            plan.editor_script().starts_with("CREATE TABLE"),
            "{}",
            plan.editor_script()
        );
    }

    #[test]
    fn a_view_is_dropped_before_the_table_it_selects_from() {
        let c = mysql(
            schema_of(vec![table("city", &[("id", "int")]), view("v", "select 1")]),
            schema_of(vec![]),
        );
        let kinds: Vec<CompareKind> = c.differences().map(|e| e.kind).collect();
        assert_eq!(kinds, vec![CompareKind::View, CompareKind::Table]);
    }

    #[test]
    fn a_view_is_created_after_the_table_it_selects_from() {
        let c = mysql(
            schema_of(vec![]),
            schema_of(vec![view("v", "select 1"), table("city", &[("id", "int")])]),
        );
        let kinds: Vec<CompareKind> = c.differences().map(|e| e.kind).collect();
        assert_eq!(kinds, vec![CompareKind::Table, CompareKind::View]);
    }

    #[test]
    fn a_trigger_is_created_after_the_table_it_hangs_off() {
        let mut t = table("city", &[("id", "int")]);
        t.triggers = vec![trigger("t_ins", "city", "SET @a = 1")];
        let c = mysql(schema_of(vec![]), schema_of(vec![t]));
        let kinds: Vec<CompareKind> = c.differences().map(|e| e.kind).collect();
        assert_eq!(kinds, vec![CompareKind::Table, CompareKind::Trigger]);
    }

    #[test]
    fn untouched_objects_do_not_disturb_the_order_of_the_differences() {
        // `Same` entries sort past every difference, so a schema with a hundred
        // identical tables in it still plans in dependency order.
        let mut left = schema_of(vec![
            table("aaa_same", &[("id", "int")]),
            table("zzz_same", &[("id", "int")]),
            table("city", &[("id", "int")]),
        ]);
        let right = schema_of(vec![
            table("aaa_same", &[("id", "int")]),
            table("zzz_same", &[("id", "int")]),
            view("v", "select 1"),
        ]);
        left.tables.push(view("v", "select 1"));
        let c = SchemaComparison::of(&left, &right, SqlDialect::MySql);
        let kinds: Vec<CompareKind> = c.differences().map(|e| e.kind).collect();
        // The view is identical on both sides, so the only difference is the
        // dropped table — and it is not preceded by anything.
        assert_eq!(kinds, vec![CompareKind::Table]);
    }

    // ── honesty about what it can't see ──────────────────────────────────────

    #[test]
    fn a_match_over_a_lossy_index_is_marked_uncertain() {
        let t = || {
            let mut t = table("city", &[("id", "int")]);
            t.schema = Some("app".to_string());
            t.indexes = vec![crate::schema::IndexInfo {
                name: "ix_lower".to_string(),
                lossy: true,
                ..Default::default()
            }];
            t
        };
        let c = SchemaComparison::of(
            &schema_of(vec![t()]),
            &schema_of(vec![t()]),
            SqlDialect::Postgres,
        );
        let e = find(&c, "table:app.city");
        assert_eq!(e.status, ObjectStatus::Same);
        assert!(e.uncertain, "a partly-read index cannot vouch for a match");
    }

    #[test]
    fn a_fully_read_match_is_not_uncertain() {
        let t = || table("city", &[("id", "int")]);
        let c = mysql(schema_of(vec![t()]), schema_of(vec![t()]));
        assert!(!find(&c, "table:city").uncertain);
    }

    #[test]
    fn a_mysql_routine_being_created_needs_its_real_source() {
        let r = RoutineInfo {
            name: "thing".to_string(),
            kind: RoutineKind::Procedure,
            body: "BEGIN SET @a = 'it\\'s'; END".to_string(),
            ..Default::default()
        };
        let right = DbSchema {
            routines: vec![std::sync::Arc::new(r)],
            ..Default::default()
        };
        let c = SchemaComparison::of(&DbSchema::default(), &right, SqlDialect::MySql);
        assert!(c.needs_source());
        assert!(find(&c, "procedure:thing()").needs_source());
    }

    #[test]
    fn a_dropped_routine_needs_no_source_and_nor_does_a_table() {
        // A DROP names the object and nothing else, so the mangled body never
        // reaches the SQL — claiming otherwise would send the caller off to
        // fetch a body it has no use for.
        let r = RoutineInfo {
            name: "thing".to_string(),
            kind: RoutineKind::Procedure,
            body: "BEGIN END".to_string(),
            ..Default::default()
        };
        let left = DbSchema {
            tables: vec![table("gone", &[("id", "int")])],
            routines: vec![std::sync::Arc::new(r)],
            ..Default::default()
        };
        let c = SchemaComparison::of(&left, &DbSchema::default(), SqlDialect::MySql);
        assert_eq!(c.counts().only_left, 2);
        assert!(!c.needs_source());
    }

    #[test]
    fn a_postgres_function_needs_no_source_fetch() {
        // The mangling is MySQL's `information_schema`; PostgreSQL's body
        // arrives verbatim, so there is nothing to go back for.
        let f = RoutineInfo {
            name: "thing".to_string(),
            schema: Some("public".to_string()),
            kind: RoutineKind::Function,
            body: "SELECT 1".to_string(),
            ..Default::default()
        };
        let right = DbSchema {
            routines: vec![std::sync::Arc::new(f)],
            ..Default::default()
        };
        let c = SchemaComparison::of(&DbSchema::default(), &right, SqlDialect::Postgres);
        assert_eq!(c.counts().only_right, 1);
        assert!(!c.needs_source());
    }

    // ── the aggregate delegates, and doesn't invent ──────────────────────────

    #[test]
    fn the_plans_statements_are_exactly_its_sets_statements_in_order() {
        // The aggregate is a concatenation, not a second emitter. If this ever
        // diverges, some statement is being built here instead of in `ddl`.
        //
        // **The expectation is built from `ddl` alone** and never reads
        // `plan.sets`. The previous form was
        // `assert_eq!(plan.emit(), plan.sets.iter().flat_map(ChangeSet::emit))`
        // — the same expression as `SchemaPlan::emit`'s own body, so it held
        // for every input and for every future body keeping that first step,
        // which is the one thing it was written to catch. `!is_empty()` saved
        // it from being vacuous, not from being tautological.
        let gone = table("gone", &[("id", "int")]);
        let fresh = table("fresh", &[("id", "int")]);
        let c = mysql(
            schema_of(vec![gone.clone()]),
            schema_of(vec![fresh.clone()]),
        );
        let plan = c.plan(|_| true);

        let mut expected = ddl::create(&TableDraft::from_table(&fresh), SqlDialect::MySql).emit();
        expected.extend(ddl::single(&gone.name, None, SqlDialect::MySql, Change::DropTable).emit());
        assert!(
            expected.len() >= 2,
            "the fixture has to plan both: {expected:?}"
        );
        assert_eq!(plan.emit(), expected);
    }

    /// **The redaction branch of [`SchemaPlan::export_script`] had no coverage
    /// anywhere in the workspace.** Its sibling test asserts
    /// `export_script() == editor_script()` on a plan with no account change —
    /// and the body's first line is `if no account change { return
    /// editor_script() }`, so that assertion is `f() == f()` and cannot fail.
    ///
    /// No builder puts an account change in a compare plan *today*, which is
    /// precisely the situation the method's own doc says it is written to
    /// survive: the property is "no plaintext password leaves this modal", and
    /// a future builder should inherit it rather than have to read the prose.
    /// So the plan is assembled here by hand.
    #[test]
    fn a_plan_carrying_an_account_change_does_not_export_the_password() {
        let draft = crate::users::AccountDraft {
            name: "reporter".to_string(),
            host: "%".to_string(),
            kind: crate::users::PrincipalKind::User,
            login: String::new(),
            also_user: false,
            external: false,
            password: "hunter2-in-the-clear".to_string(),
            scram_salt: None,
            password_policy: None,
        };
        let name = draft.name.clone();
        let plan = SchemaPlan {
            sets: vec![ddl::single(
                &name,
                None,
                SqlDialect::MySql,
                Change::CreateAccount(Box::new(draft)),
            )],
            dialect: SqlDialect::MySql,
            cycles: false,
            omissions: Vec::new(),
            clashes: Vec::new(),
        };
        assert!(
            plan.editor_script().contains("hunter2-in-the-clear"),
            "the fixture has to carry a password for this to mean anything: {}",
            plan.editor_script()
        );

        let out = plan.export_script();
        assert!(
            !out.contains("hunter2-in-the-clear"),
            "a password reached the clipboard and a saved editor tab: {out}"
        );
        assert!(out.contains(ddl::PASSWORD_PLACEHOLDER), "{out}");
        assert!(
            out.contains("CREATE USER") || out.to_uppercase().contains("CREATE USER"),
            "the statement itself still travels: {out}"
        );
    }

    #[test]
    fn a_namespaced_triggers_key_qualifies_its_table() {
        let mut t = TableInfo {
            name: "city".to_string(),
            schema: Some("app".to_string()),
            columns: vec![col("id", "int")],
            ..Default::default()
        };
        t.triggers = vec![TriggerInfo {
            name: "t_ins".to_string(),
            schema: Some("app".to_string()),
            table: "city".to_string(),
            action: TriggerAction::Body("SET @a = 1".to_string()),
            ..Default::default()
        }];
        let c = SchemaComparison::of(
            &schema_of(vec![t]),
            &DbSchema::default(),
            SqlDialect::Postgres,
        );
        assert!(
            keys(&c).contains(&"trigger:app.city.t_ins".to_string()),
            "{:?}",
            keys(&c)
        );
    }

    #[test]
    fn a_plan_with_a_drop_in_it_calls_itself_irreversible() {
        // The heading titles the *destructive* list, so it only means anything
        // where there is one — a create-only plan has nothing for it to head,
        // which `a_pure_create_is_not_destructive` is what pins.
        let c = mysql(
            schema_of(vec![table("gone", &[("id", "int")])]),
            schema_of(vec![]),
        );
        let plan = c.plan(|_| true);
        assert!(!plan.destructive().is_empty());
        assert_eq!(plan.risk_heading(), "This can't be undone");
    }

    #[test]
    fn the_editor_script_keeps_a_trigger_body_runnable() {
        // **Deliberately not MySQL**, which is where this test used to be: a
        // MySQL body arrives escape-mangled, so no compare plan can carry one
        // and `plan` now says so rather than emitting it — see
        // `a_mysql_body_is_kept_out_of_the_plan_and_disclosed_by_it`. That
        // move takes `client_script`'s DELIMITER wrapping out of reach from
        // here, so this is **not** a test of it; `editor_script`'s doc says so.
        //
        // What is left to pin is the composition SQLite actually runs: a body
        // full of `;` has to leave `editor_script` as one statement the app's
        // own splitter keeps whole. The assertion used to be
        // `script.contains("t_ins")`, which held for any join of any emit.
        let mut t = table("city", &[("id", "int")]);
        t.triggers = vec![trigger(
            "t_ins",
            "city",
            "BEGIN SET @a = 1; SET @b = 2; END",
        )];
        let c = SchemaComparison::of(
            &schema_of(vec![table("city", &[("id", "int")])]),
            &schema_of(vec![t]),
            SqlDialect::Sqlite,
        );
        let script = c.plan(|_| true).editor_script();
        assert!(script.contains("t_ins"), "{script}");

        // The property the name claims, rather than a substring: the app's own
        // splitter has to hand this back as **one** statement with the body
        // whole, and terminated. The two `;` between BEGIN and END are what
        // would cut it into three.
        let stmts = crate::sql::executable_statements(&script, SqlDialect::Sqlite);
        assert_eq!(stmts.len(), 1, "the splitter cut the body up: {stmts:?}");
        assert!(
            stmts[0].contains("SET @b = 2; END"),
            "the tail of the body did not survive: {}",
            stmts[0]
        );
        assert!(
            script.trim_end().ends_with(';'),
            "a client splitting on `;` needs the last statement terminated: {script}"
        );
    }

    /// **The disclosure the preview modal was missing.** On MySQL every
    /// routine, trigger and event difference is kept out of the plan — the body
    /// `information_schema` hands back has had its escapes resolved, so the
    /// `CREATE` written from it is not the routine that was there. The row in
    /// the tree said so; nothing past it did. `unsupported()` was empty, so the
    /// withheld block stayed hidden and Apply stayed enabled; the preview's
    /// subject was a count of what *was* included, and success read "Applied N
    /// statements to 1 object" over a three-difference comparison.
    ///
    /// `SchemaComparison::needs_source`, written to disclose exactly this, had
    /// no production caller at all — its only three call sites were its own
    /// three asserts.
    #[test]
    fn a_mysql_body_is_kept_out_of_the_plan_and_disclosed_by_it() {
        let left = table("city", &[("id", "int")]);
        let mut right = table("city", &[("id", "int"), ("name", "text")]);
        right.triggers = vec![trigger("t_ins", "city", "BEGIN SET @a = 1; END")];
        let c = mysql(schema_of(vec![left]), schema_of(vec![right]));
        assert!(c.needs_source(), "a differing MySQL trigger is in there");

        let plan = c.plan(|_| true);
        // The table's ALTER is the whole plan …
        assert_eq!(plan.len(), 1);
        assert!(
            plan.emit().iter().all(|s| !s.contains("TRIGGER")),
            "{:?}",
            plan.emit()
        );
        // … and Apply is not refused, because what *is* in the plan is complete.
        assert!(plan.unsupported().is_empty());
        // But the plan says what it left behind, naming the object.
        assert_eq!(plan.omitted().len(), 1);
        assert!(plan.omitted()[0].contains("t_ins"), "{:?}", plan.omitted());
    }

    /// The exclusion is `plan`'s own, not only the caller's. A key that reached
    /// the selection by some other route — a comparison replaced under a stale
    /// set, a future "invert" — still cannot put an untrustworthy body into
    /// `emit`.
    #[test]
    fn a_blocked_body_cannot_be_planned_however_the_predicate_answers() {
        let mut right = table("city", &[("id", "int")]);
        right.triggers = vec![trigger("t_ins", "city", "BEGIN SET @a = 1; END")];
        let c = mysql(
            schema_of(vec![table("city", &[("id", "int")])]),
            schema_of(vec![right]),
        );
        let blocked = c
            .differences()
            .find(|e| e.needs_source())
            .expect("the trigger");
        let mut selected = HashSet::new();
        selected.insert(blocked.key());
        assert!(!is_planned(blocked, &selected), "no tick-box, no plan");
        // And even a predicate that says yes to everything cannot.
        assert!(c.plan(|_| true).emit().is_empty());
        assert_eq!(c.plan(|_| true).omitted().len(), 1);
    }

    #[test]
    fn an_empty_plan_carries_the_dialect_it_was_built_for() {
        let c = SchemaComparison::of(
            &DbSchema::default(),
            &DbSchema::default(),
            SqlDialect::Sqlite,
        );
        let plan = c.plan(|_| true);
        assert!(plan.is_empty());
        assert_eq!(plan.dialect, SqlDialect::Sqlite);
    }

    // ── the side-by-side text ────────────────────────────────────────────────

    #[test]
    fn a_differing_object_carries_both_sides_ddl() {
        let c = mysql(
            schema_of(vec![table("city", &[("id", "int")])]),
            schema_of(vec![table("city", &[("id", "int"), ("name", "text")])]),
        );
        let e = find(&c, "table:city");
        assert!(e.left_ddl.contains("`id`"), "{}", e.left_ddl);
        assert!(!e.left_ddl.contains("`name`"), "{}", e.left_ddl);
        assert!(e.right_ddl.contains("`name`"), "{}", e.right_ddl);
    }

    #[test]
    fn a_one_sided_object_leaves_the_other_sides_ddl_empty() {
        // What makes the diff pane read as a whole-object add or remove without
        // the view needing to know which case it is looking at.
        let c = mysql(
            schema_of(vec![table("gone", &[("id", "int")])]),
            schema_of(vec![table("fresh", &[("id", "int")])]),
        );
        let gone = find(&c, "table:gone");
        assert!(!gone.left_ddl.is_empty());
        assert!(gone.right_ddl.is_empty());
        let fresh = find(&c, "table:fresh");
        assert!(fresh.left_ddl.is_empty());
        assert!(!fresh.right_ddl.is_empty());
    }

    #[test]
    fn every_kind_captures_a_ddl_for_the_side_that_holds_it() {
        // The pane is one `line_diff` over these two strings, so a kind whose
        // builder was never wired would show an empty diff and read as
        // "identical" — the failure this covers, over every kind at once.
        let mut t = table("city", &[("id", "int")]);
        t.triggers = vec![trigger("t_ins", "city", "SET @a = 1")];
        let right = DbSchema {
            tables: vec![t, view("v", "select 1")],
            enums: vec![EnumInfo {
                name: "mood".to_string(),
                values: vec!["ok".to_string()],
                ..Default::default()
            }],
            domains: vec![DomainInfo {
                name: "feeling".to_string(),
                base_type: "text".to_string(),
                ..Default::default()
            }],
            sequences: vec![SequenceInfo {
                name: "counter".to_string(),
                ..Default::default()
            }],
            routines: vec![std::sync::Arc::new(RoutineInfo {
                name: "fn_thing".to_string(),
                kind: RoutineKind::Function,
                body: "SELECT 1".to_string(),
                ..Default::default()
            })],
            events: vec![std::sync::Arc::new(EventInfo {
                name: "nightly".to_string(),
                body: "DO SET @a = 1".to_string(),
                ..Default::default()
            })],
            ..Default::default()
        };
        let c = SchemaComparison::of(&DbSchema::default(), &right, SqlDialect::Postgres);
        assert!(c.entries.len() >= 7, "{:?}", keys(&c));
        for e in &c.entries {
            assert!(
                !e.right_ddl.trim().is_empty(),
                "{} ({:?}) captured no DDL for the side that holds it",
                e.key(),
                e.kind
            );
        }
    }

    // ── comparability ────────────────────────────────────────────────────────

    #[test]
    fn one_dialect_compares_with_itself() {
        assert!(comparable(SqlDialect::MySql, SqlDialect::MySql).is_ok());
        assert!(comparable(SqlDialect::Postgres, SqlDialect::Postgres).is_ok());
        assert!(comparable(SqlDialect::Sqlite, SqlDialect::Sqlite).is_ok());
        assert!(comparable(SqlDialect::DuckDb, SqlDialect::DuckDb).is_ok());
        assert!(comparable(SqlDialect::DuckDb, SqlDialect::Sqlite).is_err());
    }

    fn duck_macro(body: &str, defaults_unread: bool) -> RoutineInfo {
        RoutineInfo {
            name: "m".into(),
            schema: Some("main".into()),
            kind: RoutineKind::Function,
            arguments: "a, b".into(),
            identity_arguments: "a, b".into(),
            language: "SQL".into(),
            body: body.into(),
            defaults_unread,
            ..Default::default()
        }
    }

    fn duck_schema(routines: Vec<RoutineInfo>) -> DbSchema {
        DbSchema {
            routines: routines.into_iter().map(std::sync::Arc::new).collect(),
            ..Default::default()
        }
    }

    /// A DuckDB macro whose parameter defaults the catalogue does not report
    /// (`b := 2`) cannot be restated: created or replaced from its reading,
    /// it arrived without them — silently, then differed again after every
    /// Apply (measured). So a source macro like that is held back, saying
    /// why, wherever the comparison would write it.
    #[test]
    fn a_duckdb_macro_whose_defaults_are_unread_is_held_back() {
        let d = SqlDialect::DuckDb;
        let source = duck_schema(vec![duck_macro("(a + b)", true)]);
        for target in [
            duck_schema(vec![]),
            duck_schema(vec![duck_macro("(a * b)", false)]),
        ] {
            let c = SchemaComparison::of(&target, &source, d);
            let e = &c.entries[0];
            assert!(e.status.is_difference(), "{:?}", e.status);
            assert!(e.unplannable(), "{:?}", e.changes.emit());
            assert_eq!(
                e.omission().why,
                OmissionWhy::HeldBack(HeldBack::DefaultsUnread)
            );
            assert!(c.plan(|_| true).emit().is_empty());
        }
    }

    /// The other side of it: a target macro whose defaults are unread is
    /// replaced or dropped as any other — the source's reading is whole —
    /// but one that matches the source is a match nobody can vouch for, its
    /// hidden defaults being exactly what could differ.
    #[test]
    fn a_duckdb_target_macro_with_unread_defaults_is_replaced_but_never_vouched_for() {
        let d = SqlDialect::DuckDb;
        let target = duck_schema(vec![duck_macro("(a + b)", true)]);
        let c = SchemaComparison::of(&target, &duck_schema(vec![duck_macro("(a * b)", false)]), d);
        let plan = c.plan(|_| true).emit();
        assert!(
            plan.iter().any(|s| s.contains("CREATE OR REPLACE MACRO")),
            "{plan:?}"
        );
        let same =
            SchemaComparison::of(&target, &duck_schema(vec![duck_macro("(a + b)", false)]), d);
        assert!(same.entries[0].uncertain);
        // Both unread and the same text: the defaults may still differ.
        let both = SchemaComparison::of(&target, &target, d);
        assert_eq!(both.entries[0].status, ObjectStatus::Same);
        assert!(both.entries[0].uncertain);
    }

    #[test]
    fn two_dialects_are_refused_by_name() {
        let e = comparable(SqlDialect::MySql, SqlDialect::Postgres).unwrap_err();
        assert!(e.contains("MySQL/MariaDB"), "{e}");
        assert!(e.contains("PostgreSQL"), "{e}");
        // Refused every way round, not just the one the picker happens to build.
        assert!(comparable(SqlDialect::Postgres, SqlDialect::MySql).is_err());
        assert!(comparable(SqlDialect::Sqlite, SqlDialect::MySql).is_err());
        assert!(comparable(SqlDialect::Postgres, SqlDialect::Sqlite).is_err());
    }

    // ── the tree's rows ──────────────────────────────────────────────────────

    fn open(kinds: &[CompareKind]) -> HashSet<String> {
        kinds.iter().map(|k| k.label().to_string()).collect()
    }

    fn mixed() -> SchemaComparison {
        mysql(
            schema_of(vec![
                table("agreed", &[("id", "int")]),
                table("changed", &[("id", "int")]),
                table("gone", &[("id", "int")]),
                view("v_gone", "select 1"),
            ]),
            schema_of(vec![
                table("agreed", &[("id", "int")]),
                table("changed", &[("id", "int"), ("extra", "int")]),
                table("fresh", &[("id", "int")]),
            ]),
        )
    }

    #[test]
    fn a_collapsed_group_shows_its_heading_and_none_of_its_objects() {
        let c = mixed();
        let rows = c.rows(RowFilter::default(), &HashSet::new());
        assert!(rows.iter().all(|r| matches!(r, CompareRow::Group { .. })));
        // Tables and the one view — two headings, no objects.
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn an_expanded_group_lists_its_objects_under_it() {
        let c = mixed();
        let rows = c.rows(RowFilter::default(), &open(&[CompareKind::Table]));
        let mut it = rows.iter();
        assert!(matches!(
            it.next(),
            Some(CompareRow::Group {
                kind: CompareKind::Table,
                ..
            })
        ));
        let names: Vec<&str> = rows
            .iter()
            .filter_map(|r| match r {
                CompareRow::Object(e) => Some(e.name.as_str()),
                _ => None,
            })
            .collect();
        // Alphabetical, and without the table both sides agree about.
        assert_eq!(names, vec!["changed", "fresh", "gone"]);
    }

    #[test]
    fn the_display_order_is_alphabetical_while_the_plan_stays_in_dependency_order() {
        // The two orders are different answers to different questions, and this
        // is the test that keeps anyone from deriving one from the other.
        let parent = table("parent", &[("id", "int")]);
        let mut child = table("child", &[("id", "int"), ("parent_id", "int")]);
        child.foreign_keys = vec![ForeignKeyInfo {
            name: "fk_parent".to_string(),
            columns: vec!["parent_id".to_string()],
            ref_table: "parent".to_string(),
            ref_columns: vec!["id".to_string()],
            ..Default::default()
        }];
        let c = mysql(schema_of(vec![]), schema_of(vec![child, parent]));

        let shown: Vec<&str> = c
            .rows(RowFilter::default(), &open(&[CompareKind::Table]))
            .iter()
            .filter_map(|r| match r {
                CompareRow::Object(e) => Some(e.name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            shown,
            vec!["child", "parent"],
            "the tree reads alphabetically"
        );

        let planned: Vec<&str> = c.differences().map(|e| e.name.as_str()).collect();
        assert_eq!(
            planned,
            vec!["parent", "child"],
            "the plan still creates the referenced table first"
        );
    }

    #[test]
    fn show_same_is_what_brings_the_agreed_objects_in() {
        let c = mixed();
        let with = c.rows(
            RowFilter {
                query: "",
                show_same: true,
            },
            &open(&[CompareKind::Table]),
        );
        let names: Vec<&str> = with
            .iter()
            .filter_map(|r| match r {
                CompareRow::Object(e) => Some(e.name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(names, vec!["agreed", "changed", "fresh", "gone"]);
    }

    #[test]
    fn a_groups_counts_tally_only_what_is_visible_beneath_it() {
        let c = mixed();
        let rows = c.rows(RowFilter::default(), &HashSet::new());
        let tables = rows
            .iter()
            .find_map(|r| match r {
                CompareRow::Group {
                    kind: CompareKind::Table,
                    counts,
                    ..
                } => Some(*counts),
                _ => None,
            })
            .expect("a table group");
        // The agreed table is filtered out, so it is not in the heading either —
        // a count that included it would contradict the rows below it.
        assert_eq!(
            tables,
            CompareCounts {
                same: 0,
                differing: 1,
                only_left: 1,
                only_right: 1,
                uncertain: 0,
            }
        );
    }

    #[test]
    fn a_query_matches_a_triggers_table_as_well_as_its_own_name() {
        // The label is what is matched, so looking up a table finds what hangs
        // off it. Searching the bare object name would hide the trigger.
        let mut r = table("city", &[("id", "int")]);
        r.triggers = vec![trigger("audit_row", "city", "SET @a = 1")];
        let c = mysql(
            schema_of(vec![table("city", &[("id", "int")])]),
            schema_of(vec![r]),
        );
        let rows = c.rows(
            RowFilter {
                query: "city",
                show_same: true,
            },
            &open(&[CompareKind::Table, CompareKind::Trigger]),
        );
        let labels: Vec<String> = rows
            .iter()
            .filter_map(|r| match r {
                CompareRow::Object(e) => Some(e.label()),
                _ => None,
            })
            .collect();
        assert!(labels.contains(&"city".to_string()), "{labels:?}");
        assert!(labels.contains(&"city.audit_row".to_string()), "{labels:?}");
    }

    #[test]
    fn a_query_matching_nothing_leaves_no_headings_behind() {
        let c = mixed();
        let rows = c.rows(
            RowFilter {
                query: "no_such_object",
                show_same: true,
            },
            &open(&[CompareKind::Table]),
        );
        assert!(rows.is_empty(), "{rows:?}");
    }

    #[test]
    fn a_query_is_trimmed_and_case_insensitive() {
        let c = mixed();
        let hits = |q: &str| {
            c.rows(
                RowFilter {
                    query: q,
                    show_same: false,
                },
                &open(&[CompareKind::Table]),
            )
            .iter()
            .filter(|r| matches!(r, CompareRow::Object(_)))
            .count()
        };
        assert_eq!(hits("CHANGED"), 1);
        assert_eq!(hits("  changed  "), 1);
    }

    #[test]
    fn the_default_expansion_opens_every_kind_that_differs_and_no_other() {
        let mut left = schema_of(vec![
            table("changed", &[("id", "int")]),
            view("agreed_view", "select 1"),
        ]);
        let right = schema_of(vec![
            table("changed", &[("id", "int"), ("extra", "int")]),
            view("agreed_view", "select 1"),
        ]);
        left.enums = vec![];
        let c = SchemaComparison::of(&left, &right, SqlDialect::MySql);
        let seed = c.default_expanded();
        assert!(seed.contains("table"), "{seed:?}");
        assert!(
            !seed.contains("view"),
            "a kind that only agrees stays shut: {seed:?}"
        );
    }

    #[test]
    fn an_all_same_comparison_has_no_rows_to_show_by_default() {
        let t = || schema_of(vec![table("city", &[("id", "int")])]);
        let c = mysql(t(), t());
        assert!(
            c.rows(RowFilter::default(), &c.default_expanded())
                .is_empty()
        );
        // The objects are still there to be shown on request.
        assert_eq!(
            c.rows(
                RowFilter {
                    query: "",
                    show_same: true
                },
                &open(&[CompareKind::Table])
            )
            .len(),
            2,
            "one heading and one object"
        );
    }

    #[test]
    fn the_counts_total_everything_either_side_holds() {
        let c = mixed();
        assert_eq!(c.counts().total(), c.entries.len());
    }

    #[test]
    fn an_empty_plan_answers_every_question_emptily() {
        let plan = SchemaPlan::default();
        assert!(plan.is_empty());
        assert_eq!(plan.len(), 0);
        assert!(plan.emit().is_empty());
        assert!(plan.editor_script().is_empty());
        assert!(plan.destructive().is_empty());
        assert!(plan.unsupported().is_empty());
        assert!(plan.summaries().is_empty());
    }

    #[test]
    fn comparing_two_empty_schemas_yields_no_entries() {
        let c = mysql(DbSchema::default(), DbSchema::default());
        assert!(c.entries.is_empty());
        assert_eq!(c.counts(), CompareCounts::default());
        assert!(!c.cycles());
    }

    // ── two databases, one schema ───────────────────────────────────
    //
    // Every "these two agree" fixture above builds one expression and compares
    // it with itself, so none of them can see a field carrying *where the side
    // was read from* rather than what is in it — which is the only thing a real
    // comparison ever holds two different values of. These build the two sides
    // separately, as two databases.

    /// The side as a real read of `db` hands it over: the tables, plus the
    /// address the server stamps on them.
    fn from_db(db: &str, tables: Vec<TableInfo>) -> DbSchema {
        DbSchema {
            tables,
            database: Some(db.to_string()),
            ..Default::default()
        }
    }

    fn fk(name: &str, ref_schema: &str, ref_table: &str) -> ForeignKeyInfo {
        ForeignKeyInfo {
            name: name.to_string(),
            columns: vec!["parent_id".to_string()],
            ref_schema: Some(ref_schema.to_string()),
            ref_table: ref_table.to_string(),
            ref_columns: vec!["id".to_string()],
            ..Default::default()
        }
    }

    fn child_of(db: &str) -> DbSchema {
        let mut child = table("child", &[("id", "int"), ("parent_id", "int")]);
        child.foreign_keys = vec![fk("fk_p", db, "parent")];
        from_db(db, vec![table("parent", &[("id", "int")]), child])
    }

    /// **The bug, at the field it lives in.** `REFERENCED_TABLE_SCHEMA` on
    /// MySQL/MariaDB *is* the database, so two structurally identical databases
    /// disagree about every table holding a foreign key — and the plan, ticked
    /// by default, emits `ADD CONSTRAINT fk_p … REFERENCES sc_cmp_b.parent`
    /// against `sc_cmp_a`. MariaDB 10.11.14 refuses that statement (errno 121)
    /// and MySQL 8.4.11 refuses it (1826); run as the two statements Copy hands
    /// the user, both accept it, and `sc_cmp_a.child`'s referential integrity
    /// then lives in `sc_cmp_b`.
    #[test]
    fn two_databases_holding_one_foreign_key_compare_the_same() {
        let c = mysql(child_of("sc_cmp_a"), child_of("sc_cmp_b"));
        let e = find(&c, "table:child");
        assert_eq!(e.status, ObjectStatus::Same, "changes: {:?}", e.changes);
        assert!(c.plan(|_| true).emit().is_empty());
    }

    /// And the premise, so the test above cannot pass for the wrong reason: it
    /// is the `ref_schema` field alone that used to differ, and clearing it on
    /// both sides is the control run that isolated it.
    #[test]
    fn the_foreign_key_pair_differs_only_in_where_it_was_read_from() {
        let (mut l, mut r) = (child_of("sc_cmp_a"), child_of("sc_cmp_b"));
        assert_ne!(l.tables[1].foreign_keys, r.tables[1].foreign_keys);
        for s in [&mut l, &mut r] {
            s.tables[1].foreign_keys[0].ref_schema = None;
        }
        assert_eq!(l.tables[1].foreign_keys, r.tables[1].foreign_keys);
    }

    /// **What the normalisation must not swallow, and the reason it
    /// re-addresses rather than strips.** MySQL allows a key into another
    /// database, and one of those is a real difference — but `fks_equal` reads
    /// an absent namespace as "the same one", so a right side cleared to `None`
    /// would have compared equal to *any* left namespace, turning this Differing
    /// into a Same. Rewriting `sc_cmp_b` to `sc_cmp_a` keeps the field explicit
    /// on both sides and the comparison honest.
    #[test]
    fn a_genuinely_cross_database_foreign_key_still_differs() {
        let side = |own: &str, points_at: &str| {
            let mut child = table("child", &[("id", "int"), ("parent_id", "int")]);
            child.foreign_keys = vec![fk("fk_p", points_at, "parent")];
            from_db(own, vec![child])
        };
        let c = mysql(side("sc_cmp_a", "sc_cmp_a"), side("sc_cmp_b", "warehouse"));
        assert_eq!(find(&c, "table:child").status, ObjectStatus::Differing);
    }

    /// A side that never said where it came from is left exactly as it arrived
    /// — the normaliser guesses at no address.
    #[test]
    fn a_side_with_no_recorded_database_is_not_normalised() {
        let mut anonymous = child_of("sc_cmp_a");
        anonymous.database = None;
        let c = mysql(anonymous, child_of("sc_cmp_a"));
        assert_eq!(
            find(&c, "table:child").status,
            ObjectStatus::Same,
            "both still name sc_cmp_a, so nothing differs either way"
        );
    }

    /// PostgreSQL's `ref_schema` is a real namespace inside one database — part
    /// of the object, not its address — so a difference there stays a
    /// difference whatever the sides call themselves.
    #[test]
    fn a_postgres_namespace_is_not_an_address_to_subtract() {
        let side = |ns: &str| {
            let mut child = table("child", &[("id", "int"), ("parent_id", "int")]);
            child.schema = Some("public".to_string());
            child.foreign_keys = vec![fk("fk_p", ns, "parent")];
            DbSchema {
                tables: vec![child],
                database: Some("shop".to_string()),
                ..Default::default()
            }
        };
        let c = SchemaComparison::of(&side("public"), &side("archive"), SqlDialect::Postgres);
        assert_eq!(find(&c, "table:child").status, ObjectStatus::Differing);
    }

    /// **The same bug on views, and this one nothing later refuses.**
    /// `VIEW_DEFINITION` is the server's rewritten body, qualified with the
    /// database it lives in, so two databases holding a byte-identical
    /// `CREATE VIEW` disagree — and `CREATE OR REPLACE VIEW` succeeds, leaving
    /// `sc_cmp_a.v` reading `sc_cmp_b`'s rows.
    #[test]
    fn two_databases_holding_one_view_compare_the_same() {
        let side = |db: &str| {
            from_db(
                db,
                vec![view(
                    "v",
                    &format!("select `{db}`.`t`.`id` AS `id` from `{db}`.`t`"),
                )],
            )
        };
        let c = mysql(side("sc_cmp_a"), side("sc_cmp_b"));
        let e = find(&c, "view:v");
        assert_eq!(e.status, ObjectStatus::Same, "changes: {:?}", e.changes);
        assert!(c.plan(|_| true).emit().is_empty());
    }

    /// A view body that really differs still differs — and the statement that
    /// migrates it names the database it will run against, not the one it was
    /// read from. That second half is what re-addressing buys over stripping:
    /// the emitted body is correct on the left server rather than merely
    /// unqualified.
    #[test]
    fn a_real_view_difference_survives_the_subtraction() {
        let side = |db: &str, cols: &str| {
            from_db(
                db,
                vec![view("v", &format!("select {cols} from `{db}`.`t`"))],
            )
        };
        let c = mysql(
            side("sc_cmp_a", "`sc_cmp_a`.`t`.`id` AS `id`"),
            side(
                "sc_cmp_b",
                "`sc_cmp_b`.`t`.`id` AS `id`,`sc_cmp_b`.`t`.`n` AS `n`",
            ),
        );
        assert_eq!(find(&c, "view:v").status, ObjectStatus::Differing);
        let sql = c.plan(|_| true).emit().join("\n");
        assert!(sql.contains("`n`"), "{sql}");
        assert!(!sql.contains("sc_cmp_b"), "{sql}");
        assert!(sql.contains("`sc_cmp_a`.`t`"), "{sql}");
    }

    /// **`DEFINER` is a server account, so it does not compare across servers.**
    /// Two servers' `shop.v` differ in it, and the emitted
    /// `CREATE OR REPLACE DEFINER = deploy@10.0.0.7` is *accepted* by the left
    /// server — after which every `SELECT` on the view is
    /// `ERROR 1449 … does not exist` and the view is permanently unusable.
    #[test]
    fn a_view_definer_neither_differs_nor_rides_into_the_statement() {
        let side = |definer: &str| {
            let mut v = view("v", "select `t`.`id` AS `id` from `t`");
            v.view_options = Some(ViewOptions {
                definer: Some(definer.to_string()),
                ..Default::default()
            });
            from_db("shop", vec![v])
        };
        let c = mysql(side("schemaic@localhost"), side("deploy@10.0.0.7"));
        assert_eq!(find(&c, "view:v").status, ObjectStatus::Same);

        // And when something else *does* differ, the replacement takes the
        // running account rather than the other server's.
        let mut right = side("deploy@10.0.0.7");
        right.tables[0].view_definition =
            Some("select `t`.`id` AS `id`,`t`.`n` AS `n` from `t`".to_string());
        let d = mysql(side("schemaic@localhost"), right);
        let sql = d.plan(|_| true).emit().join("\n");
        assert!(sql.contains("`n`"), "{sql}");
        assert!(!sql.contains("DEFINER"), "{sql}");
    }

    /// **The other three definers, which the same rule is about.**
    ///
    /// `TriggerInfo`, `RoutineInfo` and `EventInfo` each carry one, each
    /// restated by its emitter, and each compared by a whole-struct equality —
    /// so a two-server comparison reported every trigger, routine and event
    /// Differing although the bodies are byte-identical, and the plan (ticked by
    /// default, built for the **left** database) carried the right server's
    /// account into it.
    ///
    /// Both outcomes are bad and one destroys: without `SUPER`/`SET_USER_ID`
    /// the `CREATE` is refused with `ERROR 1227` — and MySQL DDL is not
    /// transactional, so the `DROP TRIGGER` above it has already run and the
    /// trigger is simply gone. With it, the `CREATE` succeeds and every `INSERT`
    /// into the table then fails `ERROR 1449 … does not exist`: the table is
    /// unwritable. The routine arm gives the same 1449 on every `CALL`; the
    /// event arm gives an event that never fires again — and an event has no
    /// caller, so the definer's rights are the *only* rights its body runs with.
    #[test]
    fn a_trigger_routine_or_event_definer_neither_differs_nor_rides_into_the_statement() {
        let side = |definer: &str| {
            let mut t = TableInfo {
                name: "city".to_string(),
                columns: vec![col("id", "int")],
                ..Default::default()
            };
            let mut tr = trigger("t_ins", "city", "BEGIN END");
            tr.definer = Some(definer.to_string());
            t.triggers = vec![tr];
            let mut s = from_db("shop", vec![t]);
            s.routines = vec![std::sync::Arc::new(RoutineInfo {
                name: "f".to_string(),
                definer: Some(definer.to_string()),
                body: "BEGIN RETURN 1; END".to_string(),
                ..Default::default()
            })];
            s.events = vec![std::sync::Arc::new(EventInfo {
                name: "e".to_string(),
                definer: Some(definer.to_string()),
                body: "BEGIN END".to_string(),
                ..Default::default()
            })];
            s
        };
        let c = mysql(side("schemaic@localhost"), side("deploy@10.0.0.7"));
        for key in ["trigger:city.t_ins", "function:f()", "event:e"] {
            assert_eq!(find(&c, key).status, ObjectStatus::Same, "{key}");
        }

        // And when something else *does* differ, the replacement takes the
        // running account rather than the other server's.
        let mut right = side("deploy@10.0.0.7");
        right.tables[0].triggers[0].action =
            crate::schema::TriggerAction::Body("BEGIN SET @x = 1; END".to_string());
        let d = mysql(side("schemaic@localhost"), right);
        assert_eq!(
            find(&d, "trigger:city.t_ins").status,
            ObjectStatus::Differing
        );
        assert_eq!(
            d.differences().count(),
            1,
            "only the body, and only the trigger"
        );

        // And the subtraction really reaches all four carriers, not only the
        // three the comparison happened to route through here.
        let carrying = side("deploy@10.0.0.7");
        let cleared = without_definer(&carrying);
        assert!(cleared.tables[0].triggers[0].definer.is_none());
        assert!(cleared.routines[0].definer.is_none());
        assert!(cleared.events[0].definer.is_none());
        // Nothing to clear borrows rather than clones.
        let plain = from_db("shop", vec![table("city", &[("id", "int")])]);
        assert!(matches!(
            without_definer(&plain),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    /// A column named after the database is not a qualifier: the qualifier is
    /// the one with no `.` in front of it.
    #[test]
    fn a_column_named_after_the_database_is_left_alone() {
        let out = requalify(
            "select `shop`.`t`.`shop` AS `shop` from `shop`.`t`",
            "shop",
            None,
            SqlDialect::MySql,
        );
        assert_eq!(out, "select `t`.`shop` AS `shop` from `t`");
    }

    /// The re-address half: the new name is written through the one identifier
    /// quoter, in the form the server wrote the rest of the body in.
    #[test]
    fn a_qualifier_is_rewritten_to_the_other_database() {
        let out = requalify(
            "select `sc_cmp_b`.`t`.`id` AS `id` from `sc_cmp_b`.`t`",
            "sc_cmp_b",
            Some("sc_cmp_a"),
            SqlDialect::MySql,
        );
        assert_eq!(
            out,
            "select `sc_cmp_a`.`t`.`id` AS `id` from `sc_cmp_a`.`t`"
        );
    }

    /// Nor is a string literal that spells it, which is what makes the one
    /// boundary lexer the right tool rather than a text replace.
    #[test]
    fn a_string_literal_spelling_the_database_is_not_a_qualifier() {
        let out = requalify(
            "select `shop`.`t`.`id` AS `id` from `shop`.`t` where `t`.`tag` = 'shop.x'",
            "shop",
            None,
            SqlDialect::MySql,
        );
        assert_eq!(
            out,
            "select `t`.`id` AS `id` from `t` where `t`.`tag` = 'shop.x'"
        );
    }

    /// The bare spelling, and a name that merely starts with the database's.
    #[test]
    fn stripping_takes_whole_identifiers_only() {
        assert_eq!(
            requalify(
                "select shop.t.id from shop.t",
                "shop",
                None,
                SqlDialect::MySql
            ),
            "select t.id from t"
        );
        assert_eq!(
            requalify(
                "select shopping.t.id from shopping.t",
                "shop",
                None,
                SqlDialect::MySql
            ),
            "select shopping.t.id from shopping.t"
        );
    }

    /// Nothing to subtract leaves the body untouched, byte for byte.
    #[test]
    fn a_body_with_no_qualifier_is_returned_as_it_came() {
        let body = "select `t`.`id` AS `id` from `t`";
        assert_eq!(requalify(body, "shop", None, SqlDialect::MySql), body);
    }

    #[test]
    fn a_key_is_unique_per_object() {
        let mut a = table("city", &[("id", "int")]);
        a.triggers = vec![trigger("t", "city", "SET @a = 1")];
        let mut b = table("town", &[("id", "int")]);
        b.triggers = vec![trigger("t", "town", "SET @a = 1")];
        let c = mysql(schema_of(vec![a, b]), DbSchema::default());
        let mut ks = keys(&c);
        let before = ks.len();
        assert_eq!(before, 4, "two tables and their two triggers");
        ks.sort();
        ks.dedup();
        assert_eq!(ks.len(), before, "duplicate keys in {ks:?}");
    }
}

/// SQL Server's modules in a comparison: what the plan built from the other
/// side's reading carries, and what it cannot.
#[cfg(test)]
mod tsql_module_tests {
    use super::*;
    use crate::schema::{IndexColumn, IndexInfo, TsqlModule, TsqlView, ViewOptions};

    const MS: SqlDialect = SqlDialect::MsSql;

    fn index(name: &str, col: &str, clustered: bool) -> IndexInfo {
        IndexInfo {
            name: name.into(),
            columns: vec![IndexColumn::plain(col)],
            unique: clustered,
            clustered: Some(clustered),
            ..Default::default()
        }
    }

    fn ms_view(name: &str, body: &str, tsql: TsqlView) -> TableInfo {
        TableInfo {
            name: name.into(),
            schema: Some("dbo".into()),
            is_view: true,
            view_definition: Some(body.into()),
            view_options: Some(ViewOptions {
                attributes: vec!["SCHEMABINDING".into()],
                tsql,
                ..ViewOptions::default()
            }),
            ..Default::default()
        }
    }

    fn tables(t: Vec<TableInfo>) -> DbSchema {
        DbSchema {
            tables: t,
            ..Default::default()
        }
    }

    /// **A view only the source holds is created with its settings and its
    /// indexes** (S6.2-L1-02): the plan was a bare `CREATE VIEW`, so a view
    /// written under `ANSI_NULLS OFF` arrived ON and an indexed view arrived
    /// unmaterialised, both seen only on a re-compare.
    #[test]
    fn a_missing_view_is_created_with_its_settings_and_its_indexes() {
        let source = tables(vec![
            ms_view(
                "v",
                "SELECT id, d FROM dbo.t WHERE d = NULL",
                TsqlView {
                    module: TsqlModule {
                        ansi_nulls_off: true,
                        ..TsqlModule::default()
                    },
                    ..TsqlView::default()
                },
            ),
            ms_view(
                "vi",
                "SELECT id, d FROM dbo.t",
                TsqlView {
                    indexes: vec![index("cix", "id", true)],
                    ..TsqlView::default()
                },
            ),
        ]);
        let plan = SchemaComparison::of(&tables(vec![]), &source, MS).plan(|_| true);
        let sql = plan.emit();
        let at = |s: &str| {
            sql.iter()
                .position(|x| x.starts_with(s))
                .unwrap_or_else(|| panic!("{s}: {sql:#?}"))
        };
        assert!(at("SET ANSI_NULLS OFF;") < at("CREATE VIEW [dbo].[v]"));
        assert!(at("CREATE VIEW [dbo].[v]") < at("SET ANSI_NULLS ON;"));
        assert!(at("CREATE VIEW [dbo].[vi]") < at("CREATE UNIQUE CLUSTERED INDEX [cix]"));
    }

    /// **An alter that drops the target's indexes says so** (S6.2-L1-05):
    /// the risk read the source's indexes, and the target's `cix`, which
    /// `ALTER VIEW` drops, went with nothing on the consent surface.
    #[test]
    fn an_alter_names_the_targets_indexes_it_drops() {
        let target = tables(vec![ms_view(
            "vi",
            "SELECT id, d FROM dbo.t",
            TsqlView {
                indexes: vec![index("cix", "id", true)],
                ..TsqlView::default()
            },
        )]);
        let source = tables(vec![ms_view(
            "vi",
            "SELECT id, d FROM dbo.t WHERE id > 0",
            TsqlView::default(),
        )]);
        let plan = SchemaComparison::of(&target, &source, MS).plan(|_| true);
        let risks = plan.destructive().join(" ");
        assert!(risks.contains("cix"), "{risks}");
    }

    fn ms_procedure(body: &str, signed: bool) -> RoutineInfo {
        RoutineInfo {
            name: "p".into(),
            schema: Some("dbo".into()),
            kind: RoutineKind::Procedure,
            body: body.into(),
            tsql: crate::schema::TsqlRoutine {
                module: TsqlModule {
                    signed,
                    ..TsqlModule::default()
                },
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn ms_trigger(body: &str, signed: bool) -> TriggerInfo {
        let mut t = TriggerInfo {
            name: "tr".into(),
            table: "t".into(),
            schema: Some("dbo".into()),
            events: vec![crate::schema::TriggerEvent::Insert],
            timing: crate::schema::TriggerTiming::After,
            action: crate::schema::TriggerAction::Body(body.into()),
            ..Default::default()
        };
        t.tsql.module.signed = signed;
        t
    }

    fn signed_sides(target_signed: bool, target_body: &str) -> (DbSchema, DbSchema) {
        let side = |signed: bool, body: &str| DbSchema {
            tables: vec![TableInfo {
                name: "t".into(),
                schema: Some("dbo".into()),
                triggers: vec![ms_trigger(body, signed)],
                ..Default::default()
            }],
            routines: vec![std::sync::Arc::new(ms_procedure(body, signed))],
            ..Default::default()
        };
        (
            side(target_signed, target_body),
            side(!target_signed, "SELECT 1"),
        )
    }

    /// **A signature is not part of a module's definition** (S6.2-L1-01): a
    /// certificate belongs to one database, so a signed procedure and
    /// trigger matching the other side's text were reported Differing, and
    /// the plan — a `CREATE OR ALTER` that strips the target's signature and
    /// cannot sign — never resolved them.
    #[test]
    fn a_signature_alone_is_not_a_difference() {
        for target_signed in [true, false] {
            let (target, source) = signed_sides(target_signed, "SELECT 1");
            let c = SchemaComparison::of(&target, &source, MS);
            let left: Vec<String> = c.differences().map(|e| e.key()).collect();
            assert!(left.is_empty(), "target signed {target_signed}: {left:?}");
        }
    }

    /// **An alter that strips the target's signature says so, for a trigger
    /// as for a procedure** — the trigger's sentence read the source's flag,
    /// so a signed target trigger lost its signature with nothing said, and
    /// an unsigned one was warned about a signature it did not have.
    #[test]
    fn an_alter_names_the_targets_signature_it_strips() {
        let (target, source) = signed_sides(true, "SELECT 2");
        let risks = SchemaComparison::of(&target, &source, MS)
            .plan(|_| true)
            .destructive()
            .join(" ");
        assert!(risks.contains("Trigger tr is signed"), "{risks}");
        assert!(risks.contains("Procedure p is signed"), "{risks}");
        let (target, source) = signed_sides(false, "SELECT 2");
        let risks = SchemaComparison::of(&target, &source, MS)
            .plan(|_| true)
            .destructive()
            .join(" ");
        assert!(!risks.contains("signed"), "{risks}");
    }

    /// **A module the source shows no definition for is not planned, and the
    /// plan says so** (S6.1-L1-05): an encrypted view was planned as `CREATE
    /// [OR ALTER] VIEW v AS ;`, one whose header was not read nested its
    /// stored `CREATE` inside another, and an encrypted procedure became a
    /// comment that "succeeded" creating nothing — each a difference the
    /// plan hid. Each is now `unplannable()`, emits nothing, and is named in
    /// `omitted`, whether the target holds it or not.
    #[test]
    fn a_module_the_source_could_not_read_is_disclosed_not_planned() {
        let hidden_view = ms_view(
            "v",
            "",
            TsqlView {
                hidden: true,
                ..TsqlView::default()
            },
        );
        let mut verbatim_view = ms_view(
            "w",
            "CREATE VIEW dbo.w WITH SOMETHING_NEW AS SELECT 1 AS x",
            TsqlView {
                verbatim: true,
                ..TsqlView::default()
            },
        );
        verbatim_view.create_sql = verbatim_view.view_definition.clone();
        let mut hidden_proc = ms_procedure("", false);
        hidden_proc.tsql.hidden = true;
        let source = DbSchema {
            tables: vec![hidden_view, verbatim_view],
            routines: vec![std::sync::Arc::new(hidden_proc)],
            ..Default::default()
        };
        let readable = |name: &str| TableInfo {
            create_sql: Some(format!("CREATE VIEW dbo.{name} AS SELECT 1 AS x")),
            ..ms_view(name, "SELECT 1 AS x", TsqlView::default())
        };
        let present = DbSchema {
            tables: vec![readable("v"), readable("w")],
            routines: vec![std::sync::Arc::new(ms_procedure("SELECT 1", false))],
            ..Default::default()
        };
        for target in [DbSchema::default(), present] {
            let c = SchemaComparison::of(&target, &source, MS);
            for key in ["view:dbo.v", "view:dbo.w", "procedure:dbo.p()"] {
                let e = c
                    .entries
                    .iter()
                    .find(|e| e.key() == key)
                    .unwrap_or_else(|| panic!("{key}"));
                assert!(
                    e.unplannable(),
                    "{key}: {:?} {:?}\n{}\n{}",
                    e.status,
                    e.changes.emit(),
                    e.left_ddl,
                    e.right_ddl
                );
            }
            let plan = c.plan(|_| true);
            assert!(plan.emit().is_empty(), "{:?}", plan.emit());
            assert_eq!(plan.omitted().len(), 3, "{:?}", plan.omitted());
        }
    }

    fn group(members: &[(i32, &str)]) -> DbSchema {
        let mut p = ms_procedure("SELECT 1", false);
        p.name = "grp".into();
        p.tsql.numbered = members.iter().map(|(n, t)| (*n, t.to_string())).collect();
        DbSchema {
            routines: vec![std::sync::Arc::new(p)],
            ..Default::default()
        }
    }

    /// **A numbered group's members are not a difference its plan cannot
    /// resolve, and a group created is created whole** (S6.1-L1-03). The
    /// members were compared but never planned: a target missing `grp;2`
    /// was Differing over two identical `CREATE` panes, with a no-op `CREATE
    /// OR ALTER` of the head as its plan and the same difference after it;
    /// and a group only the source held was created without its members.
    /// A member cannot be altered or dropped apart from its group, so the
    /// members are left out of what is compared — the entry is flagged as
    /// one the comparison cannot vouch for, and the panes show them.
    #[test]
    fn a_numbered_groups_members_are_shown_not_planned_and_created_with_it() {
        let member = "CREATE PROCEDURE dbo.grp;2 AS SELECT 2";
        let c = SchemaComparison::of(&group(&[]), &group(&[(2, member)]), MS);
        let e = c.entries.iter().find(|e| e.name == "grp").expect("grp");
        assert_eq!(e.status, ObjectStatus::Same, "{:?}", e.changes.emit());
        assert!(e.uncertain);
        assert!(e.right_ddl.contains("grp;2") && !e.left_ddl.contains("grp;2"));

        let plan =
            SchemaComparison::of(&DbSchema::default(), &group(&[(2, member)]), MS).plan(|_| true);
        let sql = plan.emit();
        let head = sql
            .iter()
            .position(|s| s.starts_with("CREATE PROCEDURE [dbo].[grp]"))
            .unwrap_or_else(|| panic!("{sql:#?}"));
        let at = sql
            .iter()
            .position(|s| s == member)
            .unwrap_or_else(|| panic!("{sql:#?}"));
        assert!(head < at, "{sql:#?}");
    }

    /// **A group only the source holds, with a member it shows no text for,
    /// is disclosed rather than created without it.** An encrypted `grp;2`
    /// became a comment statement inside the plan, so the group was created
    /// head-only and the Apply reported a success over a member that never
    /// arrived — the unread routine's case one level down. Where the target
    /// holds the group the members are not planned at all, so the pair is
    /// still drafted, and the readable members of a group still create.
    #[test]
    fn a_group_whose_member_the_source_could_not_read_is_disclosed_not_created() {
        let readable = "CREATE PROCEDURE dbo.grp;2 AS SELECT 2";
        let source = group(&[(2, readable), (3, "")]);
        let c = SchemaComparison::of(&DbSchema::default(), &source, MS);
        let e = c.entries.iter().find(|e| e.name == "grp").expect("grp");
        assert!(e.unplannable(), "{:#?}", e.changes.emit());
        let plan = c.plan(|_| true);
        assert!(plan.emit().is_empty(), "{:#?}", plan.emit());
        assert!(
            plan.omitted()
                .iter()
                .any(|o| o.contains("grp") && o.contains("could not be read")),
            "{:?}",
            plan.omitted()
        );

        // Both sides hold it: the head is drafted with the target's members.
        let c = SchemaComparison::of(&group(&[]), &source, MS);
        let e = c.entries.iter().find(|e| e.name == "grp").expect("grp");
        assert!(!e.unplannable() && e.uncertain, "{:?}", e.status);
    }
}
